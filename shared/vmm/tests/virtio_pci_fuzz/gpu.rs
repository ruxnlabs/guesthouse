// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress tests for `VirtioGpuDevice` over `VirtioPciDevice` and `PciBus`.
//!
//! Exercises controlq and cursorq, 2D and 3D commands, resource/context/blob lifecycles,
//! scanouts, fences, BAR 2 hostmem overlays, concurrent guest RAM mutations, recoverable
//! `VIRGL_OP_DEVICE_FAULT` resets, and fatal hostile worker failures (wrong opcodes, bad
//! flags, unexpected FDs, truncated/oversize replies, nested blob floods, mid-command
//! disconnects, and mid-command hangs). Proves the GPU either recovers cleanly after reset
//! or stays cleanly dead (`DEVICE_NEEDS_RESET`) while sibling VM devices keep working.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_gpu_worker_proto::virgl::*;
use guesthouse_vmm::layout::{RAM_BASE, host_page_size};
use guesthouse_vmm::mem::{FakeStage2Mapper, GuestMemory};
use guesthouse_vmm::pci::bus::{PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus};
use guesthouse_vmm::pci::ecam::PciEcamDevice;
use guesthouse_vmm::virtio::{
    VIRTIO_F_VERSION_1, VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC, VirtioDevice, VirtioGpuConfig,
    VirtioGpuDevice, VirtioRngDevice,
};

use crate::gpu_worker::{
    GPU_CTRL_HDR_LEN, MOCK_GPU_FEATURES, MockGpuWorker, VIRTIO_GPU_FLAG_FENCE, WorkerMode,
};
use crate::panic_guard::PanicGuard;
use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, QueueLayout, RamMutator, Rng, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE,
    VirtioHarness, WORKER_TIMEOUT, active_fuzz_guard, idle_cpu_check_guard, process_cpu_time, read_u16,
    setting,
};

const VIRTIO_STATUS_DEVICE_NEEDS_RESET: u64 = 0x40;

