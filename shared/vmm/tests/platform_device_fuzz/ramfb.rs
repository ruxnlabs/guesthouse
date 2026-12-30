// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for `RamFb` installed on `FwCfg`, with a live background
//! `RamFbPublisher`, concurrent guest-RAM pixel mutation, invalid-config rejection checks,
//! pause/viewer toggling, and post-reset pixel + pause verification.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::devices::FwCfg;
use guesthouse_vmm::devices::fw_cfg::FW_CFG_FILE_DIR;
use guesthouse_vmm::devices::ramfb::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, MAX_RAMFB_HEIGHT,
    MAX_RAMFB_WIDTH, RAMFB_CFG_SIZE, RAMFB_FW_CFG_FILE, RamFb, RamFbConfig, RamFbFrameSink,
};
use guesthouse_vmm::layout::RAM_BASE;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::traits::MmioDevice;

use crate::{RamMutator, Rng, WORKER_TIMEOUT};

const RAM_SIZE: usize = 2 << 20;
const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;
const REG_DMA_HI: u64 = 0x10;

#[derive(Clone)]
struct CapturedFrame {
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    pixels: Vec<u8>,
}

struct FuzzRamFbSink {
    has_viewers: AtomicBool,
    publish_count: AtomicUsize,
    close_count: AtomicUsize,
    last: Mutex<Option<CapturedFrame>>,
    wake: Condvar,
}

impl FuzzRamFbSink {
    fn new() -> Self {
        Self {
            has_viewers: AtomicBool::new(true),
            publish_count: AtomicUsize::new(0),
            close_count: AtomicUsize::new(0),
            last: Mutex::new(None),
            wake: Condvar::new(),
        }
    }

    fn wait_for_match(&self, pred: impl Fn(&CapturedFrame) -> bool) -> CapturedFrame {
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let mut guard = self.last.lock().unwrap();
        loop {
            if let Some(ref f) = *guard
                && pred(f)
            {
                return f.clone();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for expected ramfb frame");
            let (next, _) = self.wake.wait_timeout(guard, rem).unwrap();
            guard = next;
        }
    }
}

impl RamFbFrameSink for FuzzRamFbSink {
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
        let mut guard = self.last.lock().unwrap();
        *guard = Some(CapturedFrame { width, height, stride, fourcc, pixels: pixels.to_vec() });
        self.publish_count.fetch_add(1, Ordering::Release);
        self.wake.notify_all();
    }

    fn has_viewers(&self) -> bool {
        self.has_viewers.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.close_count.fetch_add(1, Ordering::Relaxed);
    }
}

fn dma_exec(fw: &FwCfg, mem: &GuestMemory, desc_gpa: u64, ctrl: u32, len: u32, addr: u64) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());
    let mut st = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut st).unwrap();
    u32::from_be_bytes(st)
}

fn find_ramfb_selector(fw: &FwCfg, mem: &GuestMemory) -> u16 {
    let desc = RAM_BASE + 0x100;
    let buf = RAM_BASE + 0x1000;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            4,
            buf
        ),
        0
    );
    let mut c = [0u8; 4];
    mem.read_bytes(buf, &mut c).unwrap();
    let count = u32::from_be_bytes(c) as usize;
    let total = 4 + count * 64;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            total as u32,
            buf,
        ),
        0
    );
    let mut dir = vec![0u8; total];
    mem.read_bytes(buf, &mut dir).unwrap();
    for i in 0..count {
        let e = &dir[4 + i * 64..4 + (i + 1) * 64];
        let sel = u16::from_be_bytes([e[4], e[5]]);
        let nul = e[8..].iter().position(|&b| b == 0).unwrap();
        if std::str::from_utf8(&e[8..8 + nul]).unwrap() == RAMFB_FW_CFG_FILE {
            return sel;
        }
    }
    panic!("etc/ramfb selector not found");
}

