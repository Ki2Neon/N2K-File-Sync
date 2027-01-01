"""Single allowlist for packaging, authenticated draft uploads and downloads."""
import argparse
import hashlib
import json
import os
import re
import subprocess
from pathlib import Path
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"
REPO = "Ki2Neon/N2K-File-Sync"
TARGETS = {
    "windows-x64": ("windows-2025", "Windows-x64-Setup.exe", "Windows x64"),
    "windows-arm64": ("windows-11-arm", "Windows-arm64-Setup.exe", "Windows ARM64"),
    "deb-x64": ("ubuntu-24.04", "Linux-amd64.deb", "Ubuntu・Debian x64"),
    "deb-arm64": ("ubuntu-24.04-arm", "Linux-arm64.deb", "Ubuntu・Debian ARM64"),
    "rpm-x64": ("ubuntu-24.04", "Linux-x86_64.rpm", "Fedora x64"),
    "rpm-arm64": ("ubuntu-24.04-arm", "Linux-aarch64.rpm", "Fedora ARM64"),
    "macos": ("macos-15", "macOS-Universal.dmg", "Mac Intel・Apple Silicon"),
    "android": ("windows-2025", "Android.apk", "Android 11+"),
    "ios": ("macos-15", "iOS-arm64.ipa", "iOS 16+"),
}
VERSION_PATTERN = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
CHECKSUM = "SHA256SUMS.txt"
# One release ships these targets before hands-on testing. This is not a QA approval.
DEVICE_QA_DEFERRED = {
    ("0.6.3", "0.7.0"): {"windows-arm64", "deb-x64", "deb-arm64", "rpm-x64", "rpm-arm64", "macos", "ios"},
}
DEVICE_NOTICE = {"0.7.0": "Windows ARM64、Linux 全 4 種、macOS、iOS は実機未検証。"}


def require(value, error):
    if not value:
        raise ValueError(error)


def version():
    cargo = (ROOT / "crates/app/Cargo.toml").read_text(encoding="utf-8")
    gradle = (ROOT / "android/app/build.gradle.kts").read_text(encoding="utf-8")
    ver = re.search(r'^version = "([^"]+)"', cargo, re.M)[1]
    require(re.fullmatch(VERSION_PATTERN, ver), "Invalid Cargo version")
    require(re.search(r'versionName = "([^"]+)"', gradle)[1] == ver, "Android version mismatch")
    require(f'name = "n2k"\nversion = "{ver}"' in (ROOT / "Cargo.lock").read_text(encoding="utf-8"), "Cargo.lock mismatch")
    return ver


def select(mode, states=None):
    if states is None:
        states = json.loads((ROOT / "scripts/distribution.json").read_text(encoding="utf-8"))
    require(set(states) == set(TARGETS), "Expected explicit state for every known target")
    require(set(states.values()) <= {"public", "testing", "development"}, "Unknown target state")
    require(states["windows-x64"] == states["android"] == "public", "Cannot drop existing releases")
    return [t for t in TARGETS if states[t] == "public" or
            (mode == "qa" and states[t] == "testing") or mode == "ci"]


def filename(target, ver=None):
    return f"N2K-{ver or version()}-{TARGETS[target][1]}"


def staged_name(target, mode):
    if target != "android":
        return filename(target)
    return "unsigned.apk" if mode == "release" else f"n2k-{version()}-local.apk"


def matrix(mode):
    jobs = [{"target": t, "runner": TARGETS[t][0]} for t in select(mode)]
    if "macos" in select(mode):
        jobs.append({"target": "macos-intel-test", "runner": "macos-15-intel"})
    return {"include": jobs}


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_digest(path, target):
    expected = json.loads(os.environ["BUILD_DIGESTS"]).get(target)
    require(sha256(path) == expected, f"Draft differs from {target} build")


def validate_package(path, target):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size > 100_000, f"Missing/truncated {path.name}")
    with path.open("rb") as f:
        head = f.read(8)
        if target.startswith("windows-"):
            require(head.startswith(b"MZ"), "Expected NSIS executable")
        elif target.startswith("deb-"):
            require(head == b"!<arch>\n", "Expected Debian archive")
        elif target.startswith("rpm-"):
            require(head.startswith(b"\xed\xab\xee\xdb"), "Expected RPM")
        elif target == "macos":
            f.seek(-512, 2)
            require(f.read(4) == b"koly", "Expected UDIF disk image")
        else:
            with ZipFile(path) as package:
                require(package.testzip() is None, "Corrupted mobile package")
                names = package.namelist()
                if target == "android":
                    abis = {s.split("/")[1] for s in names if s.startswith("lib/") and s.endswith(".so")}
                    require(abis == {"arm64-v8a", "x86_64"} and
                            all(f"lib/{abi}/libn2k.so" in names for abi in abis), "Unexpected APK ABIs")
                else:
                    require(any(re.fullmatch(r"Payload/[^/]+\.app/Info\.plist", n) for n in names), "Missing iOS app")
                    require(not any(n.endswith("embedded.mobileprovision") for n in names), "Personal signing profile in IPA")