fn gpu_cmd_header(cmd_type: u32, flags: u32, fence_id: u64, ctx_id: u32, body_words: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; GPU_CTRL_HDR_LEN + body_words.len() * 4];
    out[0..4].copy_from_slice(&cmd_type.to_le_bytes());
    out[4..8].copy_from_slice(&flags.to_le_bytes());
    out[8..16].copy_from_slice(&fence_id.to_le_bytes());
    out[16..20].copy_from_slice(&ctx_id.to_le_bytes());
    for (i, &w) in body_words.iter().enumerate() {
        let off = GPU_CTRL_HDR_LEN + i * 4;
        out[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn submit_gpu_cmd(
    h: &VirtioHarness,
    mem: &GuestMemory,
    q: &mut QueueLayout,
    q_idx: u16,
    bufs: (u64, u64),
    req: &[u8],
    resp_len: u32,
) -> u16 {
    let (req_gpa, resp_gpa) = bufs;
    let slot = (q.avail_idx % (q.size / 2)) * 2;
    let _ = mem.write_bytes(req_gpa, req);
    if resp_len > 0 {
        q.write_desc(mem, slot, req_gpa, req.len() as u32, VRING_DESC_F_NEXT, slot + 1);
        q.write_desc(mem, slot + 1, resp_gpa, resp_len, VRING_DESC_F_WRITE, 0);
    } else {
        q.write_desc(mem, slot, req_gpa, req.len() as u32, 0, 0);
    }
    q.push_head(mem, slot);
    // Arm EVENT_IDX used_event for this completion so post-reset IRQ checks work with EVENT_IDX on.
    q.arm_used_event(mem, q.avail_idx.wrapping_sub(1));
    h.notify(q_idx);
    q.avail_idx
}

fn wait_used_or_fault(gpu: &VirtioGpuDevice, mem: &GuestMemory, q: &QueueLayout, expected: u16) -> bool {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        if gpu.needs_reset() {
            return false;
        }
        let idx = read_u16(mem, q.used + 2);
        if idx.wrapping_sub(expected) < 0x8000 {
            return true;
        }
        assert!(Instant::now() < deadline, "virtio-gpu command stalled without used advance or fault");
        thread::yield_now();
    }
}

fn verify_sibling_rng(rng_h: &VirtioHarness, mem: &GuestMemory, base_gpa: u64, label: &str) {
    rng_h.reenable_pci();
    let mut rq = QueueLayout::new(base_gpa, 16);
    rq.clear(mem);
    rng_h.activate(VIRTIO_F_VERSION_1, &[(0, &rq)]);
    rng_h.clear_irq();
    let out_gpa = base_gpa + 0x1000;
    mem.write_bytes(out_gpa, &[0u8; 16]).unwrap();
    rq.write_desc(mem, 0, out_gpa, 16, VRING_DESC_F_WRITE, 0);
    rq.push_head(mem, 0);
    rng_h.notify(0);
    let (_, written) = rq.wait_used(mem, 1);
    assert_eq!(written, 16, "sibling virtio-rng returned wrong length ({label})");
    rng_h.assert_irq_raised(label);
}

fn build_structured_gpu_cmd(
    rng: &mut Rng,
    page: u64,
    hostmem_size: u64,
    fence_seq: &mut u64,
) -> (u16, Vec<u8>, u32) {
    *fence_seq += 1;
    let fence_id = *fence_seq;
    let fenced = if rng.bool() { VIRTIO_GPU_FLAG_FENCE } else { 0 };
    let res_id = 1 + (rng.range(4) as u32);
    let ctx_id = 1 + (rng.range(2) as u32);
    let blob_id = 10 + (rng.range(3) as u32);
    let max_blob_slots = (hostmem_size / page).clamp(1, 8);
    let blob_off = (rng.next() % max_blob_slots) * page;

    match rng.range(20) {
        0 => (0, gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, fenced, fence_id, 0, &[]), 512),
        1 => (0, gpu_cmd_header(VIRTIO_GPU_CMD_GET_EDID, fenced, fence_id, 0, &[0, 0]), 256),
        2 => (0, gpu_cmd_header(VIRTIO_GPU_CMD_GET_CAPSET_INFO, fenced, fence_id, 0, &[0, 0]), 64),
        3 => (
            0,
            gpu_cmd_header(VIRTIO_GPU_CMD_GET_CAPSET, fenced, fence_id, 0, &[VIRTIO_GPU_CAPSET_VIRGL2, 1]),
            64,
        ),
        4 => (
            0,
            gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, fenced, fence_id, 0, &[res_id, 1, 64, 64]),
            32,
        ),
        5 => {
            // Attach 1 backing entry pointing to guest RAM.
            let backing_gpa = RAM_BASE + 0x1_8000;
            let body = [res_id, 1, backing_gpa as u32, (backing_gpa >> 32) as u32, 4096, 0];
            (0, gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, fenced, fence_id, 0, &body), 32)
        }
        6 => (
            0,
            gpu_cmd_header(
                VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
                fenced,
                fence_id,
                0,
                &[0, 0, 32, 32, 0, 0, res_id, 0],
            ),
            32,
        ),
        7 => (
            0,
            gpu_cmd_header(VIRTIO_GPU_CMD_SET_SCANOUT, fenced, fence_id, 0, &[0, 0, 64, 64, 0, res_id]),
            32,
        ),
        8 => (
            0,
            gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_FLUSH, fenced, fence_id, 0, &[0, 0, 64, 64, res_id, 0]),
            32,
        ),
        9 => {
            (0, gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING, fenced, fence_id, 0, &[res_id, 0]), 32)
        }
        10 => (0, gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_UNREF, fenced, fence_id, 0, &[res_id, 0]), 32),
        11 => {
            let mut body = vec![4u32, VIRTIO_GPU_CAPSET_VIRGL2];
            body.resize(2 + 16, 0);
            body[2] = u32::from_le_bytes(*b"fuzz");
            (0, gpu_cmd_header(VIRTIO_GPU_CMD_CTX_CREATE, fenced, fence_id, ctx_id, &body), 32)
        }
        12 => (
            0,
            gpu_cmd_header(
                VIRTIO_GPU_CMD_RESOURCE_CREATE_3D,
                fenced,
                fence_id,
                0,
                &[res_id, 2, 1, 2, 64, 64, 1, 1, 0, 0, 0, 0],
            ),
            32,
        ),
        13 => (
            0,
            gpu_cmd_header(
                if rng.bool() {
                    VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE
                } else {
                    VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE
                },
                fenced,
                fence_id,
                ctx_id,
                &[res_id, 0],
            ),
            32,
        ),
        14 => {
            // Fenced SUBMIT_3D (also triggers periodic recoverable VIRGL_OP_DEVICE_FAULT in mock worker).
            let cmd = if rng.bool() {
                gpu_cmd_header(VIRTIO_GPU_CMD_SUBMIT_3D, VIRTIO_GPU_FLAG_FENCE, fence_id, ctx_id, &[4, 0, 0])
            } else {
                gpu_cmd_header(
                    if rng.bool() {
                        VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D
                    } else {
                        VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D
                    },
                    fenced,
                    fence_id,
                    ctx_id,
                    &[0, 0, 0, 16, 16, 1, 0, 0, res_id, 0, 64, 0],
                )
            };
            (0, cmd, 32)
        }
        15..=17 => {
            // Blob lifecycle: CREATE_BLOB -> MAP_BLOB -> SET_SCANOUT_BLOB -> UNMAP_BLOB -> UNREF.
            match rng.range(5) {
                0 => (
                    0,
                    gpu_cmd_header(
                        VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
                        fenced,
                        fence_id,
                        ctx_id,
                        &[blob_id, 2, 1, 0, 1, 0, page as u32, (page >> 32) as u32],
                    ),
                    32,
                ),
                1 => (
                    0,
                    gpu_cmd_header(
                        VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
                        fenced,
                        fence_id,
                        0,
                        &[blob_id, 0, blob_off as u32, (blob_off >> 32) as u32],
                    ),
                    32,
                ),
                2 => {
                    let mut body = vec![0u32; 18];
                    body[2] = 64;
                    body[3] = 64;
                    body[4] = 0;
                    body[5] = blob_id;
                    body[6] = 64;
                    body[7] = 64;
                    body[8] = 1;
                    body[10] = 256;
                    (0, gpu_cmd_header(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, fenced, fence_id, 0, &body), 32)
                }
                3 => (
                    0,
                    gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, fenced, fence_id, 0, &[blob_id, 0]),
                    32,
                ),
                _ => {
                    (0, gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_UNREF, fenced, fence_id, 0, &[blob_id, 0]), 32)
                }
            }
        }
        18 => (0, gpu_cmd_header(VIRTIO_GPU_CMD_CTX_DESTROY, fenced, fence_id, ctx_id, &[]), 32),
        _ => {
            // Cursor queue (`q = 1`): UPDATE_CURSOR or MOVE_CURSOR, with or without reply tail.
            let op = if rng.bool() { VIRTIO_GPU_CMD_UPDATE_CURSOR } else { VIRTIO_GPU_CMD_MOVE_CURSOR };
            let resp = if rng.bool() { 32 } else { 0 };
            (
                1,
                gpu_cmd_header(
                    op,
                    fenced,
                    fence_id,
                    0,
                    &[0, (rng.next() & 0xff) as u32, 16, 0, res_id, 0, 0, 0],
                ),
                resp,
            )
        }
    }
}

