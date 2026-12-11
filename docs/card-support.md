# Card Support

This document lists GPU support requirement for the host system, which is system guesthouse runs on. This also includes additional information such as environment variables and nitpicks with certain cards.

Windows hosts will use GPU-PV for sharing the GPU. Linux hosts replicate GPU-PV for windows guests, and use kernel drivers for linux guests. Keep in mind guests created on one GPU cannot be swapped to other brand, e.g. you cannot switch a guest from a NVIDIA GPU to an AMD GPU.

> [!NOTE]
> If you're within this supported range of cards but guesthouse fails, please open a [bug report](https://github.com/ruxnlabs/guesthouse/issues/new/choose).

#### Global environment variables

| Variable | Action |
|---|---|
| `GUESTHOUSE_UNMAP_AT_UNLOCK=1` | Restores old behavior that causes buffers on the CPU view to not be locked, which will cause crashes with H.264 on AMD. |

## Nvidia

The most stable at the current moment. The target driver version for a windows guest is 617.42. Target driver for linux guests uses the host driver via the `nvfwd` device, which is a guesthouse device called "NVIDIA Forward". More information about this kernel module can be found in the linux [README.md](../guest/linux/README.md)

Linux hosts require the kernel module `/dev/nvidiactl` to be running and the `nvidia-smi` command available on PATH to function. The host's driver has to be on branch 615 or 620. Every 620 driver is tested, and every 615 driver from 615.78.08 on.

All cards starting from the GTX 1650 (`turing`) work without issue, including all 2000, 3000, 4000, and 5000 series cards, along side workstation cards like the RTX A1000 and A5500. Mobile chips (laptops) within this range should also work. Older cards are unlikely to work as they are discontinued by NVIDIA (except security updates) and not supported by `nvidia-open`.

#### NVIDIA Caveats

##### Memory Clock Speeds

On linux hosts, if the guest is being streamed via [remote view](remote-view.md), guesthouse will ramp memory clock speeds to the supported maximum to decrease encoding times, which isn't done by default and causes 20-40ms delays if disabled. This should be disabled if you manage the clock speeds yourself. This behaviour can be disabled in the advanced settings of a guest, labled `Full Memory Clock While Viewed` or via cli `guesthouse-vm set NAME stream-clocks off`.

Locking the clock requires root, so a helper is created in `/usr/local/libexec/guesthouse/guesthouse-clock-helper` or `/run/wrappers/bin` on NixOS.

The drawback to having this enabled is power cost.

| Card | Enabled | Disabled |
|---|---|---|
| RTX 3080 TI | 100W | 17W |

---

| API/Feature | Results |
|---|---|
| Desktop | Works |
| HDR | Works |
| Direct3D 11 | Works |
| Direct3D 12 | Works |
| Vulkan | Works |
| OpenGL | Works |
| OpenCL | Works |
| Video Decoding/Encoding | Works |

| Testing Card | Results |
|---|---|
| RTX 5090 | Works |
| RTX 5080 | Works |
| RTX 5060 Ti | Works |
| RTX 4090 | Works |
| RTX 4080 | Works |
| RTX 3090 | Works |
| RTX 3050 | Works |
| RTX 2080 | Works |
| GTX 1660 SUPER | Works |
| RTX A1000 | Works |
| RTX A5500 | Works |

#### NVIDIA Additional environment variables

| Variable | Action |
|---|---|
| `GUESTHOUSE_NVIDIA_CARD=x` | Set what graphics card by PCI address that guesthouse will try to use. | 
| `GUESTHOUSE_ASYNC_MESSAGES=0` | Makes the guest wait for each submission and signal to be answered, as it did before async messages were on by default. |
| `GUESTHOUSE_CONTEXT_GROUPS=0` | Gives every queue of a guest program a channel group of its own on the card, as before the queues of one program shared a group by default. Slower in Direct3D 12 games; for telling whether a fault comes from the shared groups. |

## AMD

AMD is stable. The target driver for a windows guest is Adrenalin 26.10.2, whose display driver is 32.0.32015.12012. The same release's 32.0.21045.20006 is taken too. Target driver for linux guests is `virtio-gpu`. Linux hosts require `/dev/udmabuf` to be accessible for maximum performance, which usually requires the `kvm` group to be assigned to the user. Guesthouse will inform you if it cannot be opened.

