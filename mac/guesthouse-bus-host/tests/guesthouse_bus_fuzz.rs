// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for Guesthouse-Bus host services (`InputService`, `StreamService`,
//! `NetService`, `FsService`, and `AudioService`).
//!
//! A concurrent mutator thread continuously corrupts service headers, ring headers (`magic`,
//! `head`, `tail`, `capacity`, `irq_state`), descriptors, and ring payloads in all BAR 4
//! shared memory slices using atomic stores while the main thread hammers MMIO reads/writes,
//! doorbells, input injection, stream socket traffic, pause/resume, and resets. Afterwards
//! the mutator stops, `reset()` restores all headers and rings, and every service must
//! process a valid end-to-end transaction cleanly.
//!
//! `FUZZ_ROUNDS` controls how many iterations run, and `FUZZ_SEED` picks the starting state.

#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "common/panic_guard.rs"]
mod panic_guard;

use std::env;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_bus_host::{
    AudioConfig, ClockOffsetHandler, FsConfig, GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_FS,
    GH_BUS_HOST_SVC_INPUT, GH_BUS_HOST_SVC_NET, GH_BUS_HOST_SVC_STREAM, GuesthouseBusHost, HostCallbacks,
    HostConfig, NetConfig, RaiseMsixHandler,
};
use guesthouse_bus_proto::{
    GH_AUDIO_CAPTURE_RING_CAP, GH_AUDIO_CAPTURE_RING_OFF, GH_AUDIO_HDR_OFF, GH_AUDIO_MAGIC,
    GH_AUDIO_PLAYBACK_RING_CAP, GH_AUDIO_PLAYBACK_RING_OFF, GH_AUDIO_QUEUE_PLAYBACK, GH_AUDIO_RING_DATA_OFF,
    GH_BUS_BAR4_STREAM_OFFSET, GH_BUS_BAR4_VDEC_OFFSET, GH_BUS_RING_MAGIC, GH_BUS_SVC_AUDIO, GH_BUS_SVC_FS,
    GH_BUS_SVC_INPUT, GH_BUS_SVC_NET, GH_BUS_SVC_STREAM, GH_FS_CTRL_MAGIC, GH_FS_CTRL_OFF,
    GH_FS_NOTIFY_RING_OFF, GH_FS_QUEUE_REQ, GH_FS_REP_RING_OFF, GH_FS_REQ_RING_OFF, GH_FS_RING_CAPACITY,
    GH_FS_RING_DESC_OFF, GH_INPUT_SLICE_DESC_OFFSET, GH_NET_ARENA_ALIGN, GH_NET_HDR_OFF, GH_NET_MAGIC,
    GH_NET_RING_CTRL_OFF, GH_NET_RING_DESC_OFF, GH_NET_RING_ENTRIES, GH_STREAM_AGENT_RX_DATA_SIZE,
    GH_STREAM_AGENT_RX_OFFSET, GH_STREAM_AGENT_SOCK, GH_STREAM_AGENT_TX_DATA_SIZE, GH_STREAM_AGENT_TX_OFFSET,
    GH_STREAM_RING_DATA_OFFSET, GH_STREAM_VDEC_RX_OFFSET, GH_STREAM_VDEC_TX_OFFSET, GhAudioHeader,
    GhFsCtrlHeader, GhFsRepDesc, GhFsReqDesc, GhInputEvent, GhNetDesc, GhNetHeader, GhNetRingCtrl, GhRingHdr,
    net_arena_size_for_queues, net_rx_ring_offset, net_tx_ring_offset,
};

const DEFAULT_ROUNDS: u64 = 20_000;
const DEFAULT_SEED: u64 = 0x4b4f_534d_4255_5339;
const TIMEOUT: Duration = Duration::from_secs(5);
const LINUX_ENODEV: i32 = -19;
/// No place a ring gets to.
const FS_NOT_RESET: u64 = u64::MAX;
/// No magic. The network's worker resets by itself too, and puts the right one back last. One that was never
/// corrupted says nothing of whether it did.
const NET_NOT_RESET: u32 = 0;

fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }

    fn bool(&mut self) -> bool {
        (self.next() & 1) != 0
    }
}

struct TempRunDir(PathBuf);