struct GpuSetup {
    mem: Arc<GuestMemory>,
    bus: Arc<PciBus>,
    mapper: Arc<FakeStage2Mapper>,
    gpu: Arc<VirtioGpuDevice>,
    gpu_h: VirtioHarness,
    rng_h: VirtioHarness,
    worker: MockGpuWorker,
    hostmem_size: u64,
}

fn spawn_gpu_setup(mode: WorkerMode, trigger_after: u64, ram_size: usize) -> GpuSetup {
    let page = host_page_size() as u64;
    let hostmem_size = (page * 16).max(1 << 20);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(u64::MAX));
    let (vmm_stream, worker_stream) = UnixStream::pair().unwrap();
    let worker = MockGpuWorker::spawn(worker_stream, mode, trigger_after, page, hostmem_size);

    let cfg = VirtioGpuConfig {
        socket_path: PathBuf::new(),
        hostmem_size,
        width: 1280,
        height: 720,
        connect_timeout: Duration::from_secs(3),
    };
    let gpu = VirtioGpuDevice::from_stream_deferred(
        vmm_stream,
        cfg,
        Arc::clone(&mem),
        Arc::clone(&mapper) as Arc<dyn guesthouse_vmm::Stage2Mapper>,
    )
    .expect("VirtioGpu handshake with mock worker failed");
    gpu.start_worker().unwrap();

    let bus = Arc::new(PciBus::new());
    let gpu_h =
        VirtioHarness::attach(&bus, PciBdf::new(0, 1, 0), Arc::clone(&gpu) as Arc<dyn VirtioDevice>, &mem);
    let rng_dev = Arc::new(VirtioRngDevice::new());
    let rng_h = VirtioHarness::attach(&bus, PciBdf::new(0, 2, 0), rng_dev, &mem);
    GpuSetup { mem, bus, mapper, gpu, gpu_h, rng_h, worker, hostmem_size }
}

