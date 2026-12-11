# Guesthouse for macOS

A Mac app that runs a Windows or Ubuntu virtual machine on Apple silicon, with the machine drawing on the Mac's own GPU. The desktop window (`mac/app`) uses the shared GPUI UI (`shared/ui`), the viewer (`mac/screen`) is a standalone AppKit/Metal window with a floating top pill, and a background agent (`mac/Agent`) owns the running machines so they carry on when the app quits. It shares its rules with the Linux and Windows hosts through the crates in `shared/`, and the Mac's part of it is `mac/host`.

I'm saying the awkward parts first, because you should know them before you build it.

## What you should know

- The graphics process, `guesthouse-pvg-host`, uses three classes of Apple's ParavirtualizedGraphics framework that Apple doesn't declare. QEMU's patch that lists them does the same. They are not a public interface, so a macOS update can break them, and then a machine has no screen until the host is changed.
- Guesthouse isn't made, endorsed or supported by Apple. macOS and Apple silicon are theirs.
- It is not on the App Store and won't be. The App Store's sandbox would not let it do this. You build it, or you take a build signed with a Developer ID.
- It needs macOS 27 and a Mac with Apple silicon.

## What works

- Making a machine from a disk image, or installing Windows 11 for ARM from an ISO you give it, or Ubuntu, which it downloads and checks against Ubuntu's checksums. The app installs Ubuntu with GNOME. The agent's install request also takes Debian 13 and Fedora 45, each downloaded and checked against the sums its project publishes (`mac/host/src/install/debian.rs`, `fedora.rs`); the app doesn't offer them.
- Starting, shutting down and turning off a machine, with the machine's screen in a window, the keyboard and the mouse.
- Copied text shared between the Mac and a Linux or Windows machine while its window is open: what you copy on the Mac can be pasted in the machine once you are at its window, and what is copied there on the Mac. Text only, up to 1 MiB, with a switch for each machine under Sharing, off until you turn it on (`clipboard` in its machine.json). The guest's end is a helper in the Linux driver package's desktop (`guest/drivers/linux-pvg/package/desktop/clipboard`), which needs `wl-clipboard`. The way back to the Mac needs a desktop with Wayland's data-control protocol, which Plasma has; it has been tried with Fedora and Plasma only. A Windows machine's end is `guest/drivers/windows-pvg/clipboard/`, which its install compiles in the guest and starts at every sign-in; it needs virtio-win's serial driver (`vioser`), which the install takes from virtio-win's pinned ISO and puts in at the first logon. The helper runs with the person's ordinary rights, and vioser's ports let only SYSTEM and administrators open them, so the helper's install also gives vioser's port class read and write for the people signed in at the machine (and no one else) and restarts the serial device; a helper that is in but whose port is still shut to them is reported as not in (`0xportclosed`). It has been tried both ways on a Windows 11 ARM machine, with the helper started at sign-in by an administrator's account with UAC on; a standard account has not been tried.
- Sound output for Linux and Windows machines (Intel HD Audio with a line out and no microphone), which plays through the Mac's sound when the QEMU that starts it was built with CoreAudio, as `qemu/mac/build.sh` builds it. With an older QEMU the machine has the card and is silent.
- Shared folders for Linux (`virtio-9p` with mount tag `guesthouse-share`) and Windows (`guesthouse-share` WebDAV over NAT networking).
- Hardware video decode for Windows guests, H.264 and HEVC, through VideoToolbox in `guesthouse-vdec` (`mac/vdec/`). The agent starts it with each Windows machine, and the guest reaches it over the virtio-serial port `com.ruxn.guesthouse.vdec`. The guest's end is a Media Foundation decoder, `ruxnmft` (`guest/drivers/windows-pvg/ruxnmft/`), that takes H.264 or HEVC and gives NV12. The Windows driver package doesn't carry it yet, so a guest has it only once it is built and registered there by hand.
- A Linux machine's processors in x86's memory ordering, for x86 programs under FEX: `"tso": true` in the machine's `machine.json` (no window sets it yet). The QEMU must have `-accel hvf,tso=on` (`qemu/mac/patches/0013-hvf-tso.patch`); the agent asks it and starts the machine without the mode, with a line in its log, when it does not know it. The guest learns it at every boot from the firmware file `opt/com.ruxn.guesthouse/tso`, which is there only when the mode is on; FEX's own ordering can be turned off in the guest then, and only then (`FEX_TSOENABLED=0`). The Linux driver package's desktop does that at every boot before anyone signs in (`guest/drivers/linux-pvg/package/desktop/fex-ordering`): `FEX_TSOENABLED=0` for every session while the file says 1, `1` otherwise. Tried with Fedora 45 and Plasma.
- A choice for each Linux machine under Hardware, Graphics, of how its programs reach the GPU: Kosmodrom or PVG (`guest_graphics` in its `machine.json`, `kosm` or `pvg`). The guest is told at every start as the firmware file `opt/com.ruxn.guesthouse/graphics`, and the Linux driver package writes it into the `default` line of `/etc/guesthouse/graphics.conf` before the desktop starts, so a change counts from the next start. A machine the app installs starts with Kosmodrom; one without the key is told nothing and keeps the guest's own file. From driver package 0.1.16 on a guest's programs take Kosmodrom whatever it is told (it has no other way for them, and without this Mac's Kosmodrom they draw in software); an older package's go through the device when told `pvg` or when this Mac has no Kosmodrom. Windows machines have no such choice.
- On guarded Windows machines, driver package 0.3.239 introduces live resize on the standalone Kosmodrom display. During setup the Mac selects the device when the package carries the session helper. On subsequent starts it uses the driver version Windows reported. The helper applies window and fullscreen size changes at sign-in while the miniport keeps the monitor connected. An explicit `graphics_device` setting takes precedence.
- A Linux machine gets a graphics device with Kosmodrom's part alone once its guest has a driver for it: QEMU's `pvg-fwd` with `kosm-only=on`, an identity of its own (1af4:10f1) and no ParavirtualizedGraphics device behind it, and a graphics process started with `--kosm-only` that makes no device of Apple's framework. Its programs, its buffers and its whole display go through Kosmodrom (protocol 1.9, where the helper keeps the guest's surfaces itself), so the guest needs a driver package that knows this device. The firmware's picture comes from `kosmfb.rom` (`mac/pvgfb` built for this device), the machine's own if its folder has one and else the app's; without it the start is dark until the guest's kernel driver is up. A guest whose module does not know the device has no desktop on it, so a machine moves by a rule (`mac/host/src/graphics_device.rs`): it has the device when the driver version its guest last reported is 0.1.16 or newer, and keeps Apple's device until then, while it is being installed, when Graphics under Hardware is PVG, and when this start's QEMU or graphics process cannot make the device. `"graphics_device": "pvg"` or `"kosm"` in its `machine.json` says the device by hand and is never changed. A snapshot keeps the reported version with the disk and going back puts it back, so a disk from before a driver went in starts on the device its module knows.
- The Windows graphics driver and the Ubuntu one, installed at the end of an install. The Windows driver is test signed, so a Windows guest runs with test signing on.
- Viewing a machine from another device, with pairing. It needs `rmhost`, which is in `mac/rmhost` and built with `sh mac/rmhost/build.sh`.
- Sending a bug report, with a preview of what is in it first.
- Snapshots of a machine that is turned off: taking one, going back to one and deleting one. Each is a clone of the disk and the firmware settings, so it shares space with them until either changes.