impl TempRunDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/kbh_fuzz_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp run_dir");
        Self(dir)
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MappedSlice {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: Concurrent guest accesses to SHM go strictly through atomic operations.
unsafe impl Send for MappedSlice {}
unsafe impl Sync for MappedSlice {}

impl MappedSlice {
    fn map_fd(fd: RawFd, len: usize) -> Self {
        // SAFETY: `fd` is an open SHM descriptor of length `len` owned by `GuesthouseBusHost`.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap slice failed");
        Self { ptr: ptr.cast(), len }
    }

    fn hdr(&self, offset: usize) -> &GhRingHdr {
        assert!(offset + std::mem::size_of::<GhRingHdr>() <= self.len);
        // SAFETY: `offset` is page-aligned inside the mapped SHM region and `GhRingHdr` is atomic.
        unsafe { &*self.ptr.add(offset).cast::<GhRingHdr>() }
    }

    fn net_hdr(&self) -> &GhNetHeader {
        let off = GH_NET_HDR_OFF as usize;
        assert!(off + std::mem::size_of::<GhNetHeader>() <= self.len);
        // SAFETY: `off == 0` is page-aligned inside the NET SHM mapping and fields are atomic.
        unsafe { &*self.ptr.add(off).cast::<GhNetHeader>() }
    }

    fn net_ring_ctrl(&self, offset: usize) -> &GhNetRingCtrl {
        assert!(offset + std::mem::size_of::<GhNetRingCtrl>() <= self.len);
        // SAFETY: `offset` is 64-byte aligned inside the NET SHM mapping and fields are atomic.
        unsafe { &*self.ptr.add(offset).cast::<GhNetRingCtrl>() }
    }

    fn fs_ctrl(&self) -> &GhFsCtrlHeader {
        let off = GH_FS_CTRL_OFF as usize;
        assert!(off + std::mem::size_of::<GhFsCtrlHeader>() <= self.len);
        // SAFETY: `off` is page-aligned inside the FS SHM mapping and fields are atomic.
        unsafe { &*self.ptr.add(off).cast::<GhFsCtrlHeader>() }
    }

    fn audio_hdr(&self) -> &GhAudioHeader {
        let off = GH_AUDIO_HDR_OFF as usize;
        assert!(off + std::mem::size_of::<GhAudioHeader>() <= self.len);
        // SAFETY: `off == 0` is page-aligned inside the AUDIO SHM mapping and fields are atomic.
        unsafe { &*self.ptr.add(off).cast::<GhAudioHeader>() }
    }

    fn atomic_store_u32(&self, offset: usize, val: u32) {
        let aligned = offset & !3;
        if aligned + 4 <= self.len {
            // SAFETY: 4-byte aligned address within the live SHM mapping.
            unsafe { AtomicU32::from_ptr(self.ptr.add(aligned).cast()) }.store(val, Ordering::Relaxed);
        }
    }

    fn read_bytes(&self, offset: usize, out: &mut [u8]) {
        assert!(offset + out.len() <= self.len);
        for (i, dst) in out.iter_mut().enumerate() {
            // SAFETY: byte address is within the live SHM mapping.
            *dst = unsafe { std::sync::atomic::AtomicU8::from_ptr(self.ptr.add(offset + i)) }
                .load(Ordering::Acquire);
        }
    }

    fn write_bytes(&self, offset: usize, src: &[u8]) {
        assert!(offset + src.len() <= self.len);
        for (i, &b) in src.iter().enumerate() {
            // SAFETY: byte address is within the live SHM mapping.
            unsafe { std::sync::atomic::AtomicU8::from_ptr(self.ptr.add(offset + i)) }
                .store(b, Ordering::Release);
        }
    }
}

impl Drop for MappedSlice {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` / `self.len` came from `libc::mmap`.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

fn inet_checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    let (chunks, rem) = bytes.as_chunks::<2>();
    for c in chunks {
        sum += u32::from(u16::from_be_bytes(*c));
    }
    if let Some(&b) = rem.first() {
        sum += u32::from(b) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn build_fuzz_eth_frame(rng: &mut Rng, src_mac: [u8; 6]) -> Vec<u8> {
    match rng.range(5) {
        0 => build_arp_request(src_mac).to_vec(),
        1 => {
            // IPv4 ICMP Echo Request to gateway 10.0.2.2 (triggers NAT ICMP Echo Reply).
            let payload_len = 8 + rng.range(48);
            let total_ip = (20 + 8 + payload_len) as u16;
            let mut f = vec![0u8; 14 + usize::from(total_ip)];
            f[0..6].copy_from_slice(&[0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);
            f[6..12].copy_from_slice(&src_mac);
            f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            let ip = &mut f[14..];
            ip[0] = 0x45;
            ip[2..4].copy_from_slice(&total_ip.to_be_bytes());
            ip[8] = 64;
            ip[9] = 1; // ICMP
            ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
            ip[16..20].copy_from_slice(&[10, 0, 2, 2]);
            let ip_csum = inet_checksum(&ip[..20]);
            ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());
            let icmp = &mut ip[20..];
            icmp[0] = 8; // Echo request
            icmp[4..8].copy_from_slice(&(rng.next() as u32).to_be_bytes());
            for b in &mut icmp[8..] {
                *b = rng.next() as u8;
            }
            let icmp_csum = inet_checksum(icmp);
            icmp[2..4].copy_from_slice(&icmp_csum.to_be_bytes());
            f
        }
        2 => {
            // IPv4 UDP packet to gateway 10.0.2.2 (DNS port 53 or random port) with random payload.
            let payload_len = 8 + rng.range(96);
            let udp_len = (8 + payload_len) as u16;
            let total_ip = 20 + udp_len;
            let mut f = vec![0u8; 14 + usize::from(total_ip)];
            f[0..6].copy_from_slice(&[0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);
            f[6..12].copy_from_slice(&src_mac);
            f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            let ip = &mut f[14..];
            ip[0] = 0x45;
            ip[2..4].copy_from_slice(&total_ip.to_be_bytes());
            ip[8] = 64;
            ip[9] = 17; // UDP
            ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
            ip[16..20].copy_from_slice(&[10, 0, 2, 2]);
            let ip_csum = inet_checksum(&ip[..20]);
            ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());
            let udp = &mut ip[20..];
            let src_port = 1024u16 + (rng.range(40_000) as u16);
            let dst_port = if rng.bool() { 53u16 } else { 1024 + (rng.range(40_000) as u16) };
            udp[0..2].copy_from_slice(&src_port.to_be_bytes());
            udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
            udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
            for b in &mut udp[8..] {
                *b = rng.next() as u8;
            }
            f
        }
        3 => {
            // IPv4 TCP SYN segment with randomized ports and sequence number.
            let mut f = vec![0u8; 14 + 20 + 20];
            f[0..6].copy_from_slice(&[0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);
            f[6..12].copy_from_slice(&src_mac);
            f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            let ip = &mut f[14..];
            ip[0] = 0x45;
            ip[2..4].copy_from_slice(&40u16.to_be_bytes());
            ip[8] = 64;
            ip[9] = 6; // TCP
            ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
            ip[16..20].copy_from_slice(&[10, 0, 2, 2]);
            let ip_csum = inet_checksum(&ip[..20]);
            ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());
            let tcp = &mut ip[20..];
            tcp[0..2].copy_from_slice(&(1024u16 + rng.range(40_000) as u16).to_be_bytes());
            tcp[2..4].copy_from_slice(&(1u16 + rng.range(1024) as u16).to_be_bytes());
            tcp[4..8].copy_from_slice(&(rng.next() as u32).to_be_bytes());
            tcp[12] = 0x50;
            tcp[13] = 0x02; // SYN
            tcp[14..16].copy_from_slice(&65535u16.to_be_bytes());
            f
        }
        _ => {
            // Random Ethernet frame with valid length (14..=512 B) to fuzz L2/L3 parsing.
            let len = 14 + rng.range(499);
            let mut f = vec![0u8; len];
            f[0..6].copy_from_slice(&[0xff; 6]);
            f[6..12].copy_from_slice(&src_mac);
            for b in &mut f[12..] {
                *b = rng.next() as u8;
            }
            f
        }
    }
}

struct ShmMutatorControl {
    stop: AtomicBool,
    paused: AtomicBool,
    corrupt_net_hdrs: AtomicBool,
    gate: Mutex<()>,
}

impl ShmMutatorControl {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            corrupt_net_hdrs: AtomicBool::new(false),
            gate: Mutex::new(()),
        })
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        let _guard = self.gate.lock().unwrap();
    }

    fn resume(&self, corrupt_net_hdrs: bool) {
        self.corrupt_net_hdrs.store(corrupt_net_hdrs, Ordering::Release);
        self.paused.store(false, Ordering::Release);
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.paused.store(false, Ordering::Release);
    }
}

fn build_arp_request(src_mac: [u8; 6]) -> [u8; 42] {
    let mut f = [0u8; 42];
    f[0..6].copy_from_slice(&[0xff; 6]);
    f[6..12].copy_from_slice(&src_mac);
    f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    f[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    f[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
    f[18] = 6;
    f[19] = 4;
    f[20..22].copy_from_slice(&1u16.to_be_bytes()); // Request
    f[22..28].copy_from_slice(&src_mac);
    f[28..32].copy_from_slice(&[10, 0, 2, 15]);
    f[38..42].copy_from_slice(&[10, 0, 2, 2]);
    f
}

fn write_net_desc(view: &MappedSlice, offset: usize, desc: GhNetDesc) {
    let mut raw = [0u8; 32];
    raw[0..4].copy_from_slice(&desc.data_off.to_ne_bytes());
    raw[4..8].copy_from_slice(&desc.data_len.to_ne_bytes());
    raw[8..12].copy_from_slice(&desc.arena_next.to_ne_bytes());
    raw[12..14].copy_from_slice(&desc.flags.to_ne_bytes());
    raw[14..16].copy_from_slice(&desc.hdr_len.to_ne_bytes());
    raw[16..18].copy_from_slice(&desc.csum_start.to_ne_bytes());
    raw[18..20].copy_from_slice(&desc.csum_offset.to_ne_bytes());
    raw[20..22].copy_from_slice(&desc.gso_size.to_ne_bytes());
    view.write_bytes(offset, &raw);
}

fn read_net_desc(view: &MappedSlice, offset: usize) -> GhNetDesc {
    let mut raw = [0u8; 32];
    view.read_bytes(offset, &mut raw);
    GhNetDesc {
        data_off: u32::from_ne_bytes(raw[0..4].try_into().unwrap()),
        data_len: u32::from_ne_bytes(raw[4..8].try_into().unwrap()),
        arena_next: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
        flags: u16::from_ne_bytes(raw[12..14].try_into().unwrap()),
        hdr_len: u16::from_ne_bytes(raw[14..16].try_into().unwrap()),
        csum_start: u16::from_ne_bytes(raw[16..18].try_into().unwrap()),
        csum_offset: u16::from_ne_bytes(raw[18..20].try_into().unwrap()),
        gso_size: u16::from_ne_bytes(raw[20..22].try_into().unwrap()),
        _pad: u16::from_ne_bytes(raw[22..24].try_into().unwrap()),
        _reserved: u64::from_ne_bytes(raw[24..32].try_into().unwrap()),
    }
}

fn write_fs_req_desc(view: &MappedSlice, offset: usize, desc: GhFsReqDesc) {
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&desc.token.to_ne_bytes());
    raw[8..12].copy_from_slice(&desc.len.to_ne_bytes());
    raw[12..16].copy_from_slice(&desc.aux.to_ne_bytes());
    raw[16..18].copy_from_slice(&desc.slot.to_ne_bytes());
    raw[18..20].copy_from_slice(&desc.flags.to_ne_bytes());
    view.write_bytes(offset, &raw);
}

fn read_fs_rep_desc(view: &MappedSlice, offset: usize) -> GhFsRepDesc {
    let mut raw = [0u8; 32];
    view.read_bytes(offset, &mut raw);
    GhFsRepDesc {
        token: u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
        len: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
        error: i32::from_ne_bytes(raw[12..16].try_into().unwrap()),
        slot: u16::from_ne_bytes(raw[16..18].try_into().unwrap()),
        flags: u16::from_ne_bytes(raw[18..20].try_into().unwrap()),
        _pad: u32::from_ne_bytes(raw[20..24].try_into().unwrap()),
        _reserved: u64::from_ne_bytes(raw[24..32].try_into().unwrap()),
    }
}

fn wait_until(label: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "{label} timed out after fuzz + reset");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn guesthouse_bus_services_survive_concurrent_shm_corruption_and_reset() {
    let _panics = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED);
    let mut rng = Rng::new(seed);

    let dir = TempRunDir::new();
    let share_dir = dir.0.join("share");
    std::fs::create_dir_all(&share_dir).expect("create share dir");
    let net_cfg = NetConfig { num_queues: 1, ..NetConfig::default() };
    let guest_mac = net_cfg.mac;

    let cfg = HostConfig {
        run_dir: dir.0.clone(),
        service_mask: GH_BUS_HOST_SVC_INPUT
            | GH_BUS_HOST_SVC_STREAM
            | GH_BUS_HOST_SVC_NET
            | GH_BUS_HOST_SVC_FS
            | GH_BUS_HOST_SVC_AUDIO,
        fs: Some(FsConfig { share_path: share_dir, fsd_bin: None, ..FsConfig::default() }),
        net: Some(net_cfg),
        audio: Some(AudioConfig { enable_capture: true, ..AudioConfig::default() }),
        callbacks: HostCallbacks {
            raise_msix: RaiseMsixHandler::None,
            clock_offset: ClockOffsetHandler::None,
        },
    };
    let host = GuesthouseBusHost::create(cfg).expect("create GuesthouseBusHost with all 5 services");

    let find_slice = |svc: u32, off: Option<u64>| {
        let info = host
            .slices()
            .iter()
            .find(|s| s.service_id == svc && off.is_none_or(|o| s.bar4_offset == o))
            .expect("missing BAR 4 slice");
        Arc::new(MappedSlice::map_fd(info.fd, info.size as usize))
    };
    let in_view = find_slice(GH_BUS_SVC_INPUT, None);
    let st_view = find_slice(GH_BUS_SVC_STREAM, Some(GH_BUS_BAR4_STREAM_OFFSET));
    let vd_view = find_slice(GH_BUS_SVC_STREAM, Some(GH_BUS_BAR4_VDEC_OFFSET));
    let net_view = find_slice(GH_BUS_SVC_NET, None);
    let fs_view = find_slice(GH_BUS_SVC_FS, None);
    let aud_view = find_slice(GH_BUS_SVC_AUDIO, None);

    let sock_path = dir.0.join(GH_STREAM_AGENT_SOCK);
    let connect_client = || {
        let client = UnixStream::connect(&sock_path).expect("connect agent stream socket");
        client.set_nonblocking(true).unwrap();
        client
    };
    let mut client = connect_client();

    let net_tx_off = net_tx_ring_offset(0).unwrap() as usize;
    let net_rx_off = net_rx_ring_offset(0).unwrap() as usize;
    let net_hdr = net_view.net_hdr();
    let net_tx_hdr = net_view.hdr(net_tx_off);
    let net_rx_hdr = net_view.hdr(net_rx_off);
    let net_tx_ctrl = net_view.net_ring_ctrl(net_tx_off + GH_NET_RING_CTRL_OFF as usize);
    let net_rx_ctrl = net_view.net_ring_ctrl(net_rx_off + GH_NET_RING_CTRL_OFF as usize);
    let arena_size = net_arena_size_for_queues(1).unwrap();
    let init_tx_arena_off = net_hdr.tx_arena_off[0].load(Ordering::Acquire) as usize;
    let init_rx_arena_off = net_hdr.rx_arena_off[0].load(Ordering::Acquire) as usize;

    // Concurrent hostile guest mutating all 6 BAR 4 SHM slices (headers, rings, descriptors, payloads).
    let mut_ctrl = ShmMutatorControl::new();
    let ctrl_m = Arc::clone(&mut_ctrl);
    let in_m = Arc::clone(&in_view);
    let st_m = Arc::clone(&st_view);
    let vd_m = Arc::clone(&vd_view);
    let net_m = Arc::clone(&net_view);
    let fs_m = Arc::clone(&fs_view);
    let aud_m = Arc::clone(&aud_view);
    let mutator = thread::Builder::new()
        .name("bus-shm-mut".into())
        .spawn(move || {
            let mut mrng = Rng::new(seed ^ 0xdead_beef);
            let st_offs = [GH_STREAM_AGENT_TX_OFFSET as usize, GH_STREAM_AGENT_RX_OFFSET as usize];
            let vd_offs = [GH_STREAM_VDEC_TX_OFFSET as usize, GH_STREAM_VDEC_RX_OFFSET as usize];
            let net_offs =
                [GH_NET_HDR_OFF as usize, net_tx_off, net_rx_off, net_tx_off + GH_NET_RING_DESC_OFF as usize];
            let fs_offs = [
                0usize,
                GH_FS_CTRL_OFF as usize,
                GH_FS_REQ_RING_OFF as usize,
                GH_FS_REP_RING_OFF as usize,
                GH_FS_NOTIFY_RING_OFF as usize,
                GH_FS_REQ_RING_OFF as usize + GH_FS_RING_DESC_OFF as usize,
            ];
            let aud_offs = [
                GH_AUDIO_HDR_OFF as usize,
                GH_AUDIO_PLAYBACK_RING_OFF as usize,
                GH_AUDIO_CAPTURE_RING_OFF as usize,
            ];
            while !ctrl_m.stop.load(Ordering::Acquire) {
                if ctrl_m.paused.load(Ordering::Acquire) {
                    thread::yield_now();
                    continue;
                }
                let _guard = ctrl_m.gate.lock().unwrap();
                if ctrl_m.paused.load(Ordering::Acquire) || ctrl_m.stop.load(Ordering::Acquire) {
                    continue;
                }
                let corrupt_net_hdrs = ctrl_m.corrupt_net_hdrs.load(Ordering::Acquire);
                for _ in 0..16 {
                    let (view, off) = match mrng.range(6) {
                        0 => {
                            let off = if corrupt_net_hdrs {
                                (mrng.range(128) * 4).min(in_m.len - 4)
                            } else {
                                let base = GH_INPUT_SLICE_DESC_OFFSET as usize;
                                base + ((mrng.next() as usize) % (in_m.len - base).saturating_sub(4).max(4))
                            };
                            (&in_m, off)
                        }
                        1 => {
                            let base = mrng.pick(&st_offs);
                            let off = if mrng.bool() {
                                base + (mrng.range(128) * 4)
                            } else {
                                (mrng.next() as usize) % st_m.len.saturating_sub(4).max(4)
                            };
                            (&st_m, off)
                        }
                        2 => {
                            let base = mrng.pick(&vd_offs);
                            let off = if mrng.bool() {
                                base + (mrng.range(128) * 4)
                            } else {
                                (mrng.next() as usize) % vd_m.len.saturating_sub(4).max(4)
                            };
                            (&vd_m, off)
                        }
                        3 => {
                            let off = if corrupt_net_hdrs {
                                if mrng.bool() {
                                    mrng.pick(&net_offs) + (mrng.range(128) * 4)
                                } else {
                                    (mrng.next() as usize) % net_m.len.saturating_sub(4).max(4)
                                }
                            } else {
                                // Mutate NET arena payload bytes while leaving ring headers valid so frames reach NAT.
                                let arena = if mrng.bool() { init_tx_arena_off } else { init_rx_arena_off };
                                arena + ((mrng.next() as usize) % (arena_size as usize).saturating_sub(4))
                            };
                            (&net_m, off)
                        }
                        4 => {
                            let base = mrng.pick(&fs_offs);
                            let off = if mrng.bool() {
                                base + (mrng.range(128) * 4)
                            } else {
                                (mrng.next() as usize) % fs_m.len.saturating_sub(4).max(4)
                            };
                            (&fs_m, off)
                        }
                        _ => {
                            let base = mrng.pick(&aud_offs);
                            let off = if mrng.bool() {
                                base + (mrng.range(128) * 4)
                            } else {
                                (mrng.next() as usize) % aud_m.len.saturating_sub(4).max(4)
                            };
                            (&aud_m, off)
                        }
                    };
                    let rand_u32 = mrng.next() as u32;
                    let val = mrng.pick(&[0u32, 1, 2, 64, 4096, 0xdead_beef, u32::MAX, 1 << 20, rand_u32]);
                    view.atomic_store_u32(off, val);
                }
                drop(_guard);
                if mrng.range(4) == 0 {
                    thread::yield_now();
                }
            }
        })
        .unwrap();

    let mut drain_buf = [0u8; 256];
    let services =
        [GH_BUS_SVC_INPUT, GH_BUS_SVC_STREAM, GH_BUS_SVC_NET, GH_BUS_SVC_FS, GH_BUS_SVC_AUDIO, 0, 99];

    let mut total_net_tx_packets = 0u64;
    let mut total_net_rx_packets = 0u64;
    let mut total_input_pushed = 0u64;
    let mut net_tx_head = 0u64;
    let mut net_tx_arena_cursor = 0u32;
    let mut net_rx_tail = 0u64;
    let mut corrupt_net_hdrs = false;
    let drain_net_rx = |net_rx_tail: &mut u64| {
        let rx_head = net_rx_hdr.head.load(Ordering::Acquire);
        if rx_head > *net_rx_tail && rx_head.wrapping_sub(*net_rx_tail) <= u64::from(GH_NET_RING_ENTRIES) {
            let last_slot = ((rx_head - 1) % u64::from(GH_NET_RING_ENTRIES)) as usize;
            let last_desc =
                read_net_desc(&net_view, net_rx_off + GH_NET_RING_DESC_OFF as usize + last_slot * 32);
            if last_desc.arena_next < arena_size {
                net_rx_ctrl.arena_tail.store(last_desc.arena_next, Ordering::Release);
            }
            *net_rx_tail = rx_head;
            net_rx_hdr.tail.store(*net_rx_tail, Ordering::Release);
        }
    };

    for round in 0..rounds {
        if round % 512 == 0 {
            if round > 0 && !corrupt_net_hdrs {
                host.vm_state_change(true);
                host.doorbell_kick(GH_BUS_SVC_NET, 0, 1);
                let deadline = Instant::now() + Duration::from_millis(100);
                while net_tx_hdr.tail.load(Ordering::Acquire) < net_tx_head && Instant::now() < deadline {
                    drain_net_rx(&mut net_rx_tail);
                    thread::yield_now();
                }
                drain_net_rx(&mut net_rx_tail);
                let ep_tx = net_tx_ctrl.packets.load(Ordering::Acquire);
                assert!(
                    ep_tx <= net_tx_head,
                    "net_tx_ctrl.packets ({ep_tx}) exceeded pushed frames ({net_tx_head})"
                );
                total_net_tx_packets += ep_tx;
                total_net_rx_packets += net_rx_ctrl.packets.load(Ordering::Acquire);
            }
            mut_ctrl.pause();
            net_hdr.magic.store(NET_NOT_RESET, Ordering::Release);
            host.vm_state_change(true);
            host.reset();
            wait_until("net epoch reset heal", || {
                net_hdr.magic.load(Ordering::Acquire) == GH_NET_MAGIC
                    && net_tx_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
                    && net_rx_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
                    && net_tx_hdr.head.load(Ordering::Acquire) == 0
                    && net_tx_hdr.tail.load(Ordering::Acquire) == 0
                    && net_rx_hdr.head.load(Ordering::Acquire) == 0
                    && net_rx_hdr.tail.load(Ordering::Acquire) == 0
            });
            client = connect_client();
            net_tx_head = 0;
            net_tx_arena_cursor = 0;
            net_rx_tail = 0;
            corrupt_net_hdrs = ((round / 512) % 2) == 1;
            mut_ctrl.resume(corrupt_net_hdrs);
        }

        match rng.range(10) {
            0..=1 => {
                let off =
                    rng.pick(&[0x00u64, 0x04, 0x08, 0x10, 0x18, 0x20, 0x30, 0x38, 0x40, 0x44, 0x48, 0x4c]);
                let sz = rng.pick(&[4u32, 8]);
                if rng.bool() {
                    host.mmio_write(off, rng.next(), sz);
                } else {
                    let _ = host.mmio_read(off, sz);
                }
            }
            2..=3 => {
                if !corrupt_net_hdrs {
                    drain_net_rx(&mut net_rx_tail);
                    let tail = net_tx_hdr.tail.load(Ordering::Acquire);
                    if net_tx_head.wrapping_sub(tail) < u64::from(GH_NET_RING_ENTRIES) - 1 {
                        let frame = build_fuzz_eth_frame(&mut rng, guest_mac);
                        let align = GH_NET_ARENA_ALIGN as usize;
                        let step = ((frame.len() + align - 1) & !(align - 1)) as u32;
                        if net_tx_arena_cursor.saturating_add(frame.len() as u32) > arena_size {
                            net_tx_arena_cursor = 0;
                        }
                        let data_off = net_tx_arena_cursor;
                        let next =
                            if data_off.saturating_add(step) < arena_size { data_off + step } else { 0 };
                        net_view.write_bytes(init_tx_arena_off + data_off as usize, &frame);
                        let slot = (net_tx_head % u64::from(GH_NET_RING_ENTRIES)) as usize;
                        write_net_desc(
                            &net_view,
                            net_tx_off + GH_NET_RING_DESC_OFF as usize + slot * 32,
                            GhNetDesc {
                                data_off,
                                data_len: frame.len() as u32,
                                arena_next: next,
                                ..GhNetDesc::default()
                            },
                        );
                        net_tx_arena_cursor = next;
                        net_tx_head = net_tx_head.wrapping_add(1);
                        net_tx_hdr.head.store(net_tx_head, Ordering::Release);
                        host.doorbell_kick(GH_BUS_SVC_NET, 0, 1);
                    }
                } else {
                    let svc = rng.pick(&services);
                    let q = rng.range(16) as u32;
                    host.doorbell_kick(svc, q, rng.next());
                }
            }
            4 => {
                let svc = rng.pick(&services);
                let q = rng.range(16) as u32;
                host.doorbell_kick(svc, q, rng.next());
            }
            5 => {
                let ev = GhInputEvent {
                    kind: (rng.next() & 0xff) as u8,
                    flags: (rng.next() & 0xff) as u8,
                    pad: 0,
                    code: (rng.next() & 0xffff) as u32,
                    value: rng.next() as i32,
                    seq_or_ts: round as u32,
                };
                if let Ok(n) = host.push_input_events(&[ev]) {
                    total_input_pushed += n as u64;
                }
                if !corrupt_net_hdrs {
                    let h = in_view.hdr(0).head.load(Ordering::Acquire);
                    in_view.hdr(0).tail.store(h, Ordering::Release);
                }
            }
            6 => {
                let payload = b"FUZZ_STREAM_DATA";
                let _ = client.write(payload);
                let _ = client.read(&mut drain_buf);
            }
            7 => {
                if corrupt_net_hdrs || rng.range(16) == 0 {
                    host.vm_state_change(rng.bool());
                } else {
                    host.vm_state_change(true);
                }
            }
            8 => {
                let svc = rng.pick(&[GH_BUS_SVC_FS, GH_BUS_SVC_AUDIO, GH_BUS_SVC_STREAM]);
                host.doorbell_kick(svc, 0, rng.next());
            }
            _ => {
                let _ = host.input_guest_ready();
                let _ = host.input_active_pointer();
                if !corrupt_net_hdrs {
                    drain_net_rx(&mut net_rx_tail);
                }
            }
        }
    }

    if !corrupt_net_hdrs {
        host.vm_state_change(true);
        host.doorbell_kick(GH_BUS_SVC_NET, 0, 1);
        let deadline = Instant::now() + Duration::from_millis(100);
        while net_tx_hdr.tail.load(Ordering::Acquire) < net_tx_head && Instant::now() < deadline {
            drain_net_rx(&mut net_rx_tail);
            thread::yield_now();
        }
        drain_net_rx(&mut net_rx_tail);
        let ep_tx = net_tx_ctrl.packets.load(Ordering::Acquire);
        assert!(ep_tx <= net_tx_head, "net_tx_ctrl.packets ({ep_tx}) exceeded pushed frames ({net_tx_head})");
        total_net_tx_packets += ep_tx;
        total_net_rx_packets += net_rx_ctrl.packets.load(Ordering::Acquire);
    }

    mut_ctrl.stop();
    mutator.join().unwrap();

    let min_net_tx = (rounds / 20).max(50);
    let min_net_rx = (rounds / 200).max(10);
    let min_input = (rounds / 50).max(20);
    println!(
        "guesthouse_bus_fuzz(rounds={rounds}): net_tx={total_net_tx_packets} net_rx={total_net_rx_packets} input={total_input_pushed}"
    );
    assert!(
        total_net_tx_packets >= min_net_tx,
        "NET NAT processed only {total_net_tx_packets} valid TX packets during fuzzing (min {min_net_tx})"
    );
    assert!(
        total_net_rx_packets >= min_net_rx,
        "NET NAT produced only {total_net_rx_packets} RX reply packets during fuzzing (min {min_net_rx})"
    );
    assert!(
        total_input_pushed >= min_input,
        "InputService accepted only {total_input_pushed} events during fuzzing (min {min_input})"
    );

    // The FS worker resets by itself, and may do so after headers that were never corrupted are looked at.
    // Only a machine's reset takes this back, in the last ring it empties.
    let fs_not_hdr = fs_view.hdr(GH_FS_NOTIFY_RING_OFF as usize);
    fs_not_hdr.tail.store(FS_NOT_RESET, Ordering::Release);
    net_hdr.magic.store(NET_NOT_RESET, Ordering::Release);

    // Final reset must heal all five services cleanly after stopping hostile guest writes.
    host.vm_state_change(true);
    host.reset();
    drop(client);

    // 1. INPUT: ring header is healed and delivers a valid injected event cleanly.
    let in_hdr = in_view.hdr(0);
    assert_eq!(in_hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC, "input ring magic not restored");
    assert_eq!(in_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(in_hdr.tail.load(Ordering::Acquire), 0);
    let sentinel = GhInputEvent { kind: 2, flags: 1, pad: 0, code: 30, value: 1, seq_or_ts: 42 };
    assert_eq!(host.push_input_events(&[sentinel]).unwrap(), 1);
    assert_eq!(in_hdr.head.load(Ordering::Acquire), 1);
    let mut raw_ev = [0u8; std::mem::size_of::<GhInputEvent>()];
    in_view.read_bytes(GH_INPUT_SLICE_DESC_OFFSET as usize, &mut raw_ev);
    assert_eq!(u32::from_le_bytes(raw_ev[4..8].try_into().unwrap()), 30);

    // 2. STREAM + VDEC: ring headers are healed and pass valid packets in both directions.
    let tx_hdr = st_view.hdr(GH_STREAM_AGENT_TX_OFFSET as usize);
    let rx_hdr = st_view.hdr(GH_STREAM_AGENT_RX_OFFSET as usize);
    assert_eq!(tx_hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC, "stream TX magic not restored");
    assert_eq!(rx_hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC, "stream RX magic not restored");
    assert_eq!(tx_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(
        vd_view.hdr(GH_STREAM_VDEC_TX_OFFSET as usize).magic.load(Ordering::Acquire),
        GH_BUS_RING_MAGIC,
        "vdec TX magic not restored"
    );
    assert_eq!(
        vd_view.hdr(GH_STREAM_VDEC_RX_OFFSET as usize).magic.load(Ordering::Acquire),
        GH_BUS_RING_MAGIC,
        "vdec RX magic not restored"
    );

    let h2g = b"HOST_TO_GUEST_OK";
    let mut client = UnixStream::connect(&sock_path).expect("reconnect agent stream socket after reset");
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    client.set_write_timeout(Some(TIMEOUT)).unwrap();
    client.write_all(h2g).unwrap();
    let rx_data_off = GH_STREAM_AGENT_RX_OFFSET as usize + GH_STREAM_RING_DATA_OFFSET as usize;
    let mut got_h2g = vec![0u8; h2g.len()];
    // A client of the last rounds may have waited to be taken when the reset came. What it wrote goes first then.
    wait_until("stream host->guest", || {
        let head = rx_hdr.head.load(Ordering::Acquire) as usize;
        assert!(head <= GH_STREAM_AGENT_RX_DATA_SIZE as usize, "stream RX head {head} not reset");
        let Some(at) = head.checked_sub(h2g.len()) else { return false };
        st_view.read_bytes(rx_data_off + at, &mut got_h2g);
        got_h2g == h2g
    });

    let g2h = b"GUEST_TO_HOST_OK";
    let tx_data_off = GH_STREAM_AGENT_TX_OFFSET as usize + GH_STREAM_RING_DATA_OFFSET as usize;
    assert!(g2h.len() <= GH_STREAM_AGENT_TX_DATA_SIZE as usize);
    st_view.write_bytes(tx_data_off, g2h);
    tx_hdr.head.store(g2h.len() as u64, Ordering::Release);
    host.doorbell_kick(GH_BUS_SVC_STREAM, 0, 1);
    let mut got_g2h = vec![0u8; g2h.len()];
    client.read_exact(&mut got_g2h).expect("stream guest->host packet did not arrive after reset");
    assert_eq!(&got_g2h, g2h, "stream guest->host bytes corrupted after reset");

    // 3. NET: header and rings heal across async reset, and ARP request -> ARP reply succeeds.
    let net_tx_off = net_tx_ring_offset(0).unwrap() as usize;
    let net_rx_off = net_rx_ring_offset(0).unwrap() as usize;
    let net_hdr = net_view.net_hdr();
    let net_tx_hdr = net_view.hdr(net_tx_off);
    let net_rx_hdr = net_view.hdr(net_rx_off);
    wait_until("net reset heal", || {
        net_hdr.magic.load(Ordering::Acquire) == GH_NET_MAGIC
            && net_tx_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
            && net_rx_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
            && net_tx_hdr.head.load(Ordering::Acquire) == 0
            && net_tx_hdr.tail.load(Ordering::Acquire) == 0
            && net_rx_hdr.head.load(Ordering::Acquire) == 0
            && net_rx_hdr.tail.load(Ordering::Acquire) == 0
    });
    assert_eq!(net_hdr.num_queues.load(Ordering::Acquire), 1);
    assert_eq!(net_hdr.tx_arena_size.load(Ordering::Acquire), net_arena_size_for_queues(1).unwrap());
    let tx_arena_off = net_hdr.tx_arena_off[0].load(Ordering::Acquire) as usize;
    let rx_arena_off = net_hdr.rx_arena_off[0].load(Ordering::Acquire) as usize;

    let arp_req = build_arp_request(guest_mac);
    net_view.write_bytes(tx_arena_off, &arp_req);
    write_net_desc(
        &net_view,
        net_tx_off + GH_NET_RING_DESC_OFF as usize,
        GhNetDesc { data_off: 0, data_len: arp_req.len() as u32, arena_next: 64, ..GhNetDesc::default() },
    );
    net_tx_hdr.head.store(1, Ordering::Release);
    host.doorbell_kick(GH_BUS_SVC_NET, 0, 1);
    wait_until("net ARP reply", || net_rx_hdr.head.load(Ordering::Acquire) >= 1);
    let rx_desc = read_net_desc(&net_view, net_rx_off + GH_NET_RING_DESC_OFF as usize);
    assert!(rx_desc.data_len >= 42, "short ARP reply len={}", rx_desc.data_len);
    let mut arp_rep = vec![0u8; rx_desc.data_len as usize];
    net_view.read_bytes(rx_arena_off + rx_desc.data_off as usize, &mut arp_rep);
    assert_eq!(&arp_rep[12..14], &0x0806u16.to_be_bytes(), "expected ARP ethertype after reset");
    assert_eq!(&arp_rep[20..22], &2u16.to_be_bytes(), "expected ARP reply opcode after reset");
    assert_eq!(&arp_rep[28..32], &[10, 0, 2, 2], "expected gateway IP in ARP reply");

    // 4. FS: control header and ring headers heal across async reset; dry-mode request yields -ENODEV.
    let fs_ctrl = fs_view.fs_ctrl();
    let fs_req_hdr = fs_view.hdr(GH_FS_REQ_RING_OFF as usize);
    let fs_rep_hdr = fs_view.hdr(GH_FS_REP_RING_OFF as usize);
    wait_until("fs reset heal", || {
        fs_not_hdr.tail.load(Ordering::Acquire) != FS_NOT_RESET
            && fs_ctrl.magic.load(Ordering::Acquire) == GH_FS_CTRL_MAGIC
            && fs_req_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
            && fs_rep_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
            && fs_not_hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
            && fs_req_hdr.capacity.load(Ordering::Acquire) == GH_FS_RING_CAPACITY
    });
    let req_tail = fs_req_hdr.tail.load(Ordering::Acquire);
    let rep_head_before = fs_rep_hdr.head.load(Ordering::Acquire);
    fs_req_hdr.head.store(req_tail, Ordering::Release);
    fs_rep_hdr.tail.store(rep_head_before, Ordering::Release);
    let req_slot_off = GH_FS_REQ_RING_OFF as usize
        + GH_FS_RING_DESC_OFF as usize
        + ((req_tail % u64::from(GH_FS_RING_CAPACITY)) as usize) * 32;
    write_fs_req_desc(
        &fs_view,
        req_slot_off,
        GhFsReqDesc { token: 0x55aa, len: 40, slot: 0, ..GhFsReqDesc::default() },
    );
    fs_req_hdr.head.store(req_tail.wrapping_add(1), Ordering::Release);
    host.doorbell_kick(GH_BUS_SVC_FS, GH_FS_QUEUE_REQ, 1);
    wait_until("fs dry-mode ENODEV reply", || fs_rep_hdr.head.load(Ordering::Acquire) != rep_head_before);
    let rep_slot_off = GH_FS_REP_RING_OFF as usize
        + GH_FS_RING_DESC_OFF as usize
        + ((rep_head_before % u64::from(GH_FS_RING_CAPACITY)) as usize) * 32;
    let rep = read_fs_rep_desc(&fs_view, rep_slot_off);
    assert_eq!(rep.token, 0x55aa, "FS reply token mismatch after fuzz + reset");
    assert_eq!(rep.error, LINUX_ENODEV, "FS dry-mode expected -ENODEV after fuzz + reset");

    // 5. AUDIO: header and ring headers heal across reset, and playback consumes fresh PCM frames.
    let aud_hdr = aud_view.audio_hdr();
    let pb_hdr = aud_view.hdr(GH_AUDIO_PLAYBACK_RING_OFF as usize);
    let cap_hdr = aud_view.hdr(GH_AUDIO_CAPTURE_RING_OFF as usize);
    assert_eq!(aud_hdr.magic.load(Ordering::Acquire), GH_AUDIO_MAGIC, "audio header magic not restored");
    assert_eq!(aud_hdr.playback_ring_off.load(Ordering::Acquire), GH_AUDIO_PLAYBACK_RING_OFF);
    assert_eq!(aud_hdr.capture_ring_off.load(Ordering::Acquire), GH_AUDIO_CAPTURE_RING_OFF);
    assert_eq!(aud_hdr.playback_active.load(Ordering::Acquire), 0);
    assert_eq!(aud_hdr.capture_active.load(Ordering::Acquire), 0);
    assert_eq!(pb_hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC, "audio PB magic not restored");
    assert_eq!(pb_hdr.capacity.load(Ordering::Acquire), GH_AUDIO_PLAYBACK_RING_CAP);
    assert_eq!(pb_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(pb_hdr.tail.load(Ordering::Acquire), 0);
    assert_eq!(cap_hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC, "audio CAP magic not restored");
    assert_eq!(cap_hdr.capacity.load(Ordering::Acquire), GH_AUDIO_CAPTURE_RING_CAP);
    assert_eq!(cap_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(cap_hdr.tail.load(Ordering::Acquire), 0);

    let before_frames = aud_hdr.playback_frames_consumed.load(Ordering::Acquire);
    let pcm = vec![0x33u8; 4096];
    aud_view.write_bytes((GH_AUDIO_PLAYBACK_RING_OFF + GH_AUDIO_RING_DATA_OFF) as usize, &pcm);
    pb_hdr.head.store(pcm.len() as u64, Ordering::Release);
    aud_hdr.playback_active.store(1, Ordering::Release);
    host.doorbell_kick(GH_BUS_SVC_AUDIO, GH_AUDIO_QUEUE_PLAYBACK, 1);
    wait_until("audio playback consumption", || {
        aud_hdr.playback_frames_consumed.load(Ordering::Acquire) > before_frames
            && pb_hdr.tail.load(Ordering::Acquire) > 0
    });

    drop(in_view);
    drop(st_view);
    drop(vd_view);
    drop(net_view);
    drop(fs_view);
    drop(aud_view);
    drop(host);
}