#[test]
fn virtio_gpu_survives_2d_3d_blob_cursor_fuzz_concurrent_ram_and_recovers_after_reset() {
    let _panics = PanicGuard::install();
    let active_guard = active_fuzz_guard();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS / 5).max(400);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4750_5531;
    let mut rng = Rng::new(seed);
    let page = host_page_size() as u64;
    let ram_size = 64 * (page as usize).max(4096);

    let GpuSetup { mem, bus, mapper, gpu, gpu_h, rng_h, worker, hostmem_size } =
        spawn_gpu_setup(WorkerMode::FuzzRecoverable, 0, ram_size);

    let mut q0 = QueueLayout::new(RAM_BASE + 0x1000, 16);
    let mut q1 = QueueLayout::new(RAM_BASE + 0x2000, 16);
    let req_gpa = RAM_BASE + 0x1_0000;
    let resp_gpa = RAM_BASE + 0x1_2000;

    // `data_pages` are the live command/response buffers read and written by the GPU
    // dispatcher; `ring_pages` add the virtqueue rings themselves during full chaos epochs.
    let mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x9933,
        vec![req_gpa, resp_gpa],
        vec![RAM_BASE + 0x1000, RAM_BASE + 0x2000],
    );

    let feats =
        VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX | MOCK_GPU_FEATURES;
    let mut fence_seq = 0u64;
    // 0 = quiet structured lifecycle, 1 = concurrent req/resp buffer mutation on live rings,
    // 2 = full chaos (concurrent ring + buffer mutation, malformed descriptors, mid-flight reset).
    let mut phase = 0u64;
    let mut mutator_buf_cmds = 0u64;
    let mut chaos_cmds = 0u64;
    let mut mid_reset_chaos_cmds = 0u64;
    let mut in_mid_reset_chaos = false;
    let total_worker_cmds = |w: &MockGpuWorker| {
        w.stats.ctrl_cmds.load(Ordering::Relaxed) + w.stats.cursor_cmds.load(Ordering::Relaxed)
    };
    let mut prev_worker_cmds = 0u64;
    let warmup_gpu = |q0: &mut QueueLayout| {
        let probe = gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0, 0, 0, &[]);
        let exp = submit_gpu_cmd(&gpu_h, &mem, q0, 0, (req_gpa, resp_gpa), &probe, 512);
        let _ = wait_used_or_fault(&gpu, &mem, q0, exp);
    };

    for round in 0..rounds {
        let now_cmds = total_worker_cmds(&worker);
        let delta_cmds = now_cmds.saturating_sub(prev_worker_cmds);
        prev_worker_cmds = now_cmds;
        if phase == 1 {
            mutator_buf_cmds += delta_cmds;
        } else if phase == 2 {
            chaos_cmds += delta_cmds;
            if in_mid_reset_chaos {
                mid_reset_chaos_cmds += delta_cmds;
            }
        }

        let need_reinit = round % 200 == 0 || gpu.needs_reset();
        if need_reinit {
            mutator.pause();
            in_mid_reset_chaos = false;
            gpu_h.reenable_pci();
            gpu_h.w(0x14, 1, 0); // PCI VirtIO reset -> sends VIRGL_OP_RESET
            assert!(
                !gpu.needs_reset(),
                "recoverable VirtioGpu stayed in needs_reset after PCI reset at round {round}"
            );
            q0.clear(&mem);
            q1.clear(&mem);
            gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);
            assert!(!gpu.needs_reset(), "VirtioGpu failed re-activation at round {round}");
            phase = (round / 200) % 3;
            match phase {
                0 => {} // mutator remains paused for clean 2D/3D/blob/fault lifecycle
                1 => {
                    prev_worker_cmds = total_worker_cmds(&worker);
                    mutator.resume(false);
                }
                _ => {
                    // Synchronize the newly activated worker with one clean command before
                    // mutating the ring pages, so chaos commands reach a live worker even under load.
                    warmup_gpu(&mut q0);
                    prev_worker_cmds = total_worker_cmds(&worker);
                    mutator.resume(true);
                }
            }
        }

        if phase != 2 || rng.range(3) != 0 {
            if phase == 1 && round % 50 == 25 {
                // Exercise zero-readable-byte chains against a live ring under concurrent RAM mutation.
                q0.write_desc(&mem, 0, resp_gpa, 32, VRING_DESC_F_WRITE, 0);
                q0.push_head(&mem, 0);
                gpu_h.notify(0);
            }
            let (qi, cmd, resp_len) = build_structured_gpu_cmd(&mut rng, page, hostmem_size, &mut fence_seq);
            let q = if qi == 0 { &mut q0 } else { &mut q1 };
            let expected = submit_gpu_cmd(&gpu_h, &mem, q, qi, (req_gpa, resp_gpa), &cmd, resp_len);
            if phase != 2 {
                let _ = wait_used_or_fault(&gpu, &mem, q, expected);
            } else {
                // Give the worker thread a scheduling turn under CPU load before the next round
                // overwrites descriptors or triggers a mid-chaos reset.
                thread::yield_now();
            }
        } else {
            // Chaos operations: config reads/writes (events_clear), BAR/ECAM toggles,
            // malformed/empty descriptors, or mid-flight PCI reset with immediate re-activation.
            match rng.range(5) {
                0 => {
                    let _ = gpu_h.r(0x3000 + (rng.next() & 0x0c), 4);
                    gpu_h.w(0x3004, 4, rng.next());
                }
                1 => {
                    let qi = rng.range(2);
                    let q = if qi == 0 { &mut q0 } else { &mut q1 };
                    let bad_addr = rng.pick(&[0u64, u64::MAX - 8, RAM_BASE + ram_size as u64 - 4, req_gpa]);
                    let bad_len = rng.pick(&[0u32, 0, 4, 24, 4096, u32::MAX]);
                    let flags = rng.pick(&[0u16, VRING_DESC_F_WRITE, VRING_DESC_F_NEXT]);
                    q.write_desc(&mem, 0, bad_addr, bad_len, flags, 1);
                    q.write_desc(&mem, 1, resp_gpa, 32, VRING_DESC_F_WRITE, 0);
                    q.push_head(&mem, 0);
                    gpu_h.notify(qi as u16);
                }
                2 => {
                    let ecam = bus.ecam_device();
                    ecam.write(
                        PciEcamDevice::encode_offset(gpu_h.bdf, 0x04),
                        2,
                        u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER) | (rng.next() & 0x400),
                    );
                }
                3 => {
                    let _ = gpu_h.r(0x2000, 1);
                }
                _ => {
                    if rng.range(2) == 0 {
                        // Explicit PCI reset mid-flight, then immediately re-activate so the
                        // remaining chaos rounds keep hitting a live GPU under RAM mutation.
                        gpu_h.w(0x14, 1, 0);
                        mutator.pause();
                        gpu_h.reenable_pci();
                        assert!(
                            !gpu.needs_reset(),
                            "recoverable VirtioGpu stayed in needs_reset after mid-chaos reset"
                        );
                        q0.clear(&mem);
                        q1.clear(&mem);
                        gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);
                        assert!(!gpu.needs_reset(), "VirtioGpu failed mid-chaos re-activation");
                        warmup_gpu(&mut q0);
                        prev_worker_cmds = total_worker_cmds(&worker);
                        in_mid_reset_chaos = true;
                        mutator.resume(true);
                    } else {
                        // Submit a zero-readable-byte chain (write-only / empty) directly to the live GPU.
                        let q = &mut q0;
                        q.write_desc(&mem, 0, resp_gpa, 32, VRING_DESC_F_WRITE, 0);
                        q.push_head(&mem, 0);
                        gpu_h.notify(0);
                    }
                }
            }
        }
    }

    mutator.stop();
    let now_cmds = total_worker_cmds(&worker);
    let delta_cmds = now_cmds.saturating_sub(prev_worker_cmds);
    if phase == 1 {
        mutator_buf_cmds += delta_cmds;
    } else if phase == 2 {
        chaos_cmds += delta_cmds;
        if in_mid_reset_chaos {
            mid_reset_chaos_cmds += delta_cmds;
        }
    }
    let mut_writes = mutator.writes();
    let st = &worker.stats;
    let ctrl_cmds = st.ctrl_cmds.load(Ordering::Relaxed);
    let cursor_cmds = st.cursor_cmds.load(Ordering::Relaxed);
    let cmds_2d = st.cmds_2d.load(Ordering::Relaxed);
    let cmds_3d = st.cmds_3d.load(Ordering::Relaxed);
    let blob_maps = st.blob_maps.load(Ordering::Relaxed);
    let blob_unmaps = st.blob_unmaps.load(Ordering::Relaxed);
    let bad_blobs = st.bad_blob_rejects.load(Ordering::Relaxed);
    let bad_blob_accepted = st.bad_blob_accepted.load(Ordering::Relaxed);
    let scanouts = st.scanouts.load(Ordering::Relaxed);
    let fences = st.fences.load(Ordering::Relaxed);
    let faults = st.device_faults.load(Ordering::Relaxed);
    let resets = st.resets.load(Ordering::Relaxed);
    println!(
        "virtio_pci_fuzz[gpu](rounds={rounds}): ctrl={ctrl_cmds} cursor={cursor_cmds} 2d={cmds_2d} 3d={cmds_3d} \
         blob_map={blob_maps} blob_unmap={blob_unmaps} bad_blob_rej={bad_blobs} bad_blob_acc={bad_blob_accepted} \
         scanout={scanouts} fences={fences} faults={faults} resets={resets} \
         mut_buf_cmds={mutator_buf_cmds} chaos_cmds={chaos_cmds} mid_reset_chaos={mid_reset_chaos_cmds} ram_mut={mut_writes}"
    );
    let min_ctrl = (rounds / 4).max(40);
    let min_small = (rounds / 80).max(5);
    let mutator_cmds = mutator_buf_cmds + chaos_cmds;
    let min_mutator_cmds = (rounds / 6).max(100);
    let min_chaos_cmds = (rounds / 200).max(5);
    assert_eq!(bad_blob_accepted, 0, "VMM accepted {bad_blob_accepted} invalid blob request(s)");
    assert!(ctrl_cmds >= min_ctrl, "too few GPU controlq cmds: {ctrl_cmds} (min {min_ctrl})");
    assert!(cursor_cmds >= min_small, "too few GPU cursorq cmds: {cursor_cmds} (min {min_small})");
    assert!(cmds_2d >= min_small, "too few GPU 2D cmds: {cmds_2d} (min {min_small})");
    assert!(cmds_3d >= min_small, "too few GPU 3D cmds: {cmds_3d} (min {min_small})");
    assert!(blob_maps >= 2, "too few GPU blob maps: {blob_maps}");
    assert!(blob_unmaps >= 1, "too few GPU blob unmaps: {blob_unmaps}");
    assert!(bad_blobs >= 4, "too few invalid blob requests rejected by VMM: {bad_blobs}");
    assert!(scanouts >= min_small, "too few GPU scanout cmds: {scanouts}");
    assert!(fences >= min_small, "too few GPU fenced cmds: {fences}");
    assert!(faults >= 1, "no recoverable VIRGL_OP_DEVICE_FAULT exercised");
    assert!(resets >= 2, "too few GPU resets: {resets}");
    assert!(
        mutator_cmds >= min_mutator_cmds,
        "too few GPU cmds processed while RAM mutator was active: {mutator_cmds} \
         (buf={mutator_buf_cmds}, chaos={chaos_cmds}, min {min_mutator_cmds})"
    );
    assert!(
        chaos_cmds >= min_chaos_cmds,
        "too few GPU cmds processed during ring-chaos epochs: {chaos_cmds} (min {min_chaos_cmds})"
    );
    assert!(
        mid_reset_chaos_cmds >= 2,
        "too few GPU cmds processed during ring-chaos after mid-chaos resets: {mid_reset_chaos_cmds}"
    );
    assert!(mut_writes >= 100, "concurrent RAM mutator wrote only {mut_writes} times");

    // Disable fault injection for deterministic post-reset functional verification.
    worker.inject_recoverable.store(false, Ordering::Release);
    bus.reset_all();
    gpu_h.reenable_pci();
    assert!(!gpu.needs_reset(), "VirtioGpu remained faulted after bus.reset_all()");
    mem.write_bytes(RAM_BASE, &vec![0u8; 0x2_0000.min(ram_size)]).unwrap();

    q0.clear(&mem);
    q1.clear(&mem);
    gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);
    gpu_h.clear_irq();

    // 1. 2D GET_DISPLAY_INFO roundtrip with fence echo + IRQ.
    let disp = gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, VIRTIO_GPU_FLAG_FENCE, 0x55aa, 0, &[]);
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &disp, 512);
    q0.wait_used(&mem, exp);
    gpu_h.assert_irq_raised("gpu post-reset display info");
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_DISPLAY_INFO));
    assert_eq!(mem.read_u32_le(resp_gpa + 4), Some(VIRTIO_GPU_FLAG_FENCE));
    assert_eq!(mem.read_u64_le(resp_gpa + 8), Some(0x55aa));

    // 2. 3D context + blob create + blob map (verify BAR 2 overlay byte!) + blob unmap.
    let mut ctx_body = vec![4u32, VIRTIO_GPU_CAPSET_VIRGL2];
    ctx_body.resize(18, 0);
    let ctx_cmd = gpu_cmd_header(VIRTIO_GPU_CMD_CTX_CREATE, 0, 0, 7, &ctx_body);
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &ctx_cmd, 32);
    q0.wait_used(&mem, exp);
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_NODATA));

    let blob_create = gpu_cmd_header(
        VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
        0,
        0,
        7,
        &[42, 2, 1, 0, 1, 0, page as u32, (page >> 32) as u32],
    );
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &blob_create, 32);
    q0.wait_used(&mem, exp);
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_NODATA));

    let blob_map = gpu_cmd_header(
        VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
        VIRTIO_GPU_FLAG_FENCE,
        0x7777,
        0,
        &[42, 0, page as u32, (page >> 32) as u32],
    );
    gpu_h.clear_irq();
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &blob_map, 32);
    q0.wait_used(&mem, exp);
    gpu_h.assert_irq_raised("gpu post-reset map blob");
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_MAP_INFO));
    assert_eq!(mem.read_u64_le(resp_gpa + 8), Some(0x7777));

    let slots = mapper.mappings();
    assert_eq!(slots.len(), 1, "BAR 2 hostmem slot missing after reset");
    let expected_marker = (42u8).wrapping_mul(17).wrapping_add(0x41);
    // SAFETY: BAR 2 page at `page` was just overlaid with a sealed RW memfd and no command is in flight.
    let got_byte = unsafe { ((slots[0].0 + page as usize) as *const u8).read_volatile() };
    assert_eq!(got_byte, expected_marker, "BAR 2 overlaid blob page mismatch after reset");

    let blob_unmap = gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, 0, 0, 0, &[42, 0]);
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &blob_unmap, 32);
    q0.wait_used(&mem, exp);
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_NODATA));

    // 2b. Verify a PCI reset evicts still-mapped BAR 2 blob overlays back to zero.
    let sticky_off = 2 * page;
    let blob_create2 = gpu_cmd_header(
        VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
        0,
        0,
        7,
        &[43, 2, 1, 0, 1, 0, page as u32, (page >> 32) as u32],
    );
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &blob_create2, 32);
    q0.wait_used(&mem, exp);
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_NODATA));
    let blob_map2 = gpu_cmd_header(
        VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
        0,
        0,
        0,
        &[43, 0, sticky_off as u32, (sticky_off >> 32) as u32],
    );
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &blob_map2, 32);
    q0.wait_used(&mem, exp);
    assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_MAP_INFO));
    let sticky_marker = (43u8).wrapping_mul(17).wrapping_add(0x41);
    // SAFETY: BAR 2 page at `sticky_off` is currently mapped to blob 43 and idle.
    let before_reset_byte = unsafe { ((slots[0].0 + sticky_off as usize) as *const u8).read_volatile() };
    assert_eq!(before_reset_byte, sticky_marker, "BAR 2 second blob page not mapped before reset");
    gpu_h.w(0x14, 1, 0);
    assert!(!gpu.needs_reset(), "VirtioGpu faulted during blob eviction reset");
    // `reset()` must remap BAR 2 back to an anonymous `---p` guard VMA (inode 0), evicting any
    // previously mapped blob overlay.
    let guard_ptr = slots[0].0 + sticky_off as usize;
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    let vma_line = maps
        .lines()
        .find(|line| {
            let (start, end) = line.split_whitespace().next().unwrap().split_once('-').unwrap();
            let start = usize::from_str_radix(start, 16).unwrap();
            let end = usize::from_str_radix(end, 16).unwrap();
            (start..end).contains(&guard_ptr)
        })
        .expect("missing BAR 2 guard VMA after VirtioGpu reset");
    let fields: Vec<_> = vma_line.split_whitespace().collect();
    assert!(
        fields[1] == "---p" && fields[4] == "0",
        "VirtioGpu reset left previous BAR 2 blob overlay mapped: {vma_line}"
    );
    q0.clear(&mem);
    q1.clear(&mem);
    gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);

    // 3. Cursorq MOVE_CURSOR roundtrip with IRQ.
    gpu_h.clear_irq();
    let cursor = gpu_cmd_header(VIRTIO_GPU_CMD_MOVE_CURSOR, 0, 0, 0, &[0, 100, 200, 0, 0, 0, 0, 0]);
    let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q1, 1, (req_gpa, resp_gpa), &cursor, 0);
    q1.wait_used(&mem, exp);
    gpu_h.assert_irq_raised("gpu post-reset cursorq");

    // 4. Sibling VM device (`VirtioRngDevice`) continues working on the same PciBus.
    verify_sibling_rng(&rng_h, &mem, RAM_BASE + 0x4000, "sibling rng after gpu fuzz");

    // 5. Idle GPU worker must park at near-zero CPU (wait for sibling fuzz tests first so
    //    `getrusage(RUSAGE_SELF)` only reflects parked workers).
    drop(active_guard);
    let _idle_guard = idle_cpu_check_guard();
    let idle_deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        let before = process_cpu_time();
        thread::sleep(Duration::from_millis(100));
        if process_cpu_time().saturating_sub(before) < Duration::from_millis(40) {
            break;
        }
        assert!(Instant::now() < idle_deadline, "idle virtio-gpu worker spun CPU");
    }

    gpu.shutdown();
    bus.reset_all();
    worker.join();
}

