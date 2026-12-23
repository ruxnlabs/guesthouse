# Testing Direct3D 11 video decode

The graphics driver offers VP9 profile 0, progressive H.264 and HEVC Main in 8-bit NV12 by default on supported Macs. **AV1 profile 0 is opt-in.** Edge can [run out of output slices while recovering from underflow](DXVA-PLAYBACK.md#what-stopped-after-av1-underflow). Only the exact value `1` of `RUXNUMD_DXVA_AV1` enables the profile. The Mac must also accept AV1. The setting affects only the Direct3D driver. The Media Foundation transform and Linux are independent.

From a new PowerShell window run `$env:RUXNUMD_DXVA_AV1 = '1'` before starting a test program or a fresh browser profile. Child processes inherit the setting. To restore the default, run `Remove-Item Env:RUXNUMD_DXVA_AV1 -ErrorAction SilentlyContinue` and launch a new process. Existing browser processes can keep their previous setting.

H.264 uses short slices and supports picture order count types 0 and 2. HEVC reconstructs short-term reference sets from the DXVA list when the slice refers to the original SPS. HEVC streams with long-term references declared in the SPS are unsupported. Each codec needs a successful OPEN from the Mac helper. The first OPEN also requires a stamped RESET. The helper checks hardware support for the codec. An initial probe with a missing helper, an older one without RESET or a busy port returns no profiles. OPEN does not validate the bitstream or reserve video hardware. Configurations require nonzero dimensions up to 8192 on either axis and at most 8192 × 4352 pixels after rounding H.264 dimensions up to multiples of 16 and HEVC to multiples of 64. The helper checks the coded size and its remaining aggregate picture budget when the first picture arrives.

The miniport opens `\Device\KosmVdec` with a kernel handle. The Media Foundation transform tries the legacy named virtio-serial port first, then KosmVdec. The miniport targets KosmVdec only. The graphics process uses the runtime's device escape, including in an AppContainer. Enumeration probes all codecs again. While streaming, it borrows one free slot and leaves other sessions running. Without a free slot a new probe reports busy. Otherwise, when no decoder is active, a probe immediately releases the port. The UMD shares the result across format checks for up to one second and invalidates it on a failed escape. Creating a decoder still needs the port and a fresh stamped RESET on reacquisition. During playback the miniport holds it until its last decoder closes. A Media Foundation transform opening the port directly and Direct3D therefore take turns. The first opener keeps it. When changing clients, close the player and enumerate the profiles again.

The miniport allows four sessions per process, sixteen total and one exchange at a time. A busy table refuses a new decoder. A partial input or unread picture belongs to one device, process and token. Storage is limited to 64 MiB per process and 192 MiB in total. The compressed input limit is 16 MiB. A rejected picture closes its session. An unknown host session, failed CLOSE, loss of framing or I/O timeout invalidates the connection. The initial port connection, profile probe and close each have a 500 ms I/O budget. An OPEN requesting GPU output has 2.5 seconds after connection. A decode request has five seconds. Device destruction drops the device's sessions. Power down or driver stop closes the port. The miniport allocates each buffered I/O request independently of the caller thread and cancels it at the deadline. The completion routine holds the buffer and file reference until the bus driver completes the request, even if the caller has exited. After a lost connection, start a new decoder at a key frame. A VM pause that preserves the stream and makes no power transition needs no new handshake.

With the matching Mac graphics host, a Metal blit copies the NV12 IOSurface planes to staging buffers and D3D11 copies them into the selected array slice. The miniport keeps the surface handle and verifies that the target belongs to the calling process. A capability probe normally has 250 ms, a submitted GPU copy two seconds. A gap of at least 250 ms between wakes allows one 250 ms grace interval within the original request budget. A probe timeout allows another attempt after five seconds. The driver tries four staging pairs without waiting, flushes once if busy, then retries before reading the same picture as bytes. The helper logs the number of successful byte readbacks per IOSurface session. See [import lifetime and fallback](DXVA-PLAYBACK.md#windows-iosurface-import-design). An older Mac graphics host gets packed NV12. P010, encryption and downsampling remain unsupported. The Media Foundation transform has its own output path.

## What ran in Windows

On 23 December 2026 a Windows 11 26H2 ARM64 clone on an M6 ran the test-signed full driver. All three active files matched the installed test package. The Windows runtime rejected `PLAYBACK_NORMAL` in `D3D11_1DDI_VIDEO_DECODER_BUFFER_INFO.Usage` with `E_UNEXPECTED` at the first buffer, before calling the create DDI. With `D3D10_DDI_USAGE_DYNAMIC` the runtime allocated the decoder buffers and opened the decoder. The Mac helper reported hardware decode for each codec.

Each visible picture had the same NV12 hash as the software reference. The table gives mean milliseconds per submitted picture for the two D3D11 entry points in separate runs with package 0.4.5.4. It includes the host round trip and upload, excludes staging readback and hashing and counts AV1 hidden pictures as submissions. These figures do not measure display rate.

| Clip | Visible pictures per run | SubmitDecoderBuffers | SubmitDecoderBuffers1 |
| --- | ---: | ---: | ---: |
| VP9 1280 × 720, 60 fps | 120 | 1.125 | 1.119 |
| VP9 3840 × 2160, 60 fps test pattern | 120 | 11.595 | 11.592 |
| AV1 3840 × 2160, 60 fps | 360 | 10.095 | 9.859 |

The 320 × 192 tests matched all 60 H.264 frames and all 60 HEVC frames with each of the two short-term reference layouts. Two concurrent processes each matched the full 720p VP9 clip and, in a second run, the full 4K AV1 clip. For both codecs a process terminated with code 77 in its third submit and the next process matched ten pictures. A separate process killed during AV1 playback left a closed session in the host log and a fresh decoder worked. Stopping the VM during another AV1 run and starting it again gave a fresh helper and ten matching pictures of each codec. These runs did not measure kernel pool usage or exercise sleep and resume, WoW64, Chrome, WebView2, Electron, VLC or mpv.

The Microsoft VP9 and AV1 extensions clear output views while starting up. The original clear path misread a video view as a graphics view and faulted in the driver. Package 0.4.5.4 clears luma and chroma separately. The probe checked a whole slice and a subrectangle against the expected Y, U and V bytes. With a D3D11 manager the source reader chose `msvp9dec_store.dll` and `av1decodermft_store.dll`. Both returned 16 NV12 decoder-bound textures. The driver logged completed submissions and the helper reported `hardware yes`. With no manager both returned 16 samples in system memory.

Edge 159.0.4402.78 played the local WebM files to the end with the browser sandbox enabled and a fresh profile for each file. Edge's DevTools Media events reported `kVideoDecoderName=D3D11VideoDecoder` and `kIsPlatformVideoDecoder=true` for both. The helper logged `hardware yes` in decode order for VP9 at 1280 × 720 and AV1 at 3840 × 2160. In that run the page reported 36 dropped frames out of 120 for VP9 and 58 out of 360 for AV1. The checks established decoder selection and reached the end of playback. They did not compare the browser's displayed pixels with the reference or establish smooth 60 fps presentation.

The [24-second playback measurements](DXVA-PLAYBACK.md) compare hardware and software decoding, separate the first second, and cover both 1080p and 5K desktops. They also describe the Windows IOSurface import and its fallback.

### GPU copy and compatibility

Package 0.4.5.12 ran in the same clone with the original winemetal.dll. We used the merged video helper in both runs. The first run used the protected import and the second used the unextended graphics host from the same Mesa pin. Both matched all 2,360 visible per-picture hashes, including two concurrent processes, clients killed during submission and the next clients after each exit. The old graphics host automatically selected bytes. A separate short trace showed a GPU copy on each of 24 submitted VP9 and AV1 pictures with the new host.

Mean milliseconds per submission exclude reading and hashing the picture. The two numbers in a cell use SubmitDecoderBuffers and SubmitDecoderBuffers1, respectively. For the two-process AV1 row they are the simultaneous processes.

| Stream | GPU copy, ms | Packed NV12, ms |
| --- | ---: | ---: |
| VP9 720p60 | 1.465 / 1.224 | 1.127 / 1.097 |
| VP9 4K60 | 5.264 / 5.145 | 10.518 / 10.604 |
| AV1 4K60 | 3.821 / 3.841 | 9.383 / 9.196 |
| AV1 4K60, two processes | 3.761 / 3.845 | 18.217 / 18.183 |
| H.264 320 × 192 | 0.855 | 0.464 |
| HEVC 320 × 192, inline / SPS short-term set | 0.805 / 0.801 | 0.428 / 0.430 |

GPU transfer reduced submission time for both 4K streams. The smaller pictures took longer on this path. These are isolated runs with a readback after each visible picture. They do not measure Edge playback.

The same driver also ran an animated window through a 2.5 s VM pause. A diagnostic build of the graphics host withheld the acknowledgement of display sequence 725 for 1.35 s. The display count advanced from 724 to 1,214 and the failure count stayed at zero. The test did not simulate an explicit refusal.

## Test in a disposable Windows ARM64 clone

Use a clone with the matching full Kosmodrom graphics package and KosmStream already installed. No replacement winemetal.dll is needed. Leave the host application, bus driver, Media Foundation registration, port permissions and the other graphics DLLs as they are. Reserve the files below for that clone. No signing key or kit file needs to cross machines.

1. Copy the following into a fresh `C:\dxva` directory. From `ROOT/build/ruxnwddm` take `ruxnwddm.sys`, `ruxnumd.dll` (ARM64X), `ruxnumd32.dll`, `d3d11vdec.exe` and `dxva-reader.exe`. Add [d3d11vdec-sign.ps1](../../../tests/windows-pvg/d3d11vdec-sign.ps1) and [d3d11vdec-check.ps1](../../../tests/windows-pvg/d3d11vdec-check.ps1). For the examples below include `vp9_720p60.vp9`, its `.idx` and `.hashes`, plus `av1_4k60.av1`, its `.dxva` and `.hashes` on an AV1 Mac. Optional tests use `vp9_4k60.vp9` with its `.idx` and `.hashes` and `h264.nal`, `hevc.nal` and `hevc-sps.nal` with a `.dxva` and `.hashes` per stream.
2. Use elevated Windows PowerShell. If [test signing](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option) is off, run `bcdedit.exe /set testsigning on` and restart the clone. If Secure Boot policy prevents this, use a test clone configured for test signing. Do not change the original VM.
3. In the clone run the commands below. The first script exports the installed display package to `original`, copies it to `driver` and replaces only the three driver binaries. It increments the fourth DriverVer component in the copy so that PnP ranks it above the installed version. It creates a seven-day, non-exportable signing key in the clone, [trusts the public certificate locally](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/installing-a-test-certificate-on-a-test-computer), signs the three files, rebuilds `ruxnwddm-full.cat` over the resulting package and signs the catalog. Each test executable stays outside the package.

```powershell
Set-Location C:\dxva
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\d3d11vdec-sign.ps1
if ($LASTEXITCODE) { throw 'Signing failed' }
pnputil.exe /add-driver .\driver\ruxnwddm-full.inf /install
```

[PNPUtil](https://learn.microsoft.com/en-us/windows-hardware/drivers/devtest/pnputil-command-syntax) can stage a package and leave the existing version selected. If necessary use Device Manager → Display adapters → Kosmodrom → Update driver → Browse my computer → Let me pick → Have Disk and select `C:\dxva\driver\ruxnwddm-full.inf`. Restart the clone. Verify the three hashes against the active package before testing.

```powershell
Set-Location C:\dxva
$sys = (Get-CimInstance Win32_SystemDriver -Filter "Name='ruxnwddm'").PathName
$dir = Split-Path ($sys -replace '^\\SystemRoot', $env:SystemRoot)
foreach ($file in 'ruxnwddm.sys','ruxnumd.dll','ruxnumd32.dll') {
    if ((Get-FileHash "$dir\$file").Hash -ne (Get-FileHash ".\driver\$file").Hash) {
        throw "Wrong active package for $file"
    }
}
.\d3d11vdec.exe --list
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\d3d11vdec-check.ps1
```

The regression script enables AV1 just for its AV1 tests when the fixture is present, then restores the previous value. To compare profile lists, run `.\d3d11vdec.exe --list` in a fresh shell, set `$env:RUXNUMD_DXVA_AV1 = '1'` and repeat the command.

Expect one unencrypted configuration per supported profile at 1920 × 1080 and 3840 × 2160, raw 2 for H.264 and 1 for the others, minimum 16 surfaces, decoder-specific flags 0, NV12 output and no P010. Expect no configuration at 8192 × 8192. The check compares every visible frame with a software reference. The probe reads a single NV12 array slice through a staging texture, hashing active bytes only, Y then UV. `decode_ms` excludes CPU readback and hashing. An AV1 show-existing frame reuses an earlier slice with zero decode time.

Individual tests can also run from a normal user account.

```powershell
.\d3d11vdec.exe vp9 vp9_720p60.vp9 1280 720
.\d3d11vdec.exe --burst vp9 vp9_720p60.vp9 1280 720 64
$env:RUXNUMD_DXVA_AV1 = '1'
.\d3d11vdec.exe --submit1 av1 av1_4k60.av1 3840 2160
.\d3d11vdec.exe --two vp9 vp9_720p60.vp9 1280 720 30
.\d3d11vdec.exe --exit vp9 vp9_720p60.vp9 1280 720
.\d3d11vdec.exe vp9 vp9_720p60.vp9 1280 720 10
```

`--burst` submits up to 16 VP9 pictures before reading any of them back. It hashes each array slice in submission order before the next batch can overwrite it. `--clear` checks the contents of two decoder views after full and partial clears before decoding the first picture. `--two` starts a second process using SubmitDecoderBuffers1 and waits for both decoders to open. Compare both sequences. `--exit` deliberately terminates the first process during its third submission with code 77. The next process must open and decode. Also try pausing and resuming during playback, probing while `vtprobe.exe --play` holds the stream and after it exits, and playing a clear VP9 or AV1 clip with the browser sandbox enabled. Check the codec and selected decoder in `edge://media-internals` or `chrome://media-internals`. A profile list alone does not establish hardware playback. Discard the clone after testing to remove its temporary trust and driver changes.

## Check cancellation and recovery with Driver Verifier

Take a snapshot of the stopped, working clone. In an elevated shell inside the clone run `verifier /querysettings` and check that no other drivers are selected. Use [Driver Verifier](https://learn.microsoft.com/en-us/windows-hardware/drivers/devtest/verifier-command-line) for one boot.

```powershell
verifier /standard /driver ruxnwddm.sys
verifier /bootmode oneboot
verifier /querysettings
```

Restart the clone. Restore the snapshot if it fails to boot. Check that the active query shows the standard checks and just the display miniport. Run the regression, including its two deliberate terminations.

```powershell
verifier /query
Set-Location C:\dxva
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\d3d11vdec-check.ps1
$env:RUXNUMD_DXVA_AV1 = '1'
.\d3d11vdec.exe --two av1 av1_4k60.av1 3840 2160 360
```

During the last command, after both processes print picture hashes, restart only the clone's video helper on the Mac. Both old decoders should fail, and new processes should decode from the key frame. Exercise the timeout separately by suspending that same helper for seven seconds during another two-process run. After each interruption run the following and compare each process's first 20 hashes with the reference file.

```powershell
.\d3d11vdec.exe --two av1 av1_4k60.av1 3840 2160 20
Get-Content .\av1_4k60.av1.hashes -TotalCount 20
verifier /query
```

Run `verifier /reset`, reboot and check `verifier /query` again. On the 0.4.5.7 test package the regression matched all 2,360 displayed pictures. In both interruption tests the two affected programs exited after a failed submit and each new process matched 20 pictures. The miniport's tracked pool usage after recovery matched its starting values in that run. No verifier stop, bugcheck, display reset or unexpected shutdown was observed. This did not test a hot unload or system sleep.

The same one-boot check with 0.4.5.12 and IOSurface import matched all 2,360 pictures. Two AV1 clients were decoding when the helper exited. Two more were decoding when it was stopped for seven seconds. All four failed the pending submission with E_FAIL. After each interruption, both fresh clients matched their first 20 pictures. The miniport's tracked allocations went from 211 paged and one nonpaged to 194 and one, respectively. After shutdown the next boot reported no driver under verification and no bugcheck or unexpected shutdown event for the test interval.

## Identify the decoder in Windows

With the Graphics Tools feature installed, `d3d11vdec.exe --debug` enables the D3D11 debug layer and includes its last messages on a failed HRESULT. For a trace without that feature set `RUXNUMD_LOG` to a fresh writable file before starting the process. Leave it unset for timing runs. The log shows `DXVA negotiated IOSurface` on open and `DXVA GPU copy` for each mapped picture (1 for success). A staging refusal reads back that same picture through the decoder port. To force the packed path for a comparison, set `$env:RUXNUMD_DXVA_BYTES = "1"` before launching a fresh process and use `Remove-Item Env:RUXNUMD_DXVA_BYTES` afterwards.

Run the source reader as the signed-in user so it can find the installed video extensions. Use the local MP4 files made below. The reader prints the name of each transform module and counts samples with an ID3D11Texture2D and the decoder bind flag. An upload can also produce a texture. Check for actual decoder submissions in the UMD log and a hardware session in the host's `vdec.out`.

```powershell
foreach ($codec in 'vp9','av1') {
    $file = (Resolve-Path ".\$codec.mp4").Path
    $env:RUXNUMD_LOG = "$PWD\$codec-$PID-umd.txt"
    .\dxva-reader.exe $file
    Select-String -Path $env:RUXNUMD_LOG -Pattern 'DXVA opened|DXVA end|DXVA destroy'
    Remove-Item Env:\RUXNUMD_LOG
    .\dxva-reader.exe $file --no-manager
}
```

For Edge, put each HTML file beside its matching WebM file and open it with a fresh local profile. Keep the sandbox enabled. The page title shows playback time, total frames and drops. Check `kVideoDecoderName` and `kIsPlatformVideoDecoder` in `edge://media-internals` for that player, or in the DevTools Media panel. The log file alone did not include these fields on Edge 159. For example, from a normal user session run the following for `vp9` and `av1`.

```powershell
$codec = 'vp9'
if ($codec -eq 'av1') { $env:RUXNUMD_DXVA_AV1 = '1' }
$url = [uri](Resolve-Path ".\$codec.html").Path
$dir = Join-Path $env:TEMP ("dxva-" + [guid]::NewGuid())
& 'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe' "--user-data-dir=$dir" --no-first-run --no-default-browser-check --disable-background-networking --disable-component-update --disable-sync --autoplay-policy=no-user-gesture-required --enable-logging "--log-file=$dir.log" '--vmodule=*/media/*=3' $url.AbsoluteUri
```

## Reproduce the reference files on macOS

Start at the repository root with `ROOT` pointing at the build root, `S` at the samples and `FFMPEG` at FFmpeg with the trace_headers bitstream filter. Use Python 3.10 or later with PyAV, NumPy, libvpx, dav1d, libx264 and libx265. The VP9 and AV1 files each have a sibling `.idx` with byte offset, length and presentation time per packet. `av1-index.py` extracts picture parameters and tile positions for fixed-size, single-tile test clips. The driver accepts multiple tiles. The AV1 sidecar begins with DXA1 and two little-endian 32-bit dimensions, then a 32-bit file offset, 32-bit length and a 912-byte DXVA picture per record. A zero length selects an existing view.

```sh
D=guest/drivers/windows-pvg/ruxnwddm
T=tests/windows-pvg
inc="$ROOT/.tools/llvm-mingw/generic-w64-mingw32/include"
LLD_LINK="$ROOT/.tools/llvm-mingw/bin/lld-link" sh "$D/build.sh" "$ROOT"
CARGO_TARGET_DIR="$ROOT/cargo" cargo build --locked --release -j3 -p guesthouse-vdec-mac
cp "$ROOT/cargo/release/guesthouse-vdec" "$ROOT/guesthouse-vdec"
python3 "$T/dxva-media.py" "$FFMPEG" "$S" "$ROOT"
python3 "$T/av1-index.py" "$FFMPEG" "$S/av1_4k60.av1" 3840 2160 "$ROOT/av1_4k60.av1.dxva"
cc -std=c17 -O2 -Wall -Wextra -Werror -idirafter "$inc" -dynamiclib "$T/dxva-host.c" -o "$ROOT/dxva-host.dylib"
python3 "$T/dxva-host.py" "$ROOT" "$S/vp9_720p60.vp9" 1280 720
python3 "$T/dxva-host.py" "$ROOT" "$ROOT/vp9_4k60.vp9" 3840 2160
python3 "$T/dxva-host.py" "$ROOT" "$S/av1_4k60.av1" 3840 2160 "$ROOT/av1_4k60.av1.dxva"
python3 "$T/dxva-nal.py" "$ROOT" h264
python3 "$T/dxva-nal.py" "$ROOT" hevc "$FFMPEG"
for test in vdec-mux dxva-mutate; do
    cc -std=c17 -O1 -g -Wall -Wextra -Werror -idirafter "$inc" -fsanitize=address,undefined \
       -fno-sanitize-recover=all "$T/$test.c" -o "$ROOT/$test"
    "$ROOT/$test"
done
```

`dxva-media.py` remuxes the 60 fps examples and generates a two-second 4K60 VP9 test pattern with libvpx. Generate the hashes again when changing encoders. `dxva-nal.py` writes DXN1 indices with 32-bit little-endian width, height and codec followed by records with byte offset, data length, picture structure size, slice control length and the two DXVA structures.

For hardware import, build the graphics host with the extension from this checkout. The optional test creates an NV12 IOSurface, verifies both Metal planes and their row padding and checks isolation, unbinding and delayed completions.

```sh
CARGO_TARGET_DIR="$ROOT/cargo" cargo build --locked --release -j3 -p guesthouse-pvg-host
mkdir -p "$ROOT/helpers"
cp "$ROOT/cargo/release/guesthouse-pvg-host" "$ROOT/helpers/"
sh mac/build-kosm-host.sh --work "$ROOT/kosm-build" --helpers "$ROOT/helpers" --test-dxva
export GUESTHOUSE_PVG_HOST="$ROOT/helpers/guesthouse-pvg-host"
export GUESTHOUSE_KOSM_HOST="$ROOT/helpers/libkosm_host.dylib"
export GUESTHOUSE_VDEC="$ROOT/guesthouse-vdec"
```

Use the development VM launcher with `GUESTHOUSE_VDEC` pointing to this helper when testing the hardware and frame count log messages. The installed signed launcher selects its bundled helper. Leave the app bundle unchanged.

To check an 8K key frame, use FFmpeg with libaom and run `python3 "$T/dxva-host.py" "$ROOT" --av1-grid "$FFMPEG"`. The test constructs four DXVA tile controls from a 7680 × 4320 AV1 frame and compares every NV12 byte from the Mac helper with dav1d. It does not need a large Windows texture array.

The harness substitutes a local socket for the Windows kernel transport. For the VP9 fixture it also opens 16 sessions with simulated device and process identities, rejects the seventeenth and checks recovery from a bad frame, a partial upload and unread pictures. It compares all visible NV12 bytes, including show-existing frames, and writes FNV-1a hashes into `ROOT`. For the two example clips the first and last hashes are `414be6d21388feb6` and `e0f2d1dfe01cee7c` (120 VP9 pictures), `050c691807c436cc` and `cac7275ceb64a5cb` (360 AV1 pictures). The short-slice tests encode 60 pictures with each encoder and use constructed DXVA parameters for those settings. The HEVC test also moves each short-term reference set into the DXVA picture list and replaces the set in the slice with an index. The comparison does not exercise the Windows runtime or the texture upload.
