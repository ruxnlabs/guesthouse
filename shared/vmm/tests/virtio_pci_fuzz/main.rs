// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress tests for VirtIO 1.0 devices over the PCI transport (`VirtioPciDevice`):
//! `VirtioBalloonDevice`, `VirtioBlkDevice`, `VirtioRngDevice`, `VirtioSerialDevice`, and
//! `HelperNetCard` (Linux) / `VirtioNetDevice` (macOS).
//!
//! Each device receives random feature negotiations, queue geometries, ring addresses,
//! descriptor chains (including loops, indirect tables, and malformed lengths), notifies,
//! MSI-X/config writes, and resets. Afterwards each device must complete a valid post-reset
//! transaction (including interrupt delivery and error-injected block I/O) and consume near-zero
//! CPU time while idle (catching busy-loop workers such as unnegotiated balloon free-page reporting).
//!
//! `FUZZ_ROUNDS` controls how many steps each device executes, and `FUZZ_SEED` picks the
//! PRNG starting state.

#![cfg(unix)]

#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod gpu_worker;
mod harness;
mod mutator;
#[path = "../common/panic_guard.rs"]
pub(crate) mod panic_guard;
mod verify;

use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixDatagram;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) use crate::harness::*;
use crate::mutator::RamMutator;
use crate::verify::FaultyBlockBackend;

#[cfg(target_os = "linux")]
use guesthouse_bus_host::{BoundNetHelper, NetConfig, NetHelperConfig};
use guesthouse_vmm::layout::{RAM_BASE, host_page_size};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::bus::{PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus};
use guesthouse_vmm::pci::ecam::PciEcamDevice;
#[cfg(target_os = "linux")]
use guesthouse_vmm::virtio::HelperNetCard;
use guesthouse_vmm::virtio::serial::{SerialPortSpec, VirtioSerialConfig, VirtioSerialDevice};
use guesthouse_vmm::virtio::{
    BlockBackend, RamSwapBackend, VIRTIO_F_VERSION_1, VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
    VirtioBalloonDevice, VirtioBlkDevice, VirtioRngDevice,
};
#[cfg(target_os = "macos")]
use guesthouse_vmm::virtio::{VirtioNetConfig, VirtioNetDevice};