def gh(*args):
    require(os.environ["GITHUB_REPOSITORY"] == REPO, "Unexpected release destination")
    return subprocess.check_output(["gh", *args], encoding="utf-8").strip()


def api(endpoint, *args):
    raw = gh("api", f"repos/{REPO}/{endpoint}", *args)
    return json.loads(raw) if raw else None


def draft():
    release_id = os.environ["DRAFT_ID"]
    require(re.fullmatch(r"\d+", release_id), "Invalid draft id")
    release = api("releases/" + release_id)
    expected = tag(os.environ["BUILD_MODE"])
    require(release["draft"] and release["tag_name"] == expected and
            release["target_commitish"] == os.environ["GITHUB_SHA"], "Unrelated draft or already published")
    return release


def tag(mode):
    return "v" + version() if mode == "release" else "qa-" + os.environ["GITHUB_RUN_ID"]


def output(key, value):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as f:
        print(f"{key}={value}", file=f)


def prepare(mode):
    sha = os.environ["GITHUB_SHA"]
    ref = os.environ["GITHUB_REF"]
    require(mode in ("release", "qa"), "Not a publication build")
    require(ref == ("refs/tags/" + tag(mode) if mode == "release" else "refs/heads/main"), "Wrong ref/version")
    require(api(f"compare/{sha}...main")["status"] in ["ahead", "identical"], "Commit is not on main")
    if mode == "release":
        check_release(sha)
    # Each run owns a unique draft. Never replace a prior published asset or
    # resume a partial upload from another run/commit.
    title = f"N2K {version()}" if mode == "release" else f"Device QA {sha[:12]}"
    marker = "N2K run " + os.environ["GITHUB_RUN_ID"]
    existing = [r for r in api("releases?per_page=100") if r["tag_name"] == tag(mode)]
    if existing:
        require(len(existing) == 1, "Duplicate releases")
        r = existing[0]
        require(r["draft"] and r["target_commitish"] == sha and marker in r["body"], "Conflicting release")
    else:
        r = api("releases", "--method", "POST", "-f", "tag_name=" + tag(mode), "-f", "name=" + title,
                "-f", "target_commitish=" + sha, "-F", "draft=true", "-f", "body=" + marker)
    output("draft", r["id"])


def check_release(sha):
    last = api("releases/latest")
    prev = last["tag_name"].removeprefix("v")
    require(re.fullmatch(VERSION_PATTERN, prev) and
            tuple(map(int, prev.split("."))) < tuple(map(int, version().split("."))), "Version must increase")
    old = {a["name"] for a in last["assets"]}
    new = [t for t in select("release") if t not in ("windows-x64", "android") and filename(t, prev) not in old]
    if new and set(new) == DEVICE_QA_DEFERRED.get((prev, version())):
        print("::notice::" + DEVICE_NOTICE[version()])
        return
    if new:
        runs = api(f"actions/workflows/verify.yml/runs?head_sha={sha}&branch=main&event=workflow_dispatch&status=success")
        require(any(r["head_sha"] == sha and r["conclusion"] == "success" for r in runs["workflow_runs"]),
                "Complete device QA on this exact main commit before tagging: " + ", ".join(new))


def upload(path, name):
    r = draft()
    require(name == Path(name).name and name.isascii(), "Invalid asset name")
    for asset in r["assets"]:
        if asset["name"] == name:
            if asset.get("digest") == "sha256:" + sha256(path):
                return
            raise ValueError("A different file already exists in this draft. Rebuild using a fresh draft.")
    url = r["upload_url"].split("{")[0]
    require(url == f"https://uploads.github.com/repos/{REPO}/releases/{r['id']}/assets", "Unexpected upload URL")
    result = json.loads(gh("api", url + "?name=" + name, "-X", "POST", "-H",
                           "Content-Type: application/octet-stream", "--input", str(path)))
    require(result["state"] == "uploaded" and result["digest"] == "sha256:" + sha256(path), "Upload mismatch")


