"""Run only in the protected release environment, never as part of a build."""
import base64
import os
from pathlib import Path
import re
import subprocess
import tempfile

import distribution as d

CERTIFICATE = "670e42a65aba57b72f8d1323e09524aece5ccfccae646bfa2a31e3381d5981ba"
TOOLS = Path(os.getenv("ANDROID_HOME", "")) / "build-tools" / "37.0.0"


def tool(name, *args, env=None):
    return subprocess.check_output([str(TOOLS / name), *map(str, args)], env=env, encoding="utf-8")


def inspect(apk):
    cert = tool("apksigner", "verify", "--verbose", "--print-certs", apk)
    signers = re.findall(r"certificate SHA-256 digest:\s*([0-9a-fA-F]+)", cert)
    d.require(len(signers) == 1 and signers[0].lower() == CERTIFICATE, "Wrong Android signing identity")
    info = tool("aapt2", "dump", "badging", apk)
    match = re.search(r"package: name='io\.n2k\.sync' versionCode='(\d+)' versionName='([^']+)'", info)
    d.require(match, "Unexpected Android application ID")
    d.require(re.search(r"^(?:minSdkVersion|sdkVersion):'30'", info, re.M), "Minimum Android SDK changed")
    return int(match[1]), match[2]


def sign():
    # Remove secrets from subprocess inheritance before running any CLI.
    keys = {k: os.environ.pop("ANDROID_" + k) for k in
            ("KEYSTORE_BASE64", "KEYSTORE_PASSWORD", "KEY_ALIAS", "KEY_PASSWORD")}
    d.require(os.environ["BUILD_MODE"] == "release" and os.environ["GITHUB_REF"] == "refs/tags/v" + d.version(), "Wrong tag")
    r = d.draft()
    unsigned = [a for a in r["assets"] if a["name"] == "unsigned.apk"]
    signed = [a for a in r["assets"] if a["name"] == d.filename("android")]
    d.require(len(unsigned) <= 1 and len(signed) <= 1 and (unsigned or signed), "Missing or duplicate release APK")
    previous = d.api("releases/latest")
    name = d.filename("android", previous["tag_name"].removeprefix("v"))
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        d.collect(root, {"assets": [a for a in previous["assets"] if a["name"] == name]}, [name])
        old_code, old_version = inspect(root / name)
        d.require(previous["tag_name"] == "v" + old_version, "Previous version mismatch")
        apk = root / d.filename("android")
        if signed:
            d.collect(root, {"assets": signed}, [apk.name])
        else:
            d.collect(root, {"assets": unsigned}, ["unsigned.apk"])
            d.check_digest(root / "unsigned.apk", "android")
            sign_payload(root, apk, keys)
        d.validate_package(apk, "android")
        tool("zipalign", "-c", "-P", "16", "4", apk)
        code, ver = inspect(apk)
        d.require(ver == d.version() and code > old_code, "Android version must increase")
        if not signed:
            d.upload(apk, apk.name)
        if unsigned:
            d.api(f"releases/assets/{unsigned[0]['id']}", "-X", "DELETE")
        d.output("digest", d.sha256(apk))


def sign_payload(root, apk, keys):
    raw = root / "unsigned.apk"
    d.validate_package(raw, "android")
    tool("zipalign", "-P", "16", "-f", "4", raw, root / "aligned.apk")
    store = root / "release.p12"
    store.write_bytes(base64.b64decode(keys["KEYSTORE_BASE64"], validate=True))
    store.chmod(0o600)
    try:
        env = {k: v for k, v in os.environ.items() if k in ("PATH", "HOME", "JAVA_HOME", "LANG")}
        env.update(KS_PASS=keys["KEYSTORE_PASSWORD"], KEY_PASS=keys["KEY_PASSWORD"])
        tool("apksigner", "sign", "--ks", store, "--ks-type", "PKCS12",
             "--ks-key-alias", keys["KEY_ALIAS"], "--ks-pass", "env:KS_PASS", "--key-pass", "env:KEY_PASS",
             "--out", apk, root / "aligned.apk", env=env)
    finally:
        store.unlink(missing_ok=True)


if __name__ == "__main__":
    sign()
