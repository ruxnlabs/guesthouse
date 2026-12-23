# Edge playback in the Windows ARM64 guest

One run per desktop, clip, mode and driver on 23 December 2026, Edge 159.0.4402.78 with its sandbox enabled, Windows 11 26H2, eight virtual CPUs, MacBook Pro M6. Both desktop modes reported 60 Hz. The test-signed clone packages were 0.4.5.4 before and 0.4.5.6 after the virtual blank timer change. They used the same user-mode DLLs, helper and decoder settings. The instrumented 0.4.5.5 build was used only for the separate timing breakdown.

Drops are **first second + following 23 seconds** of wall time. Media time shows how far playback had advanced at the last sample. A short media time means playback stalled. rAF is the mean number of animation callbacks per second after the first second. HW denotes `D3D11VideoDecoder` with `hardware yes` on the Mac. SW used `--disable-accelerated-video-decode` and reported `VpxVideoDecoder` or `Dav1dVideoDecoder`.

The CPU columns are for the **before** runs, in percent of one logical CPU. Edge includes the GPU process, also shown in parentheses. The Mac columns are `guesthouse-vmm`, `guesthouse-pvg-host` and `guesthouse-vdec`. Guest samples use process time deltas over about 24.2 seconds. Mac process time is sampled every half second, omitting the first second of the control request and the final partial interval. Both are averages across the observation window including any stalls, so a stalled player can have a lower average CPU cost.

| Desktop | Clip | Decode | Drops before | Drops after | rAF before / after | Media s before / after | Edge (GPU) | VMM / PVG / vdec |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1080p | Animation | — | — | — | 58.22 / 59.99 | — | 19.1 (9.0) | 50.4 / 5.4 / 0.0 |
| 1080p | VP9 720p | HW | 4 + 43 | 3 + 2 | 58.41 / 59.98 | 23.94 / 23.86 | 16.3 (11.2) | 59.1 / 4.5 / 1.9 |
| 1080p | VP9 720p | SW | 4 + 41 | 3 + 0 | 58.7 / 59.99 | 23.99 / 23.99 | 45.6 (10.6) | 85.5 / 6.7 / 0.0 |
| 1080p | VP9 1080p | HW | 5 + 33 | 3 + 2 | 58.79 / 60.02 | 23.91 / 23.88 | 26.6 (19.1) | 59.2 / 5.1 / 4.8 |
| 1080p | VP9 1080p | SW | 4 + 46 | 4 + 1 | 58.6 / 60.0 | 23.98 / 23.99 | 48.9 (10.3) | 91.3 / 5.4 / 0.0 |
| 1080p | AV1 4K | HW | 5 + 70 | 5 + 44 | 59.27 / 60.01 | 22.69 / 22.72 | 52.6 (48.0) | 85.6 / 2.8 / 6.6 |
| 1080p | AV1 4K | SW | 12 + 49 | 5 + 1 | 58.33 / 60.03 | 23.86 / 23.90 | 141.3 (16.0) | 184.5 / 5.6 / 0.0 |
| 5K | Animation | — | — | — | 58.91 / 60.01 | — | 37.3 (17.2) | 75.0 / 7.4 / 0.0 |
| 5K | VP9 720p | HW | 7 + 21 | 8 + 2 | 59.87 / 59.96 | 23.93 / 23.88 | 19.9 (13.3) | 62.3 / 5.5 / 2.7 |
| 5K | VP9 720p | SW | 5 + 21 | 5 + 3 | 61.13 / 59.92 | 23.99 / 23.99 | 41.8 (11.3) | 78.2 / 7.0 / 0.0 |
| 5K | VP9 1080p | HW | 6 + 49 | 7 + 2 | 59.05 / 59.96 | 23.95 / 23.88 | 23.9 (18.0) | 68.5 / 5.5 / 4.5 |
| 5K | VP9 1080p | SW | 8 + 22 | 7 + 4 | 60.57 / 59.85 | 23.98 / 23.99 | 47.7 (10.9) | 101.5 / 6.0 / 0.0 |
| 5K | AV1 4K | HW | 8 + 53 | 8 + 61 | 59.13 / 59.92 | 13.20 / 22.42 | 32.8 (29.1) | 71.8 / 2.5 / 4.3 |
| 5K | AV1 4K | SW | 7 + 46 | 6 + 3 | 59.52 / 59.91 | 23.88 / 23.87 | 100.4 (9.6) | 204.9 / 5.6 / 0.0 |