## What doesn't work yet

- There is no stable release yet, only nightly builds. The nightly builds are signed with a Developer ID and notarised. The Windows and Linux guest driver packages are published, and an install downloads them.
- Windows needs an installer you download yourself. Microsoft's page can't be automated.
- No machine has a microphone.
- There is no video encode for a guest, and the Windows driver offers Direct3D 11 no video decoder (it reports no decoder profiles), so only Media Foundation reaches the decode.
- A snapshot of a running machine. A machine has to be turned off to take one or go back to one, and its disk has to be on an APFS volume with its folder.
- An install doesn't set a guest up for sound yet. A Fedora guest sees the card and has no driver for it until `kernel-modules` is installed for its kernel, as Fedora's cloud image leaves the sound drivers out, and it has no sound server.
- The screen window doesn't pass every key to the guest. Command-Tab, Mission Control, and the Globe key stay with the Mac.
- It has been tried on one Mac and one kind of GPU. Expect rough edges.

## Build

You need Xcode 27, XcodeGen and Rust with the `aarch64-apple-darwin` target. The graphics process and QEMU with the `pvg-fwd` device are in `mac/pvg-host` and `qemu/mac/`, and `docs/mac-host.md` says how to build them. The nightly build carries them inside the app. An app you build yourself finds them through its Settings or an environment variable, or in `Contents/Helpers` if you put them there with `mac/nightly.sh --helpers`.

```sh
./build.sh
```

That runs `build-core.sh` (cargo builds the GPUI app, the viewer and the Rust core, `mac/host`, with its `guesthouse-share` and `guesthouse-vm`; it also builds `guesthouse-frame-snap` and `guesthouse-vdec`), `xcodegen generate` and `xcodebuild`. The app ends up in `build/dd/Build/Products/Release/Guesthouse.app`, signed ad hoc, or with your certificate if you set `GUESTHOUSE_SIGN_IDENTITY`.

The core's tests run without a guest:

```sh
cargo test -p guesthouse-host-mac
```

## Where things are

- `mac/host/` is the Rust core: machines, the agent, installs, reports, the rules of the app's pages. The agent's Swift shell calls it through `mac/host/include/guesthouse_core.h`.
- `mac/app/` is the GPUI desktop app (`shared/ui`), `mac/screen/` is the standalone Rust + AppKit/Metal screen viewer, `mac/vdec/` is the VideoToolbox H.264/HEVC decode helper, `mac/Agent/` is the background agent, `mac/Shared/` is what the bundled Swift targets share, and `mac/Launchd/` holds the agent's launchd plist.
- `mac/Tests/` are the Swift tests of how the app and the agent hold each other to a code requirement. `mac/rmframes/` is how the graphics process hands the screen to the viewer as IOSurfaces, MIT. `mac/pvgfb/` is the UEFI driver that gives a guest's firmware its screen on the graphics device, MIT; the helpers carry `pvgfb.rom` and `kosmfb.rom`.

If you add logic that doesn't touch the system, put it in a shared crate if one has it, or shape it like the other hosts' version first.

## Licence

GPL-2.0-or-later, see the repo's `LICENSE`. `rmframes/` and `pvgfb/` are MIT. What I took from other projects is in `THIRD-PARTY.md` in the repo's root.
