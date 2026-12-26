// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress tests for the Hyper-V VMBus bridge (`VmbusBridge`), `HvTimeSync`,
//! `NetVsp`, and (on Linux) `GpupvChannelDevice` and `HvSocket`.
//!
//! A concurrent mutator thread continuously corrupts guest ring headers, indices, and
//! packet descriptors in shared guest RAM while the main thread issues random VMBus
//! hypercalls, SynIC MSR writes, GPADL operations, opens/closes, signals, and resets.
//! Afterwards the mutator stops, the bridge resets, and a clean end-to-end exchange must
//! pass cleanly through the ring.
//!
//! `FUZZ_ROUNDS` controls how many iterations run, and `FUZZ_SEED` picks the starting state.

#![cfg(unix)]

#[cfg(target_os = "linux")]
mod hvsock;
mod netvsp;
#[path = "../common/panic_guard.rs"]
pub mod panic_guard;

use std::env;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::devices::vmbus::{
    HV_X64_MSR_EOM, HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0,
    HVCALL_POST_MESSAGE, HVCALL_SIGNAL_EVENT, HvTimeSync, HypercallInfo, SynicBackend, SynicMsrUpdate,
    VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE, VMBUS_VERSION_WIN10, VmbusBridge, VmbusChannelConfig,
    VmbusChannelHandle, VmbusDevice, VmbusExitHandler, VmbusGuid, VmbusPacketKind,
};
use guesthouse_vmm::error::VmmError;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::traits::VmClock;

pub const DEFAULT_ROUNDS: u64 = 200_000;
pub const DEFAULT_SEED: u64 = 0x564d_4255_5339_0001;
pub const POST_GPA: u64 = 0x1000;
pub const TX_GPA: u64 = 8 * 4096;
pub const RX_GPA: u64 = 10 * 4096;
pub const RING_DATA_BYTES: usize = 4096;
#[cfg(target_os = "linux")]
const TIMEOUT: Duration = Duration::from_secs(5);

pub fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }

    pub fn bool(&mut self) -> bool {
        (self.next() & 1) != 0
    }
}

#[derive(Default)]
pub struct FuzzSynic {
    messages: Mutex<Vec<Vec<u8>>>,
    pub slot_busy: AtomicBool,
}

impl FuzzSynic {
    pub fn take_messages(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.messages.lock().unwrap())
    }
}

impl SynicBackend for FuzzSynic {
    fn num_vcpus(&self) -> Option<u32> {
        Some(2)
    }

    fn post_message(&self, _vp: u32, _sint: u8, _ty: u32, payload: &[u8]) -> Result<(), VmmError> {
        if self.slot_busy.load(Ordering::Acquire) {
            return Err(VmmError::Busy);
        }
        let mut msgs = self.messages.lock().unwrap();
        if msgs.len() < 128 {
            msgs.push(payload.to_vec());
        }
        Ok(())
    }

    fn signal_event_flag(&self, _vp: u32, _sint: u8, _flag: u16) -> Result<(), VmmError> {
        Ok(())
    }

    fn register_eventfd(&self, _id: u32, _fd: RawFd) -> Result<(), VmmError> {
        Err(VmmError::NoDevice)
    }

    fn unregister_eventfd(&self, _id: u32, _fd: RawFd) -> Result<(), VmmError> {
        Ok(())
    }

    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        if update.msr == HV_X64_MSR_EOM {
            self.slot_busy.store(false, Ordering::Release);
        }
    }
}

struct MockClock;

impl VmClock for MockClock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        Ok(0)
    }
    fn resume_clock(&self, _paused_at: u64) -> Result<(), VmmError> {
        Ok(())
    }
    fn clock_offset(&self) -> u64 {
        0
    }
}

/// Echo device that drains inbound ring packets and sends completion packets back.
#[derive(Default)]
struct EchoDevice {
    channel: Mutex<Option<VmbusChannelHandle>>,
    echoed: AtomicU64,
}