At both resolutions the moving bar reached 60 callbacks per second within 0.02 Hz after the change. Every hardware VP9 run then dropped **two** pictures after the first second, down from 21–49. Starting a clip still cost several pictures. The 1080p desktop's AV1 hardware run went from 70 to 44 drops after the first second but still lost about a second to buffering. Software AV1 there reached the end with only one drop after the first second.

On 5K, compare media time before comparing AV1 drop counts. The first hardware run stalled at 13.20 s, even though the page stayed visible and animated. In seconds 2–24 it dropped 53 of the 752 frames counted. With the new timer it reached 22.42 s and dropped 61 of 1,302. During those 23 seconds it still spent 1.35 s waiting. Stalls also appeared on the 1080p desktop in separate automatic-start and diagnostic runs. These are individual observations, with substantial variability in when the player runs out of buffered frames.

## Where the time went

The short clips in [DXVA.md](DXVA.md) start with Edge. In a separate fresh-profile test with automatic playback and media logging, the first VP9 hardware frame callback came after 921 ms, with 7 animation callbacks in the first second and 10 reported drops in the second. Software VP9 reached its first callback at 116 ms. The two runs still dropped 60 and 53 pictures, respectively, in seconds 2–24. The short tests establish decoder selection. A single such run cannot distinguish launch delay from sustained loss.

**Presentation.** [The driver](ruxnwddm/umd_present.c) advertises one RGB primary and no video overlay. The desktop uses composited flips. Across the 25 runs with display counters, `wddmtool pvg` recorded 34,448 desktop flips shown, zero failures and zero display blits. The only two superseded flips occurred in the initial software AV1 run at 1080p. Of the timed shows, 34,419 took under 2 ms and all took under 16 ms. Timing ends at the helper's acknowledgement, before physical scanout. Callbacks lagged even without video. Some video runs exceeded the requested rate. [The show acknowledgement](ruxnwddm/pvg_kosm_display.c) follows work initiated by Windows. The old [virtual blank timer](ruxnwddm/flip.c) corrected its next deadline towards that acknowledgement by up to 1/32 period **on every tick**. Adding that much each time gives 58.18 Hz at a requested 60 Hz. The changed timer advances from its previous deadline and keeps the existing late, idle and refresh-change handling.

**Decode and transfers.** A separate diagnostic package timed successful decoder submissions on the original clock. It recorded the calling process and thread and used performance counters in the [miniport](ruxnwddm/vdec_mux.h) and [UMD](ruxnwddm/umd_decoder.c). In each run the submission thread was the earliest thread by start time in Edge's GPU process, consistent with the GPU main thread. Values below are milliseconds. These runs include tracing overhead.

| Clip and desktop | Calls | To frame header | Read NV12 | Other PUT | GET and copy | Upload | Total mean / p95 | Over 16.67 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| VP9 720p on 1080p | 1,548 | 1.12 | 0.23 | 0.04 | 0.30 | 0.06 | 1.76 / 3.58 | 1 |
| AV1 4K on 1080p | 941 | 2.67 | 6.79 | 0.13 | 1.74 | 0.39 | 11.72 / 17.95 | 64 |
| AV1 4K on 5K | 429 | 2.71 | 5.97 | 0.09 | 1.48 | 0.53 | 10.78 / 12.88 | 5 |

A coded frame can be hidden or shown again. Submission counts need not equal displayed pictures. Time to the header includes sending compressed input, host processing and waiting for the reply. It does not isolate VideoToolbox. [The video gate](ruxnwddm/vdec.c) serializes this exchange through the packed reply. The rest of PUT includes any gate acquisition delay and allocation. This delay was small with one active decoder. Each 3840 × 2160 NV12 frame carries 12,441,600 bytes, or about 746 MB per second at 60 fps. Returning one picture to user mode takes 203 GET escapes of at most 60 KiB. Only the [upload](ruxnwddm/umd_resource_inner.c) takes the inner D3D context lock.

For AV1, successive calls on that thread started 18.41 and 18.42 ms apart on average while frames arrived. The gaps **outside** the timed decoder work averaged 6.69 and 7.65 ms. Both instrumented AV1 runs reported `DECODER_UNDERFLOW` and had no further completed submissions in the observation window. The host frame counts exactly matched the completed calls. The traces show too little throughput and an empty player queue. They do not establish which work occupied every gap or why playback failed to recover after the last underflow. The CPU transfer dominates the measured submission cost. The GPU upload alone accounts for a small fraction.

