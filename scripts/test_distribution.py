import os
import json
import plistlib
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.parse import quote
from zipfile import ZipFile

import altstore
import distribution as d
import downloads
import sign_android


class DistributionTest(unittest.TestCase):
    def test_first_release_does_not_link_unverified_packages(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            self.assertTrue((d.ROOT / "docs/distribution.md").is_file())
            for f in ("README.md", "docs/index.html"):
                shutil.copyfile(d.ROOT / f, root / f)
            files = [d.filename(t, "1.2.3") for t in ("windows-x64", "android")]
            downloads.update("1.2.3", files, root)
            page = root / "docs/index.html"
            first = page.read_text(encoding="utf-8")
            self.assertEqual(first.count("data-package="), 2)
            self.assertNotIn("altstore-classic://", first)
            self.assertNotIn("/n2k.exe", first)
            self.assertNotIn("releases/download/v0.6.2/", first)
            downloads.update("1.2.3", files, root)
            self.assertEqual(page.read_text(encoding="utf-8"), first)
            full = [d.filename(t, "2.0.1") for t in d.TARGETS]
            downloads.update("2.0.1", full, root)
            for f in (page, root / "README.md"):
                text = f.read_text(encoding="utf-8")
                for name in full:
                    self.assertIn("/v2.0.1/" + name, text)
            self.assertEqual(page.read_text(encoding="utf-8").count("data-package="), 9)
            self.assertIn("altstore-classic://source?url=" + quote(altstore.SOURCE_URL, safe=""),
                          page.read_text(encoding="utf-8"))
            self.assertNotIn(d.DEVICE_NOTICE["0.7.0"], page.read_text(encoding="utf-8"))
            downloads.update("0.7.0", [d.filename(t, "0.7.0") for t in d.TARGETS], root)
            self.assertIn(d.DEVICE_NOTICE["0.7.0"], page.read_text(encoding="utf-8"))

    def test_altstore_uses_ipa_metadata_and_preserves_version_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "source.json"
            ipa = Path(tmp) / "N2K.ipa"
            date = "2027-01-01T14:21:05Z"
            privacy = {"NSCameraUsageDescription": "登録用の QR コードを読む。"}

            def pack(ver, build):
                info = dict(privacy, CFBundleIdentifier="io.n2k.sync", CFBundleShortVersionString=ver,
                            CFBundleVersion=build, MinimumOSVersion="16.0")
                with ZipFile(ipa, "w") as z:
                    z.writestr("Payload/N2K.app/N2K", bytes(101000))
                    z.writestr("Payload/N2K.app/Info.plist", plistlib.dumps(info))

            pack("0.7.0", "7001")
            altstore.update(path, ipa, "0.7.0", date)
            old = json.loads(path.read_bytes())["apps"][0]["versions"][0]
            self.assertEqual(old["buildVersion"], "7001")
            self.assertEqual(old["sha256"], d.sha256(ipa))
            self.assertEqual(old["size"], ipa.stat().st_size)
            self.assertEqual(old["date"], date)
            self.assertEqual(old["minOSVersion"], "16.0")
            self.assertTrue(old["downloadURL"].endswith("/v0.7.0/N2K-0.7.0-iOS-arm64.ipa"))
            with self.assertRaisesRegex(ValueError, "IPA identity"):
                altstore.update(path, ipa, "0.7.1", date)
            pack("0.7.1", "7002")
            altstore.update(path, ipa, "0.7.1", date)
            expected = path.read_bytes()
            altstore.update(path, ipa, "0.7.1", date)
            app, = json.loads(expected)["apps"]
            self.assertEqual(app["bundleIdentifier"], "io.n2k.sync")
            self.assertEqual(app["appPermissions"], {"entitlements": [], "privacy": privacy})
            self.assertEqual(app["versions"][0]["version"], "0.7.1")
            self.assertEqual(app["versions"][1:], [old])
            pack("0.7.1", "7003")
            with self.assertRaisesRegex(ValueError, "replace"):
                altstore.update(path, ipa, "0.7.1", date)
            pack("0.7.0", "7001")
            with self.assertRaisesRegex(ValueError, "roll back"):
                altstore.update(path, ipa, "0.7.0", date)
            self.assertEqual(path.read_bytes(), expected)

    @patch.dict(os.environ, {"GITHUB_SHA": "abc", "BUILD_DIGESTS": '{"ios":"wrong"}'})
    def test_altstore_only_uses_the_public_tag_and_original_build(self):
        release = {"draft": False, "prerelease": False, "tag_name": "v" + d.version(), "target_commitish": "abc",
                   "published_at": "2027-01-01T14:21:05Z", "assets": [{"name": d.filename("ios")}]}
        for edit in ({"draft": True}, {"prerelease": True}, {"target_commitish": "def"}, {"tag_name": "v0.0.0"}):
            with patch.object(d, "api", return_value={**release, **edit}), self.assertRaisesRegex(ValueError, "public"):
                altstore.publish_source(None)

        def collect(directory, release, names):
            (directory / names[0]).write_bytes(b"changed")

        with patch.object(d, "api", return_value=release), patch.object(d, "collect", side_effect=collect), \
                self.assertRaisesRegex(ValueError, "differs from ios build"):
            altstore.publish_source(None)

    def test_device_qa_deferral_only_for_the_seven_launch_packages(self):
        last = {"tag_name": "v0.6.3", "assets": [{"name": d.filename(t, "0.6.3")}
                                                 for t in ("windows-x64", "android")]}
        with patch.object(d, "version", return_value="0.7.0"), patch.object(d, "select", return_value=list(d.TARGETS)):
            with patch.object(d, "api", return_value=last) as api:
                d.check_release("abc")
                api.assert_called_once_with("releases/latest")
        for ver, targets in [("0.7.1", list(d.TARGETS)), ("0.7.0", ["windows-x64", "android", "ios"])]:
            with patch.object(d, "version", return_value=ver), patch.object(d, "select", return_value=targets), \
                    patch.object(d, "api", side_effect=[last, {"workflow_runs": []}]):
                with self.assertRaisesRegex(ValueError, "Complete device QA"):
                    d.check_release("abc")

    def test_build_digest_is_independent_of_github_download(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "unsigned.apk"
            p.write_bytes(b"verified")
            with patch.dict(os.environ, {"BUILD_DIGESTS": json.dumps({"android": d.sha256(p)})}):
                d.check_digest(p, "android")
                p.write_bytes(b"changed")
                with self.assertRaises(ValueError):
                    d.check_digest(p, "android")

    def test_android_identity_and_minimum_sdk(self):
        good = "V3.0 Signer: certificate SHA-256 digest: " + sign_android.CERTIFICATE
        info = "package: name='io.n2k.sync' versionCode='10' versionName='0.6.3'\nminSdkVersion:'30'"
        with patch.object(sign_android, "tool", side_effect=[good, info]):
            self.assertEqual(sign_android.inspect("a.apk"), (10, "0.6.3"))
        for cert, metadata in [(good + "a", info), (good, info.replace("io.n2k", "other")),
                               (good, info.replace("30", "31"))]:
            with patch.object(sign_android, "tool", side_effect=[cert, metadata]), self.assertRaises(ValueError):
                sign_android.inspect("a.apk")

    def test_allowlist(self):
        states = {k: "development" for k in d.TARGETS}
        states.update({"windows-x64": "public", "android": "public", "deb-x64": "testing"})
        self.assertEqual(d.select("release", states), ["windows-x64", "android"])
        self.assertIn("deb-x64", d.select("qa", states))
        self.assertNotIn("ios", d.select("qa", states))
        self.assertEqual(len(d.select("ci", states)), 9)
        states["android"] = "testing"
        with self.assertRaises(ValueError):
            d.select("release", states)

    def test_filenames(self):
        names = {d.filename(t) for t in d.TARGETS}
        self.assertEqual(len(names), 9)
        self.assertTrue(all(n.endswith(("Setup.exe", ".deb", ".rpm", ".ipa", ".dmg", ".apk")) for n in names))
        self.assertNotIn("n2k.exe", names)

    def test_guard_before_publication(self):
        with self.assertRaises(ValueError):
            d.collect(None, {"assets": [{"name": "unsigned.apk"}]}, ["signed.apk"])
        with self.assertRaises(ValueError):
            d.collect(None, {"assets": []}, ["signed.apk"])
        with self.assertRaises(ValueError):
            d.collect(None, {"assets": [{"name": "x"}] * 2}, ["x"])

    def test_candidates_and_releases_have_different_verified_apks(self):
        for mode in ("qa", "release"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as root:
                dist = Path(root) / "local"
                windows = d.filename("windows-x64")
                android = d.filename("android") if mode == "release" else d.staged_name("android", mode)
                payloads = {windows: b"MZ" + bytes(101000)}
                apk = Path(root) / "test.apk"
                with ZipFile(apk, "w") as z:
                    for abi in ("arm64-v8a", "x86_64"):
                        z.writestr("lib/" + abi + "/libn2k.so", bytes(101000))
                payloads[android] = apk.read_bytes()
                build = {"windows-x64": d.hashlib.sha256(payloads[windows]).hexdigest(),
                         "android": "unsigned hash" if mode == "release" else d.sha256(apk)}
                env = {"BUILD_DIGESTS": json.dumps(build), "ANDROID_DIGEST": d.sha256(apk)}

                def draft():
                    return {"assets": [{"id": k, "name": k, "state": "uploaded",
                                         "digest": "sha256:" + d.hashlib.sha256(v).hexdigest()}
                                        for k, v in payloads.items()]}

                def download(args, stdout, check):
                    stdout.write(payloads[args[2].split("/")[-1]])

                def upload(path, name):
                    self.assertEqual(name, d.CHECKSUM)
                    payloads[name] = path.read_bytes()

                with (patch.dict(os.environ, env), patch.object(d, "DIST", dist),
                      patch.object(d, "draft", side_effect=draft),
                      patch.object(d, "select", return_value=["windows-x64", "android"]),
                      patch.object(d.subprocess, "run", side_effect=download),
                      patch.object(d, "upload", side_effect=upload) as put):
                    _, files, sums = d.verify_draft(mode)
                    self.assertEqual(set(files), {windows, android})
                    self.assertEqual(payloads[d.CHECKSUM], sums.encode())
                    self.assertNotIn("unsigned.apk", sums)
                    self.assertIn(d.sha256(apk) + "  " + android, sums)
                    shutil.rmtree(dist)
                    d.verify_draft(mode)
                    put.assert_called_once()
                    shutil.rmtree(dist)
                    payloads[windows] += b"replaced"
                    with self.assertRaisesRegex(ValueError, "differs from windows-x64"):
                        d.verify_draft(mode)

    @patch.dict(os.environ, {"DRAFT_ID": "77", "BUILD_MODE": "release", "GITHUB_SHA": "abc"})
    def test_draft_is_bound_to_commit_and_tag(self):
        r = {"draft": True, "target_commitish": "abc", "tag_name": "v" + d.version()}
        with patch.object(d, "api", return_value=r):
            self.assertEqual(d.draft(), r)
            for edit in ({"draft": False}, {"target_commitish": "def"}, {"tag_name": "v0.0.1"}):
                with patch.object(d, "api", return_value={**r, **edit}), self.assertRaises(ValueError):
                    d.draft()

    def test_new_targets_require_qa_at_the_tagged_commit(self):
        last = {"tag_name": "v0.1.0", "assets": []}
        with patch.object(d, "select", return_value=["android", "ios"]):
            for sha in ("invalid", "abc"):
                result = {"workflow_runs": [{"head_sha": sha, "conclusion": "success"}]}
                with patch.object(d, "api", side_effect=[last, result]):
                    if sha == "abc":
                        d.check_release(sha)
                    else:
                        with self.assertRaises(ValueError):
                            d.check_release("abc")

    def test_package_formats(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "file"
            path.write_bytes(b"A" * 101000)
            for target in ("windows-x64", "deb-x64", "rpm-arm64", "macos"):
                with self.assertRaises(ValueError):
                    d.validate_package(path, target)
            with ZipFile(path, "w") as z:
                z.writestr("lib/arm64-v8a/libn2k.so", b"A" * 101000)
            with self.assertRaises(ValueError):
                d.validate_package(path, "android")
            with ZipFile(path, "a") as z:
                z.writestr("lib/x86_64/libn2k.so", b"B")
            d.validate_package(path, "android")
            with ZipFile(path, "w") as z:
                z.writestr("Payload/N2K.app/Info.plist", b"A" * 101000)
                z.writestr("Payload/N2K.app/embedded.mobileprovision", b"test")
            with self.assertRaises(ValueError):
                d.validate_package(path, "ios")
