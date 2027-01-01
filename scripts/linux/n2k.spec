Name: n2k
Version: %{app_version}
Release: 1
Summary: N2K peer-to-peer file and clipboard synchronization
License: LicenseRef-Proprietary
URL: https://github.com/Ki2Neon/N2K-File-Sync
Requires: webkit2gtk4.1 >= 2.40, gtk3, libnotify, libappindicator-gtk3, xdg-utils
Recommends: xdg-desktop-portal, gnome-keyring
%global debug_package %{nil}

%description
Synchronize files and clipboard directly between registered devices.

%install
mkdir -p %{buildroot}
cp -a %{app_root}/usr %{buildroot}/

%files
/usr/bin/n2k
/usr/share/applications/io.n2k.sync.desktop
/usr/share/pixmaps/n2k.png
/usr/lib/udev/rules.d/70-n2k.rules
