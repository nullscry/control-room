Name:           control-room
Version:        0.1.3
Release:        1%{?dist}
Summary:        Control panel for the services, checks and maintenance of a few Linux machines
License:        MIT OR Apache-2.0
URL:            https://github.com/nullscry/control-room
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz
ExclusiveArch:  x86_64

# The crates are downloaded during the build (COPR: "internet access during builds").
BuildRequires:  cargo >= 1.95
BuildRequires:  gcc
BuildRequires:  desktop-file-utils

# Programs the app runs on this machine.
Requires:       bash
Requires:       curl
Requires:       fontconfig
Requires:       iproute
Requires:       iputils
Requires:       openssh-clients
Requires:       systemd
Requires:       util-linux
Requires:       hicolor-icon-theme
# Loaded at run time, so RPM can't see that they are needed.
Requires:       libglvnd-egl
Requires:       libwayland-client
Requires:       libwayland-egl
Requires:       libxkbcommon
Recommends:     libglvnd-glx
Recommends:     libX11
Recommends:     libX11-xcb
Recommends:     libXcursor
Recommends:     libXi
Recommends:     libxkbcommon-x11
# Terminal jobs, the sudo password dialog, symbols and notifications.
Recommends:     kitty
Recommends:     (ksshaskpass if plasma-workspace else openssh-askpass)
Recommends:     dejavu-sans-fonts
Recommends:     libnotify
Recommends:     xdg-utils
# Disk health, the Hardware page and device names and makers.
Recommends:     avahi-tools
Recommends:     btrfs-progs
Recommends:     fwupd
Recommends:     glx-utils
Recommends:     hwdata
Recommends:     jq
Recommends:     pciutils
Recommends:     python3
Recommends:     smartmontools
Recommends:     usbutils
Recommends:     vulkan-tools
Suggests:       syncthing

%description
Control Room shows what is running, what is broken and what needs attention on
the few Linux machines you own, and lets you fix it with a click. It covers
systemd services, your own checks and actions, the home network, Syncthing
conflicts, disk health and cleanup. Other machines are reached over plain ssh
and need nothing installed.

%prep
%autosetup

%build
cargo build --release --locked -p control-room

%install
install -Dm755 target/release/control-room -t %{buildroot}%{_bindir}
install -Dm644 art/control-room.desktop -t %{buildroot}%{_datadir}/applications
install -Dm644 art/logo.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/control-room.svg

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/control-room.desktop

%files
%license LICENSE-MIT LICENSE-APACHE
%doc README.md registry.example.toml contrib
%{_bindir}/control-room
%{_datadir}/applications/control-room.desktop
%{_datadir}/icons/hicolor/scalable/apps/control-room.svg

%changelog
* Tue Dec 22 2026 Bartu Sivri <nullscry@nullscry.com> - 0.1.3-1
- Show the memory of every AMD and NVIDIA graphics card, without waking sleeping ones

* Tue Dec 22 2026 Bartu Sivri <nullscry@nullscry.com> - 0.1.2-1
- Show the logo in the sidebar
- Update egui to 0.38 and other dependencies

* Tue Dec 22 2026 Bartu Sivri <nullscry@nullscry.com> - 0.1.1-1
- Allow internet access in the COPR build, so cargo can download the crates

* Tue Dec 22 2026 Bartu Sivri <nullscry@nullscry.com> - 0.1.0-1
- First package