All cards from RDNA1 to RDNA4 should work without issue, which includes the RX 5000-9000 series and integrated graphics (Phoenix, Strix, etc). Earlier cards and iGPUs starting from Polaris are not currently supported or handled by guesthouse.

On iGPUs, a portion of the hardware reserved memory (acting as VRAM) will be given to the guest.

#### AMD Caveats

##### Hardware Decoding/Encoding AMD

On by default on the families AMD's driver knows (RDNA1 to RDNA4 cards, Rembrandt, Phoenix, Raphael and Strix). A card with two video engines, such as the RX 7900 XTX, gets video from RDNA3 on: its guest sees one engine, and amdgpu shares the work between the two. That hasn't run on a card with two engines yet. An RDNA2 card with two (RX 6800 to 6950 XT) isn't offered video yet, and its guest decodes and encodes on the CPU. Pass `GUESTHOUSE_AMD_VIDEO=0` in the environment to turn it off.

The AMD driver lists hardware decoders (H.264, HEVC, VP9 and AV1 through Direct3D 11 and Direct3D 12) and encoders (`h264_amf`, `hevc_amf`, `av1_amf`, and Direct3D 12's H.264 and HEVC). Media Foundation finds AMD's encoders too (`h264_mf`, `hevc_mf` and `av1_mf` in ffmpeg). Video work the card's firmware refuses can reset `amdgpu`'s video ring, which reaches everything on the host using it.

| Testing Card | Results | Driver |
|---|---|---|
| Radeon 780M, RDNA3 | Works, 1080p 2ms | 32.0.32015.12012 |
| Radeon AI PRO R9700, RDNA4 | Decode of five codecs bit-exact, AMF, Direct3D 12 and Media Foundation encode | 32.0.32015.12012 |

---

| API/Feature | Results |
|---|---|
| Desktop | Works |
| HDR | Works |
| Direct3D 11 | Works |
| Direct3D 12 | Works |
| Vulkan | Works |
| OpenGL | Works |
| OpenCL | Unknown |
| Video Decoding/Encoding | Works on a card with one video engine; on by default on RDNA3 and later cards with two, not yet run on one. See [Hardware Decoding/Encoding AMD](#hardware-decodingencoding-amd) |
| FSR 4 | Works on an RDNA4 card |

| Testing Card | Results |
|---|---|
| Radeon AI PRO R9700, RDNA4 | Works |
| RX 9070 XT, RDNA4 | Works |
| RX 7900 XTX, RDNA3 | Works |
| RX 7800 XT, RDNA3 | Works |
| RX 6900 XT, RDNA2 | Works |
| RX 6700 XT, RDNA2 | Works |
| RX 6700, RDNA2 | Works |
| RX 6600 XT, RDNA2 | Works |
| Radeon Graphics (Ryzen 9 9950X3D), RDNA2 | Works |
| RX 5700 XT, RDNA1 | Works |

#### AMD Additional environment variables

| Variable | Action |
|---|---|
| `GUESTHOUSE_AMD_CARD=x` | Set what graphics card by PCI address that guesthouse will try to use. | 
| `GUESTHOUSE_AMD_VIDEO_CLOSE=1` | Causes the daemon to close a encode session when the guest driver says it's finished. |
| `GUESTHOUSE_AMD_VIDEO_REST=x` | Holds a encode session first call until the video engine has been idle x milliseconds. This makes RustDesk's codec probe run out of time and misses encoders. |
| `GUESTHOUSE_AMD_GL_COPY=1` | Makes copying OpenGL frames slower by not calling DXGI via the AMD driver, can fix broken applications. This only applies to windows guests. |
| `GUESTHOUSE_AMD_GIVE_WAY=1` | Gives away the card when other applications or virtual machines on the host request it, can prevent waiting if a lot of work is being requested. |
| `GUESTHOUSE_AMD_VRAM_LOCK=0` | Moves memory the guest locks for its CPU to guest pages, the old way. By default it stays in video memory when the guest's driver asked for it there and the QEMU in use can map it into the window. |
| `GUESTHOUSE_ASYNC_MESSAGES=0` | Makes the guest wait for each submission and signal to be answered. On by default for AMD and NVIDIA; `=1` turns it on for Intel. |
| `GUESTHOUSE_AMD_ALWAYS_VALID=0` | Makes every submission list its buffers, the old way. By default video memory that only one guest process uses is always valid in that process's GPU address space, so its submissions don't list it, which cuts the daemon's time per submission in games that hold hundreds of buffers. Memory that later has to be shared, exported or read by the CPU is first copied to a plain buffer. A card with no DMA engine to copy with keeps the old way. |

## Intel

> [!CAUTION]
> Very experimental, prone to causing hangs and GPU driver resets. Many things remain untested.

Highly unfinished and unstable, and has only run on a singular card at the moment. The target driver version for a windows guest is 32.0.101.9175.

#### Intel Additional environment variables

| Variable | Action |
|---|---|
| `GUESTHOUSE_INTEL_VRAM_LOCK=1` | Keeps memory the guest locks for its CPU in video memory, as on AMD. Untested: it hasn't run on any Intel card yet. |

All cards and iGPUs starting from Lunar Lake fall into the supported range. On linux hosts, Alchemist, Meteor Lake and Arrow Lake are possible but require kernel parameters to change from the `i915` driver to the `xe` driver, which guesthouse will offer.

#### Intel Debugging

For a very summary on testing and reporting guesthouse on a Intel card, you can do the following:

1. Download Intel's graphics driver 32.0.101.9175 for Arc from Intel's site, specifcally `gfx_win_101.9175.exe`
2. Create a new windows guest in guesthouse and select the downloaded driver for the GPU, let it install and attempt to install the graphics drivers
3. After it's done, start the virtual machine and let it sit for 1-2 minutes. If the GPU fails then the guest will fallback to software rendering
4. Open a terminal and run the following (where `MACHINE` is the name of the guest folder in `~/.local/share/guesthouse/machines` or your chosen folder):

```
# This will make the guest run a series of tests, attempting to use all APIs (OpenGL, OpenCL, Vulkan, Direct3D) and run Dxdiag
# It can take up to 15 minutes to complete
~/.local/lib/guesthouse/current/guesthouse-task dxdiag MACHINE
```

5. Once done, logs are written to four files in `test-report` in the machine's folder, `api-check.txt`, `dxdiag.txt`, `daemon.out`, and `intel-probe.txt`.

If the terminal reports that the agent failed, the guest has likely frozen or stopped responding. In this case, find the file `daemon.out` in `$XDG_RUNTIME_DIR/guesthouse/run` (usually `/run/user/1000/guesthouse/run`).

Finally, open a [report](https://github.com/ruxnlabs/guesthouse/issues/new/choose) with all logs files. If the agent failed, attach `daemon.out` and `api-check.txt` instead.

For extended debugging information and testing, see [Extended Intel Debugging](intel-debugging.md) and specfically [Trying It](intel-debugging.md#trying-it)

---

| API/Feature | Results |
|---|---|
| Desktop | Works |
| HDR | Unknown |
| Direct3D 11 | Works |
| Direct3D 12 | Works |
| Vulkan | Works |
| OpenGL | Unknown |
| OpenCL | Works |
| Hardware Video Decoding | Unknown |

| Testing Card | Results |
|---|---|
| Arc B580 | Unstable, random host freezing. |

#### Additional environment variables

| Variable | Action |
|---|---|
| `GUESTHOUSE_INTEL_CARD=x` | Set what graphics card by PCI address that guesthouse will try to use. |
| `GUESTHOUSE_INTEL_RUN_ON_CARD=x` | `0` does not run anything on the card, `compute` runs only OpenCL applications on the card. |
| `GUESTHOUSE_INTEL_SOFTWARE_DESKTOP=1` | If enabled, runs the desktop via software (CPU), otherwise runs it on the GPU. | 

## Apple silicon

A Mac host is a nightly preview. It needs a Mac with Apple silicon and macOS 27. The guest draws on the Mac's GPU through Metal: a Windows 11 ARM guest with Guesthouse's own display driver, and a Linux guest through Kosmodrom, which gives it Vulkan, and OpenGL over Zink. Both guest driver packages are downloaded during an install. See [the Mac host](mac-host.md).

For a Windows 11 ARM guest:

| API/Feature | Results |
|---|---|
| Desktop | Works |
| Direct3D 9 | Works |
| Direct3D 11 | Works |
| Direct3D 12 | Works |
| Vulkan | Works |
| OpenGL | Works |
| OpenCL | Unknown |
| Hardware Video Decoding | Not in the driver package yet. The Mac's end, H.264 and HEVC through VideoToolbox, is in the app |
| Hardware Video Encoding | Not there yet |

| Testing Mac | Results |
|---|---|
| Mac mini, M4 | Works |
