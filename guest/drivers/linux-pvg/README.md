# Linux graphics driver for the Mac host

This is the Linux guest's driver for the Mac host's graphics device, and the package the Mac app installs it with in an Ubuntu guest. With it, Ubuntu on a Mac draws on the Mac's GPU: weston, GNOME or KDE Plasma, GL through Zink, and Vulkan. It's s3k000's work.

## What you should know

- The device is the one macOS's ParavirtualizedGraphics framework gives a machine. Apple doesn't document its protocol. Everything this driver knows about it was seen from outside, on macOS 27.2.1 (26B131), so a macOS update can change it and break the driver. On the host side the graphics process also uses three framework classes Apple doesn't declare, which `docs/mac-host.md` names.
- Guesthouse isn't affiliated with Apple, and the Mac app isn't distributed through the App Store.
- It's early. It has been tried on one Mac, with Ubuntu 26.04 for arm64 on its own kernel (7.0), and with Debian 13 for arm64 on the kernel of trixie-backports (7.3).

## What's here

| Path | What | Licence |
|---|---|---|
| `driver/` | The kernel module `pvg`: the PCI device and its rings, a display through KMS, buffer objects, the device's tasks and objects, submits with fences and sync objects, and the surface mapper | GPL-2.0, as a Linux kernel module |
| `driver/ruxnpvg_proto.h` | The device's numbers, shared with the Windows driver | MIT |
| `uapi/pvg_drm.h` | What a program includes to reach the driver. Our Vulkan driver's bridge in Mesa builds against it | MIT |
| `package/` | The Ubuntu package: DKMS, our Mesa's place beside Ubuntu's, the desktops, `install.sh`, and the scripts that make it | GPL-2.0-or-later, apart from `build-mesa.sh`, `vm-mesa.sh` and `drirc/` (MIT) |

Each file's SPDX line says its licence, and [LICENSE](LICENSE) says it per folder.

## Building the module

It builds out of tree against a kernel's headers. On Ubuntu 26.04 for arm64, from this folder:

```sh
sudo apt install build-essential linux-headers-$(uname -r)
make -C /lib/modules/$(uname -r)/build M=$PWD/driver modules
sudo insmod driver/pvg.ko
```

It only does anything in a Mac host's guest, where the device is. The CI job in `.github/workflows/linux-pvg.yml` builds it this way against Ubuntu 26.04's headers, and once through DKMS, on every change here.

In a guest the package does it with DKMS instead, which builds the module again for every kernel Ubuntu installs, so a kernel update needs nothing from Guesthouse. `package/dkms/dkms.conf` is that setup; the sources go in `/usr/src/pvg-VERSION` with `driver/` and `uapi/` side by side, as here.

## Secure Boot

