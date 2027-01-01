# Building the Windows graphics driver

Everything here is cross-built on an arm64 Mac. Nothing needs Visual Studio, the package's catalog is made on Windows. The production DXMT shader helpers use Xcode's Metal compiler. The kernel driver is built with clang and lld-link against Microsoft's driver kit. The user-mode parts are built with llvm-mingw.

## What you need

All of it goes in one folder, called `ROOT` below. None of it is in this repo.

| Where in `ROOT` | What | From |
|---|---|---|
| `.tools/llvm-mingw` | llvm-mingw 20261215, the macOS universal build | [its releases](https://github.com/mstorsjo/llvm-mingw/releases) |
| `.tools/wdk/microsoft.windows.wdk.arm64` | Microsoft's driver kit for arm64, 10.0.28000 | the `Microsoft.Windows.WDK.ARM64` package on nuget.org, unzipped |
| `.tools/wdk/microsoft.windows.sdk.cpp`, `.tools/wdk/microsoft.windows.sdk.cpp.arm64` | the Windows SDK's headers and arm64 libraries, 10.0.28000 | the `Microsoft.Windows.SDK.CPP` and `Microsoft.Windows.SDK.CPP.arm64` packages, unzipped |
| `.tools/src/dxmt` | DXMT at commit `f9bff574266e135291e00099de2268738b1f72ce` | `git clone https://github.com/3Shain/dxmt` |
| `.tools/src/mesa` | Mesa (`pvg-air`) at the source pin in `mac/build-kosm-host.sh` | `git clone -b pvg-air https://github.com/ruxnlabs/mesa` |
| `.venv/bin/meson`, `.venv/bin/cmake` | meson, cmake, mako, pyyaml, packaging | `python3 -m venv ROOT/.venv && ROOT/.venv/bin/pip install meson cmake mako pyyaml packaging` |

Also `ninja`, `python3`, `lld-link` (`LLD_LINK` names it if it isn't `/opt/homebrew/bin/lld-link`), and `osslsigncode` from Homebrew, plus `llvm`, `spirv-tools`, `spirv-llvm-translator`, `libclc`, `bison`, and `pkgconf` for the Mesa tools and Windows Vulkan/OpenGL ICDs.

Microsoft's packages are under Microsoft's licence, which you accept when you fetch them. Don't commit them or pass them on.

## Steps

1. DXMT's shader compiler, airconv, and the LLVM 15 it needs, for the Mac and for Windows on arm64 (and 32-bit x86 for WoW64). This takes a while the first time, and fetches LLVM 15.0.7's source and checks its SHA-256:

        sh dxmt-win/airconv-build.sh ROOT

   After changing the airconv patches, use a fresh build root. The fetch step applies the patches when it first creates `ROOT/.tools/airconv-src`.

2. The kernel driver, the user-mode driver and the tools:

        sh ruxnwddm/build.sh ROOT

3. `winemetal.dll`, DXMT's Direct3D 11, Direct3D 12, and DXGI under our names (`ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxndxgi.dll`), and the test programs:

        sh dxmt-win/build.sh ROOT

   To rebuild only the two winemetal DLLs for an existing DXMT package after step 1, use `RUXN_STANDIN=0 CHECKS=0 sh dxmt-win/build.sh ROOT --winemetal`. The outputs are `ROOT/build/dxmt-win/obj/winemetal.dll` (ARM64X) and `ROOT/build/dxmt-win/obj-x86/winemetal32.dll` (x86). Both must go into the package before generating its catalog. Set `DEVELOPER_DIR` to an Xcode installation with the Metal toolchain for both build steps.

4. In the dedicated Mesa build checkout, prepare the same verified source tree as the Mac helper and Windows CI. Run from `guest/drivers/windows-pvg` with `ROOT` replaced by the build directory:

        tree=$(sh ../../../mac/build-kosm-host.sh --source-tree ROOT/.tools/src/mesa)
        git -C ROOT/.tools/src/mesa read-tree -m -u HEAD "$tree"

   Build Mesa's native SPIR-V and AIR tools, then the Vulkan 1.4 (`ruxnvk.dll`) and OpenGL 4.6 (`ruxngl.dll`) ICDs:

        sh vk-win/mesa-tools-build.sh ROOT
        sh vk-win/build.sh ROOT
        sh gl-win/build.sh ROOT

The output is in `ROOT/build/ruxnwddm`, `ROOT/build/dxmt-win`, `ROOT/build/vk-win`, and `ROOT/build/gl-win`. `ruxnumd.dll`, `winemetal.dll`, `ruxndxgi.dll`, `ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxnvk.dll`, and `ruxngl.dll` are built as ARM64X hybrid DLLs so both native arm64 and x64 apps under Prism load them, alongside 32-bit x86 companion DLLs (`ruxnumd32.dll`, `winemetal32.dll`, `ruxndxgi32.dll`, `ruxnd3d11_32.dll`, `ruxnd3d12_32.dll`, `ruxnvk32.dll`, `ruxngl32.dll`) for 32-bit x86 WoW64 processes.

### Developer debug symbols (`RUXN_DEV_PDB=1`)

Set `RUXN_DEV_PDB=1` on `dxmt-win/airconv-build.sh`, `ruxnwddm/build.sh`, `dxmt-win/build.sh`, and `vk-win/build.sh` to emit matching CodeView PDB files while keeping release optimization (`-O2` / `--buildtype=release`). The scripts compile ARM64, ARM64EC, and x64 targets with `-g -gcodeview`, replace `-s` with `-Wl,--pdb=<path>` on llvm-mingw links, and add `/DEBUG:FULL /PDB:<path> /OPT:REF,ICF` on `lld-link` links. The embedded CodeView record stores only the bare PDB filename (`/PDBALTPATH:%_PDB%` / `-Wl,--Xlink=/pdbaltpath:%_PDB%`) so host paths are not written into binaries while Lens still matches by GUID and age.

Build `dxmt-win/airconv-build.sh` with `RUXN_DEV_PDB=1` as well if you want shader-compiler line info inside `winemetal.pdb`. On ARM64EC, `dxmt-win/build.sh` defines `-DDECLSPEC_CHPE_PATCHABLE=` under `RUXN_DEV_PDB=1` to avoid an LLVM 23 CodeView `.debug$S` associative-section error on `DXMT_HOTPATCHABLE` COMDAT methods (release builds leave `DECLSPEC_CHPE_PATCHABLE` enabled). PDBs stay beside the build outputs (`ROOT/build/ruxnwddm/*.pdb`, `ROOT/build/dxmt-win/obj/*.pdb`, `ROOT/build/dxmt-win/arm64x/*.pdb`, `ROOT/build/vk-win/*/arm64x/*.pdb`, or `meson/` / `arm64/` when `RUXN_ARM64X=0`) and are never copied to `stick/` or put in the installer or release manifest. Switching `RUXN_DEV_PDB` between `0` (or unset) and `1` automatically discards cached objects and Meson build directories from the opposite mode.

`RUXN_DEV_PDB=1` changes the binaries, even with release optimization. Symbols
fit only the build they came from. For a release, keep the PDBs from the build
that supplied the files for signing. A rebuild from the same commit can have
different IDs. With the default
ARM64X build, set `RUXN_PDB_ROOT` to that same build folder when packaging the signed files.

    RUXN_PDB_ROOT=ROOT sh release/package.sh SIGNED_DIR OUT_DIR

This writes a private `guesthouse-windows-driver-VERSION-symbols.zip` beside `OUT_DIR`.
It holds the kernel, user-mode driver, winemetal, DXGI, D3D11 and D3D12 PDBs, plus the
full Vulkan ICD's PDB when present. OpenGL and the x86 companions are outside
this archive. Keep the zip outside the upload. The installer and the manifest
stay the same. Without `RUXN_PDB_ROOT` no archive is made.

## Seeing a frame and a fault in Lens

The user-mode driver and winemetal register the TraceLogging provider
`Guesthouse.Ruxnumd.Lens`. Lens enables faults with `--lens` and also records which
commit wrote the presented image with `--lens-depth deep`. Neither needs a driver log
or a manifest. To look at the raw events in Windows, start a trace in an elevated
command prompt, run the program, then stop the trace.

    logman start GuesthouseRender -ets -o "%TEMP%\guesthouse-render.etl" -p "{1ffd689b-213c-5548-cbd8-671c03da8e7f}" 0x3 4
    logman stop GuesthouseRender -ets

Open the ETL in Windows Performance Analyzer under Generic Events. Filter by provider
and process. Use mask `0x1` for faults alone. The payloads are little-endian, packed,
and begin with a version byte. Append fields at the end so readers can keep using
the prefix. The writer is in `ruxnwddm/umd_lens.c`, the guest reader in
`guest/windows/app/src/exec/lens/etw_render.rs`.

* `Fault` (opcode 10, keyword 1) has `version:u8`, `kind:u8`, `count:u32`, and in v1
  a zero-terminated UTF-8 detail of up to 120 bytes. Kinds 1 through 7 are
  `left_out`, `stand_in`, `call_failed`, `device_lost`, `pipeline_failed`, `unsupported`
  and `dxmt_error`. Each site reports immediately, then at most once per second
  for that kind. Further occurrences or a Present after the deadline report
  the accumulated repeats. The last Direct3D device to close in the process
  and FreeLibrary flush pending counts early. Closing a probe device leaves
  the other devices' counts alone. Process termination can still lose repeats.
  After 512 sites each kind
  gets its own overflow counter. Lens also checks DXGI Present results and keeps
  the first example and total reported count per kind in `render.fault`.
  Several layers can report the same failure.
* `FrameCommit` (opcode 11, keyword 2) has `version:u8`, `frame:u64`, `ctx:u16`,
  `queue:u16`, `open_serial:u32`, `commit_no:u64`, and in v1 `present_tid:u32` and
  `present_qpc:u64`. For asynchronous D3D11, winemetal matches the Win32
  event passed to Flush1 with the queue event ID and value signalled by the
  encoder. This can be after Present returns. Winemetal keeps the last 256
  signals by full event ID. A higher value suffices when the history shows
  where the queue crossed the requested value. A later write to the surface
  before the match, or an uncertain crossing, leaves the frame without a row.
  Lens matches the original thread and timestamp inside a DXGI Present of the
  same process and uses its one-based Present_Start number in `frame.way`.
  Each packed row lists PID, frame, start and end QPC, context, queue, open serial
  and commit number. A zero commit means no writer was identified. Such frames
  and unmatched events have no row. Long runs retain a sample.
* `FrameRead` (opcode 12, keyword 2) has `version:u8`, then two groups of
  `ctx:u16`, `open_serial:u32`, `queue:u16`, `commit_no:u64`, producer first and
  reader second. The ETW header gives the reader's PID. Include `dwm.exe` when
  viewing the trace. Winemetal has committed a buffer which lists the surface
  for reading. At that point the driver takes the latest writer published for
  the same surface token and helper epoch in the shared GPU synchronization
  table, before releasing the read hold. This works even when no queue wait
  was sent. The picture may have changed since encoding or change again before
  the GPU samples it. A binding alone cannot tell which pixels were used or
  whether the compositor's result reached the display.

Lens uses a separate `GuesthouseLensRender` ETW session for this provider so
its system-wide traffic has its own per-processor buffers. If the session is
unavailable, `lens.status` says so and DXGI and kernel capture continue.
When a run ends while another continues, Lens flushes the active sessions,
starting with the driver. It sends its own empty marker to the driver and
GPU sessions and waits for each consumer to see a marker beyond the flush.
The kernel uses its next event's QPC, as does a session where Windows
could not enable the marker. The three waits overlap and have one 500 ms
deadline. The first retry also advances idle processors on guests with one
processor group. The capture thread then restores its original affinity.
In `lens.status`, the ETW delivery note gives elapsed milliseconds per
session since the start of the drain. A timeout names the stream that did
not confirm delivery. Data already received is kept.

Early faults can precede a job notification. The agent holds up to 64 for
five seconds, at most eight per PID. Events must follow both the start of
the run and process creation and fall no later than the reported exit. When
Windows cannot give the creation time, the agent uses the first observation
instead. If the job reuses a retired process number, `lens.status` reports
the gap. The frame timeline can describe only the first process with that PID.

Readers such as `dwm.exe` are outside the command. A deep capture keeps a read
only when its producer matches all four fields of a `FrameCommit` for a different
PID in the command. The agent can match up to 256 reads that arrived first,
within 1.5 s of the corresponding commit. Missing shared GPU synchronization,
a missing or late producer event, or an unstable entry can leave a frame
without a read.
Each `frame.read` row has the eight numbers above in that order. Repeated
composition keeps the first three distinct reader commits and the latest one.
Lens samples `frame.way` and its matching reads together. It adds the eight
longest intervals per process, measured from the preceding Present_Start,
to the regular sample. The rows are in time order. Both events together get
up to 16 KiB including envelopes. Under pressure Lens thins the regular
sample first, then repeated reads, then the number of long intervals per
process. A shortfall of available DXGI or matching driver events can leave
gaps. The two streams can arrive in either order. The agent holds at most
2,048 unmatched records from each. To allow for a presenting thread moving
between processors, it orders up to 4,096 DXGI start and stop records by QPC
over a window of 1.5 s. A full queue can shorten this window.

In `render.fault`, `effect` is `missing` for `left_out`, `stand_in`, `device_lost`,
`pipeline_failed` and `unsupported`. Only these kinds count towards the digest's
`faults` and can raise `render_fault`. For `call_failed` and `dxmt_error` the
effect is `unclear`. A program might be probing a feature or recover from a
failed call. Inspect these events with `inspect render.fault`. General DXMT
warnings and a geometry shader's retry in compute are omitted.

The optional `frame.profile.presents_dropped` counts presents beyond the
1,048,576-present or 64-presenter history limit. `busiest_thread_ms` is the
median of the longest measured thread times per frame, rounded to 0.1 ms.
It is omitted unless a majority of frames have measured CPU time.

A program can get wrong pixels with every call succeeding. Check its exit code
(`program_failed`) or compare the image to a reference. Older drivers still
give Lens DXGI results but have no events from this provider.

On the Mac, `sh dxmt-win/tests/check-lens.sh OUT` runs the writer against stand-ins
for ETW, checks the layouts and keywords, and exercises repeats and surface matching.

## Check the Vulkan ICDs

The native tools build checks that all six acceleration structure kernels
compile to AIR. Rebuild the tools when changing the Mesa checkout. The Vulkan
build checks the mesh and acceleration structure implementations in each
architecture before packaging the DLLs.

On an Apple10 or newer host with mesh and RT v2 support, copy the contents of
`ROOT/build/vk-win/stick` to a Windows ARM64 guest. Use a command prompt in
the signed-in user's desktop session. Windows composition can be unavailable
in a service session, causing physical device enumeration to fail even in a
headless test.

Wave 6 enables `VK_KHR_ray_tracing_pipeline` and `VK_KHR_pipeline_library`
by default on Apple10+ hosts with RT v2. An empty or unrecognized
`KK_KOSM_RT_PIPELINE` value uses that default. Leave the host mesh and ray
query switches unset. The probe reads only the guest environment, so
disabling capabilities on the host can cause a parity failure.

Run the full matrix from `cmd.exe` in the directory with the copied DLLs
and probes (the default build includes WoW64).

    check-parity.cmd > "%TEMP%\vk-parity.log" 2>&1
    echo %ERRORLEVEL%
    type "%TEMP%\vk-parity.log"

The script clears guest overrides for mesh, atomic64 and queue count locally
and sets the two RT switches for each row below. Each row runs
`vkprobe --direct --parity` on native ARM64, x64 through the ARM64EC half of
the hybrid DLL, and x86 through the WoW64 DLL. Expect `12 runs, 0 failed`
and exit code zero. Any failure gives a nonzero exit code.

| `KK_KOSM_RT_PIPELINE` | `KK_KOSM_RAY_QUERY` | RT pipeline and pipeline library | Acceleration structures, ray query and position fetch | Mesh and task |
|---|---|---|---|---|
| unset (default) | unset | on | on | on |
| `0` | unset | off | on | on |
| `1` | unset | on | on | on |
| unset | `0` | off | off | on |

`KK_KOSM_RT_PIPELINE=0` disables just the two pipeline extensions.
`KK_KOSM_RAY_QUERY=0` disables RT v2, including both pipeline extensions,
even with `KK_KOSM_RT_PIPELINE=1`. The probe checks that disabled extensions
are absent and their feature bits are clear. For a separate negative control,
set `KK_KOSM_MESH=0` and run an individual probe. This disables
`VK_EXT_mesh_shader` and should fail parity because mesh and task shading
are required in every row.

Every run checks Vulkan 1.4, both queue families, deferred host operations,
buffer device address and triangle readback. With ray queries enabled, the
probe also checks build sizes for a one-instance TLAS. With RT pipelines
enabled, it requests ray tracing pipelines, indirect tracing and primitive
culling at device creation and checks the pipeline creation, shader group
handle, stack size and direct/indirect trace entry points. The handle size
must be 32 bytes, base alignment at least 64 bytes and handle alignment at
least 32 bytes. Minimum limits are 2 levels of recursion, 2^30 dispatch
invocations, 32 hit attribute bytes and a 4096-byte shader group stride.

Both the default and explicit-on runs print the device address of a 64 MiB
storage buffer and read the triangle back from its last 256 KiB. Actual
ray dispatch, mesh execution and ray queries in render stages need separate
tests.

To repeat just the default checks with other guest overrides unset, run

    set KK_KOSM_RT_PIPELINE=
    set KK_KOSM_RAY_QUERY=
    vkprobe-arm64.exe --direct --parity
    vkprobe-x64.exe --direct --parity
    vkprobe-x86.exe --direct --parity

Omit `--direct` to try the installed Vulkan loader first, or omit `--parity`
for the basic triangle test.

The Wave 3 guest still needs `set KK_KOSM_MESH=1` and
`set KK_KOSM_RAY_QUERY=1`. To include the experimental atomic64 checks
in an individual run, set both `KK_KOSM_ATOMIC64_LOCKS=1` and
`KK_KOSM_R64_IMAGE=1`. The probe also requests atomic64 automatically
when the device reports image atomics.

## Check Direct3D 12 attachments

Run `d3d12tri.exe dxmt attachments` beside the matching DXMT DLLs.
The same pipeline draws the left half with a second, unwritten sRGB view
of a typeless texture and the right half with a null descriptor instead.
Both halves must contain triangle pixels and compute must report zero
wrong words. After changing DXMT patches, start with a fresh build directory
so the cached source matches the patch series.

## Check DXIL shader inputs

On a Windows ARM64 test guest with Kosmodrom, put `d3d12more-x64.exe` from the DXMT build beside its `ruxndxgi.dll`, `ruxnd3d12.dll` and `winemetal.dll`. In a command prompt run

    set RUXN_AIR_CACHE=0
    d3d12more-x64.exe dxmt inputmask

The two controls and three partial-mask cases should each report `wrong=0/256` for both colour patterns. The vertex and pixel shaders read all four components even when the input usage mask reports only X. This test runs only when named in direct DXMT mode because the modified shaders are unsigned.

Rasterizer ordered views are tested on the Mac with DXC and vkd3d-compiler, against the airconv built in step 1:

    DXC=/path/to/dxc VKD3D=/path/to/vkd3d-compiler sh dxmt-win/rov/check.sh ROOT OUT

For the driver in Windows, build `dxmt-win/rov/rovwin.cpp` with llvm-mingw (`aarch64-w64-mingw32-clang++ -std=c++20 -O2 -static -s rovwin.cpp -o rovwin.exe -ld3d11 -ld3d12 -ld3dcompiler_47`) and put it beside `rov.hlsl` and the files of `OUT/shaders`. It has to end with `all ordered shaders are right`.

## GPU work that does not end

macOS ends an endless compute job neither with an error nor after a time. When a command buffer has been on the GPU for 10 s without an end, the driver hands over nothing more and reports the Direct3D 12 device as removed. Time in which the Mac still builds a pipeline, or in which the work waits for another program or the CPU, does not count. Windows itself allows 2 s on other drivers.

A program whose GPU work legally takes longer needs a higher limit, in milliseconds from 1000 to 600000, set before it starts:

    set RUXN_GPU_LOSS_MS=60000

Anything but a number means 10 s. A second limit is fixed: when the Mac's helper has work of the program and gets no further with it for 600 s, it is taken to hang, and the device is removed too. The log names which of the two it was. Neither counts while the Mac sleeps or the virtual machine is paused.

`d3d12guard.exe system submit` and `system wait` try the path with 4 s of short jobs and a limit of 1 s, `d3d12guard.exe system counts` the limits of indirect dispatches.

## Checking private placed buffers

Winemetal can keep a Metal buffer view after the guest releases its
resource. The heap still owns the storage. The next resource gets a new
guest object and a reference to the heap. Reuse requires the same private
heap, 64 KiB aligned offset, options and exact length (1 to 65,536 bytes),
and completion of the previous submission. Both lengths at one offset
share the completion mark. Releasing the heap retires its views.

Set `RUXN_PLACED_BUFFERS` before starting the process. It defaults to off.
Use `1` for one length at each of 2,048 table entries, or `2` for two
lengths at each of 1,024 entries. Either mode retains at most 2,048 idle
views. Collisions and work in flight can reduce reuse. Shared heaps keep
their usual path.

Run these explicit tests with the installed driver on Windows ARM64.
Use a fresh process for each setting. Leave profiling off for timings.

    set RUXN_PLACED_BUFFERS=1
    d3d12more.exe system placedwidth
    set RUXN_PLACED_BUFFERS=2
    d3d12more.exe system placedwidth
    d3d12more.exe system placedbuf
    d3d12more.exe system placedupload
    set RUXN_PLACED_BUFFERS=

`placedwidth` alternates lengths at 76 fixed offsets, introduces a third
length and returns to the first two. Each block checks addresses and reads
back previously written bytes, a full write and a partial overwrite. Look
for eight completed fences and `placedwidth PASS`. Compare blocks 3 and 4
after both lengths have been seen. The other tests compare repeated and
fresh offsets on default and upload heaps.

For a separate diagnostic run set `RUXNUMD_PROFILE_DIR` to an existing
directory, `RUXNUMD_FRAME_STATS=1` and `RUXNUMD_TIMELINE=1`. The process
profile replaces verbose buffer and successful placement records with
per-Present `umd12 timing` lines. Each records the performance counter,
frequency and the count, summed ticks, earliest start and latest end of
inner CreatePlacedResource calls reported since the last sample. Calls
on different threads can overlap. Zero calls give zero timestamps.
`umd12 pixel` times shader handling in the driver and `umd12 pipeline`
times the inner graphics pipeline creation. Match them by pixel shader
hash. These CPU timings exclude work before the driver receives the
shader and do not measure GPU execution. With reuse enabled,
`winemetal: placed_v2` reports cumulative lookups, hits and idle views.

## Signing

Build the Kosmodrom panel on Windows before gathering the files to sign. From the repository root,
run `rustup target add aarch64-pc-windows-msvc` and
`cargo build --locked --release --target aarch64-pc-windows-msvc -p guesthouse-kosm-panel`.
Put `target/aarch64-pc-windows-msvc/release/guesthouse-kosm-panel.exe` beside the driver files.
`release/sign.ps1` signs the panel with the same test certificate as the graphics driver.

Windows only loads a kernel driver that's signed. For a test build, make your own test certificate and set `SIGN_CERT` and `SIGN_KEY` to its PEM certificate and key before step 2. Without them the driver is built and not signed. The user-mode DLLs don't need a signature of their own, but the package's catalog, `ruxnwddm-full.cat`, covers every file in it and must be signed with the same certificate. The catalog is made on Windows, with PowerShell's `New-FileCatalog -CatalogVersion 2.0` over the package's folder, and signed with `Set-AuthenticodeSignature` (or with `Inf2Cat` and `signtool` from the driver kit).

Never put the private key in the package or in this repo. `release/package.sh` refuses a folder that has one.

## The setup program

The driver is installed by one file, `guesthouse-guest-setup.exe`. Three steps make it, all on the Mac:

1. `dotnet build -c Release release/GuesthouseResize.csproj -o SIGNED_DIR` builds the display helper, and `ruxnmft/build.sh ROOT` the video decoder's DLLs; put them beside the signed driver files.
2. `release/payload.sh SIGNED_DIR PAYLOAD` lays out what the program installs: `setup.ps1`, `driver\` with the INF, the catalog and the INF's files, the display helper, the Kosmodrom panel, the Media Foundation decoder and the public certificate when `SIGNED_DIR` has one. It prints the version, from the INF's `DriverVer`.
3. Build `windows/setup` twice, for Windows on ARM with `--features guest` (the program) and for the Mac (the packer), then pack:
   `guesthouse-setup --pack --exe target/aarch64-pc-windows-gnullvm/release/guesthouse-setup.exe --payload PAYLOAD --version VERSION --out guesthouse-guest-setup.exe`.

To sign with your own certificate, sign the exes and DLLs in `PAYLOAD` before step 3, and the packed exe after it; signing the packed exe changes nothing the program reads. `guesthouse-setup --pack --uninstaller --exe ... --version VERSION --out PAYLOAD/uninstall.exe` makes the uninstaller ahead, so that it is signed with the rest.

Try it in a guest with `guesthouse-guest-setup.exe --dry-run`, which changes nothing.

The Windows graphics workflow stages the signed setup files as the `windows-pvg-setup-payload` artifact for step 3. Its separate loose-file publication serves older Mac apps and does not register a decoder.

### Video decode

The full `ruxnwddm/build.sh` build includes Direct3D 11 decoding and `d3d11vdec.exe`. See [Testing DXVA](DXVA.md) for a clone-only signing procedure, picture checks and the test for an interrupted session. The rest of this section covers the separate Media Foundation transform.

Build with `sh ruxnmft/build.sh ROOT` before signing. Put both `ruxnmft.dll` (ARM64X, native ARM64 and x64 through Prism) and `ruxnmft32.dll` (x86) in the signing folder. Both need an embedded signature Windows trusts. The two 64-bit architectures share one COM registration. The installer invokes `media.ps1` for both registry views. It retains the current registered copies under `Decoders` while it updates the payload under `media`. Existing players may keep a DLL loaded until they close. The helper checks both files before changing registration. On a failed install or uninstall it attempts to restore the previous pair in reverse order and reports any rollback errors. Uninstall unregisters the copies it owns before removing the files. If a registered DLL is missing or its signature is invalid, repair the installation before uninstalling.

H.264 and HEVC take Annex B access units, with the parameter sets in the stream or in the media type. Setup registers all four codecs even before the port starts. When a player asks for VP9 or AV1, the transform checks whether the Mac can decode it and return only the shown pictures. If the port is busy, the helper is too old or the Mac lacks the hardware, it refuses the input type so the player can try another decoder.

- VP9 takes one frame or superframe per sample, profile 0 or 10-bit profile 2. Change size at a key frame.
- AV1 takes one temporal unit per sample, Main profile with 8 or 10 bits, on M3 or later. Give it a sequence header in the stream or in `MF_MT_MPEG_SEQUENCE_HEADER` (an OBU or av1C). It takes up to eight frames, either whole or with separate frame headers and tile groups, in one operating point without temporal or spatial layers, frame IDs or a decoder model. The transform takes timing and colour out of the sequence header and leaves the frames, tiles and film grain intact. This lets VideoToolbox show a reference picture directly and keeps the original sample levels.
- Both take 4:2:0 and return 8-bit NV12 with the stream's range. P010 is available only on the host's IOSurface path. A sample can contain hidden frames followed by at most one shown picture. Only that picture gets the sample's time and duration. After losing a session the decoder waits for a VP9 key frame or a shown AV1 key frame with a sequence header. That header can come from the media type, a sample of its own or the key frame sample.

Run `vtprobe.exe --seek-av1 hidden.av1` with `mac/vdec/tests/hidden.av1` and the DLL beside the probe. It checks the first picture, a seek and a discontinuity with the sequence in av1C and again with a separate sequence sample.

In a test guest run `vtprobe.exe --registered` to create the transform through COM and check all four registrations. Use `vtprobe.exe --registered vp9` or `vtprobe.exe --registered av1` to check just one. The probe reports separately whether the transform accepts the type now. To test fallback, install a second decoder and run `vtprobe.exe --fallback FILE.mp4` with an 8-bit VP9 or AV1 movie. The probe keeps the port busy if available, puts Guesthouse first for this process and checks that the Media Foundation source reader tries it and still reads an NV12 picture. After removal run `vtprobe.exe --unregistered` in a fresh process. This checks all four registrations and that COM reports the class as unregistered. Repeat both checks with ARM64, x64 and x86 builds of the probe. The build script supplies the ARM64 probe.

In an isolated lab clone with synthetic USB sources only, `vtprobe.exe --synthetic` plays a 500 Hz tone and checks 1 kHz PCM and a two-tone YUY2 image from the Guesthouse USB devices. Feed the devices before starting the probe and impose a process timeout because a camera read can block. WaveOut completion alone does not verify the tone at the virtual output.

Use `vtprobe.exe --play STREAM h264 1920 1080 60` with `h264`, `hevc`, `vp9` or `av1`. STREAM holds the samples end to end, without container headers. Each line in `STREAM.idx` gives the byte offset, byte count and presentation frame number at 60 Hz. Use `-1` for a VP9 or AV1 sample with no shown picture. Leave the full index in place. The optional final number selects the first 60 presentation times, including any extra input needed to decode them. The probe drains, checks presentation times and durations, and draws numbered frames with GDI. It reports the number of pictures returned, how many in the interval were ready by its deadline, and GDI submissions overall and by that deadline. A submission counts only as a draw request. Verify visibility independently at the guest desktop. The transform opens the exclusive video port itself. The first owner, either the transform or the graphics driver, keeps it until its last session closes. Registration does not make the transform the preferred decoder.

Run `vtprobe.exe --cadence 120` on a 1920 × 1080 desktop to check 120 numbered synthetic frames without the decoder. The optional count defaults to 60 and accepts 1 through 255. Use the same count for each `--play` test. At 60 fps, 120 frames span 119 intervals or 1.98333 seconds. Count each number on its first appearance at the exported desktop, even if a faster desktop shows that number several times.

The player queues up to six NV12 frames at 1080p and two at larger sizes. The desktop thread uses NEON for unscaled, limited-range BT.709 on ARM64. It primes the window while the decoder fills the queue. At a reported 60 Hz it follows the compositor via DwmFlush. At higher rates the timer follows the original video timestamps. On a fast desktop (at least 90 Hz) it limits catch-up to a quarter of a video interval per frame to give the compositor time to consume a late bitmap. A 120 Hz virtual desktop gives each 60 fps timestamp two scanout opportunities. Verify `refresh_hz` in the output, since the guest can select a different mode.

Set `GUESTHOUSE_VDEC_STATS=1` in the probe process to log payload bytes, read count, time spent reading and time spent decompressing at session close. After playback, each `GDI` line gives the frame number, nominal deadline, time ready for the blit and time drawn in seconds from the start of input. The trace covers up to 32,768 frames. For longer clips within that limit, the top marker row carries the low byte of the frame number and the second row carries the high byte. The readiness and drawing deadlines include startup. The decoder duration includes any wait for a free display slot.

QEMU patch 0026 reduces notifications across multiple guest buffers. Windows vioser can still complete one read per 4 KiB descriptor. The client limits the requested read length accordingly and reuses compressed frame storage.

The peers negotiate display order and LZ4 independently. The Windows reader initially requests raw NV12. It times payload reads alone and requests compression below 150 MB/s, returning to raw above 200 MB/s. These are initial thresholds from a synthetic 1080p socket test. LZ4 costs about 8 ms per 3.1 MB frame on that host and typically saves about half the bytes. The host can always send raw NV12 when a block saves less than one eighth. Monitor the helper log for hardware use and actual payload bytes.

## The package of loose files

Mac apps from before the setup program fetch the driver as loose files. With the files signed, `release/package.sh SIGNED_DIR OUT_DIR` lays that package out: each file under the name it's published by, a `.sha256` beside each, and `guesthouse-windows-driver-latest.json`. `SIGNED_DIR` holds `ruxnwddm.sys`, `ruxnwddm-full.inf`, `ruxnwddm-full.cat`, `ruxnumd.dll`, `winemetal.dll`, `ruxndxgi.dll`, `ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxnvk.dll`, `ruxnvk_icd.json`, `ruxngl.dll`, the 32-bit x86 WoW64 files (`ruxnumd32.dll`, `winemetal32.dll`, `ruxndxgi32.dll`, `ruxnd3d11_32.dll`, `ruxnd3d12_32.dll`, `ruxnvk32.dll`, `ruxnvk32_icd.json`, `ruxngl32.dll`), `guesthouse-kosm-panel.exe`, and the public certificate as `ruxn-driver.cer`.

## Checking conservative rasterization

On a Windows guest with the driver installed, run in a command prompt

```bat
d3d12conservative.exe
d3d12conservative-x64.exe
d3d12conservative.exe warp
```

It draws 64 triangles in every way the driver supports and compares them,
pixel by pixel, with what a calculation on the CPU says they touch. Then it
draws indexed strips with cuts and compares them with the same triangles in a
list. The last line should be `conservative rasterization PASS`. `warp` puts Microsoft's own
rasterizer through the same check. On Windows 11 build 26100 that one doesn't
pass: it leaves out triangles smaller than a pixel behind a geometry shader and
doesn't keep the order of ordered views everywhere.

## Check views of some of a volume's depth slices

Metal has no view of part of a volume's planes. The second word of such a
view's descriptor holds the first slice and their number. The shader adds the
one and compares with the other, for reads, writes and atomics, and reports the
number as the depth. A clear goes by the same range. A slice outside the view
reads 0 and is not written, which Metal's language promises for a coordinate
outside the texture. It promises nothing for atomics, so the shader leaves
those out.

The test takes the code for the descriptor and the clear from the patched DXMT,
converts shaders in DXIL and in SM5 bytecode, and runs all of it on a volume in
memory. It needs native airconv, no GPU and no Windows.

    python3 dxmt-win/tests/check-volumes.py ROOT OUT

`dxmt_command.metal` has changed with this: a library compiled from an older
source clears the wrong slices. Direct3D 11 binds the whole depth, as before.

## Copies and volume views in Windows

`slices.exe` copies whole arrays, cubes, volumes and block formats, copies
between depth and colour, and reads, writes, adds to, exchanges, measures and
clears some of a volume's depth slices. It compares each byte with what
Direct3D asks for. The largest texture has 64 texels
a side and no shader has a loop.

The last two cases read a volume right after a clear or a shader's writes, and
again after a copy. Wrong only the first time, a write was not visible yet;
wrong each time, the read goes to the wrong place.

These two pass on Windows 11 build 26300, with `system` and with `warp`. The three
before them, which also measure a view and use atomics, don't yet. With `system`
each has 3 wrong values: a read right after the clear gives 0 instead of 9 for
all but the view's first slice, though the volume holds 9 in the end. With `warp`
they have 10, 10 and 6, as WARP goes by the whole depth in places. So compare
what each one prints there, not only the last line.

    aarch64-w64-mingw32-clang -std=c11 -O2 -Wall -Wextra -Werror \
        dxmt-win/tests/slices.c -o slices.exe -ld3d12 -ld3dcompiler -ldxgi -ldxguid
    slices.exe warp
    slices.exe system

## Check texture copies between formats

Metal has no copy between a depth format and a colour one. `CopyResource` and
`CopyTextureRegion` take such a copy through a buffer. The test runs both
functions of the patched DXMT with its own format table on textures in memory.
It fails for a blit the Mac's side refuses, and for one between depth and
colour. It needs the headers of step `airconv_mac`, no GPU and no Windows.

    python3 dxmt-win/tests/check-copies.py ROOT/build/dxmt-win/src \
        ROOT/.tools/airconv-mac/directx OUT

## Checking typed resource access in shaders

After building airconv for the Mac, this translates twelve small shaders and looks
at the result. Six read and write typed buffers whose elements are narrower or
wider than the shader's own type. Two sample a colour texture and a shadow map
from the same range of descriptors. The other four copy buffers with three
numbers an element and run on the CPU, with stand-ins for Metal's reads and
writes. None of it needs a GPU.

    python3 dxmt-win/tests/check-typed.py ROOT OUT

`texel_window.c` is for Windows. It writes two views in a buffer too large for
one Metal texture and compares what a shader and the CPU read. Run it with
`warp` and with `system`.

    aarch64-w64-mingw32-clang -std=c11 -O2 dxmt-win/tests/texel_window.c \
        -o texel_window.exe -ld3d12 -ld3dcompiler -ldxgi -ldxguid

## Checking D3D12 logic operations

Build DXMT and winemetal together when changing the pipeline interface.
On a Windows guest with the driver installed, run the two commands from
the test programs directory.

```bat
d3d12logic-x64.exe
d3d12logic-x64.exe warp
```

The first selects Kosmodrom through system D3D12. The second selects
WARP. Use `d3d12logic.exe` for native ARM64. The test compiles shader
model 5.0 shaders with the system D3DCompiler_47 DLL. The pixel shader
reads the background and source colours from two aligned offsets in an
upload buffer through a root CBV at b0. The test requires
RGBA8_UINT and compares the 16 operations, partial channel masks,
ordinary writes, a second XOR and an untouched control against CPU
results. It also checks RGBA8_UNORM and BGRA8_UNORM. For each of those
formats the test expects either correct pixels when advertised or
E_INVALIDARG on the first logic pipeline when unsupported.

## Checking memory writes of pixel shaders under MSAA

After building airconv for the Mac, this translates small pixel shaders and looks
at the result:

    python3 dxmt-win/tests/check-msaa.py ROOT OUT

The test for Windows counts how often a shader writes at each of 4096 pixels.
Build it with llvm-mingw and run it beside our DLLs with `dxmt`, with `system`
for the installed driver, or with `warp` to compare. The number is 11 or 12.

    aarch64-w64-mingw32-clang -std=c11 -O2 -Wall -Wextra -Werror \
        dxmt-win/tests/ps_uav.c -o ps_uav.exe -ld3d12 -ld3d11 -ld3dcompiler -ldxgi -ldxguid
    ps_uav.exe system 12

A shader writes once a pixel under 4x MSAA, and four times if it reads
`SV_SampleIndex`. Only the first covered sample gets the old value of an atomic
operation. A triangle cut at the edge of the viewport can write twice there.
Rasterizer ordered views under MSAA are still refused.

`probe` after the 12 draws with 8 samples a pixel into a target of six faces and
resolves one of them. All 4096 pixels must be white. The Mac says which sample
counts it has. Direct3D 11 still offers 2 and 4.

    ps_uav.exe system 12 probe

## Checking sample positions and resolves of a part

Two tests run on the Mac:

    cc -std=c11 -Wall -Wextra -Werror dxmt-win/tests/sample_positions_test.c -o positions && ./positions
    c++ -std=c++17 -Wall -Wextra -Werror dxmt-win/tests/resolve_test.cpp -o resolve && ./resolve

On Windows `ps_uav.exe system 12 positions` draws with moved samples, and
`resolve_region` resolves a rectangle to another place in every mode and
compares each pixel, those around the rectangle too:

    aarch64-w64-mingw32-clang -std=c11 -O2 -Wall -Wextra -Werror \
        dxmt-win/tests/resolve_region.c -o resolve_region.exe -ld3d12 -ld3dcompiler -ldxgi -ldxguid
    resolve_region.exe system
    resolve_region.exe system faces
## Checking ExecuteIndirect of many draws

`d3d12multi.exe` (`d3d12multi-x64.exe` under Prism) draws 17 lists of
commands through ExecuteIndirect and again one by one, and compares the
images. Each line should end with `ok` and the last with `PASS`. Add
`warp` for Microsoft's software adapter.

    d3d12multi.exe
    d3d12multi.exe time 240000 100000 7
    set RUXN_MULTI_DRAW=0
    d3d12multi.exe time 240000 100000 7

`time` prints how long seven passes with MaxCommandCount 240,000 take when
the count buffer says 100,000. `RUXN_MULTI_DRAW=0` goes back to one
indirect draw a command, as on a Mac without the feature. Another number is
the least MaxCommandCount handed over in one record (32 without it).

## Checking that compiled shaders are freed

Build this test for the wanted architecture and run it on Windows beside
`winemetal.dll`, or `winemetal32.dll` on x86. It makes and releases 4096 copies
of 8 KiB, needs no GPU, and fails if the process keeps more than 8 MiB of them.

    aarch64-w64-mingw32-clang -std=c11 -O2 -Wall -Wextra -Werror \
        dxmt-win/tests/wm_data_test.c -o wm_data_test.exe -lpsapi

## Shaders in the forms of their pipelines

A shader is converted in another form when a geometry or hull shader follows,
or for another kind of target. This takes each through all of them, and LLVM's
verifier looks at what comes out. Metal's own compiler has no part in it.

    python3 dxmt-win/tests/check-pipelines.py ROOT OUT [SHADERS [SIGNATURES]]

It uses the shaders in `sm6/`. SHADERS is a folder of a program's instead, as
`RUXNUMD_SHADER_DUMP` writes them, its root signatures too.

What one shader writes and the next one reads have to go by the same names,
also in shaders whose signatures were stripped. This asks Metal itself for such
pairs, so it needs a Mac with Metal 4:

    python3 dxmt-win/tests/check-stage-signatures.py ROOT OUT

The caches of `wm_shader.c`, in memory and on the disk, run under the sanitizers
with a stand-in for Windows:

    sh dxmt-win/tests/check-shader-cache.sh ROOT OUT

## Check the experimental Direct3D ray tracing path

Build `airconv`, `ruxnwddm` and DXMT from the same revision. The DXIL compiler
and the Windows DLLs share a private pipeline format. After changing either set
of patches, start with fresh source directories under the build root. On the
Mac, run the geometry planning, command-stream wire, RDAT/association metadata,
host capability, and shader-compiler tests after building `airconv_mac`:

    sh dxmt-win/tests/check-dxr.sh ROOT OUT

On an Apple GPU with ray tracing support in compute and fragment stages,
`RUN_GPU=1 sh dxmt-win/tests/check-dxr.sh ROOT OUT` also runs the bounded
rendering and indirect `DispatchRays` GPU tests.

The installed Windows driver offers experimental DXR 1.1 only when
`RUXN_RAYTRACING=1` is set before device creation. Both the WDDM adapter and
direct DXMT `OPTIONS5` queries require Kosmodrom 1.12 with ray queries, RT v2
structures, and render-stage queries; any missing feature or opt-in leaves the
tier at `D3D12_RAYTRACING_TIER_NOT_SUPPORTED`. The selection does not raise the
Direct3D feature level.

GPU builds, refits, clones and compaction retain their inputs on the GPU for
tools visualization and serialization with BLAS address relocation. The
compiler bounds query traversal and source shader loops at 4096 steps and
limits expanded shader size inside a linked kernel.

## Tessellation with a geometry shader

Direct3D 12 refuses to make a pipeline that has both. For work on a program
that needs one, `RUXN_LEAVE_OUT_GEO_TESS=1` in its environment gives it a
pipeline whose draws do nothing, and the log says so once. It is off for
everybody else: a missing picture must not look like a finished driver.

    python3 dxmt-win/tests/left-out.py ROOT/build/dxmt-win/src OUT
