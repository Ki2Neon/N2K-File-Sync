#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export MACOSX_DEPLOYMENT_TARGET=13.0
version=$(python3 scripts/distribution.py version)
for arch in x86_64 aarch64; do
  rustup target add "$arch-apple-darwin"
  cargo build --release --locked --target "$arch-apple-darwin" -p n2k --bin n2k
done
stage=$(mktemp -d)
contents="$stage/N2K.app/Contents"
icons=$(mktemp -d)/N2K.iconset
mkdir -p "$contents/MacOS" "$contents/Resources" "$icons" dist
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" docs/assets/n2k.png --out "$icons/icon_${size}x${size}.png" >/dev/null
  sips -z $((size*2)) $((size*2)) docs/assets/n2k.png --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$contents/Resources/N2K.icns"
lipo -create target/{x86_64,aarch64}-apple-darwin/release/n2k -output "$contents/MacOS/n2k"
lipo -verify_arch arm64 x86_64 "$contents/MacOS/n2k"
cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>n2k</string>
<key>CFBundleName</key><string>N2K</string>
<key>CFBundleIdentifier</key><string>io.n2k.sync</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleIconFile</key><string>N2K</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>CFBundleVersion</key><string>$version</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>登録する機器を探し、許可されたデータを同期します。</string>
<key>NSDocumentsFolderUsageDescription</key><string>選択した書類を同期します。</string>
<key>NSRemovableVolumesUsageDescription</key><string>選択した外部ストレージのデータを同期します。</string>
</dict></plist>
EOF
plutil -lint "$contents/Info.plist"
codesign --force --sign - "$stage/N2K.app"
codesign --verify --strict --all-architectures "$stage/N2K.app"
ln -s /Applications "$stage/Applications"
image="dist/N2K-$version-macOS-Universal.dmg"
hdiutil create -volname N2K -srcfolder "$stage" -format UDZO -ov "$image"
hdiutil verify "$image"