fn write_random_chains(
    mem: &GuestMemory,
    q: &mut QueueLayout,
    rng: &mut Rng,
    data_base: u64,
    ram_size: u64,
    chaos: bool,
) {
    let n = usize::from(q.size);
    for i in 0..n {
        let d_addr = data_base + (rng.next() & 0x3ff0);
        let r_addr = RAM_BASE + (rng.next() % ram_size);
        let addr = if chaos {
            rng.pick(&[d_addr, q.desc, RAM_BASE + ram_size - 8, 0, u64::MAX - 16, r_addr])
        } else {
            d_addr
        };
        let r_len = (rng.next() as u32) & 0xfff;
        let len = rng.pick(&[0u32, 4, 16, 512, 4096, if chaos { u32::MAX } else { 64 }, r_len]);
        let flags = if chaos {
            rng.pick(&[
                0u16,
                VRING_DESC_F_WRITE,
                VRING_DESC_F_NEXT,
                VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
                VRING_DESC_F_INDIRECT,
                VRING_DESC_F_INDIRECT | VRING_DESC_F_WRITE,
                0xffff,
            ])
        } else {
            rng.pick(&[0u16, VRING_DESC_F_WRITE])
        };
        let next = if rng.bool() { ((i + 1) % n) as u16 } else { rng.next() as u16 };
        q.write_desc(mem, i as u16, addr, len, flags, next);
    }
    if chaos {
        let jump = rng.pick(&[1u16, 2, 4, 16, 255]);
        for _ in 0..jump.min(8) {
            q.push_head(mem, rng.next() as u16 % q.size.max(1));
        }
        if rng.range(8) == 0 {
            write_u16(mem, q.avail + 2, q.avail_idx.wrapping_add(jump));
        }
    } else if q.avail_idx.wrapping_sub(read_u16(mem, q.used + 2)) < q.size / 2 {
        q.push_head(mem, rng.next() as u16 % q.size.max(1));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlkReqMode {
    Random,
    Valid,
    FastValid,
}

fn seed_blk_fuzz_request_at(
    mem: &GuestMemory,
    q: &mut QueueLayout,
    rng: &mut Rng,
    data_base: u64,
    slot: u16,
    mode: BlkReqMode,
) {
    let desc_base = slot * 3;
    let slot_u64 = u64::from(slot);
    let hdr = data_base + slot_u64 * 0x100;
    let sts = hdr + 0x80;
    // Place data payload in the pages concurrently mutated by `blk_mutator` (data_base + 0x1000..).
    let payload = data_base + 0x1000 + slot_u64 * 0x400;
    let valid = mode != BlkReqMode::Random || rng.bool();
    let req_type = match mode {
        BlkReqMode::FastValid => rng.pick(&[0u32, 1]),
        BlkReqMode::Valid => rng.pick(&[0u32, 1, 4, 11, 13]),
        BlkReqMode::Random if valid => rng.pick(&[0u32, 1, 4, 11, 13]),
        BlkReqMode::Random => rng.pick(&[0u32, 1, 4, 8, 11, 13, 99]),
    };
    let sector =
        if valid { rng.pick(&[0u64, 1, 2, 3, 15]) } else { rng.pick(&[0u64, 1, 2, 3, 511, 512, u64::MAX]) };
    let mut raw_hdr = [0u8; 16];
    raw_hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    raw_hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    let _ = mem.write_bytes(hdr, &raw_hdr);

    let mut seg = [0u8; 16];
    seg[0..8].copy_from_slice(&sector.to_le_bytes());
    let nsec = if valid { rng.pick(&[1u32, 2]) } else { rng.pick(&[0u32, 1, 2, 8, u32::MAX]) };
    seg[8..12].copy_from_slice(&nsec.to_le_bytes());
    seg[12..16]
        .copy_from_slice(&(if valid { 0u32 } else { rng.pick(&[0u32, 1, 3, u32::MAX]) }).to_le_bytes());
    let _ = mem.write_bytes(payload, &seg);
    let _ = mem.write_bytes(sts, &[0xff]);

    let payload_len = match req_type {
        11 | 13 if valid => 16,
        11 | 13 => rng.pick(&[0u32, 5, 16, 32, 512]),
        4 => 0,
        0 | 1 if valid => 512,
        _ => rng.pick(&[0u32, 16, 512, 1024]),
    };
    let data_flags = if req_type == 0 || req_type == 8 { VRING_DESC_F_WRITE } else { 0 };
    if payload_len == 0 {
        q.write_desc(mem, desc_base, hdr, 16, VRING_DESC_F_NEXT, desc_base + 1);
        q.write_desc(mem, desc_base + 1, sts, 1, VRING_DESC_F_WRITE, 0);
    } else {
        q.write_desc(mem, desc_base, hdr, 16, VRING_DESC_F_NEXT, desc_base + 1);
        q.write_desc(mem, desc_base + 1, payload, payload_len, VRING_DESC_F_NEXT | data_flags, desc_base + 2);
        q.write_desc(mem, desc_base + 2, sts, 1, VRING_DESC_F_WRITE, 0);
    }
    q.push_head(mem, desc_base);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FuzzStep {
    Quiet,
    Chaos,
    QuietEnd,
}

fn assert_queue_drained(
    h: &VirtioHarness,
    mem: &GuestMemory,
    q: &QueueLayout,
    q_idx: u16,
    label: &str,
    mut tick: impl FnMut(),
) {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    h.notify(q_idx);
    while read_u16(mem, q.used + 2) != q.avail_idx {
        assert!(
            Instant::now() < deadline,
            "{label} queue {q_idx} lost completion(s): avail={} used={}",
            q.avail_idx,
            read_u16(mem, q.used + 2)
        );
        tick();
        thread::yield_now();
    }
}

fn submit_and_drain(
    h: &VirtioHarness,
    mem: &GuestMemory,
    q: &mut QueueLayout,
    q_idx: u16,
    label: &str,
    buf: (u64, u32, u16),
    mut tick: impl FnMut(),
) {
    assert_queue_drained(h, mem, q, q_idx, label, &mut tick);
    q.write_desc(mem, 0, buf.0, buf.1, buf.2, 0);
    q.push_head(mem, 0);
    assert_queue_drained(h, mem, q, q_idx, label, tick);
}

#[allow(clippy::too_many_arguments)]
fn fuzz_virtio_device(
    h: &VirtioHarness,
    mem: &GuestMemory,
    ram_size: u64,
    rng: &mut Rng,
    rounds: u64,
    extra_features: &[u64],
    mutator: Option<&RamMutator>,
    mut on_round: impl FnMut(&GuestMemory, &mut [QueueLayout], &mut Rng, u64, FuzzStep),
) -> u64 {
    let q_count = usize::from(h.num_queues).min(6);
    let mut queues: Vec<QueueLayout> =
        (0..q_count).map(|i| QueueLayout::new(RAM_BASE + 0x1000 + (i as u64) * 0x1000, 16)).collect();
    let data_base = RAM_BASE + 0x1_0000;
    let mut used_completions = 0u64;
    let mut chaos = false;

    for round in 0..rounds {
        if round % 256 == 0 {
            if let Some(m) = mutator {
                m.pause();
            }
            if round > 0 && !chaos {
                on_round(mem, &mut queues, rng, data_base, FuzzStep::QuietEnd);
            }
            // Reset and join the previous epoch's device workers BEFORE reading/clearing the
            // virtqueues so an in-flight async completion cannot write a stale `used.idx` into
            // the freshly zeroed ring of the next epoch.
            h.w(0x14, 1, 0);
            for q in &mut queues {
                // Only count `used.idx` from quiet epochs where `mutator` did not touch ring pages.
                if round > 0 && !chaos {
                    used_completions += u64::from(read_u16(mem, q.used + 2));
                }
                q.clear(mem);
            }
            chaos = ((round / 256) % 2) == 1;
            let mut feats = if !chaos || rng.bool() { VIRTIO_F_VERSION_1 } else { 0 };
            if rng.bool() {
                feats |= VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX;
            }
            for &f in extra_features {
                if !chaos || rng.bool() {
                    feats |= f;
                }
            }
            let refs: Vec<(u16, &QueueLayout)> =
                queues.iter().enumerate().map(|(i, q)| (i as u16, q)).collect();
            h.activate(feats, &refs);
            if let Some(m) = mutator {
                m.resume(chaos);
            }
        }

        let step = if chaos { FuzzStep::Chaos } else { FuzzStep::Quiet };
        if round % (if chaos { 16 } else { 8 }) == 0 {
            on_round(mem, &mut queues, rng, data_base, step);
        }

        match rng.range(12) {
            0..=3 => {
                let qi = rng.range(q_count);
                write_random_chains(mem, &mut queues[qi], rng, data_base, ram_size, chaos);
                h.notify(qi as u16);
            }
            4..=5 if chaos => {
                let off =
                    rng.pick(&[0x00u64, 0x08, 0x0c, 0x10, 0x14, 0x16, 0x18, 0x1a, 0x1c, 0x20, 0x28, 0x30]);
                let rand_st = rng.next() & 0xff;
                let (r_gpa, r_val) = (RAM_BASE + ((rng.next() % ram_size) & !0x3), rng.next());
                let (size, val) = match off {
                    0x14 => (1, rng.pick(&[0u64, 1, 3, 0x0b, 0x0f, 0x80, rand_st])),
                    0x16 => (2, rng.range(q_count + 2) as u64),
                    0x18 => (2, rng.pick(&[0u64, 1, 2, 3, 16, 64, 256, 65535])),
                    0x1c => (2, rng.pick(&[0u64, 1, 2])),
                    0x10 | 0x1a => (2, rng.pick(&[0u64, 1, 0xffff])),
                    0x20 | 0x28 | 0x30 => (8, rng.pick(&[RAM_BASE + 0x1000, r_gpa, 0, r_val])),
                    _ => (4, r_val),
                };
                h.w(off, size, val);
            }
            4..=5 => on_round(mem, &mut queues, rng, data_base, step),
            6 => {
                // DeviceCfg + ISR + CommonCfg reads.
                let off = rng.pick(&[0x00u64, 0x04, 0x12, 0x14, 0x15, 0x18, 0x1c, 0x2000, 0x3000, 0x3004]);
                let _ = h.r(off, rng.pick(&[1, 2, 4]));
            }
            7 => {
                // DeviceCfg write.
                let off = 0x3000 + (rng.next() & 0x3c);
                h.w(off, rng.pick(&[1, 2, 4]), rng.next());
            }
            8 => {
                // PCI config / MSI-X control.
                let off = rng.pick(&[0x04u16, 0x42, 0x50]);
                let ecam = h.bus.ecam_device();
                if rng.bool() {
                    let _ = ecam.read(PciEcamDevice::encode_offset(h.bdf, off), 2);
                } else {
                    ecam.write(
                        PciEcamDevice::encode_offset(h.bdf, off),
                        2,
                        if off == 0x04 {
                            u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER) | (rng.next() & 0x400)
                        } else {
                            rng.next() & 0xffff
                        },
                    );
                }
            }
            9 => {
                // Corrupt payload memory.
                let mut bytes = [0u8; 64];
                rng.fill(&mut bytes);
                let _ = mem.write_bytes(data_base + (rng.next() & 0x3fc0), &bytes);
            }
            10 => h.notify(rng.range(q_count + 2) as u16),
            _ if chaos && rng.range(8) == 0 => h.w(0x14, 1, 0),
            _ => h.notify(rng.range(q_count) as u16),
        }
    }
    if let Some(m) = mutator {
        m.pause();
    }
    if !chaos {
        on_round(mem, &mut queues, rng, data_base, FuzzStep::QuietEnd);
    }
    h.w(0x14, 1, 0);
    if !chaos {
        for q in &queues {
            used_completions += u64::from(read_u16(mem, q.used + 2));
        }
    }
    println!("virtio_pci_fuzz(bdf={:?}, rounds={rounds}): used_completions={used_completions}", h.bdf);
    used_completions
}

#[test]
fn virtio_devices_survive_random_pci_transport_and_park_when_idle() {
    let _panics = panic_guard::PanicGuard::install();
    let active_guard = active_fuzz_guard();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED);
    let mut rng = Rng::new(seed);

    let hp = host_page_size();
    let ram_size = 64 * hp.max(4096);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    let bus = Arc::new(PciBus::new());

    // 1. VirtioBalloonDevice
    let min_used = (rounds / 100).max(10);
    let balloon = Arc::new(VirtioBalloonDevice::new());
    let balloon_h = VirtioHarness::attach(&bus, PciBdf::new(0, 1, 0), balloon.clone(), &mem);
    let balloon_pfn = ((RAM_BASE + (32 * hp) as u64) >> 12) as u32;
    let u = fuzz_virtio_device(
        &balloon_h,
        &mem,
        ram_size as u64,
        &mut rng,
        rounds,
        &[1 << 5],
        None,
        |m, qs, _, base, step| match step {
            FuzzStep::Quiet => {
                let pfn_gpa = base + 0x200;
                let _ = m.write_u32_le(pfn_gpa, balloon_pfn);
                submit_and_drain(&balloon_h, m, &mut qs[0], 0, "virtio-balloon", (pfn_gpa, 4, 0), || {});
                submit_and_drain(&balloon_h, m, &mut qs[1], 1, "virtio-balloon", (pfn_gpa, 4, 0), || {});
            }
            FuzzStep::QuietEnd => {
                assert_queue_drained(&balloon_h, m, &qs[0], 0, "virtio-balloon", || {});
                assert_queue_drained(&balloon_h, m, &qs[1], 1, "virtio-balloon", || {});
            }
            FuzzStep::Chaos => {}
        },
    );
    assert!(u >= min_used, "virtio-balloon completed only {u} descriptors (min {min_used})");

    // 2. VirtioBlkDevice (FLUSH, MQ, DISCARD, WRITE_ZEROES, concurrent RAM mutation, pause/flush,
    //    and EIO/ENOSPC backend errors while I/O is in flight)
    let raw_blk_backend = Arc::new(RamSwapBackend::new(256 << 10).unwrap());
    let mut sector0 = [0u8; 512];
    sector0[0..16].copy_from_slice(b"VIRTIO_BLK_FUZZ!");
    // SAFETY: `sector0` stays valid during the synchronous write.
    unsafe { raw_blk_backend.writev(0, &[(sector0.as_ptr(), sector0.len())]).unwrap() };
    let blk_backend = Arc::new(FaultyBlockBackend::new(Arc::clone(&raw_blk_backend)));
    blk_backend.set_mode(1);
    let blk = Arc::new(VirtioBlkDevice::new(Arc::clone(&blk_backend) as Arc<dyn BlockBackend>, 2));
    let blk_h = VirtioHarness::attach(&bus, PciBdf::new(0, 2, 0), blk.clone(), &mem);
    let blk_mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x424c_4b31,
        vec![RAM_BASE + 0x1_1000, RAM_BASE + 0x1_2000, RAM_BASE + 0x1_3000],
        vec![RAM_BASE + 0x1000, RAM_BASE + 0x2000, RAM_BASE + 0x1_0000],
    );
    let mut blk_flushes = 0u64;
    let u = fuzz_virtio_device(
        &blk_h,
        &mem,
        ram_size as u64,
        &mut rng,
        rounds,
        &[1 << 9, 1 << 12, 1 << 13, 1 << 14],
        Some(&blk_mutator),
        |m, qs, r, base, step| {
            if step == FuzzStep::QuietEnd {
                let _ = blk.flush_sync(Duration::from_millis(500));
                blk_flushes += 1;
                return;
            }
            if r.range(16) == 0 {
                blk_backend.set_mode(r.pick(&[1, 1, 2]));
                let _ = blk.flush_sync(Duration::from_millis(200));
                blk_flushes += 1;
                blk_backend.set_mode(1);
            }
            let qi = r.range(qs.len());
            if step == FuzzStep::Quiet {
                // Push a burst of 3 valid requests (including >= 2 fast-path IN/OUT requests so
                // the parallel worker pool runs with QD >= 2) and fail if any completion is lost.
                let before = read_u16(m, qs[qi].used + 2);
                seed_blk_fuzz_request_at(m, &mut qs[qi], r, base, 0, BlkReqMode::FastValid);
                seed_blk_fuzz_request_at(m, &mut qs[qi], r, base, 1, BlkReqMode::FastValid);
                seed_blk_fuzz_request_at(m, &mut qs[qi], r, base, 2, BlkReqMode::Valid);
                blk_h.notify(qi as u16);
                let deadline = Instant::now() + WORKER_TIMEOUT;
                while read_u16(m, qs[qi].used + 2).wrapping_sub(before) < 3 {
                    assert!(
                        Instant::now() < deadline,
                        "virtio-blk lost completion(s) in quiet epoch on queue {qi}: \
                         got {} of 3",
                        read_u16(m, qs[qi].used + 2).wrapping_sub(before)
                    );
                    thread::yield_now();
                }
            } else {
                seed_blk_fuzz_request_at(m, &mut qs[qi], r, base, 0, BlkReqMode::Random);
                blk_h.notify(qi as u16);
            }
        },
    );
    blk_mutator.stop();
    let blk_ops = blk_backend.ops.load(Ordering::Relaxed);
    let blk_errs = blk_backend.errors_injected.load(Ordering::Relaxed);
    let blk_mut_writes = blk_mutator.writes();
    println!(
        "virtio_pci_fuzz[blk](rounds={rounds}): used={u} backend_ops={blk_ops} errs={blk_errs} \
         flushes={blk_flushes} ram_mut={blk_mut_writes}"
    );
    assert!(
        u >= min_used && blk_ops >= (rounds / 200).max(10) && blk_errs >= 2 && blk_flushes >= 2,
        "virtio-blk too quiet: used={u} ops={blk_ops} errs={blk_errs} flushes={blk_flushes}"
    );
    assert!(blk_mut_writes >= 100, "virtio-blk concurrent RAM mutator wrote only {blk_mut_writes} times");
    blk_backend.set_mode(0);

    // 3. VirtioRngDevice
    let rng_dev = Arc::new(VirtioRngDevice::new());
    let rng_h = VirtioHarness::attach(&bus, PciBdf::new(0, 3, 0), rng_dev, &mem);
    let u = fuzz_virtio_device(
        &rng_h,
        &mem,
        ram_size as u64,
        &mut rng,
        rounds,
        &[],
        None,
        |m, qs, _, base, step| match step {
            FuzzStep::Quiet => {
                submit_and_drain(
                    &rng_h,
                    m,
                    &mut qs[0],
                    0,
                    "virtio-rng",
                    (base + 0x200, 16, VRING_DESC_F_WRITE),
                    || {},
                );
            }
            FuzzStep::QuietEnd => assert_queue_drained(&rng_h, m, &qs[0], 0, "virtio-rng", || {}),
            FuzzStep::Chaos => {}
        },
    );
    assert!(u >= min_used, "virtio-rng completed only {u} descriptors (min {min_used})");

    // 4. VirtioSerialDevice (with live host UnixStream client RX/TX, disconnects/reconnects,
    //    and concurrent guest RAM mutation)
    let tmp = tempfile::tempdir().unwrap();
    let serial_sock = tmp.path().join("fuzz.sock");
    let serial = Arc::new(
        VirtioSerialDevice::bind(&VirtioSerialConfig {
            controller: true,
            ports: vec![SerialPortSpec {
                name: "fuzz".to_string(),
                socket: serial_sock.clone(),
                hangup_on_close: false,
            }],
        })
        .unwrap(),
    );
    serial.start_worker().unwrap();
    let serial_h = VirtioHarness::attach(&bus, PciBdf::new(0, 4, 0), serial.clone(), &mem);
    let serial_mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x5345_5231,
        vec![RAM_BASE + 0x1_1000, RAM_BASE + 0x1_2000, RAM_BASE + 0x1_3000],
        vec![RAM_BASE + 0x3000, RAM_BASE + 0x4000, RAM_BASE + 0x5000, RAM_BASE + 0x6000],
    );
    let mut serial_client: Option<UnixStream> = None;
    let mut serial_host_tx = 0u64;
    let mut serial_host_rx = 0u64;
    let mut serial_reconnects = 0u64;
    let u = fuzz_virtio_device(
        &serial_h,
        &mem,
        ram_size as u64,
        &mut rng,
        rounds,
        &[1 << 1],
        Some(&serial_mutator),
        |m, qs, r, base, step| {
            // Reconnect or drop the host Unix-socket peer to exercise accept/EOF/backpressure paths.
            if serial_client.is_none() || (step == FuzzStep::Chaos && r.range(16) == 0) {
                serial_client = UnixStream::connect(&serial_sock).ok().inspect(|s| {
                    let _ = s.set_nonblocking(true);
                    serial_reconnects += 1;
                });
            }
            let mut pump_serial_client = || {
                if let Some(ref mut client) = serial_client {
                    if let Ok(n) = client.write(b"HOST_RX_FUZZ_DATA") {
                        serial_host_tx += n as u64;
                    }
                    let mut sink = [0u8; 256];
                    while let Ok(n) = client.read(&mut sink) {
                        if n == 0 {
                            serial_client = None;
                            break;
                        }
                        serial_host_rx += n as u64;
                    }
                }
            };
            if step == FuzzStep::Quiet && qs.len() >= 6 {
                // Keep port 1 open and feed RX/TX buffers on queues 2..=5.
                let ctrl_addr = base + 0x100;
                let _ = m.write_bytes(ctrl_addr, &[0, 0, 0, 0, 0, 0, 1, 0]);
                let _ = m.write_bytes(ctrl_addr + 8, &[1, 0, 0, 0, 3, 0, 1, 0]);
                let _ = m.write_bytes(ctrl_addr + 16, &[1, 0, 0, 0, 6, 0, 1, 0]);
                for i in 0..3u16 {
                    qs[3].write_desc(m, i, ctrl_addr + u64::from(i) * 8, 8, 0, 0);
                    qs[3].push_head(m, i);
                }
                serial_h.notify(3);
                qs[2].write_desc(m, 0, base + 0x200, 64, VRING_DESC_F_WRITE, 0);
                qs[2].push_head(m, 0);
                serial_h.notify(2);

                qs[4].write_desc(m, 0, base + 0x400, 64, VRING_DESC_F_WRITE, 0);
                qs[4].push_head(m, 0);
                serial_h.notify(4);

                let tx_addr = base + 0x600;
                let _ = m.write_bytes(tx_addr, b"GUEST_TX_FUZZ_DATA");
                submit_and_drain(
                    &serial_h,
                    m,
                    &mut qs[5],
                    5,
                    "virtio-serial",
                    (tx_addr, 18, 0),
                    &mut pump_serial_client,
                );
            }
            pump_serial_client();
            match step {
                FuzzStep::Quiet => {
                    let p0_addr = base + 0x640;
                    let _ = m.write_bytes(p0_addr, b"PORT0_TX_FUZZ_OK");
                    submit_and_drain(
                        &serial_h,
                        m,
                        &mut qs[1],
                        1,
                        "virtio-serial",
                        (p0_addr, 16, 0),
                        &mut pump_serial_client,
                    );
                }
                FuzzStep::QuietEnd => {
                    if qs.len() >= 6 {
                        assert_queue_drained(
                            &serial_h,
                            m,
                            &qs[5],
                            5,
                            "virtio-serial",
                            &mut pump_serial_client,
                        );
                    }
                    assert_queue_drained(&serial_h, m, &qs[1], 1, "virtio-serial", pump_serial_client);
                }
                FuzzStep::Chaos => {}
            }
        },
    );
    drop(serial_client);
    serial_mutator.stop();
    let serial_mut_writes = serial_mutator.writes();
    println!(
        "virtio_pci_fuzz[serial](rounds={rounds}): used={u} host_tx={serial_host_tx} \
         host_rx={serial_host_rx} reconnects={serial_reconnects} ram_mut={serial_mut_writes}"
    );
    assert!(u >= min_used, "virtio-serial completed only {u} descriptors (min {min_used})");
    assert!(
        serial_host_tx >= 64 && serial_host_rx >= 32,
        "virtio-serial host client too quiet: host_tx={serial_host_tx} host_rx={serial_host_rx}"
    );
    assert!(serial_mut_writes >= 100, "virtio-serial RAM mutator wrote only {serial_mut_writes} times");

    // 5. VirtIO-Net (`HelperNetCard` on Linux, `VirtioNetDevice` on macOS)
    #[cfg(target_os = "linux")]
    let (net_h, net_lan, net_stop, net_helper_thread) = {
        let net_sock = tmp.path().join("net.sock");
        let (tap, lan) = UnixDatagram::pair().unwrap();
        lan.set_nonblocking(true).unwrap();
        let net_cfg = NetHelperConfig {
            socket_path: net_sock.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: None,
        };
        let helper = BoundNetHelper::bind_with_tap(net_cfg, tap.into()).unwrap();
        let stop = helper.stop_handle();
        let helper_thread = thread::spawn(move || helper.run().unwrap());
        let card = Arc::new(
            HelperNetCard::connect(tmp.path(), &net_sock, [0x52, 0x54, 0x00, 0x12, 0x34, 0x56], 1500, false)
                .unwrap(),
        );
        card.start_worker().unwrap();
        let h = VirtioHarness::attach(&bus, PciBdf::new(0, 5, 0), card, &mem);
        let u = fuzz_virtio_device(
            &h,
            &mem,
            ram_size as u64,
            &mut rng,
            rounds,
            &[1 << 3, 1 << 5, 1 << 16],
            None,
            |m, qs, r, base, step| {
                let mut sink = [0u8; 2048];
                while lan.recv(&mut sink).is_ok() {}
                if step != FuzzStep::QuietEnd {
                    let mut rx_frame = [0u8; 64];
                    r.fill(&mut rx_frame);
                    let _ = lan.send(&rx_frame);
                }
                match step {
                    FuzzStep::Quiet => {
                        let tx_gpa = base + 0x800;
                        let mut frame = [0u8; 12 + 60];
                        frame[12..24].copy_from_slice(&[0xff; 12]);
                        let _ = m.write_bytes(tx_gpa, &frame);
                        submit_and_drain(&h, m, &mut qs[1], 1, "virtio-net", (tx_gpa, 72, 0), || {
                            while lan.recv(&mut sink).is_ok() {}
                        });
                    }
                    FuzzStep::QuietEnd => {
                        assert_queue_drained(&h, m, &qs[1], 1, "virtio-net", || {
                            while lan.recv(&mut sink).is_ok() {}
                        });
                    }
                    FuzzStep::Chaos => {}
                }
            },
        );
        assert!(u >= min_used, "virtio-net completed only {u} descriptors (min {min_used})");
        (h, lan, stop, helper_thread)
    };
    #[cfg(target_os = "macos")]
    let net_h = {
        let card = Arc::new(VirtioNetDevice::new(VirtioNetConfig::default()));
        let h = VirtioHarness::attach(&bus, PciBdf::new(0, 5, 0), card, &mem);
        let u = fuzz_virtio_device(
            &h,
            &mem,
            ram_size as u64,
            &mut rng,
            rounds,
            &[1 << 3, 1 << 5, 1 << 16],
            None,
            |m, qs, _, base, step| match step {
                FuzzStep::Quiet => {
                    let tx_gpa = base + 0x800;
                    let mut frame = [0u8; 12 + 60];
                    frame[12..24].copy_from_slice(&[0xff; 12]);
                    let _ = m.write_bytes(tx_gpa, &frame);
                    submit_and_drain(&h, m, &mut qs[1], 1, "virtio-net", (tx_gpa, 72, 0), || {});
                }
                FuzzStep::QuietEnd => assert_queue_drained(&h, m, &qs[1], 1, "virtio-net", || {}),
                FuzzStep::Chaos => {}
            },
        );
        assert!(u >= min_used, "virtio-net completed only {u} descriptors (min {min_used})");
        h
    };

    // Post-reset functional check on all five devices (with distinct non-overlapping rings).
    bus.reset_all();
    for h in [&balloon_h, &blk_h, &rng_h, &serial_h, &net_h] {
        h.reenable_pci();
    }
    mem.write_bytes(RAM_BASE, &vec![0u8; 0x2_0000.min(ram_size)]).unwrap();

    // 4a. Balloon: verify inflate works after reset, then re-activate WITHOUT reporting feature
    //     while configuring & kicking queue 2 (must park at ~0 CPU).
    let mut bq0 = QueueLayout::new(RAM_BASE + 0x1000, 16);
    let mut bq1 = QueueLayout::new(RAM_BASE + 0x2000, 16);
    let mut bq2 = QueueLayout::new(RAM_BASE + 0x3000, 16);
    balloon_h.activate(VIRTIO_F_VERSION_1 | (1 << 5), &[(0, &bq0), (1, &bq1), (2, &bq2)]);
    let pfn_buf = RAM_BASE + 0x1_0000;
    let target_gpa = RAM_BASE + (32 * hp) as u64;
    mem.write_u32_le(pfn_buf, (target_gpa >> 12) as u32).unwrap();
    bq0.write_desc(&mem, 0, pfn_buf, 4, 0, 0);
    bq0.push_head(&mem, 0);
    balloon_h.notify(0);
    bq0.wait_used(&mem, 1);
    assert_eq!(balloon.inflated_4k_pages(), 1, "balloon did not inflate after fuzz + reset");

    // Re-activate without VIRTIO_BALLOON_F_FREE_PAGE_REPORTING and kick queue 2.
    bq0.clear(&mem);
    bq1.clear(&mem);
    bq2.clear(&mem);
    balloon_h.activate(VIRTIO_F_VERSION_1, &[(0, &bq0), (1, &bq1), (2, &bq2)]);
    bq2.write_desc(&mem, 0, target_gpa, 4096, VRING_DESC_F_WRITE, 0);
    bq2.push_head(&mem, 0);
    balloon_h.notify(2);

    // 4b. VirtioBlk: verify READ, error-injected WRITE, WRITE+READ, WRITE_ZEROES, DISCARD, and IRQs.
    verify::verify_virtio_blk_after_reset(&blk_h, &blk_backend, &mem);

    // 4c. VirtioRng: request 16 random bytes.
    let mut rng_q0 = QueueLayout::new(RAM_BASE + 0x5000, 16);
    rng_h.activate(VIRTIO_F_VERSION_1, &[(0, &rng_q0)]);
    rng_q0.write_desc(&mem, 0, RAM_BASE + 0x1_4000, 16, VRING_DESC_F_WRITE, 0);
    rng_q0.push_head(&mem, 0);
    rng_h.notify(0);
    assert_eq!(rng_q0.wait_used(&mem, 1).1, 16, "virtio-rng returned wrong length after fuzz + reset");

    // 4d. VirtioSerial: verify control path and bidirectional host <-> guest port 1 exchange.
    verify::verify_virtio_serial_after_reset(&serial_h, &serial_sock, &mem);

    // 4e. VirtioNet: verify frame TX and RX roundtrip + IRQs after fuzz + reset.
    //     Use non-overlapping ring GPAs (0xa000, 0xb000) since serial uses 0x6000..=0x9000.
    #[cfg(target_os = "linux")]
    verify::verify_helper_net_after_reset(&net_h, &net_lan, &mem);
    #[cfg(target_os = "macos")]
    verify::verify_virtio_net_arp_after_reset(&net_h, &mem);

    // 5. Idle CPU check: wait for sibling fuzz tests to pause/finish and for workers to park
    //    under scheduler load, then require a quiet 150 ms window with near-zero CPU time
    //    (catching busy-loop workers such as unnegotiated balloon free-page reporting).
    drop(active_guard);
    let _idle_guard = idle_cpu_check_guard();
    let idle_deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        let cpu_before = process_cpu_time();
        thread::sleep(Duration::from_millis(150));
        let cpu_used = process_cpu_time().saturating_sub(cpu_before);
        if cpu_used < Duration::from_millis(50) {
            break;
        }
        assert!(Instant::now() < idle_deadline, "idle VirtIO workers burned {cpu_used:?} CPU in 150 ms");
    }

    serial.shutdown();
    bus.reset_all();
    #[cfg(target_os = "linux")]
    {
        net_stop.stop();
        let _ = net_helper_thread.join();
    }
}
