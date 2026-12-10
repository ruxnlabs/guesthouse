# The Mac host

This is the Mac app: `mac/app/` is the GPUI desktop app (on `shared/ui`), `mac/screen/` is the standalone Rust + AppKit/Metal viewer, `mac/Agent/` is the background agent, and `mac/host/` is the Rust core. It runs Windows 11 for ARM or Ubuntu on Apple silicon, with the guest drawing on the Mac's GPU.

It is a preview, and both guest driver packages are published and downloaded automatically during an install:

- The Windows guest driver package (test-signed for Windows 11 ARM) is published at `https://files.ruxn.com/p/guesthouse-windows-driver/`. If it cannot be reached, an install offers to go on without it.
- The Ubuntu guest's driver package is built from `guest/drivers/linux-pvg/` and our Mesa branch in [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa), and published on files.ruxn.com by `.github/workflows/linux-package.yml`. If it cannot be reached, an Ubuntu install offers to go on without it.

The graphics process and the QEMU it needs are here: `mac/pvg-host`, `mac/pvg-sys` and `qemu/mac/`, below. The nightly build carries them, and rmhost: QEMU with its firmware and libraries, the graphics process and rmhost are inside the app (`Contents/Helpers`, `Contents/Frameworks` and `Contents/Resources/qemu`), each signed with the hardened runtime, QEMU with the hypervisor entitlement and nothing else. `Contents/Resources/NOTICE.txt` says what is in the app, under what licence and where its source is. The app finds them there first, and otherwise through its Settings or an environment variable (`GUESTHOUSE_QEMU`, `GUESTHOUSE_PVG_QEMU`, `GUESTHOUSE_PVG_HOST`, `GUESTHOUSE_RMHOST`). A build signed with a Developer ID runs only the copies inside its own bundle, takes no program path from Settings, the environment or a request, and the app and the agent talk over XPC only. Ad hoc and development builds keep the lookup above and the Unix socket.

The graphics process uses three classes of Apple's ParavirtualizedGraphics framework that Apple doesn't declare: `PGMemoryMapDescriptor`, `PGIOSurfaceHostDeviceDescriptor` and `PGIOSurfaceHostDevice`. The two mapper classes are declared as QEMU's own `apple-gfx-mmio.m` declares them, and the memory map, `PGMemoryMapDescriptor` and the property that takes it, as the patch on QEMU's list adds it. It also calls `reset` on `PGIOSurfaceHostDevice`, which no header or patch names. None of that is a public interface, so a macOS update can break it. Guesthouse isn't affiliated with Apple, and the app isn't distributed through the App Store.

## How the pieces fit

Six programs can run for one machine.

- The app, `mac/app`, shows the machines and their settings. It doesn't run a machine itself.
- The viewer, `mac/screen` (`guesthouse-screen`), runs in its own window per machine with a floating top pill, reading the guest's `IOSurface` frames from `rmframes` with no copy and displaying `BGRA8` or HDR `'RGhA'` surfaces on Metal.
- The agent, `mac/Agent` on the core in `mac/host`, owns the running machines, so they carry on when the app quits. It starts QEMU and the graphics process for each machine and talks to both over sockets.
- `guesthouse-pvg-host`, the graphics process in `mac/pvg-host`, one per machine. It holds the machine's graphics device, which is macOS's own, from the ParavirtualizedGraphics framework. That device was written for Apple's own guest driver and trusts it in places: a few things a guest can say end the process the device is in. So nothing the guest says reaches the device before the guard in `mac/pvg-sys` has read it: every register write, and every command in the guest's rings. If the guard refuses something, the device never sees it. If the device dies anyway, it's this process that goes, not QEMU or the agent. It hands the guest's picture to the viewer as IOSurfaces, through `rmframes`, with no copy on the way.
- QEMU, with the `pvg-fwd` device from `qemu/mac/`. The machine's RAM is shared memory. `pvg-fwd` shows the guest a PCI device and forwards its register reads and writes over a socket to the graphics process, which maps the same RAM. The interrupts come back the same way.
- `guesthouse-vdec`, the VideoToolbox hardware decode helper in `mac/vdec/`, spawned automatically by the agent when a Windows guest opens its virtio-serial video port to decode H.264/HEVC streams for DXMT/Media Foundation.