### AV1 and the D3D11 frame cap

The display timer and the [D3D11 frame cap](ruxnwddm/umd_framecap.c) operate independently. The [present path](ruxnwddm/umd_present.c) can sleep after an immediate present, which can take time away from decoder work on the same thread. A control on the new timer set `RUXNUMD_FRAME_CAP=0` only in the environment of the launched Edge process. AV1 reached 23.79 s with 13 drops after the first second on the 1080p desktop, and 23.72 s with 12 on 5K. This also exercised the playback page linked below.

For a matched comparison we then used that same page with both explicit settings in one boot, a fresh profile each time, display rate first at 1080p and off first at 5K. The settings apply only to immediate presents. This test did not trace individual sleeps.

| Desktop | RUXNUMD_FRAME_CAP | Drops | Media s | Waiting ms after 1 s | Edge (GPU) | VMM / PVG / vdec |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1080p | 1 | 6 + 31 | 23.14 | 553 | 50.8 (45.4) | 101.0 / 3.2 / 6.7 |
| 1080p | 0 | 4 + 169 | 18.80 | 4931 | 50.4 (44.6) | 106.1 / 2.7 / 5.3 |
| 5K | 1 | 8 + 6 | 1.34 | 22368 | 6.5 (4.5) | 119.3 / 0.4 / 0.2 |
| 5K | 0 | 11 + 64 | 23.08 | 501 | 54.2 (50.1) | 102.3 / 3.9 / 8.1 |

Turning the cap off did not reliably prevent underflow. At 1080p the two uncapped runs differed by 156 drops after the first second, and the second one stalled. With the order reversed on 5K the capped run stalled at 1.34 s. It showed only six further drops because playback stopped, while animation callbacks continued at 59.99 Hz. These observations give no basis for a global cap change. The timer fix leaves application frame caps unchanged.

The separate [D3D11 reference checks](../../../tests/windows-pvg/d3d11vdec-check.ps1) passed again on the changed timer, including VP9, AV1, H.264, HEVC, simultaneous decoders and restart after process exit during submission. With readback excluded, single-process VP9 720p took 1.090 and 1.074 ms per submitted frame on the two submission paths. AV1 4K took 9.828 and 9.790 ms. These timings omit the gaps between decoder calls in Edge.

## Reproduce the playback test

Use the [DXVA test package and source files](DXVA.md) and a fresh Edge profile per run. These commands produce 24-second local clips, with 1,440 frames at 60 fps, from the two short WebM samples. They concatenate the compressed frames before playback to avoid seeks in the browser. The 1080p case is the 720p source scaled and encoded again, so it tests the larger picture size on the same content.

```sh
ffmpeg -v error -stream_loop 11 -i vp9.webm -map 0:v:0 -c copy vp720.webm
ffmpeg -v error -stream_loop 3 -i av1.webm -map 0:v:0 -c copy av4k.webm
ffmpeg -v error -threads 1 -i vp9.webm -filter_threads 1 -vf scale=1920:1080 -an \
    -c:v libvpx-vp9 -threads 3 -row-mt 1 -tile-columns 1 -deadline realtime \
    -cpu-used 6 -lag-in-frames 0 -b:v 7M -g 60 vp1080-short.webm
ffmpeg -v error -stream_loop 11 -i vp1080-short.webm -map 0:v:0 -c copy vp1080.webm
```

Put [dxva-playback.html](../../../tests/windows-pvg/dxva-playback.html) next to those three files. Open it with `#raf` for the moving bar, or `#vp720`, `#vp1080` or `#av4k` for a video. Click Start after the browser has settled. The page prints per-second differences of cumulative counters and all playback state changes after 24 seconds. Use a new page for each run. Keep the tab visible and check the selected decoder in the DevTools Media panel. The page also exposes `begin()` and `finish()` for automation.

```powershell
$edge = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
$profile = Join-Path $env:TEMP ([guid]::NewGuid())
$page = ([uri](Resolve-Path .\dxva-playback.html).Path).AbsoluteUri + '#vp720'
$opts = @("--user-data-dir=$profile", '--no-first-run', '--no-default-browser-check',
          '--disable-sync', '--disable-background-networking', '--disable-component-update',
          '--window-size=1200,820', '--window-position=20,20', '--new-window')
# For software decode only, uncomment the following line.
# $opts += '--disable-accelerated-video-decode'
& $edge @opts $page
```

