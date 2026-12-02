# SPDX-License-Identifier: GPL-2.0-or-later
# guesthouse-steam: Steam as an option in a Fedora guest of Guesthouse's.
# vm-steam.sh fills in @VERSION@ and builds it from this folder's files.
Name:       guesthouse-steam
Version:    @VERSION@
Release:    1%{?dist}
Summary:    Guesthouse: Valve's Steam client under FEX, fetched at its first start
License:    GPL-2.0-or-later
URL:        https://github.com/ruxnlabs/guesthouse
BuildArch:  noarch
Source0:    guesthouse-steam
Source1:    guesthouse-steam.desktop
Source2:    Steam_730_cs2.json
Source3:    vulkan-thunk.json
Source4:    copyright
Source5:    fex-config.json
# Guesthouse's own build of FEX (2611.1-1.1.guesthouse, with the
# ThunkFastFPCR patch) or any later one, Fedora's included.
Requires:   fex-emu >= 2611.1
Requires:   fex-emu-thunks >= 2611.1
Requires:   fex-emu-rootfs-fedora
Requires:   pvg-mesa
Requires:   curl
Requires:   tar
Requires:   gzip
Requires:   coreutils
Requires:   bash
# The x86 programs are FEX's: QEMU's x86 entries in binfmt_misc would take them.
Requires(post): systemd
# /usr/bin/steam is ours here.
Conflicts:  steam

%description
Steam as an option in a Fedora guest on the Mac: a menu entry and the command
guesthouse-steam (and steam), which run Valve's Steam client for x86-64 Linux
under FEX. Steam itself is not in this package: at the first start the command
fetches Valve's launcher from repo.steampowered.com (a fixed version, checked by
its SHA-256) into the person's data folder, and Valve's launcher fetches the
client, as on any Linux. Steam's own terms apply to it.

Steam's own windows are drawn by FEX's x86-64 Mesa in software. Counter-Strike 2
draws through FEX's Vulkan thunk on Guesthouse's driver (pvg-mesa), by an
AppConfig of FEX's. FEX's settings for every account name Fedora's x86-64 root
file system (fex-emu-rootfs-fedora). QEMU's x86 entries in binfmt_misc are masked, so that x86
programs go to FEX.

Guesthouse's fex-emu, built beside this package, carries a patch that is not
part of FEX (ThunkFastFPCR). This patch was written with an AI assistant
(Claude) and is not part of FEX; do not send it upstream.

%prep

%build

%install
install -Dpm 0755 %{SOURCE0} %{buildroot}%{_bindir}/guesthouse-steam
ln -s guesthouse-steam %{buildroot}%{_bindir}/steam
install -Dpm 0644 %{SOURCE1} %{buildroot}%{_datadir}/applications/guesthouse-steam.desktop
install -Dpm 0644 %{SOURCE2} %{buildroot}%{_datadir}/fex-emu/AppConfig/Steam_730_cs2.json
install -Dpm 0644 %{SOURCE3} %{buildroot}%{_datadir}/guesthouse/steam/vulkan-thunk.json
# FEX's own settings for every account: Fedora's x86-64 root file system
# (fex-emu-rootfs-fedora). An account's ~/.fex-emu/Config.json still wins.
install -Dpm 0644 %{SOURCE5} %{buildroot}%{_datadir}/fex-emu/Config.json
install -Dpm 0644 %{SOURCE4} %{buildroot}%{_docdir}/guesthouse-steam/copyright
install -d %{buildroot}%{_sysconfdir}/binfmt.d
for n in qemu-x86_64 qemu-i386 qemu-i486; do
	ln -s /dev/null %{buildroot}%{_sysconfdir}/binfmt.d/$n-static.conf
done

%post
# QEMU's x86 entries out of binfmt_misc now, not only from the next boot.
for n in qemu-x86_64 qemu-i386 qemu-i486; do
	[ -e /proc/sys/fs/binfmt_misc/$n ] && echo -1 > /proc/sys/fs/binfmt_misc/$n || :
done
/bin/systemctl try-restart systemd-binfmt.service > /dev/null 2>&1 || :

%postun
if [ $1 -eq 0 ]; then
	/bin/systemctl try-restart systemd-binfmt.service > /dev/null 2>&1 || :
fi

%files
%{_bindir}/guesthouse-steam
%{_bindir}/steam
%{_datadir}/applications/guesthouse-steam.desktop
%{_datadir}/fex-emu/AppConfig/Steam_730_cs2.json
%config(noreplace) %{_datadir}/fex-emu/Config.json
%dir %{_datadir}/guesthouse
%{_datadir}/guesthouse/steam/
%{_sysconfdir}/binfmt.d/qemu-x86_64-static.conf
%{_sysconfdir}/binfmt.d/qemu-i386-static.conf
%{_sysconfdir}/binfmt.d/qemu-i486-static.conf
%dir %{_docdir}/guesthouse-steam
%{_docdir}/guesthouse-steam/copyright

%changelog
* Wed Dec 02 2026 Guesthouse contributors <144541403+s3k000@users.noreply.github.com> - @VERSION@-1
- Steam under FEX as an option for Fedora guests