The guard knows one macOS build at a time. The device's registers and commands aren't published, so `mac/pvg-sys/src/profile.rs` holds what was seen on each build it knows, and on a build it doesn't know the graphics process won't start. Today that's macOS 27.2.1 (26B131) only. A new macOS build needs a look at the device and a profile before machines on it have a screen.

To build the two programs for the app:

```sh
brew install glib pixman ninja pkgconf
sh qemu/mac/build.sh
sh mac/build-pvg-host.sh
sh mac/build-kosm-host.sh
```

That leaves QEMU, the libraries it needs, its firmware and licences, the graphics process and `libkosm_host.dylib` (Kosmodrom, below) in `target/mac-helpers/`, laid out for `mac/nightly.sh --helpers` (below). [qemu/mac/README.md](../qemu/mac/README.md) says what the patches are.

The graphics process and the guard are s3k000's work.

### Kosmodrom

Kosmodrom is how Windows 11 ARM (by default, on protocol 1.10) and Linux guests reach the Mac's GPU directly on Metal. On Linux, KosmicKrisp built with Mesa's `-Dkosmickrisp-bridge=kosm` writes records into guest memory; on Windows, `ruxnwddm` + DXMT + KosmicKrisp do the same (supporting D3D12 with mesh shaders and GPU timestamps, D3D11, D3D9, Vulkan, and OpenGL, plus direct display, cursor, and `'RGhA'` HDR/EDR frames). `libkosm_host.dylib`, built from Mesa's `src/kosmickrisp/bridge/remote/host/`, reads those records in place in the graphics process and replays them on Metal. Mesa's `src/kosmickrisp/bridge/remote/PROTOCOL.md` describes the records.