#[test]
fn virtio_gpu_hostile_worker_faults_and_hangs_leave_device_cleanly_dead_while_vm_continues() {
    let _panics = PanicGuard::install();
    let _active_guard = active_fuzz_guard();
    let page = host_page_size() as u64;
    let ram_size = 64 * (page as usize).max(4096);
    let feats = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_EVENT_IDX | MOCK_GPU_FEATURES;

    let fatal_cmd_modes = [
        WorkerMode::WrongOpcode,
        WorkerMode::NonZeroFlags,
        WorkerMode::UnexpectedFdOnReply,
        WorkerMode::MalformedFaultFrame,
        WorkerMode::TruncatedHeader,
        WorkerMode::TruncatedPayload,
        WorkerMode::OversizeReply,
        WorkerMode::OversizeWireHeader,
        WorkerMode::TooManyNestedBlobs,
        WorkerMode::VanishMidCommand,
    ];

    let mut total_healthy_cmds = 0u64;
    for mode in fatal_cmd_modes {
        let GpuSetup { mem, bus, gpu, gpu_h, rng_h, worker, .. } = spawn_gpu_setup(mode, 1, ram_size);
        let mut q0 = QueueLayout::new(RAM_BASE + 0x1000, 16);
        let mut q1 = QueueLayout::new(RAM_BASE + 0x2000, 16);
        let req_gpa = RAM_BASE + 0x1_0000;
        let resp_gpa = RAM_BASE + 0x1_2000;
        gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);

        // First command succeeds cleanly before fault triggers.
        let ok_cmd = gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0, 0, 0, &[]);
        let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &ok_cmd, 512);
        q0.wait_used(&mem, exp);
        assert_eq!(mem.read_u32_le(resp_gpa), Some(VIRTIO_GPU_RESP_OK_DISPLAY_INFO));
        total_healthy_cmds += 1;

        // Second command hits the hostile worker fault. Write a sentinel to verify oversize/bad
        // replies never touch guest memory.
        let sentinel = [0x5au8; 64];
        mem.write_bytes(resp_gpa, &sentinel).unwrap();
        gpu_h.clear_irq();
        let bad_cmd =
            gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, VIRTIO_GPU_FLAG_FENCE, 99, 0, &[1, 1, 64, 64]);
        let _ = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &bad_cmd, 32);

        let deadline = Instant::now() + WORKER_TIMEOUT;
        while !gpu.needs_reset() {
            assert!(Instant::now() < deadline, "VirtioGpu did not enter needs_reset for {mode:?}");
            thread::sleep(Duration::from_millis(1));
        }
        assert_ne!(
            gpu_h.r(0x14, 1) & VIRTIO_STATUS_DEVICE_NEEDS_RESET,
            0,
            "DEVICE_NEEDS_RESET bit missing for {mode:?}"
        );
        let mut after_buf = [0u8; 64];
        mem.read_bytes(resp_gpa, &mut after_buf).unwrap();
        assert_eq!(after_buf, sentinel, "hostile reply ({mode:?}) clobbered guest output buffer");

        // Guest PCI reset must finish promptly and leave the dead GPU cleanly failed, while
        // the sibling VirtioRngDevice keeps running on the same bus.
        let reset_start = Instant::now();
        gpu_h.w(0x14, 1, 0);
        assert!(reset_start.elapsed() < Duration::from_secs(2), "reset stalled on dead GPU ({mode:?})");
        assert!(gpu.needs_reset(), "dead GPU ({mode:?}) falsely cleared needs_reset after reset");

        // Re-activation attempt must fail cleanly into DEVICE_NEEDS_RESET without hanging.
        q0.clear(&mem);
        q1.clear(&mem);
        gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);
        assert!(gpu.needs_reset());
        assert_ne!(gpu_h.r(0x14, 1) & VIRTIO_STATUS_DEVICE_NEEDS_RESET, 0);

        verify_sibling_rng(&rng_h, &mem, RAM_BASE + 0x4000, &format!("sibling rng after {mode:?}"));
        gpu.shutdown();
        bus.reset_all();
        worker.join();
    }

    // Also verify bad SET_FEATURES_DONE and bad RESET_DONE leave the GPU cleanly dead.
    for (mode, trigger) in [(WorkerMode::BadSetFeaturesAck, 0), (WorkerMode::BadResetAck, 1)] {
        let GpuSetup { mem, bus, gpu, gpu_h, rng_h, worker, .. } = spawn_gpu_setup(mode, trigger, ram_size);
        let mut q0 = QueueLayout::new(RAM_BASE + 0x1000, 16);
        let q1 = QueueLayout::new(RAM_BASE + 0x2000, 16);
        let req_gpa = RAM_BASE + 0x1_0000;
        let resp_gpa = RAM_BASE + 0x1_2000;
        gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);
        if mode == WorkerMode::BadResetAck {
            assert!(!gpu.needs_reset());
            let ok_cmd = gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0, 0, 0, &[]);
            let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &ok_cmd, 512);
            q0.wait_used(&mem, exp);
            gpu_h.w(0x14, 1, 0);
        }
        assert!(gpu.needs_reset(), "VirtioGpu did not enter needs_reset for {mode:?}");
        verify_sibling_rng(&rng_h, &mem, RAM_BASE + 0x4000, &format!("sibling rng after {mode:?}"));
        gpu.shutdown();
        bus.reset_all();
        worker.join();
    }

    // Finally, verify a worker that hangs mid-command does not block sibling VM devices,
    // bus.reset_all() returns within RESET_PATIENCE, and shutdown() interrupts promptly.
    {
        let GpuSetup { mem, bus, gpu, gpu_h, rng_h, worker, .. } =
            spawn_gpu_setup(WorkerMode::HangMidCommand, 1, ram_size);
        let mut q0 = QueueLayout::new(RAM_BASE + 0x1000, 16);
        let q1 = QueueLayout::new(RAM_BASE + 0x2000, 16);
        let req_gpa = RAM_BASE + 0x1_0000;
        let resp_gpa = RAM_BASE + 0x1_2000;
        gpu_h.activate(feats, &[(0, &q0), (1, &q1)]);

        let ok_cmd = gpu_cmd_header(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, 0, 0, 0, &[]);
        let exp = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &ok_cmd, 512);
        q0.wait_used(&mem, exp);
        total_healthy_cmds += 1;

        let hang_cmd = gpu_cmd_header(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, 0, 0, 0, &[7, 1, 64, 64]);
        let _ = submit_gpu_cmd(&gpu_h, &mem, &mut q0, 0, (req_gpa, resp_gpa), &hang_cmd, 32);
        worker.hang.wait_entered();

        // While the GPU worker is hung mid-command, sibling VM devices keep working immediately.
        let sibling_start = Instant::now();
        verify_sibling_rng(&rng_h, &mem, RAM_BASE + 0x4000, "sibling rng during hung gpu");
        assert!(sibling_start.elapsed() < Duration::from_secs(1));

        // Bus reset must not wait the full 5s worker timeout; RESET_PATIENCE bounds it to ~1s.
        let reset_start = Instant::now();
        bus.reset_all();
        assert!(
            reset_start.elapsed() < Duration::from_millis(2500),
            "bus.reset_all() blocked on hung GPU worker for {:?}",
            reset_start.elapsed()
        );
        verify_sibling_rng(&rng_h, &mem, RAM_BASE + 0x4000, "sibling rng after bus reset with hung gpu");

        // Shutdown must interrupt the in-flight worker read immediately instead of waiting 5s.
        let shutdown_start = Instant::now();
        gpu.shutdown();
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(2),
            "gpu.shutdown() stalled on hung worker for {:?}",
            shutdown_start.elapsed()
        );
        worker.join();
    }

    assert_eq!(total_healthy_cmds, (fatal_cmd_modes.len() as u64) + 1);
}