The module isn't signed. The Mac app's machines have no Secure Boot (QEMU's firmware there has none), so Linux loads it and notes that it taints the kernel. With Secure Boot on, Ubuntu's kernel would refuse it until DKMS's own key is enrolled with `mokutil`, which needs someone at the firmware's screen.

## The package

The app fetches the package by its manifest from `files.ruxn.com/p/guesthouse-linux-driver/`, a project of its own on the file site, puts it on a small disk labelled `RUXN`, and a service in the installed system runs `install.sh` from it once for each version. The folder holds:

| File | What |
|---|---|
| `install.sh` | Installs the packages below with what they need from Ubuntu's archive, after checking each file against the manifest |
| `pvg-dkms_V_all.deb` | The module's sources for DKMS, loaded at every start |
| `pvg-mesa_V_arm64.deb` | Our Mesa in `/opt/pvg-mesa`, used on the pvg device only. Ubuntu's Mesa stays and serves everything else |
| `guesthouse-desktop_V_all.deb` | weston on the pvg device at boot, at the scale and with the keyboard layout the app gives |
| `guesthouse-gnome_V_all.deb`, `guesthouse-plasma_V_all.deb` | Ubuntu's GNOME or KDE Plasma in weston's place, when the install asked for one |
| `guesthouse-linux-driver-latest.json` | `{"version": V, "files": [{"name": "guesthouse-linux-driver-V-FILE", "as": FILE, "sha256": HEX}], "signature": HEX}` |

The app takes the package only when the manifest carries the release key's signature of its fields (RELEASING.md, "The release key"), which `linux-package.yml` adds as it publishes it, and checks every file against that SHA-256 before it puts it on the disk. `install.sh` comes on the same disk, so its own check against the manifest is of the disk, not of where the package came from.

`install.sh` runs as root, with the network. On the serial port it says exactly `guesthouse: driver installed`, or `guesthouse: driver failed CODE`, where CODE is `root`, `system`, `files`, `network`, `headers`, `packages`, `module` or `account` (its header says what each means). Its log is `/var/log/guesthouse/driver-install.log`.

Each `.deb` has its copyright file in `/usr/share/doc/PACKAGE/copyright`. `pvg-mesa`'s carries Mesa's licence page and every licence text of Mesa's `licenses/` folder, from the commit it was built from.

The version is in `package/version.txt`. In that project each file is published as `guesthouse-linux-driver-V-FILE`, once, and the manifest last; a new version is a new `version.txt`.

### Building it

`package/build-here.sh` makes the folder on Ubuntu 26.04 for arm64 itself, a machine, a runner or a container, with no VM. As root:

```sh
PVG_HEADERS=linux-headers-generic sh guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/build-here.sh $PWD target/linux-pvg/package
```

That's what `.github/workflows/linux-package.yml` runs, and on a push to main it publishes the result. In a container the headers are `linux-headers-generic`, since the container runs another kernel; on a real Ubuntu leave `PVG_HEADERS` out.

`package/make-package.sh` makes the same folder on a Mac, in an Ubuntu 26.04 arm64 VM started by the QEMU that `qemu/mac/build.sh` builds:

```sh
PVG_IMAGE=ubuntu-26.04-server-cloudimg-arm64.img sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 900
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh sudo sh -s < guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/package
```

For a Debian 13 guest the package is made the same way on Debian's own generic arm64 cloud image (`debian-13-generic-arm64.qcow2` from cloud.debian.org) as the build VM, in a VM folder of its own; `vm.sh` notes which system the VM is, and `make-package.sh` keeps that Mesa apart (`target/linux-pvg/mesa-debian-13`). Debian 13's own kernel, 6.12, is too old for the module, so the VM needs the kernel of trixie-backports (7.3), as the guest gets it:

```sh
export PVG_VM=$PWD/target/linux-pvg/vm-debian PVG_VM_PORT=22641
PVG_IMAGE=debian-13-generic-arm64.qcow2 sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 900
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo PVG_HEADERS=linux-headers-arm64/trixie-backports sh -s' < guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo DEBIAN_FRONTEND=noninteractive apt-get -y install linux-image-arm64/trixie-backports'
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/package-debian
```

Its `install.sh` takes Debian 13 alone, its GNOME is Debian's (`gnome/control.debian`), and DKMS builds the module only for kernels from 7.0 on. The Mac app fetches it from a project of its own on the file site (`driver::LINUX_DEBIAN`), which `.github/workflows/linux-package.yml` publishes from a Debian 13 container, with trixie-backports added for the kernel headers.

For a Fedora 45 guest (aarch64) the package is `.rpm` files, made the same way on Fedora's `Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2` (from dl.fedoraproject.org, checked against `Fedora-Cloud-45-1.4-aarch64-CHECKSUM`). When the VM is Fedora, `make-package.sh` makes the packages with `vm-rpms.sh` instead of `vm-debs.sh`: the same five, with the same files and scriptlets, in Fedora's places (`/usr/lib64/gbm`, `/etc/gdm/custom.conf`), with Requires from `*/control.fedora` and the libraries our Mesa links found by rpmbuild. QEMU's socket paths must stay under 104 bytes, so the VM folder is reached by a short link:

```sh
ln -sfn $PWD/target/linux-pvg/fedora/vm /tmp/ghfed
export PVG_VM=/tmp/ghfed PVG_VM_PORT=22651
PVG_IMAGE=Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2 sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 3600
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo sh -s' < guest/drivers/linux-pvg/package/vm-packages.sh
PVG_VM_UP=yes sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/fedora/pkg
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
```

Mesa is built with Fedora's GCC 16, which takes a `-Wnonnull` in Mesa's `src/air` for an error, so `make-package.sh` passes `-Wno-error=nonnull` there; it links no LLVM (mesa_clc is built with Fedora's LLVM 23). dkms brings `kernel-devel-matched` and with it Fedora's newest kernel, so DKMS builds the module for the running kernel and that one (7.2 and 7.3 were tried). dconf owns Fedora's `/etc/dconf/profile/user`, so `guesthouse-gnome` adds its database to that file instead of shipping one. The packages are unsigned: dnf installs them as local files (`install.sh` checks them against the manifest first), but plain `rpm -i` refuses them unless given `--nosignature`.

The Mac app fetches it from a project of its own on the file site (`driver::LINUX_FEDORA`), which `.github/workflows/linux-package.yml` publishes from a `fedora:45` container with no VM: `build-here.sh` takes Fedora 45 and runs `vm-mesa.sh` and `vm-rpms.sh` as the VM does, with `PVG_HEADERS=kernel-devel`. It checks the module by having dnf install `pvg-dkms` and DKMS build it against `kernel-devel`'s newest tree. A container has no kernel in `/lib/modules`, so the check gives that tree the `build` link a kernel package would make.

Both fetch our Mesa at the commit `package/lib.sh` pins and wayland-protocols 1.50 at the sum Mesa's own wrap file names, and check both. `PVG_MESA_TREE` (and `PVG_MESA_COMMIT`) builds from a Mesa tree of your own instead. Nothing in the package is signed and it holds no key.

### Steam, as an option (Fedora)

`package/steam/` makes, apart from the driver's package, what a Fedora 45 guest needs to run Valve's Steam client for x86-64 Linux under FEX: `guesthouse-steam` (the command `guesthouse-steam`, also as `steam`, a menu entry, an AppConfig of FEX's that puts Counter-Strike 2 on FEX's Vulkan thunk to our driver, FEX's settings for every account naming Fedora's x86-64 root file system, and masks for QEMU's x86 entries in binfmt_misc, which would otherwise take x86 programs from FEX) and our build of `fex-emu`. Steam is not in the package: at its first start the command fetches Valve's launcher 1.0.0.87 from repo.steampowered.com, checked by its SHA-256, into `~/.local/share/guesthouse-steam`, and Valve's launcher fetches the client. Steam's own windows are drawn in software by FEX's x86-64 Mesa.

Our `fex-emu` is Fedora's packaging of FEX (its dist-git pull request 24, brought to 2611.1) with one patch, `fex-thunk-fast-fpcr.patch`: eleven Vulkan functions whose code in our driver has no floating-point instruction that FPCR's AFP bits change cross the thunk without FEX's two FPCR writes (`FEX_THUNKFASTFPCR=0` turns it off). **This patch was written with an AI assistant (Claude) and is not part of FEX. FEX takes no AI-written code: do not send it, or anything made from it, to FEX.** Its release, `1.1.guesthouse`, sorts above Fedora's `1` of the same version and below Fedora's next release or version, so Fedora's next FEX replaces ours on `dnf upgrade`.

```sh
export PVG_VM=/tmp/ghfed PVG_VM_PORT=22651
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 3600
PVG_VM_UP=yes sh guest/drivers/linux-pvg/package/steam/make-steam.sh $PWD target/linux-pvg/fedora/steam
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
```

In the guest, after the driver's package: `dnf install ./fex-emu-2611.1-*.rpm ./fex-emu-filesystem-*.rpm ./fex-emu-thunks-*.rpm ./guesthouse-steam-*.rpm`. The Mac app does not offer it yet.

### Our Mesa

The Vulkan driver is KosmicKrisp with a bridge to this driver, and GL is Zink over it. That's s3k000's branch of Mesa, `pvg-air` in [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa). `vm-mesa.sh` builds it for the package: no LLVM linked, through glvnd under the vendor name `pvg`, every library with the run path `/opt/pvg-mesa/lib`.