impl VmbusDevice for EchoDevice {
    fn name(&self) -> &'static str {
        "echo-fuzz"
    }

    fn config(&self) -> VmbusChannelConfig {
        VmbusChannelConfig {
            class_id: VmbusGuid([0x11; 16]),
            instance_id: VmbusGuid([0x22; 16]),
            channel_flags: VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE,
            mmio_size_mb: 0,
            user_data: [0; 120],
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, _user_data: &[u8; 120]) -> Result<(), VmmError> {
        *self.channel.lock().unwrap() = Some(channel);
        Ok(())
    }

    fn on_close(&self) {
        *self.channel.lock().unwrap() = None;
    }

    fn on_reset(&self) {
        *self.channel.lock().unwrap() = None;
    }

    fn on_notify(&self, channel: &VmbusChannelHandle) {
        for _ in 0..8 {
            match channel.try_recv_packet() {
                Ok(Some(pkt)) => {
                    if channel
                        .send_packet(VmbusPacketKind::Completion, 0, pkt.transaction_id, &pkt.payload)
                        .is_ok()
                    {
                        self.echoed.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    }
}

pub fn post_msg(bridge: &VmbusBridge, mem: &GuestMemory, kind: u32, words: &[u32]) -> u64 {
    let size = 8 + (words.len() * 4) as u32;
    let mut bytes = Vec::with_capacity(24 + words.len() * 4);
    for w in [1u32, 0, 1, size, kind, 0].into_iter().chain(words.iter().copied()) {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let _ = mem.write_bytes(POST_GPA, &bytes);
    bridge.on_hypercall(HypercallInfo {
        input: u64::from(HVCALL_POST_MESSAGE),
        params: [POST_GPA, 0],
        longmode: true,
        ..Default::default()
    })
}

pub fn signal_relid(bridge: &VmbusBridge, relid: u32) -> u64 {
    bridge.on_hypercall(HypercallInfo {
        input: u64::from(HVCALL_SIGNAL_EVENT) | (1 << 16),
        params: [u64::from(relid), 0],
        longmode: true,
        ..Default::default()
    })
}

pub fn write_valid_inband_packet(mem: &GuestMemory, tx_gpa: u64, tx_id: u64, payload: &[u8]) {
    let padded_len = (payload.len() + 7) & !7;
    let total = 16 + padded_len;
    let mut pkt = vec![0u8; total + 8];
    pkt[0..2].copy_from_slice(&0x0006u16.to_le_bytes()); // Inband
    pkt[2..4].copy_from_slice(&2u16.to_le_bytes()); // offset = 16 / 8
    pkt[4..6].copy_from_slice(&((total / 8) as u16).to_le_bytes());
    pkt[6..8].copy_from_slice(&1u16.to_le_bytes()); // response requested
    pkt[8..16].copy_from_slice(&tx_id.to_le_bytes());
    pkt[16..16 + payload.len()].copy_from_slice(payload);
    // Trailing 8-byte previous write_index stays 0 (packet starts at 0).
    mem.write_bytes(tx_gpa + 4096, &pkt).unwrap();
    let _dma = mem.begin_dma();
    let (ptr, _) = mem.resolve_slices(tx_gpa, 4).unwrap();
    // SAFETY: aligned atomic access matching VMBus ring control header.
    unsafe { AtomicU32::from_ptr(ptr.cast()) }.store(pkt.len() as u32, Ordering::Release);
}

pub struct MutatorControl {
    stop: AtomicBool,
    paused: AtomicBool,
    corrupt_rings: AtomicBool,
    gate: Mutex<()>,
}

impl MutatorControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            corrupt_rings: AtomicBool::new(false),
            gate: Mutex::new(()),
        })
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        let _guard = self.gate.lock().unwrap();
    }

    pub fn resume(&self, corrupt_rings: bool) {
        self.corrupt_rings.store(corrupt_rings, Ordering::Release);
        self.paused.store(false, Ordering::Release);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.paused.store(false, Ordering::Release);
    }
}

pub fn spawn_controlled_mutator(
    mem: Arc<GuestMemory>,
    ctrl: Arc<MutatorControl>,
    seed: u64,
    data_pages: Vec<u64>,
    ring_pages: Vec<u64>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("vmbus-mut".into())
        .spawn(move || {
            let mut rng = Rng::new(seed);
            while !ctrl.stop.load(Ordering::Acquire) {
                if ctrl.paused.load(Ordering::Acquire) {
                    thread::yield_now();
                    continue;
                }
                let _guard = ctrl.gate.lock().unwrap();
                if ctrl.paused.load(Ordering::Acquire) || ctrl.stop.load(Ordering::Acquire) {
                    continue;
                }
                let corrupt_rings = ctrl.corrupt_rings.load(Ordering::Acquire) && !ring_pages.is_empty();
                for _ in 0..16 {
                    let pages = if corrupt_rings && rng.bool() { &ring_pages } else { &data_pages };
                    let page = pages[rng.range(pages.len())];
                    let off = if rng.bool() {
                        rng.pick(&[0u64, 4, 8, 12, 16, 24, 32, 64])
                    } else {
                        rng.next() & 0xffc
                    };
                    let rand_u32 = rng.next() as u32;
                    let val =
                        rng.pick(&[0u32, 1, 8, 16, 4096, 4095, 0x0006, 0x0009, 0xffff, u32::MAX, rand_u32]);
                    let _ = mem.write_u32_le(page + off, val);
                }
                drop(_guard);
                if rng.range(4) == 0 {
                    thread::yield_now();
                }
            }
        })
        .unwrap()
}

pub fn try_push_tx_raw(mem: &GuestMemory, write_idx: &mut u32, raw: &[u8]) -> bool {
    let _dma = mem.begin_dma();
    let (hdr_ptr, _) = mem.resolve_slices(TX_GPA, 8).unwrap();
    // SAFETY: 4-byte aligned ring write_index and read_index headers.
    let read_idx = unsafe { AtomicU32::from_ptr(hdr_ptr.add(4).cast()) }.load(Ordering::Acquire) as usize;
    let start = *write_idx as usize;
    if read_idx < RING_DATA_BYTES && (read_idx & 7) == 0 && start < RING_DATA_BYTES && (start & 7) == 0 {
        let used = (RING_DATA_BYTES + start - read_idx) % RING_DATA_BYTES;
        let free = RING_DATA_BYTES - used - 1;
        if raw.len() > free {
            return false;
        }
    }
    for (i, &b) in raw.iter().enumerate() {
        let pos = (start + i) % RING_DATA_BYTES;
        let _ = mem.write_bytes(TX_GPA + 4096 + pos as u64, &[b]);
    }
    *write_idx = ((start + raw.len()) % RING_DATA_BYTES) as u32;
    // SAFETY: 4-byte aligned ring write_index header.
    unsafe { AtomicU32::from_ptr(hdr_ptr.cast()) }.store(*write_idx, Ordering::Release);
    true
}

pub fn try_push_tx_packet(
    mem: &GuestMemory,
    write_idx: &mut u32,
    kind: u16,
    flags: u16,
    tx_id: u64,
    payload: &[u8],
) -> bool {
    let padded = (payload.len() + 7) & !7;
    let total = 16 + padded;
    let mut raw = vec![0u8; total + 8];
    raw[0..2].copy_from_slice(&kind.to_le_bytes());
    raw[2..4].copy_from_slice(&2u16.to_le_bytes());
    raw[4..6].copy_from_slice(&((total / 8) as u16).to_le_bytes());
    raw[6..8].copy_from_slice(&flags.to_le_bytes());
    raw[8..16].copy_from_slice(&tx_id.to_le_bytes());
    raw[16..16 + payload.len()].copy_from_slice(payload);
    raw[total..total + 8].copy_from_slice(&u64::from(*write_idx).to_le_bytes());
    try_push_tx_raw(mem, write_idx, &raw)
}

pub fn try_push_tx_gpa_direct(
    mem: &GuestMemory,
    write_idx: &mut u32,
    flags: u16,
    tx_id: u64,
    pfn: u64,
    gpa_len: u32,
    payload: &[u8],
) -> bool {
    let padded = (payload.len() + 7) & !7;
    let total = 40 + padded;
    let mut raw = vec![0u8; total + 8];
    raw[0..2].copy_from_slice(&0x0009u16.to_le_bytes()); // GpaDirect
    raw[2..4].copy_from_slice(&5u16.to_le_bytes()); // header = 40 / 8
    raw[4..6].copy_from_slice(&((total / 8) as u16).to_le_bytes());
    raw[6..8].copy_from_slice(&flags.to_le_bytes());
    raw[8..16].copy_from_slice(&tx_id.to_le_bytes());
    raw[20..24].copy_from_slice(&1u32.to_le_bytes()); // range_count = 1
    raw[24..28].copy_from_slice(&gpa_len.to_le_bytes());
    raw[32..40].copy_from_slice(&pfn.to_le_bytes());
    raw[40..40 + payload.len()].copy_from_slice(payload);
    raw[total..total + 8].copy_from_slice(&u64::from(*write_idx).to_le_bytes());
    try_push_tx_raw(mem, write_idx, &raw)
}

pub fn drain_rx_ring(mem: &GuestMemory) -> bool {
    let _dma = mem.begin_dma();
    let (hdr_ptr, _) = mem.resolve_slices(RX_GPA, 8).unwrap();
    // SAFETY: 4-byte aligned ring write_index and read_index headers.
    let write_idx = unsafe { AtomicU32::from_ptr(hdr_ptr.cast()) }.load(Ordering::Acquire);
    let read_idx = unsafe { AtomicU32::from_ptr(hdr_ptr.add(4).cast()) }.load(Ordering::Acquire);
    if (write_idx as usize) < RING_DATA_BYTES
        && (read_idx as usize) < RING_DATA_BYTES
        && ((write_idx | read_idx) & 7) == 0
        && read_idx != write_idx
    {
        // SAFETY: 4-byte aligned ring read_index header.
        unsafe { AtomicU32::from_ptr(hdr_ptr.add(4).cast()) }.store(write_idx, Ordering::Release);
        return true;
    }
    false
}

fn open_channel_clean(bridge: &VmbusBridge, mem: &GuestMemory, synic: &FuzzSynic, relid: u32) {
    assert_eq!(post_msg(bridge, mem, 14, &[VMBUS_VERSION_WIN10, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
    assert_eq!(post_msg(bridge, mem, 3, &[]), 0);
    assert_eq!(
        post_msg(bridge, mem, 8, &[relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]),
        0
    );
    synic.take_messages();
    let mut open = [0u32; 35];
    open[..5].copy_from_slice(&[relid, 1, 1, 0, 2]);
    assert_eq!(post_msg(bridge, mem, 5, &open), 0);
    let reply = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 20 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 6)
        .expect("missing OPEN_RESULT on clean epoch open");
    assert_eq!(u32::from_le_bytes(reply[16..20].try_into().unwrap()), 0, "clean epoch open failed");
}

#[allow(clippy::too_many_arguments)]
fn fuzz_bridge_loop(
    bridge: &VmbusBridge,
    mem: &GuestMemory,
    synic: &FuzzSynic,
    mut_ctrl: &MutatorControl,
    rng: &mut Rng,
    rounds: u64,
    primary_relid: u32,
    relids: &[u32],
    async_worker: bool,
) {
    let mut tx_idx = 0u32;
    let mut corrupt_rings = false;

    for round in 0..rounds {
        if round % 1024 == 0 {
            if round > 0 && !corrupt_rings && async_worker {
                let deadline = Instant::now() + Duration::from_millis(10);
                while mem.read_u32_le(TX_GPA + 4).unwrap_or(tx_idx) != tx_idx && Instant::now() < deadline {
                    drain_rx_ring(mem);
                    thread::yield_now();
                }
                drain_rx_ring(mem);
            }
            mut_ctrl.pause();
            synic.slot_busy.store(false, Ordering::Release);
            bridge.reset();
            synic.take_messages();
            mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();
            tx_idx = 0;
            open_channel_clean(bridge, mem, synic, primary_relid);
            corrupt_rings = ((round / 1024) % 4) == 3;
            mut_ctrl.resume(corrupt_rings);
        }

        match rng.range(12) {
            0..=3 => {
                // Push a valid Inband or GpaDirect packet with random payload and signal the channel.
                let mut payload = [0u8; 32];
                let plen = 8 + rng.range(25);
                for b in &mut payload[..plen] {
                    *b = rng.next() as u8;
                }
                let pushed = if rng.range(4) == 0 {
                    let pfn = 12 + (rng.range(4) as u64);
                    let gpa_len = (1 + rng.range(256)) as u32;
                    try_push_tx_gpa_direct(mem, &mut tx_idx, 1, round + 1, pfn, gpa_len, &payload[..plen])
                } else {
                    try_push_tx_packet(mem, &mut tx_idx, 0x0006, 1, round + 1, &payload[..plen])
                };
                if pushed {
                    let _ = signal_relid(bridge, primary_relid);
                } else if async_worker {
                    let _ = signal_relid(bridge, primary_relid);
                    drain_rx_ring(mem);
                    thread::yield_now();
                }
                drain_rx_ring(mem);
            }
            4..=5 => {
                let relid = rng.pick(relids);
                let _ = signal_relid(bridge, relid);
                drain_rx_ring(mem);
            }
            6 => {
                let kind = if corrupt_rings {
                    rng.pick(&[1u32, 2, 3, 5, 7, 8, 9, 11, 13, 14, 16, 21, 22, 24, 99])
                } else {
                    rng.pick(&[1u32, 2, 3, 9, 13, 21, 22, 24, 99])
                };
                let len = rng.range(36);
                let mut words = Vec::with_capacity(len);
                for i in 0..len {
                    let w = if i == 0 && rng.bool() {
                        rng.pick(relids)
                    } else if i == 1 && rng.bool() {
                        rng.pick(&[0u32, 1, 2, VMBUS_VERSION_WIN10])
                    } else {
                        rng.next() as u32
                    };
                    words.push(w);
                }
                let _ = post_msg(bridge, mem, kind, &words);
            }
            7 => {
                let rand_in = rng.next();
                let rand_p0 = rng.next();
                let call = HypercallInfo {
                    input: rng.pick(&[
                        u64::from(HVCALL_POST_MESSAGE),
                        u64::from(HVCALL_SIGNAL_EVENT),
                        u64::from(HVCALL_SIGNAL_EVENT) | (1 << 16),
                        rand_in,
                    ]),
                    params: [rng.pick(&[POST_GPA, 0, u64::MAX, 1, 2, rand_p0]), rng.next()],
                    longmode: rng.bool(),
                    ..Default::default()
                };
                let _ = bridge.on_hypercall(call);
            }
            8 => {
                let msr = rng.pick(&[
                    HV_X64_MSR_SCONTROL,
                    HV_X64_MSR_SIEFP,
                    HV_X64_MSR_SIMP,
                    HV_X64_MSR_EOM,
                    HV_X64_MSR_SINT0 + 2,
                ]);
                if rng.bool() {
                    synic.slot_busy.store(rng.bool(), Ordering::Release);
                }
                bridge.on_synic_msr(SynicMsrUpdate {
                    vcpu_idx: rng.range(2) as u32,
                    msr,
                    control: rng.next(),
                    evt_page: rng.next(),
                    msg_page: rng.next(),
                });
            }
            9 => {
                let relid = rng.pick(relids);
                if corrupt_rings || relid != primary_relid || rng.range(128) == 0 {
                    if rng.bool() {
                        let mut open = [0u32; 35];
                        open[..5].copy_from_slice(&[relid, (round as u32).wrapping_add(1), 1, 0, 2]);
                        let _ = post_msg(bridge, mem, 5, &open);
                    } else {
                        let _ = post_msg(bridge, mem, 7, &[relid]);
                    }
                }
            }
            10 => {
                let _ = synic.take_messages();
                drain_rx_ring(mem);
            }
            _ => {
                if corrupt_rings && rng.range(32) == 0 {
                    bridge.reset();
                } else {
                    drain_rx_ring(mem);
                }
            }
        }
    }
    if !corrupt_rings && async_worker {
        let deadline = Instant::now() + Duration::from_millis(20);
        while mem.read_u32_le(TX_GPA + 4).unwrap_or(tx_idx) != tx_idx && Instant::now() < deadline {
            drain_rx_ring(mem);
            thread::yield_now();
        }
        drain_rx_ring(mem);
    }
}

#[test]
fn vmbus_survives_random_messages_gpadls_and_concurrent_ring_mutation() {
    let _panics = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED);
    let mut rng = Rng::new(seed);

    let mem = Arc::new(GuestMemory::new_shm(0, 16 * 4096).unwrap());
    let synic = Arc::new(FuzzSynic::default());
    let bridge =
        VmbusBridge::new(Arc::clone(&mem), Arc::clone(&synic) as Arc<dyn SynicBackend>, 7, 0x1000_0000, 4096)
            .unwrap();

    let ts = HvTimeSync::new(Arc::new(MockClock), Arc::new(|| false));
    let echo = Arc::new(EchoDevice::default());
    let ts_relid = bridge.register_device(Arc::clone(&ts) as Arc<dyn VmbusDevice>).unwrap();
    let echo_relid = bridge.register_device(Arc::clone(&echo) as Arc<dyn VmbusDevice>).unwrap();
    ts.start_worker().unwrap();

    let mut_ctrl = MutatorControl::new();
    let data_pages = vec![RX_GPA + 4096, 12 * 4096, 13 * 4096, 14 * 4096, 15 * 4096];
    let ring_pages = vec![TX_GPA, TX_GPA + 4096, RX_GPA];
    let mutator = spawn_controlled_mutator(
        Arc::clone(&mem),
        Arc::clone(&mut_ctrl),
        seed ^ 0xaa55,
        data_pages,
        ring_pages,
    );

    fuzz_bridge_loop(
        &bridge,
        &mem,
        &synic,
        &mut_ctrl,
        &mut rng,
        rounds,
        echo_relid,
        &[ts_relid, echo_relid, 99, 256],
        false,
    );

    mut_ctrl.stop();
    mutator.join().unwrap();

    let echoed = echo.echoed.load(Ordering::Relaxed);
    println!("vmbus_fuzz[echo](rounds={rounds}): echoed={echoed}");
    let min_echoed = (rounds / 20).max(50);
    assert!(
        echoed >= min_echoed,
        "EchoDevice processed only {echoed} packets during fuzzing (min {min_echoed})"
    );

    // Post-reset verification: cleanly negotiate and echo a packet through EchoDevice.
    synic.slot_busy.store(false, Ordering::Release);
    bridge.reset();
    synic.take_messages();
    mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();

    assert_eq!(post_msg(&bridge, &mem, 14, &[VMBUS_VERSION_WIN10, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
    assert_eq!(post_msg(&bridge, &mem, 3, &[]), 0);
    assert_eq!(
        post_msg(&bridge, &mem, 8, &[echo_relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]),
        0
    );
    synic.take_messages();
    let mut open = [0u32; 35];
    open[..5].copy_from_slice(&[echo_relid, 1, 1, 0, 2]);
    assert_eq!(post_msg(&bridge, &mem, 5, &open), 0);
    let open_reply = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 20 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 6)
        .expect("missing OPEN_RESULT after fuzz + reset");
    assert_eq!(u32::from_le_bytes(open_reply[16..20].try_into().unwrap()), 0);

    write_valid_inband_packet(&mem, TX_GPA, 0x7777, b"VMBUS_OK");
    assert_eq!(signal_relid(&bridge, echo_relid), 0);

    let rx_write = mem.read_u32_le(RX_GPA).unwrap();
    assert!(rx_write >= 24, "expected echoed completion in RX ring, write_index={rx_write}");
    assert_eq!(mem.read_u64_le(RX_GPA + 4096 + 8), Some(0x7777));
    let mut got = [0u8; 8];
    mem.read_bytes(RX_GPA + 4096 + 16, &mut got).unwrap();
    assert_eq!(&got, b"VMBUS_OK");

    ts.shutdown();
    bridge.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn gpupv_vmbus_survives_concurrent_ring_corruption_and_reopens() {
    let _panics = panic_guard::PanicGuard::install();
    use guesthouse_transport::{FrameFlags, FrameHeader, FrameKind, HEADER_SIZE};
    use guesthouse_vmm::devices::gpupv::{GpupvChannelConfig, GpupvChannelDevice};
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;

    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4750_5556;
    let mut rng = Rng::new(seed);

    let (vmm_sock, mut daemon_sock) = UnixStream::pair().unwrap();
    daemon_sock.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let stop_daemon = Arc::new(AtomicBool::new(false));
    let stop_d = Arc::clone(&stop_daemon);
    let daemon_echoed = Arc::new(AtomicU64::new(0));
    let daemon_echoed_t = Arc::clone(&daemon_echoed);

    let daemon_thread = thread::Builder::new()
        .name("gpupv-fuzz-d".into())
        .spawn(move || {
            let mut hdr_buf = [0u8; HEADER_SIZE];
            while !stop_d.load(Ordering::Acquire) {
                match daemon_sock.read_exact(&mut hdr_buf) {
                    Ok(()) => {}
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
                    Err(_) => break,
                }
                let hdr = FrameHeader::parse(&hdr_buf);
                let mut payload = vec![0u8; hdr.payload_len as usize];
                if !payload.is_empty() && daemon_sock.read_exact(&mut payload).is_err() {
                    break;
                }
                match hdr.kind {
                    FrameKind::Inband | FrameKind::GpaDirect => {
                        let reply = FrameHeader::completion(hdr.transaction, payload.len()).encode();
                        if daemon_sock.write_all(&reply).is_err() || daemon_sock.write_all(&payload).is_err()
                        {
                            break;
                        }
                        daemon_echoed_t.fetch_add(1, Ordering::Relaxed);
                    }
                    FrameKind::Reset => {
                        let ack = FrameHeader {
                            kind: FrameKind::Other(0xf015),
                            flags: FrameFlags(0),
                            transaction: hdr.transaction,
                            payload_len: 0,
                        }
                        .encode();
                        let _ = daemon_sock.write_all(&ack);
                    }
                    _ => {}
                }
            }
        })
        .unwrap();

    let cfg = GpupvChannelConfig::vgpu("vgpu-fuzz.sock".into());
    let gpupv = GpupvChannelDevice::from_stream_deferred(vmm_sock, cfg, None).unwrap();
    let mem = Arc::new(GuestMemory::new_shm(0, 16 * 4096).unwrap());
    let synic = Arc::new(FuzzSynic::default());
    let bridge =
        VmbusBridge::new(Arc::clone(&mem), Arc::clone(&synic) as Arc<dyn SynicBackend>, 7, 0x1000_0000, 4096)
            .unwrap();
    gpupv.start_worker().unwrap();
    let relid = bridge.register_device(Arc::clone(&gpupv) as Arc<dyn VmbusDevice>).unwrap();

    let mut_ctrl = MutatorControl::new();
    let data_pages = vec![RX_GPA + 4096, 12 * 4096, 13 * 4096, 14 * 4096, 15 * 4096];
    let ring_pages = vec![TX_GPA, TX_GPA + 4096, RX_GPA];
    let mutator = spawn_controlled_mutator(
        Arc::clone(&mem),
        Arc::clone(&mut_ctrl),
        seed ^ 0x55aa,
        data_pages,
        ring_pages,
    );

    fuzz_bridge_loop(&bridge, &mem, &synic, &mut_ctrl, &mut rng, rounds, relid, &[relid], true);

    mut_ctrl.stop();
    mutator.join().unwrap();

    let relayed = daemon_echoed.load(Ordering::Relaxed);
    println!("vmbus_fuzz[gpupv](rounds={rounds}): relayed={relayed}");
    let min_relayed = (rounds / 400).max(20);
    assert!(
        relayed >= min_relayed,
        "GPU-PV daemon relayed only {relayed} packets during fuzzing (min {min_relayed})"
    );

    synic.slot_busy.store(false, Ordering::Release);
    bridge.reset();
    synic.take_messages();
    mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();

    assert_eq!(post_msg(&bridge, &mem, 14, &[VMBUS_VERSION_WIN10, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
    assert_eq!(post_msg(&bridge, &mem, 3, &[]), 0);
    assert_eq!(
        post_msg(&bridge, &mem, 8, &[relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]),
        0
    );
    synic.take_messages();
    let mut open = [0u32; 35];
    open[..5].copy_from_slice(&[relid, 99, 1, 0, 2]);
    assert_eq!(post_msg(&bridge, &mem, 5, &open), 0);
    let open_reply = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 20 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 6)
        .expect("missing OPEN_RESULT for GPU-PV after fuzz + reset");
    assert_eq!(
        u32::from_le_bytes(open_reply[16..20].try_into().unwrap()),
        0,
        "GPU-PV relay died during guest ring fuzzing"
    );

    write_valid_inband_packet(&mem, TX_GPA, 0x8888, b"GPUPVOK!");
    assert_eq!(signal_relid(&bridge, relid), 0);

    let deadline = Instant::now() + TIMEOUT;
    while mem.read_u32_le(RX_GPA).unwrap() < 24 {
        assert!(Instant::now() < deadline, "GPU-PV completion did not arrive after fuzz + reset");
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(mem.read_u64_le(RX_GPA + 4096 + 8), Some(0x8888));
    let mut got = [0u8; 8];
    mem.read_bytes(RX_GPA + 4096 + 16, &mut got).unwrap();
    assert_eq!(&got, b"GPUPVOK!");

    gpupv.shutdown();
    bridge.shutdown();
    stop_daemon.store(true, Ordering::Release);
    daemon_thread.join().unwrap();
}