A guest may also show its frames through Kosmodrom (protocol 1.7; in a Linux guest the module's `kosm_display=1`). The guest's kernel then tells of a frame whose buffer is a surface with a record in Kosmodrom's kernel ring, not with the device's swap command, and the graphics process copies that surface on the GPU into the frame it publishes with `--frames`, where the display's own frames go, and answers with Kosmodrom's interrupt. No register is read or written for such a frame. The guest's words are checked first: the mapper must have a surface under the id the record names, of the size and pitch it names and of the size of the published picture; a record that fails is answered as not shown, and the guest's next frame comes through the device. The process offers this only when it publishes frames, since a window of its own (`--window`) is drawn from the device's display, and only with a dylib that has `kosm_host_shown`. The boot screen and the console, the mode list, a change of size and the cursor stay the device's; its display keeps the last picture it was told of, and the control socket's `frame` writes the picture the frame export has while a guest shows this way. `status` ends in `kosm on|off shown N refused N cursor N` for it.

A guest may go further and make Kosmodrom all of its display (protocol 1.8; in a Linux guest `kosm_display=2`, which is the module's default from driver package 0.1.16 on). The process offers that with a dylib that has `kosm_host_modes`. The guest's kernel says so with a record, and from then on every frame comes as such a record, the console's copied picture and the first frame of a size among them: the frames the process publishes are made anew when a record's size is not theirs, and the device's display is told nothing. The cursor comes the same way, its place and whether it shows in each record and its picture when that changed (read from the guest kernel's memory and copied before anything else is done with it), and goes to the frame export's cursor as the device's does. A surface the guest gives up is named in a record, and the process lets go of the texture it kept over it, so the mapper can unmap it without a frame of the device's. The mode list goes the other way: while the guest has taken the display, the control socket's `modes` and a window's size are written into Kosmodrom's kernel block with its interrupt (the answer ends in `through Kosmodrom`), and the device's display is handed no list, so no mode event and no acknowledgement pass through the device; when the guest gives the display back, sets up anew or is reset, the newest list goes to the device. After its display is up such a guest sends the device no command for it. What stays Apple's device: the mapper, which maps a surface when it is made and unmaps it when it is freed, the firmware's picture, and a window of the process's own (`--window`), which is still drawn from the device's display and so shows nothing new for such a guest.

None of that is left for a guest whose kernel names its surfaces to Kosmodrom itself (protocol 1.9; in a Linux guest all of them on the device below, and on the paravirtualized graphics device with `kosm_surfaces=1` beside `kosm_display=2`). The dylib then keeps the surfaces: it shows the pages the guest's kernel names as one range and lays its textures over that, a program's and the display's alike, with no mapper. A frame of such a surface is copied into the published frame from a texture the dylib hands out (`kosm_host_own_surface_texture`), on a queue of the frame export's own, and a surface's memory goes back to the guest only when Metal has let go of everything over it.

So a Linux machine can have a graphics device with Kosmodrom's part alone, and has it once its guest reported a driver that knows the device (package 0.1.16; `"graphics_device": "pvg"` or `"kosm"` in its `machine.json` says the device by hand, and `mac/README.md` has the rule). QEMU's `pvg-fwd` is then made with `kosm-only=on` (patch 0015): a PCI function of another identity, 1af4:10f1, with Kosmodrom's BAR 4 and vectors and none of the device's registers. The graphics process is started with `--kosm-only` and makes no device of Apple's framework; its log says so, its `status` ends in `device none`, and it has no window of its own. The firmware's picture comes from `kosmfb.rom`, `mac/pvgfb` built for this device, in the machine's folder or else beside QEMU's firmware in the app: the firmware's framebuffer is guest memory, QEMU tells the process where it is, and the process copies it into the published frame ten times a second until the guest's kernel driver shows its first frame. Without that file the start is dark until then, about ten seconds. The guest needs a driver package whose kernel module knows the device (it binds both identities); a guest without one stays on the firmware's framebuffer. The id is not a registered one yet.

It is on when `libkosm_host.dylib` lies beside `guesthouse-pvg-host` (in the app, `Contents/Helpers/`) and loads with the interface the graphics process speaks. Then the process offers it to QEMU, `pvg-fwd` gives the guest BAR 4 and a third interrupt (`qemu/mac/patches/0012`), and the guest's driver takes it if its protocol has the same major version. Otherwise the device is what it was, and nothing is said to the guest. `GUESTHOUSE_KOSM_HOST` names another dylib for a try, and set but empty turns Kosmodrom off.

Its records do not pass the guard: they never reach the device. The dylib checks them itself, as section 9 of `PROTOCOL.md` says, and section 14 lists what it does not keep apart yet, among them one guest process's shaders from another's memory. `mac/build-kosm-host.sh` builds the dylib from the Mesa commit it names, the one whose `kosm_protocol.h` the guest's driver carries, and the nightly puts it in the app.

### The picture before a driver

A guest's firmware and installer show on the device only if the device carries a driver for them: its option ROM. The framework names one (`guesthouse-pvg-host --option-rom` prints where), but it is an x86-64 image and the guests here are arm64, so it is not used. `mac/pvgfb` is our own: a small UEFI driver that puts a framebuffer on the device and publishes it as a Graphics Output Protocol. The app gives it to every machine it installs, Windows or Ubuntu (it is copied into the machine's folder and named by `option_rom` in `machine.json`), so the boot prompt and Setup's pages show, and so does Windows until its driver runs. A machine made from a disk image you chose has one only if you give it one.

### A Windows install

The install step starts the machine with the installer disc and an answer disc. Windows' disc boots only when a key is pressed during the firmware's "Press any key to boot from CD or DVD", so the agent presses the space bar over the machine's control socket for as long as that prompt stands, which the serial log says, and stops when the installer has started. The answer file picks the edition with Microsoft's generic key for it (no product key page) and settles the keyboard and region pages. While Windows installs, the bar only guesses at the time left; when the disk has written nothing for five minutes a line under it says so, as a hint.

