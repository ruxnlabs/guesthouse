# The QEMU patch

Guesthouse needs some changes to QEMU. They're in `qemu-gpupv.patch`, on top of QEMU 11.1.3 (commit `005c61c0ef6f`).

For a Windows guest, QEMU knows nothing about any GPU. It offers the guest the devices and VMBus channels it expects on Hyper-V, and passes every packet to a separate daemon over a socket.

For a Linux guest the patch adds a device, `nvfwd`, in `hw/misc/nvfwd`. It forwards the calls of NVIDIA's Linux driver to the host's. `guest/linux/README.md` says how that works.

Two more changes are for a Linux guest on an AMD card. QEMU's D-Bus display reads the guest's GL frames back into shared memory for a viewer that takes no dmabufs, which the app's viewer doesn't, and `-vga virtio` makes the GL device on a GL display, in the VGA's place on the bus.

An Android guest needs one more on the GL device: `resource_uuid=on` makes it answer the guest's requests for a buffer's UUID. Android's allocator asks for one for every buffer it shares, and the guest's kernel refuses those buffers on a GPU that can't answer.

QEMU's HDA sound card gets a larger buffer, 32 KiB in place of 8, and aims for the same fill as before. With PipeWire at a quantum of 1024 or 2048 the small one filled up and was thrown away over and over, so the sound crackled and ran too fast.

For an AMD card, QEMU shows the guest a virtio GPU on the host's card, through virglrenderer. The distros' virglrenderer has no AMD native context, so it's built from upstream's source first, with native context for AMD and Venus. It needs libdrm 2.4.121 or newer, libepoxy and Mesa's GBM.

An Intel card on the xe driver goes the same way, as an experiment. Upstream's virglrenderer has no renderer for xe, so `virglrenderer-xe.patch` adds one before the build, and its first lines say where it comes from. It needs the kernel's `drm/xe_drm.h`, which Linux 6.8's headers have. [`guest/linux/README.md`](../guest/linux/README.md#an-intel-card-on-xe) says what the guest needs.

```sh
git clone --depth 1 --branch virglrenderer-1.3.0 https://gitlab.freedesktop.org/virgl/virglrenderer.git
git -C virglrenderer apply /path/to/virglrenderer-xe.patch
meson setup virgl-build virglrenderer --prefix="$PWD/virgl" --libdir=lib -Dplatforms=egl -Dvenus=true \
  -Ddrm-renderers=amdgpu-experimental,xe-experimental -Dvideo=false -Dtests=false -Dbuildtype=release
ninja -C virgl-build install

git clone --depth 1 --branch v11.1.3 https://gitlab.com/qemu-project/qemu.git
cd qemu
git am /path/to/qemu-gpupv.patch /path/to/qemu-host-loopback.patch
mkdir build && cd build
PKG_CONFIG_PATH="$PWD/../../virgl/lib/pkgconfig" ../configure --target-list=x86_64-softmmu --enable-kvm \
  --enable-slirp --enable-dbus-display --enable-pipewire --audio-drv-list=pipewire --enable-libusb \
  --disable-docs --disable-guest-agent --disable-tools --disable-werror --disable-gtk \
  --disable-sdl --enable-opengl --enable-virglrenderer --disable-spice --disable-curses \
  --disable-modules
ninja qemu-system-x86_64 hw/misc/nvfwd/nvfwd-sensord
cp hw/misc/nvfwd/nvfwd-sensord ../../virgl/libexec/virgl_render_server .
```

You'll need QEMU's usual build dependencies. A release comes with QEMU built, so this is only for building it yourself.

To run this QEMU yourself, with the daemon beside it, see [standalone](../docs/standalone.md).

## The host's loopback

`qemu-host-loopback.patch` gives QEMU's user network a setting, `host-loopback=off`, and the app gives it to every machine on that network. With it, 10.0.2.2 and the IPv6 prefix lead to no service on the host's loopback, the guest's packets to a loopback or unspecified address are dropped, and the rest works as usual: the internet, DNS through 10.0.2.3, forwards from the host, which arrive from 10.0.2.2, and the shared folder on 10.0.2.4. One thing doesn't: libslirp refuses the guest's UDP to 10.0.2.2, answers to a UDP forward included, so a UDP forward works only for a sender that isn't on loopback. The remote view sends from this PC's network address for that reason. A restricted network (`restrict=on`) drops all of the guest's UDP, answers too. It sets libslirp's own `disable_host_loopback`. passt has the same rule, with its loopback mapping off. A release's QEMU has the patch, and so do the macOS part's QEMU, which `packaging/build-macos-part.sh` builds from reims-vgpu's tree, the Mac host's (`mac/patches/0007`) and the Proxmox package. At each start the app asks the machine's QEMU whether it knows the setting, and a QEMU that doesn't isn't started: the app says to use the QEMU that comes with Guesthouse or to turn passt on.

## The frame viewer patch

`qemu-gh-frames.patch` sits on top of this one (`git am` it after), and adds a device, `gh-frames`, in `hw/display/gh-frames.c`. It connects to the daemon's frame socket and shows the GPU's picture as a QEMU graphic console, so a libvirt-run machine has a display: the firmware's boot output (the device registers `etc/ramfb`), the Windows boot manager, and then the desktop, all on one channel. It builds with the flags above, `--disable-spice` included - the device talks to QEMU's console layer, not to spice. See [standalone-spicedisplay](../docs/standalone-spicedisplay.md) for a setup that runs it under libvirt, with systemd units, a hook, and what the display costs.

The patch is GPL-2.0-or-later, apart from the tables in `hw/misc/nvfwd`, which come from NVIDIA's open modules and keep NVIDIA's MIT notice.
