import os
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from zipfile import ZipFile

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