See `mac/README.md` for how to build it.

## Nightly builds

A nightly build of the Mac app is built from `main` by hand, when someone runs `.github/workflows/mac-nightly.yml` on a GitHub-hosted Mac (the `xcode-27` image, which has Xcode 27 and macOS 27). `mac/nightly.sh` does the building in two parts, `--stage` (the build, in a job with no key) and `--from-stage` (the signing, in the one job that has the keys, which builds nothing): a Release build, every program in it signed with the hardened runtime, a signed disk image, notarisation and stapling, then the image, its `.sha256` and `guesthouse-macos-nightly.json` (version, commit, date, file, size, sha256 and the lowest macOS). The app's Settings can look for it: Updates, Look for nightly builds, which is off unless you turn it on.

The first one was published on 2026-11-28.

The workflow needs these:

- An environment called `mac-nightly`, limited to `main`, with five secrets: `MAC_SIGN_P12_BASE64` and `MAC_SIGN_P12_PASSWORD` (the Developer ID Application certificate and its key), `MAC_NOTARY_KEY`, `MAC_NOTARY_KEY_ID` and `MAC_NOTARY_ISSUER_ID` (an App Store Connect key that notarises). `mac/nightly.sh` never prints them and puts the certificate in a keychain of its own that it deletes.
- The Worker behind files.ruxn.com taking `mac-nightly.yml` for the project `guesthouse-nightly`, whose files are at `/p/guesthouse-nightly/`, as it takes `release-files.yml` for `/p/guesthouse/`. It takes only `Guesthouse-nightly-YYYYMMDD-<8 hex>.dmg` and its `.dmg.sha256` (written once), and `Guesthouse-nightly.dmg`, its `.sha256` and `guesthouse-macos-nightly.json` (which are replaced). The upload has no secret: `scripts/files-publish.sh` sends the job's GitHub OIDC token.
- For the 14-day cleanup (`mac-nightly-cleanup.yml`), the repository variable `FILES_BUCKET` and an environment `mac-nightly-cleanup` with the bucket's keys. Without them the cleanup does nothing.

A nightly is the release's major and minor with the date as the patch (`0.1.20261128`), so it is newer than the release it follows and older than the next one.

## Helpers inside the app

`mac/nightly.sh --helpers FOLDER` puts the programs the app runs inside the app, each signed with the hardened runtime and its own entitlements (`mac/Nightly/entitlements/NAME.entitlements`, none if there is no file). The folder is laid out as the app wants it:

- the programs (`guesthouse-screen`, `guesthouse-pvg-host`, `guesthouse-vdec`, `guesthouse-vm`, `guesthouse-share`, `guesthouse-frame-snap`, `qemu-system-aarch64`, `rmhost`, and `ruxn-mcp` when staged with `GUESTHOUSE_MCP_DIR`) and `libkosm_host.dylib` go to `Contents/Helpers`, where the app looks for them first and the graphics process looks for the dylib;
- `Resources/` goes to `Contents/Resources`: QEMU's firmware (`edk2-aarch64-code.fd`, `edk2-aarch64-vars.fd`) and the firmware option ROMs (`pvgfb.rom` and `kosmfb.rom`, built by `mac/pvgfb/build.sh`, which the helpers job runs) in `Resources/qemu`, which a QEMU in the app finds beside itself;
- `Frameworks/` goes to `Contents/Frameworks`: libraries QEMU needs.

`sh mac/rmhost/build.sh --helpers FOLDER` puts `rmhost` in such a folder. QEMU needs the hypervisor entitlement and has its file; the graphics process needs no entitlement, so it has none in a signed build, and in an ad hoc build only the one that lets it load `libkosm_host.dylib`. `sh qemu/mac/build.sh`, `sh mac/build-pvg-host.sh` and `sh mac/build-kosm-host.sh` put QEMU, its libraries and firmware, the graphics process and its `libkosm_host.dylib` in such a folder too.
