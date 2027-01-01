#!/usr/bin/env bash
# Build inside a native, disposable Ubuntu or Fedora container.
set -euo pipefail
cd /src
case "$1" in
  deb)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y --no-install-recommends build-essential ca-certificates curl cmake clang pkg-config \
      libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev libxdo-dev libssl-dev \
      libdbus-1-dev libudev-dev dbus-x11 xvfb xauth python3 file
    arch=$(dpkg --print-architecture)
    ;;
  rpm)
    dnf -y install gcc gcc-c++ make cmake clang clang-devel git-core pkgconf-pkg-config \
      gtk3-devel webkit2gtk4.1-devel libappindicator-gtk3-devel libxdo-devel openssl-devel \
      dbus-devel systemd-devel libnotify dbus-x11 xorg-x11-server-Xvfb xorg-x11-xauth rpm-build python3 file
    arch=$(uname -m)
    ;;
  *) exit 2 ;;
esac
export PATH="$HOME/.cargo/bin:$PATH"
curl --fail --silent --show-error --proto '=https' --tlsv1.2 https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$RUST_VERSION"
version=$(python3 scripts/distribution.py version)
export CARGO_PROFILE_TEST_DEBUG=0
cargo build --locked --release -p n2k --bin n2k
RUST_TEST_THREADS=1 dbus-run-session -- xvfb-run -a cargo test --locked --workspace --no-fail-fast
mkdir -p dist
root=$(mktemp -d)
install -Dm755 target/release/n2k "$root/usr/bin/n2k"
install -Dm644 docs/assets/n2k.png "$root/usr/share/pixmaps/n2k.png"
install -Dm644 scripts/linux/n2k.desktop "$root/usr/share/applications/io.n2k.sync.desktop"
install -Dm644 scripts/linux/70-n2k.rules "$root/usr/lib/udev/rules.d/70-n2k.rules"
file "$root/usr/bin/n2k"
ldd "$root/usr/bin/n2k" | tee /tmp/n2k-ldd
if grep -q 'not found' /tmp/n2k-ldd; then exit 1; fi
out="$PWD/dist/N2K-$version-Linux-$arch.$1"
if [[ $1 == deb ]]; then
  mkdir "$root/DEBIAN"
  cat > "$root/DEBIAN/control" <<EOF
Package: n2k
Version: $version
Architecture: $arch
Maintainer: N2K <58184492+Ki2Neon@users.noreply.github.com>
Description: N2K peer-to-peer file and clipboard synchronization
Depends: libc6 (>= 2.35), libgtk-3-0, libwebkit2gtk-4.1-0 (>= 2.40), libayatana-appindicator3-1 | libappindicator3-1, libxdo3, xdg-utils, libstdc++6, libudev1, libdbus-1-3
Recommends: xdg-desktop-portal, gnome-keyring
EOF
  dpkg-deb --root-owner-group --build "$root" "$out"
  test "$(dpkg-deb -f "$out" Version)" = "$version"
  test "$(dpkg-deb -f "$out" Architecture)" = "$arch"
  dpkg-deb --contents "$out"
  apt-get install -y --no-install-recommends "$out"
  cmp "$root/usr/bin/n2k" /usr/bin/n2k
  dpkg -r n2k
else
  top=$(mktemp -d)
  rpmbuild --define "_topdir $top" --define "app_root $root" --define "app_version $version" -bb scripts/linux/n2k.spec
  cp "$top/RPMS/$arch/n2k-$version-1.$arch.rpm" "$out"
  test "$(rpm -qp --qf '%{VERSION}-%{ARCH}' "$out")" = "$version-$arch"
  rpm -qpl "$out"
  dnf -y --setopt=install_weak_deps=False install "$out"
  rpm -V n2k
  rpm -e n2k
fi
test ! -e /usr/bin/n2k