The measured runs used loopback DevTools to start playback after launching Edge and to collect page counters and Media events. They used the same sampling scheme as this page, with the controls and printed report added afterwards. The video occupied 960 × 540 CSS pixels. Windows selected 150% scaling at 1080p and 450% at 5K, so the two desktops also differ in composition work. The animation uses the same area. `requestAnimationFrame` describes the browser's opportunity to draw. It cannot verify the pixels that reached the physical Mac display. The drop counter comes from `getVideoPlaybackQuality()`. A player with an empty buffer can stop advancing without adding any drops.

## Proposed IOSurface path

The measurements above use packed NV12. The following design has no Windows implementation in this branch. It keeps D3D11 textures stable, including all views of a decoder array. VideoToolbox chooses the IOSurface for each picture, so a GPU blit into the application's slice still has to happen. The [Linux copy](../linux-pvg/vdec/kosm_vdec_gpu.h) solves the same lifetime problem for exported VA buffers.

1. **Negotiate per decoder.** In [vdec_mux.h](ruxnwddm/vdec_mux.h) request `VDEC_OPEN_IOSURFACE` only for a Kosmodrom device whose graphics host advertises `KOSM_FEATURE_VDEC_IOSURFACE`, whose transport enforces ownership as described below, and whose inner driver can import and copy both planes. Require `VDEC_FEAT_IOSURFACE` in the OPEN reply. Keep the existing packed path for a missing feature or old host. Respect the separate flags for reset and decode order. Take the protocol definitions from [vdec_proto.h](../../../mac/vdec/vdec_proto.h) after the host changes settle.
2. **Validate and account in the miniport.** In [vdec.c](ruxnwddm/vdec.c), [vdec_request.h](ruxnwddm/vdec_request.h) and the mux, consume `VDEC_RSP_SURFACE` with exactly 64 bytes of metadata and the terminal DONE or ERR. Check session, request stamp, increasing frame id, matching handle, dimensions, crop, pitches, status, flags and NV12 format using checked arithmetic. Keep format and plane layout explicit for eventual P010. The escape returns an opaque ticket bound to this device, process, session generation and picture. Reject stale, duplicate and foreign tickets. Never accept a raw surface number from the application.
3. **Authorize imports on the host.** The current [import record](dxmt-win/kosm_records.h) names a slot in a VM-wide table. A guest that can submit arbitrary Kosmodrom records could bypass a ticket check in the UMD. Require either a privileged kernel submission path or a host-checked grant tied to a context, slot generation and owner. Enforce it at every way to read a video slot, including surface-backed regions. Keep the feature off until that boundary exists. Reusing an index after release must never expose another process's picture.
4. **Preserve ordering.** Route the ticket from [umd_decoder.c](ruxnwddm/umd_decoder.c) and [umd_resource_inner.c](ruxnwddm/umd_resource_inner.c) to DXMT's Kosmodrom command encoder. Import Y and UV as read-only textures with `KOSM_OP_VDEC_IMPORT`. Copy R8 and RG8 into the same subresource the packed upload uses, with rounded-up chroma extents. Order both copies with preceding writes and subsequent sampling, including across queues. Retain the source planes and destination until the GPU fence completes. Only then destroy the temporary imports and send `VDEC_CMD_FREE_SURFACE`. Keep waits bounded and outside the video gate and device lock.
5. **Bound failure.** Start with one outstanding picture per session, within the four-per-process and sixteen-global session limits and the host's [32 slots](../../../mac/vdec/vdec_mach_proto.h). Retire grants on close, process death, suspend, device stop and helper restart. Never reuse a slot while GPU work can still read it. On import failure before submission, `VDEC_CMD_READ_SURFACE` can fetch that same retained picture as FRAME and DONE. Validate it as on today's path, then free the surface. If a timeout, backpressure or eviction leaves ownership or decoder state uncertain, fail that decoder and restart on a key frame. Replaying a submitted access unit can corrupt reference history.

Compare both planes against the existing hash tests, with multiple array slices and delayed GPU completion. Exercise hostile tickets, stale grants, quota exhaustion, killing a client with pending copies, the packed fallback and pause/resume before enabling this in the sandbox.