fn write_cfg(fw: &FwCfg, mem: &GuestMemory, desc: u64, cfg_buf: u64, sel: u16, cfg: &RamFbConfig) -> u32 {
    mem.write_bytes(cfg_buf, &cfg.encode()).unwrap();
    dma_exec(
        fw,
        mem,
        desc,
        (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
        RAMFB_CFG_SIZE as u32,
        cfg_buf,
    )
}

pub fn run(rounds: u64, seed: u64) {
    let mut rng = Rng::new(seed);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, RAM_SIZE).unwrap());
    let fw = Arc::new(FwCfg::new(2, Arc::clone(&mem)));
    let sink = Arc::new(FuzzRamFbSink::new());
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);
    let sel = find_ramfb_selector(&fw, &mem);

    let desc_gpa = RAM_BASE + 0x2000;
    let cfg_gpa = RAM_BASE + 0x2100;
    let fb_base = RAM_BASE + 0x2_0000;
    let fourccs = [DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_ABGR8888];

    // Live background publisher running at 240 Hz (~4 ms period), paused during Phase 1 so
    // deterministic capture_once pixel checks do not race it, then unpaused for Phase 2 & 3.
    let mut publisher = ramfb.try_start_publisher(240).expect("failed to start ramfb publisher");
    publisher.set_paused(true);

    let pixel_pages: Vec<u64> = (0..64).map(|i| fb_base + i * 0x1000).collect();
    let mutator = RamMutator::spawn(Arc::clone(&mem), seed ^ 0xcafe_babe, pixel_pages);

    let mut valid_cfgs_applied = 0u64;
    let mut invalid_cfgs_rejected = 0u64;
    let mut resets = 0u64;

    // Phase 1: structured valid + invalid configs with strict acceptance/rejection and pixel checks.
    let structured = (rounds / 40).max(20);
    for _ in 0..structured {
        if rng.bool() {
            let width = rng.pick(&[1u32, 4, 8, 16, 32, 64]);
            let height = rng.pick(&[1u32, 2, 4, 16, 24, 32]);
            let min_stride = width * 4;
            let stride = rng.pick(&[0u32, min_stride, min_stride + 8, min_stride + 32]);
            let expected_stride = if stride == 0 { min_stride } else { stride };
            let fourcc = rng.pick(&fourccs);
            let addr = fb_base + (rng.range(8) as u64) * 0x1000;
            let cfg = RamFbConfig { addr, fourcc, flags: 0, width, height, stride };
            assert_eq!(write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &cfg), 0);
            let expected = RamFbConfig { stride: expected_stride, ..cfg };
            assert_eq!(ramfb.current_config(), Some(expected), "valid ramfb config was not applied");
            // Stamp distinct first and last row markers so stride/row indexing errors are caught.
            let first_px = (rng.next() as u32) | 1;
            let last_px = if height == 1 { first_px } else { first_px ^ 0xa55a_5aa5 };
            mem.write_u32_le(addr, first_px).unwrap();
            let last_row_off = u64::from(height - 1) * u64::from(expected_stride);
            mem.write_u32_le(addr + last_row_off, last_px).unwrap();
            assert!(
                ramfb.capture_once(),
                "ramfb capture_once skipped frame after fresh valid config {expected:?}"
            );
            let captured = sink.last.lock().unwrap().clone().expect("missing captured frame");
            assert_eq!(
                (captured.width, captured.height, captured.stride, captured.fourcc),
                (width, height, min_stride, fourcc)
            );
            assert_eq!(&captured.pixels[..4], &first_px.to_le_bytes(), "Phase 1 captured row 0 mismatch");
            let last_dst = (height - 1) as usize * min_stride as usize;
            assert_eq!(
                &captured.pixels[last_dst..last_dst + 4],
                &last_px.to_le_bytes(),
                "Phase 1 captured last row ({}) mismatch",
                height - 1
            );
            valid_cfgs_applied += 1;
        } else {
            let prev = ramfb.current_config();
            let bad = match rng.range(10) {
                0 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 1,
                    width: 8,
                    height: 4,
                    stride: 32,
                },
                1 => RamFbConfig {
                    addr: fb_base,
                    fourcc: u32::from_le_bytes(*b"RG16"),
                    flags: 0,
                    width: 8,
                    height: 4,
                    stride: 32,
                },
                2 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 0,
                    height: 4,
                    stride: 32,
                },
                3 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 8,
                    height: 0,
                    stride: 32,
                },
                4 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: MAX_RAMFB_WIDTH + 1,
                    height: 2,
                    stride: 0,
                },
                5 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 2,
                    height: MAX_RAMFB_HEIGHT + 1,
                    stride: 0,
                },
                6 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 8,
                    height: 4,
                    stride: 28,
                },
                7 => RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 8,
                    height: 4,
                    stride: 34,
                },
                8 => RamFbConfig {
                    addr: mem.end_ipa() - 16,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 8,
                    height: 4,
                    stride: 32,
                },
                _ => RamFbConfig {
                    addr: u64::MAX - 8,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 4,
                    height: 4,
                    stride: 16,
                },
            };
            assert_eq!(write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &bad), 0);
            assert_eq!(
                ramfb.current_config(),
                prev,
                "invalid ramfb config {bad:?} unexpectedly replaced active config"
            );
            invalid_cfgs_rejected += 1;
        }
    }

    // Phase 2: concurrent RAM mutator + live publisher + pause/viewer/reset transitions.
    // Count frames published specifically during Phase 2 so Phase 1 cannot mask a silent chaos phase.
    let frames_before_chaos = sink.publish_count.load(Ordering::Acquire);
    publisher.set_paused(false);
    mutator.resume();
    let chaos_rounds = (rounds / 10).max(50);
    let min_mut_writes = (chaos_rounds / 4).clamp(50, 500);
    let min_chaos_frames = (chaos_rounds / 60).clamp(5, 30) as usize;
    let min_resets = (chaos_rounds / 400).clamp(2, 5);
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut step = 0u64;
    while step < chaos_rounds
        || ((mutator.writes() < min_mut_writes
            || sink.publish_count.load(Ordering::Acquire) - frames_before_chaos < min_chaos_frames
            || resets < min_resets)
            && Instant::now() < deadline)
    {
        if step >= chaos_rounds {
            // Keep publisher unpaused with viewers and an active config while waiting for
            // background threads to reach their chaos floors on low-core hosts.
            if !sink.has_viewers.swap(true, Ordering::AcqRel) {
                ramfb.set_paused(true);
            }
            ramfb.set_paused(false);
            if ramfb.current_config().is_none() {
                let cfg = RamFbConfig {
                    addr: fb_base,
                    fourcc: DRM_FORMAT_XRGB8888,
                    flags: 0,
                    width: 16,
                    height: 8,
                    stride: 64,
                };
                let _ = write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &cfg);
            }
            if resets < min_resets {
                ramfb.reset();
                fw.reset();
                resets += 1;
            }
            let _ = mem.write_u32_le(fb_base, rng.next() as u32);
            let _ = ramfb.capture_once();
            thread::yield_now();
            step += 1;
            continue;
        }
        match rng.range(8) {
            0..=3 => {
                let width = rng.pick(&[4u32, 16, 32, 64, 128]);
                let height = rng.pick(&[2u32, 8, 16, 32, 64]);
                let stride = width * 4 + rng.pick(&[0u32, 4, 16]);
                let addr = fb_base + (rng.range(16) as u64) * 0x1000;
                let cfg = RamFbConfig { addr, fourcc: rng.pick(&fourccs), flags: 0, width, height, stride };
                let _ = write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &cfg);
            }
            4 => {
                // Disable framebuffer (addr == 0).
                let off = RamFbConfig { addr: 0, fourcc: 0, flags: 0, width: 0, height: 0, stride: 0 };
                let _ = write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &off);
            }
            5 => {
                ramfb.set_paused(rng.bool());
                sink.has_viewers.store(rng.bool(), Ordering::Release);
            }
            6 => {
                let _ = ramfb.capture_once();
            }
            _ => {
                if rng.range(16) == 0 {
                    ramfb.reset();
                    fw.reset();
                    resets += 1;
                }
            }
        }
        if step.is_multiple_of(256) {
            thread::yield_now();
        }
        step += 1;
    }
    mutator.pause();
    let mutator_writes = mutator.writes();
    let chaos_frames = sink.publish_count.load(Ordering::Acquire) - frames_before_chaos;
    mutator.stop();

    let min_valid = (structured / 5).max(3);
    let min_invalid = (structured / 5).max(3);
    assert!(
        valid_cfgs_applied >= min_valid,
        "too few valid ramfb configs: {valid_cfgs_applied} < {min_valid}"
    );
    assert!(
        invalid_cfgs_rejected >= min_invalid,
        "too few rejected invalid ramfb configs: {invalid_cfgs_rejected} < {min_invalid}"
    );
    assert!(
        chaos_frames >= min_chaos_frames,
        "too few published ramfb frames during chaos phase: {chaos_frames} < {min_chaos_frames}"
    );
    assert!(
        mutator_writes >= min_mut_writes,
        "too few concurrent RAM mutator writes: {mutator_writes} < {min_mut_writes}"
    );
    assert!(resets >= min_resets, "too few ramfb resets: {resets} < {min_resets}");

    // Phase 3: deterministic post-reset verification (24-row stride stripping, same-pixel reconfig,
    // no-viewer suppression, and pause freeze).
    sink.has_viewers.store(true, Ordering::Release);
    ramfb.set_paused(false);
    ramfb.reset();
    fw.reset();
    assert_eq!(ramfb.current_config(), None, "ramfb stayed active after reset");

    let verify_gpa = fb_base + 0x4000;
    let width = 8u32;
    let height = 24u32;
    let row_bytes = (width * 4) as usize;
    let padded_stride = 40u32; // 32 active bytes + 8 bytes 0xee padding per row
    let mut expected_v1 = Vec::with_capacity(row_bytes * height as usize);
    let mut raw_v1 = vec![0xeeu8; (padded_stride * height) as usize];
    for y in 0..height as usize {
        for x in 0..row_bytes {
            let b = ((y * 37 + x * 13 + 7) & 0xff) as u8;
            raw_v1[y * padded_stride as usize + x] = b;
            expected_v1.push(b);
        }
    }
    mem.write_bytes(verify_gpa, &raw_v1).unwrap();

    let verify_cfg = RamFbConfig {
        addr: verify_gpa,
        fourcc: DRM_FORMAT_ABGR8888,
        flags: 0,
        width,
        height,
        stride: padded_stride,
    };
    assert_eq!(write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &verify_cfg), 0);

    let f1 = sink.wait_for_match(|f| {
        f.width == width
            && f.height == height
            && f.stride == row_bytes as u32
            && f.fourcc == DRM_FORMAT_ABGR8888
            && f.pixels == expected_v1
    });
    assert_eq!(f1.pixels, expected_v1, "post-reset published pixels mismatch");

    // Reconfiguring with identical pixel bytes (different format) must still publish a frame.
    publisher.set_paused(true);
    let reconfig = RamFbConfig { fourcc: DRM_FORMAT_XRGB8888, ..verify_cfg };
    assert_eq!(write_cfg(&fw, &mem, desc_gpa, cfg_gpa, sel, &reconfig), 0);
    assert!(
        ramfb.capture_once(),
        "ramfb did not publish a frame after reconfiguration with unchanged pixel bytes"
    );
    let reconfig_frame = sink.last.lock().unwrap().clone().expect("missing reconfigured frame");
    assert_eq!(reconfig_frame.fourcc, DRM_FORMAT_XRGB8888);
    assert_eq!(reconfig_frame.pixels, expected_v1);
    publisher.set_paused(false);

    // Without viewers, the unpaused publisher must stop publishing even as guest RAM changes.
    sink.has_viewers.store(false, Ordering::Release);
    thread::sleep(Duration::from_millis(20));
    let count_no_viewers = sink.publish_count.load(Ordering::Acquire);

    let mut expected_v2 = expected_v1.clone();
    for b in &mut expected_v2 {
        *b ^= 0xff;
    }
    let mut raw_v2 = vec![0x11u8; (padded_stride * height) as usize];
    for y in 0..height as usize {
        raw_v2[y * padded_stride as usize..y * padded_stride as usize + row_bytes]
            .copy_from_slice(&expected_v2[y * row_bytes..(y + 1) * row_bytes]);
    }
    mem.write_bytes(verify_gpa, &raw_v2).unwrap();

    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        sink.publish_count.load(Ordering::Acquire),
        count_no_viewers,
        "ramfb publisher kept publishing frames without viewers"
    );
    sink.has_viewers.store(true, Ordering::Release);
    // Wake the publisher out of its zero-wakeup no-viewer park.
    publisher.set_paused(true);
    publisher.set_paused(false);
    let f2 = sink.wait_for_match(|f| f.pixels == expected_v2);
    assert_eq!(f2.pixels, expected_v2);

    // Pausing must freeze background frame publishing even when guest RAM changes.
    publisher.set_paused(true);
    thread::sleep(Duration::from_millis(20));
    let count_while_paused = sink.publish_count.load(Ordering::Acquire);

    let mut expected_v3 = expected_v1.clone();
    for b in &mut expected_v3 {
        *b ^= 0x55;
    }
    let mut raw_v3 = vec![0x22u8; (padded_stride * height) as usize];
    for y in 0..height as usize {
        raw_v3[y * padded_stride as usize..y * padded_stride as usize + row_bytes]
            .copy_from_slice(&expected_v3[y * row_bytes..(y + 1) * row_bytes]);
    }
    mem.write_bytes(verify_gpa, &raw_v3).unwrap();

    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        sink.publish_count.load(Ordering::Acquire),
        count_while_paused,
        "ramfb publisher kept publishing frames while paused"
    );

    // Resuming must deliver the updated framebuffer.
    publisher.set_paused(false);
    let f3 = sink.wait_for_match(|f| f.pixels == expected_v3);
    assert_eq!(f3.pixels, expected_v3);

    publisher.stop();
    assert_eq!(sink.close_count.load(Ordering::Relaxed), 1, "publisher did not close sink on stop");
    eprintln!(
        "platform_fuzz/ramfb: valid={valid_cfgs_applied} invalid_rej={invalid_cfgs_rejected} \
         chaos_frames={chaos_frames} mut_wr={mutator_writes} resets={resets}"
    );
}