def collect(directory, release, names):
    assets = release["assets"]
    require(len(assets) == len(names) and {a["name"] for a in assets} == set(names), "Asset set differs from allowlist")
    directory.mkdir(exist_ok=True, parents=True)
    for a in assets:
        path = directory / a["name"]
        require(a["state"] == "uploaded" and not path.exists(), "Unexpected output or incomplete asset")
        with path.open("xb") as f:
            subprocess.run(["gh", "api", f"repos/{REPO}/releases/assets/{a['id']}", "-H", "Accept: application/octet-stream"],
                           stdout=f, check=True)
        require(a["digest"] == "sha256:" + sha256(path), "Downloaded asset does not match GitHub digest")


def verify_draft(mode):
    r = draft()
    files = {(filename(t) if mode == "release" else staged_name(t, mode)): t for t in select(mode)}
    previous_sum = [a for a in r["assets"] if a["name"] == CHECKSUM]
    require(len(previous_sum) <= 1, "Duplicate checksums")
    collect(DIST, {"assets": [a for a in r["assets"] if a["name"] != CHECKSUM]}, files.keys())
    for name, t in files.items():
        validate_package(DIST / name, t)
        if t == "android" and mode == "release":
            require(sha256(DIST / name) == os.environ["ANDROID_DIGEST"], "APK was replaced after signing")
        else:
            check_digest(DIST / name, t)
    sums = "".join(f"{sha256(DIST / name)}  {name}\n" for name in sorted(files))
    (DIST / CHECKSUM).write_bytes(sums.encode())
    if previous_sum:
        require(previous_sum[0]["digest"] == "sha256:" + sha256(DIST / CHECKSUM), "Mismatched checksums on retry")
    else:
        upload(DIST / CHECKSUM, CHECKSUM)
    r = draft()
    verify = DIST / "verified"
    collect(verify, r, [*files, CHECKSUM])
    require(all(sha256(verify / f) == sha256(DIST / f) for f in [*files, CHECKSUM]), "Draft changed")
    return r, files, sums


def report_candidates():
    r, _, sums = verify_draft("qa")
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        print(f"### [実機検証用の下書き]({r['html_url']})", file=summary)
        print(f"対象コミット `{os.environ['GITHUB_SHA']}`\n", file=summary)
        print("Android は開発用署名。配布版が入っていない検証端末を使用。", file=summary)
        print(f"\n```\n{sums}```", file=summary)


def publish():
    r, files, _ = verify_draft("release")
    notes = api("releases/generate-notes", "-X", "POST", "-f", "tag_name=" + r["tag_name"])["body"]
    if version() in DEVICE_NOTICE:
        notes = "**" + DEVICE_NOTICE[version()] + "**\n\n" + notes
    notes += "\n\n" + "\n".join("- " + TARGETS[t][2] for t in files.values())
    notes += "\n\n[導入手順と署名の注意](https://github.com/" + REPO + "/blob/" + r["tag_name"] + "/docs/distribution.md)"
    result = api(f"releases/{r['id']}", "-X", "PATCH", "-F", "draft=false", "-f", "make_latest=true", "-f", "body=" + notes)
    require(not result["draft"], "Publish failed")
    collect(DIST / "public", api(f"releases/{r['id']}"), [*files, CHECKSUM])
    require(all(sha256(DIST / "public" / f) == sha256(DIST / f) for f in [*files, CHECKSUM]), "Published asset mismatch")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("action", choices=["version", "matrix", "prepare", "stage", "candidates", "publish", "pages"])
    p.add_argument("target", nargs="?")
    args = p.parse_args()
    mode = os.environ.get("BUILD_MODE", "ci")
    require(mode in ("ci", "qa", "release"), "Invalid mode")
    if args.action == "version":
        print(version())
    elif args.action == "matrix":
        print(json.dumps(matrix(mode), separators=(",", ":")))
    elif args.action == "prepare":
        prepare(mode)
    elif args.action == "stage":
        target = args.target
        require(target in select(mode), "Disabled platform")
        name = staged_name(target, mode)
        file = DIST / name
        if target == "android" and mode == "release":
            file = DIST / f"n2k-{version()}-release.apk"
        validate_package(file, target)
        if mode != "ci":
            output(target, sha256(file))
            upload(file, name)
    elif args.action == "candidates":
        require(mode == "qa", "Candidates require a device QA run")
        report_candidates()
    elif args.action == "publish":
        require(mode == "release", "Public release requires a tag")
        publish()
    elif args.action == "pages":
        from downloads import update
        update(version(), {filename(t): TARGETS[t][2] for t in select("release")})


if __name__ == "__main__":
    main()
