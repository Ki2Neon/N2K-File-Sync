#!/usr/bin/env bash
# Build only an unsigned device IPA. No signing identity or account is used.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin ]] || { echo 'iOS ビルドには macOS と Xcode が必要' >&2; exit 1; }
export IPHONEOS_DEPLOYMENT_TARGET=16.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
target=aarch64-apple-ios
xcrun --sdk iphoneos --show-sdk-path >/dev/null
rustup target add "$target"
version=$(awk -F '"' '/^version = /{print $2; exit}' crates/app/Cargo.toml)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'invalid N2K version' >&2; exit 1; }
build=$(awk -F. '{print 1 + $1*1000000 + $2*1000 + $3}' <<< "$version")
cargo build --release --locked --target "$target" -p n2k --bin n2k
tmp=$(mktemp -d "${TMPDIR:-/tmp}/n2k-ios.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
app="$tmp/Payload/N2K.app"
mkdir -p "$app" dist
install -m 0755 "$CARGO_TARGET_DIR/$target/release/n2k" "$app/N2K"
cp ios/Info.plist "$app/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Info.plist"
plutil -replace CFBundleVersion -string "$build" "$app/Info.plist"
plutil -lint "$app/Info.plist"
for spec in 120:60@2x 180:60@3x 152:76@2x 167:83.5@2x; do
    size="${spec%:*}"
    sips -z "$size" "$size" docs/assets/n2k.png --out "$app/Icon${spec#*:}.png" >/dev/null
done
xcrun lipo "$app/N2K" -verify_arch arm64
xcrun vtool -show-build "$app/N2K" | grep -Eq 'platform[[:space:]]+IOS([[:space:]]|$)'
# ld may add a development-only ad hoc signature. Leave re-signing to the recipient.
if codesign -d "$app/N2K" 2>/dev/null; then codesign --remove-signature "$app/N2K"; fi
(cd "$tmp" && /usr/bin/zip -q -r -X N2K.ipa Payload)
/usr/bin/unzip -tq "$tmp/N2K.ipa"
artifact="dist/N2K-$version-iOS-arm64.ipa"
mv "$tmp/N2K.ipa" "$artifact"
echo "Unsigned iOS device archive: $artifact"
