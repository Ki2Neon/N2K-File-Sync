"""Build the AltStore Classic source from the same public IPA as the site."""
import json
import os
import plistlib
import tempfile
from pathlib import Path
from zipfile import ZipFile

import distribution as d
from distribution import require

SITE = "https://ki2neon.github.io/N2K-File-Sync/"
SOURCE_URL = SITE + "source.json"
BUNDLE_ID = "io.n2k.sync"


def update(path, ipa, ver, published_at):
    d.validate_package(ipa, "ios")
    with ZipFile(ipa) as package:
        # ios.sh strips the signature and packages one app without extensions.
        require("Payload/N2K.app/N2K" in package.namelist() and
                [n for n in package.namelist() if n.endswith("/Info.plist")] == ["Payload/N2K.app/Info.plist"],
                "Unexpected iOS bundle layout; check AltStore permissions")
        info = plistlib.loads(package.read("Payload/N2K.app/Info.plist"))
    require(info["CFBundleIdentifier"] == BUNDLE_ID and info["CFBundleShortVersionString"] == ver,
            "IPA identity differs from release")
    privacy = {k: v for k, v in info.items() if "UsageDescription" in k}
    require(all(isinstance(v, str) and v.strip() for v in privacy.values()), "Missing iOS usage description")
    entry = {
        "version": ver,
        "buildVersion": info["CFBundleVersion"],
        "date": published_at,
        "downloadURL": f"https://github.com/{d.REPO}/releases/download/v{ver}/{d.filename('ios', ver)}",
        "size": ipa.stat().st_size,
        "sha256": d.sha256(ipa),
        "minOSVersion": info["MinimumOSVersion"],
    }
    versions = []
    if path.exists():
        previous, = json.loads(path.read_text(encoding="utf-8"))["apps"]
        require(previous["bundleIdentifier"] == BUNDLE_ID, "Unexpected AltStore app")
        versions = previous["versions"]
        if versions and versions[0]["version"] == ver:
            require(versions[0] == entry, "Cannot replace a published IPA")
            versions = versions[1:]
        # Classic uses the first compatible version, regardless of its release date.
        require(all(tuple(map(int, v["version"].split("."))) < tuple(map(int, ver.split("."))) for v in versions),
                "Refusing to roll back the AltStore source")

    source = {
        "name": "N2K",
        "website": SITE,
        "apps": [{
            "name": "N2K",
            "bundleIdentifier": BUNDLE_ID,
            "developerName": "Ki2Neon",
            "subtitle": "PC と iPhone・iPad を LAN で直接同期",
            "localizedDescription": "ファイルの同期、写真・動画のバックアップ、クリップボードの共有に対応。"
                                    "クラウドや N2K アカウントは不要。クリップボードはアプリを前面にして使用。"
                                    "バックグラウンド同期は iOS の制限を受ける。",
            "iconURL": SITE + "assets/n2k.png",
            "tintColor": "#2364F0",
            "category": "utilities",
            "versions": [entry, *versions],
            "appPermissions": {"entitlements": [], "privacy": privacy},
        }],
        "news": [],
    }
    path.write_bytes((json.dumps(source, ensure_ascii=False, indent=2) + "\n").encode("utf-8"))


def publish_source(path):
    ver = d.version()
    release = d.api("releases/latest")
    require(not release["draft"] and not release["prerelease"] and release["published_at"] and
            release["tag_name"] == "v" + ver and release["target_commitish"] == os.environ["GITHUB_SHA"],
            "Expected the latest public release from this tag")
    name = d.filename("ios", ver)
    assets = [a for a in release["assets"] if a["name"] == name]
    with tempfile.TemporaryDirectory() as tmp:
        d.collect(Path(tmp), {"assets": assets}, [name])
        ipa = Path(tmp) / name
        d.check_digest(ipa, "ios")
        update(path, ipa, ver, release["published_at"])


if __name__ == "__main__" and "ios" in d.select("release"):
    publish_source(Path("docs/source.json"))
