%bcond_without gtk

Name:           gigamap
Version:        0.1.0
Release:        1%{?dist}
Summary:        See where your disk space went and get it back

License:        GPL-3.0-or-later
URL:            https://github.com/chrismin13/Gigamap
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.zst

BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  rust >= 1.92
%if %{with gtk}
BuildRequires:  appstream
BuildRequires:  blueprint-compiler
BuildRequires:  desktop-file-utils
BuildRequires:  gtk4-devel >= 4.22
BuildRequires:  libadwaita-devel >= 1.9
%endif

Requires:       polkit

%description
Gigamap shows where your disk space went and helps you get it back on atomic
Linux desktops (Fedora Silverblue/Kinoite, Bazzite, Universal Blue) as well as
regular Linux systems. It accounts for btrfs snapshots, ostree system versions,
Flatpak runtimes, and containers in one clear breakdown, and moves personal
data to the Trash instead of deleting it outright.

%prep
%autosetup -n %{name}-%{version} -a 1

%build
cargo build --release --offline --locked -p gigamap-cli
%if %{with gtk}
cargo build --release --offline --locked -p gigamap-gtk
%endif

%install
install -Dm755 target/release/gigamap %{buildroot}%{_bindir}/gigamap
install -Dm644 data/com.chrismin13.Gigamap.policy \
    %{buildroot}%{_datadir}/polkit-1/actions/com.chrismin13.Gigamap.policy

%if %{with gtk}
install -Dm755 target/release/gigamap-gtk %{buildroot}%{_bindir}/gigamap-gtk
install -Dm644 data/com.chrismin13.Gigamap.desktop \
    %{buildroot}%{_datadir}/applications/com.chrismin13.Gigamap.desktop
install -Dm644 data/com.chrismin13.Gigamap.metainfo.xml \
    %{buildroot}%{_datadir}/metainfo/com.chrismin13.Gigamap.metainfo.xml
install -Dm644 data/icons/hicolor/scalable/apps/com.chrismin13.Gigamap.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/com.chrismin13.Gigamap.svg
install -Dm644 data/icons/hicolor/symbolic/apps/com.chrismin13.Gigamap-symbolic.svg \
    %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps/com.chrismin13.Gigamap-symbolic.svg
%endif

%check
%{buildroot}%{_bindir}/gigamap --help >/dev/null
%if %{with gtk}
desktop-file-validate %{buildroot}%{_datadir}/applications/com.chrismin13.Gigamap.desktop
appstreamcli validate --no-net %{buildroot}%{_datadir}/metainfo/com.chrismin13.Gigamap.metainfo.xml
%endif

%files
%license LICENSE
%doc README.md
%{_bindir}/gigamap
%{_datadir}/polkit-1/actions/com.chrismin13.Gigamap.policy
%if %{with gtk}
%{_bindir}/gigamap-gtk
%{_datadir}/applications/com.chrismin13.Gigamap.desktop
%{_datadir}/metainfo/com.chrismin13.Gigamap.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/com.chrismin13.Gigamap.svg
%{_datadir}/icons/hicolor/symbolic/apps/com.chrismin13.Gigamap-symbolic.svg
%endif

%changelog
* Wed Dec 02 2026 Christos Miniotis <info@chrismin13.com> - 0.1.0-1
- Initial RPM package with polkit policy
