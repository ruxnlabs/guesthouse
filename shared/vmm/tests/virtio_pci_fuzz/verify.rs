// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Post-reset functional checks for VirtIO PCI devices after randomized stress testing.

use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixDatagram;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::time::Instant;

use guesthouse_vmm::layout::{RAM_BASE, host_page_size};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::bus::{PciBdf, PciBus};
use guesthouse_vmm::virtio::{BlockBackend, RamSwapBackend, VIRTIO_F_VERSION_1, VirtioBlkDevice};

use crate::{QueueLayout, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VirtioHarness, WORKER_TIMEOUT};

/// Wraps a [`RamSwapBackend`] and injects `ENOSPC`/`EIO` failures on demand to exercise
/// `VirtioBlkDevice` error paths during fuzzing and post-reset checks.
pub(crate) struct FaultyBlockBackend {
    inner: Arc<RamSwapBackend>,
    /// `0` = normal, `1` = intermittent errors every 5th op, `2` = fail every op with `ENOSPC`.
    mode: AtomicU8,
    pub(crate) ops: AtomicU64,
    pub(crate) errors_injected: AtomicU64,
}

impl FaultyBlockBackend {
    pub(crate) fn new(inner: Arc<RamSwapBackend>) -> Self {
        Self { inner, mode: AtomicU8::new(0), ops: AtomicU64::new(0), errors_injected: AtomicU64::new(0) }
    }

    pub(crate) fn set_mode(&self, mode: u8) {
        self.mode.store(mode, Ordering::Release);
    }

    fn maybe_fail(&self) -> io::Result<()> {
        match self.mode.load(Ordering::Acquire) {
            0 => Ok(()),
            2 => {
                self.errors_injected.fetch_add(1, Ordering::Relaxed);
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
            _ => {
                let n = self.ops.fetch_add(1, Ordering::Relaxed);
                if n.is_multiple_of(5) {
                    self.errors_injected.fetch_add(1, Ordering::Relaxed);
                    let errno = if (n / 5).is_multiple_of(2) { libc::ENOSPC } else { libc::EIO };
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl BlockBackend for FaultyBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.inner.capacity_bytes()
    }
    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
    fn physical_block_size(&self) -> u32 {
        self.inner.physical_block_size()
    }
    fn discard_granularity(&self) -> u32 {
        self.inner.discard_granularity()
    }
    fn writeback(&self) -> bool {
        self.inner.writeback()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn serial(&self) -> &str {
        self.inner.serial()
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        self.maybe_fail()?;
        // SAFETY: forwarded directly to `RamSwapBackend` with caller's invariants.
        unsafe { self.inner.readv(offset, slices) }
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.maybe_fail()?;
        // SAFETY: forwarded directly to `RamSwapBackend` with caller's invariants.
        unsafe { self.inner.writev(offset, slices) }
    }
    fn flush(&self) -> io::Result<()> {
        self.maybe_fail()?;
        self.inner.flush()
    }
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.maybe_fail()?;
        self.inner.discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        self.maybe_fail()?;
        self.inner.write_zeroes(offset, len, unmap)
    }
}

pub(crate) fn verify_virtio_blk_after_reset(
    blk_h: &VirtioHarness,
    blk_backend: &FaultyBlockBackend,
    mem: &GuestMemory,
) {
    let mut blk_q0 = QueueLayout::new(RAM_BASE + 0x4000, 16);
    blk_h.activate(VIRTIO_F_VERSION_1 | (1 << 9) | (1 << 13) | (1 << 14), &[(0, &blk_q0)]);
    let blk_hdr = RAM_BASE + 0x1_1000;
    let blk_data = RAM_BASE + 0x1_2000;
    let blk_sts = RAM_BASE + 0x1_3000;
    let mut next_used = 0u16;

    let mut run_blk = |q: &mut QueueLayout, head: u16, label: &str| -> u8 {
        mem.write_bytes(blk_sts, &[0xff]).unwrap();
        q.push_head(mem, head);
        blk_h.notify(0);
        next_used += 1;
        q.wait_used(mem, next_used);
        blk_h.assert_irq_raised(label);
        let mut s = [0xffu8; 1];
        mem.read_bytes(blk_sts, &mut s).unwrap();
        s[0]
    };

    // 1. Sector 0 may have been validly overwritten during fuzzing; compare against the backend.
    blk_backend.set_mode(0);
    blk_h.clear_irq();
    mem.write_bytes(blk_hdr, &[0u8; 16]).unwrap(); // type=0 (IN), sector=0
    mem.write_bytes(blk_data, &[0u8; 512]).unwrap();
    blk_q0.write_desc(mem, 0, blk_hdr, 16, VRING_DESC_F_NEXT, 1);
    blk_q0.write_desc(mem, 1, blk_data, 512, VRING_DESC_F_NEXT | VRING_DESC_F_WRITE, 2);
    blk_q0.write_desc(mem, 2, blk_sts, 1, VRING_DESC_F_WRITE, 0);
    assert_eq!(run_blk(&mut blk_q0, 0, "blk rd0"), 0);
    let mut got_blk = [0u8; 512];
    mem.read_bytes(blk_data, &mut got_blk).unwrap();
    let mut expected = [0u8; 512];
    // SAFETY: `expected` stays valid and writable for the synchronous read.
    unsafe { blk_backend.readv(0, &mut [(expected.as_mut_ptr(), expected.len())]).unwrap() };
    assert_eq!(got_blk, expected, "virtio-blk sector 0 mismatch against backend after fuzz + reset");

    // 2. Backend write error (ENOSPC) must return IOERR and still raise a completion interrupt.
    blk_backend.set_mode(2);
    let mut req_hdr = [0u8; 16];
    req_hdr[0..4].copy_from_slice(&1u32.to_le_bytes()); // type=1 (OUT)
    req_hdr[8..16].copy_from_slice(&1u64.to_le_bytes()); // sector=1
    let mut marker = [0xa5u8; 512];
    marker[0..16].copy_from_slice(b"VIRTIO_BLK_OK!!!");
    mem.write_bytes(blk_hdr, &req_hdr).unwrap();
    mem.write_bytes(blk_data, &marker).unwrap();
    blk_q0.write_desc(mem, 3, blk_hdr, 16, VRING_DESC_F_NEXT, 4);
    blk_q0.write_desc(mem, 4, blk_data, 512, VRING_DESC_F_NEXT, 5);
    blk_q0.write_desc(mem, 5, blk_sts, 1, VRING_DESC_F_WRITE, 0);
    assert_eq!(run_blk(&mut blk_q0, 3, "blk wr-err"), 1);
    blk_backend.set_mode(0);

    // 3. Clean WRITE + READ roundtrip on sector 1 with interrupts.
    assert_eq!(run_blk(&mut blk_q0, 3, "blk wr1"), 0);

    req_hdr[0..4].copy_from_slice(&0u32.to_le_bytes()); // type=0 (IN)
    mem.write_bytes(blk_hdr, &req_hdr).unwrap();
    mem.write_bytes(blk_data, &[0u8; 512]).unwrap();
    blk_q0.write_desc(mem, 6, blk_hdr, 16, VRING_DESC_F_NEXT, 7);
    blk_q0.write_desc(mem, 7, blk_data, 512, VRING_DESC_F_NEXT | VRING_DESC_F_WRITE, 8);
    blk_q0.write_desc(mem, 8, blk_sts, 1, VRING_DESC_F_WRITE, 0);
    assert_eq!(run_blk(&mut blk_q0, 6, "blk rd1"), 0);
    mem.read_bytes(blk_data, &mut got_blk).unwrap();
    assert_eq!(got_blk, marker, "virtio-blk sector 1 roundtrip mismatch after fuzz + reset");

    // 4. Malformed QD=1 DISCARD (non-16B segment payload -> synchronous completion) MUST raise IRQ.
    let mut bad_discard_hdr = [0u8; 16];
    bad_discard_hdr[0..4].copy_from_slice(&11u32.to_le_bytes()); // VIRTIO_BLK_T_DISCARD
    mem.write_bytes(blk_hdr, &bad_discard_hdr).unwrap();
    mem.write_bytes(blk_data, &[0u8; 16]).unwrap();
    blk_q0.write_desc(mem, 9, blk_hdr, 16, VRING_DESC_F_NEXT, 10);
    blk_q0.write_desc(mem, 10, blk_data, 5, VRING_DESC_F_NEXT, 11);
    blk_q0.write_desc(mem, 11, blk_sts, 1, VRING_DESC_F_WRITE, 0);
    assert_ne!(run_blk(&mut blk_q0, 9, "blk bad-discard"), 0);

    // 5. Valid WRITE_ZEROES on sector 1 zeros the sector and raises IRQ.
    let mut wz_hdr = [0u8; 16];
    wz_hdr[0..4].copy_from_slice(&13u32.to_le_bytes()); // VIRTIO_BLK_T_WRITE_ZEROES
    let mut seg = [0u8; 16];
    seg[0..8].copy_from_slice(&1u64.to_le_bytes()); // sector 1
    seg[8..12].copy_from_slice(&1u32.to_le_bytes()); // 1 sector
    mem.write_bytes(blk_hdr, &wz_hdr).unwrap();
    mem.write_bytes(blk_data, &seg).unwrap();
    blk_q0.write_desc(mem, 12, blk_hdr, 16, VRING_DESC_F_NEXT, 13);
    blk_q0.write_desc(mem, 13, blk_data, 16, VRING_DESC_F_NEXT, 14);
    blk_q0.write_desc(mem, 14, blk_sts, 1, VRING_DESC_F_WRITE, 0);
    assert_eq!(run_blk(&mut blk_q0, 12, "blk write-zeroes"), 0);
    // SAFETY: `expected` stays valid and writable for the synchronous read.
    unsafe { blk_backend.readv(512, &mut [(expected.as_mut_ptr(), expected.len())]).unwrap() };
    assert_eq!(expected, [0u8; 512], "sector 1 was not zeroed by WRITE_ZEROES");

    // 6. Valid DISCARD on sector 1 succeeds and raises IRQ.
    mem.write_bytes(blk_hdr, &bad_discard_hdr).unwrap(); // VIRTIO_BLK_T_DISCARD
    assert_eq!(run_blk(&mut blk_q0, 12, "blk discard"), 0);
}

#[cfg(target_os = "linux")]
pub(crate) fn verify_helper_net_after_reset(net_h: &VirtioHarness, lan: &UnixDatagram, mem: &GuestMemory) {
    let mut rx_q = QueueLayout::new(RAM_BASE + 0xa000, 16);
    let mut tx_q = QueueLayout::new(RAM_BASE + 0xb000, 16);
    net_h.activate(VIRTIO_F_VERSION_1 | (1 << 5) | (1 << 16), &[(0, &rx_q), (1, &tx_q)]);
    net_h.clear_irq();

    // Drain any frames left over on the tap peer from the fuzz phase.
    let mut drain = [0u8; 2048];
    while lan.recv(&mut drain).is_ok() {}

    // Guest -> host TX roundtrip.
    let tx_buf = RAM_BASE + 0x1_6000;
    let mut tx_frame = [0u8; 12 + 60];
    tx_frame[12..28].copy_from_slice(b"VIRTIO_NET_TX_OK");
    mem.write_bytes(tx_buf, &tx_frame).unwrap();
    tx_q.write_desc(mem, 0, tx_buf, tx_frame.len() as u32, 0, 0);
    tx_q.push_head(mem, 0);
    net_h.notify(1);
    tx_q.wait_used(mem, 1);
    net_h.assert_irq_raised("virtio-net TX");

    lan.set_nonblocking(false).unwrap();
    lan.set_read_timeout(Some(WORKER_TIMEOUT)).unwrap();
    let deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        let n = lan.recv(&mut drain).expect("virtio-net TX frame missing on tap peer");
        if drain[..n] == tx_frame[12..] {
            break;
        }
        assert!(Instant::now() < deadline, "did not observe post-reset TX frame on tap peer");
    }

    // Host -> guest RX roundtrip.
    let rx_buf = RAM_BASE + 0x1_7000;
    mem.write_bytes(rx_buf, &[0u8; 256]).unwrap();
    rx_q.write_desc(mem, 0, rx_buf, 256, VRING_DESC_F_WRITE, 0);
    rx_q.push_head(mem, 0);
    net_h.notify(0);

    let mut inbound = [0x33u8; 64];
    inbound[0..16].copy_from_slice(b"VIRTIO_NET_RX_OK");
    lan.send(&inbound).unwrap();
    let (_, rx_len) = rx_q.wait_used(mem, 1);
    net_h.assert_irq_raised("virtio-net RX");
    assert_eq!(rx_len as usize, 12 + inbound.len(), "unexpected virtio-net RX length");
    let mut got_rx = [0u8; 64];
    mem.read_bytes(rx_buf + 12, &mut got_rx).unwrap();
    assert_eq!(got_rx, inbound, "virtio-net RX frame mismatch after fuzz + reset");
}

pub(crate) fn verify_virtio_serial_after_reset(
    serial_h: &VirtioHarness,
    sock_path: &Path,
    mem: &GuestMemory,
) {
    let mut q2 = QueueLayout::new(RAM_BASE + 0x6000, 16); // control RX (device -> guest)
    let mut q3 = QueueLayout::new(RAM_BASE + 0x7000, 16); // control TX (guest -> device)
    let mut q4 = QueueLayout::new(RAM_BASE + 0x8000, 16); // port 1 RX (host -> guest)
    let mut q5 = QueueLayout::new(RAM_BASE + 0x9000, 16); // port 1 TX (guest -> host)
    for q in [&mut q2, &mut q3, &mut q4, &mut q5] {
        q.clear(mem);
    }
    serial_h.activate(VIRTIO_F_VERSION_1 | (1 << 1), &[(2, &q2), (3, &q3), (4, &q4), (5, &q5)]);
    serial_h.clear_irq();

    // Offer control RX buffers so the device can announce PORT_ADD / PORT_NAME / PORT_OPEN.
    let ctrl_rx_buf = RAM_BASE + 0x1_5000;
    for i in 0..8u16 {
        q2.write_desc(mem, i, ctrl_rx_buf + u64::from(i) * 64, 64, VRING_DESC_F_WRITE, 0);
        q2.push_head(mem, i);
    }
    serial_h.notify(2);

    // Send DEVICE_READY, PORT_READY(1), and PORT_OPEN(1) on control TX queue 3.
    let ctrl_tx_buf = RAM_BASE + 0x1_5400;
    let msgs: [[u8; 8]; 3] = [
        [0, 0, 0, 0, 0, 0, 1, 0], // port 0, DEVICE_READY=0, value=1
        [1, 0, 0, 0, 3, 0, 1, 0], // port 1, PORT_READY=3, value=1
        [1, 0, 0, 0, 6, 0, 1, 0], // port 1, PORT_OPEN=6, value=1
    ];
    for (i, msg) in msgs.iter().enumerate() {
        let addr = ctrl_tx_buf + (i as u64) * 16;
        mem.write_bytes(addr, msg).unwrap();
        q3.write_desc(mem, i as u16, addr, 8, 0, 0);
        q3.push_head(mem, i as u16);
    }
    serial_h.notify(3);
    q3.wait_used(mem, 3);

    // Connect a host Unix-socket client and verify bidirectional RX and TX roundtrip.
    let mut client = UnixStream::connect(sock_path).expect("virtio-serial host client connect after reset");
    client.set_read_timeout(Some(WORKER_TIMEOUT)).unwrap();
    client.set_write_timeout(Some(WORKER_TIMEOUT)).unwrap();

    // Host -> guest RX.
    let rx_buf = RAM_BASE + 0x1_5800;
    mem.write_bytes(rx_buf, &[0u8; 64]).unwrap();
    q4.write_desc(mem, 0, rx_buf, 64, VRING_DESC_F_WRITE, 0);
    q4.push_head(mem, 0);
    serial_h.notify(4);
    serial_h.clear_irq();
    let host_msg = b"SERIAL_HOST_TO_GUEST!";
    client.write_all(host_msg).unwrap();
    let (_, rx_len) = q4.wait_used(mem, 1);
    serial_h.assert_irq_raised("virtio-serial RX");
    assert_eq!(rx_len as usize, host_msg.len(), "virtio-serial RX byte count mismatch");
    let mut got_guest = vec![0u8; host_msg.len()];
    mem.read_bytes(rx_buf, &mut got_guest).unwrap();
    assert_eq!(&got_guest, host_msg, "virtio-serial host->guest payload mismatch after reset");

    // Guest -> host TX.
    let tx_buf = RAM_BASE + 0x1_5c00;
    let guest_msg = b"SERIAL_GUEST_TO_HOST!";
    mem.write_bytes(tx_buf, guest_msg).unwrap();
    q5.write_desc(mem, 0, tx_buf, guest_msg.len() as u32, 0, 0);
    q5.push_head(mem, 0);
    serial_h.clear_irq();
    serial_h.notify(5);
    q5.wait_used(mem, 1);
    serial_h.assert_irq_raised("virtio-serial TX");
    let mut got_host = vec![0u8; guest_msg.len()];
    client.read_exact(&mut got_host).unwrap();
    assert_eq!(&got_host, guest_msg, "virtio-serial guest->host payload mismatch after reset");
}

#[cfg(target_os = "macos")]
pub(crate) fn verify_virtio_net_arp_after_reset(net_h: &VirtioHarness, mem: &GuestMemory) {
    let mut rx_q = QueueLayout::new(RAM_BASE + 0xa000, 16);
    let mut tx_q = QueueLayout::new(RAM_BASE + 0xb000, 16);
    net_h.activate(VIRTIO_F_VERSION_1 | (1 << 5) | (1 << 16), &[(0, &rx_q), (1, &tx_q)]);
    net_h.clear_irq();

    let rx_buf = RAM_BASE + 0x1_7000;
    mem.write_bytes(rx_buf, &[0u8; 256]).unwrap();
    rx_q.write_desc(mem, 0, rx_buf, 256, VRING_DESC_F_WRITE, 0);
    rx_q.push_head(mem, 0);
    net_h.notify(0);

    // ARP request: guest 10.0.2.15 asking for gateway 10.0.2.2.
    let mut arp = [0u8; 12 + 42];
    let f = &mut arp[12..];
    f[0..6].copy_from_slice(&[0xff; 6]);
    f[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    f[14..16].copy_from_slice(&1u16.to_be_bytes());
    f[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
    f[18] = 6;
    f[19] = 4;
    f[20..22].copy_from_slice(&1u16.to_be_bytes());
    f[22..28].copy_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    f[28..32].copy_from_slice(&[10, 0, 2, 15]);
    f[38..42].copy_from_slice(&[10, 0, 2, 2]);

    let tx_buf = RAM_BASE + 0x1_6000;
    mem.write_bytes(tx_buf, &arp).unwrap();
    tx_q.write_desc(mem, 0, tx_buf, arp.len() as u32, 0, 0);
    tx_q.push_head(mem, 0);
    net_h.notify(1);
    tx_q.wait_used(mem, 1);
    let (_, rx_len) = rx_q.wait_used(mem, 1);
    net_h.assert_irq_raised("virtio-net ARP");
    assert!(rx_len as usize >= 12 + 42, "expected ARP reply after fuzz + reset");
}

#[test]
fn virtio_blk_post_reset_check_accepts_valid_writes_to_sector_zero() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let hp = host_page_size();
    let ram_size = 64 * hp.max(4096);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    let bus = Arc::new(PciBus::new());
    let raw_blk_backend = Arc::new(RamSwapBackend::new(256 << 10).unwrap());
    let mut sector0 = [0u8; 512];
    sector0[0..16].copy_from_slice(b"VIRTIO_BLK_FUZZ!");
    // SAFETY: `sector0` stays valid during the synchronous write.
    unsafe { raw_blk_backend.writev(0, &[(sector0.as_ptr(), sector0.len())]).unwrap() };
    let blk_backend = Arc::new(FaultyBlockBackend::new(raw_blk_backend));
    let blk = Arc::new(VirtioBlkDevice::new(Arc::clone(&blk_backend) as Arc<dyn BlockBackend>, 2));
    let blk_h = VirtioHarness::attach(&bus, PciBdf::new(0, 2, 0), blk, &mem);
    // A valid guest write to sector 0 during fuzzing updates the backend legitimately.
    let mut q0 = QueueLayout::new(RAM_BASE + 0x4000, 16);
    blk_h.activate(VIRTIO_F_VERSION_1, &[(0, &q0)]);
    let hdr = RAM_BASE + 0x1_1000;
    let data = RAM_BASE + 0x1_2000;
    let sts = RAM_BASE + 0x1_3000;
    let mut req_hdr = [0u8; 16];
    req_hdr[0..4].copy_from_slice(&1u32.to_le_bytes()); // VIRTIO_BLK_T_OUT, sector 0
    mem.write_bytes(hdr, &req_hdr).unwrap();
    let mut overwritten = [0x5au8; 512];
    overwritten[0..16].copy_from_slice(b"FUZZ_OVERWROTE_0");
    mem.write_bytes(data, &overwritten).unwrap();
    mem.write_bytes(sts, &[0xff]).unwrap();
    q0.write_desc(&mem, 0, hdr, 16, VRING_DESC_F_NEXT, 1);
    q0.write_desc(&mem, 1, data, 512, VRING_DESC_F_NEXT, 2);
    q0.write_desc(&mem, 2, sts, 1, VRING_DESC_F_WRITE, 0);
    q0.push_head(&mem, 0);
    blk_h.notify(0);
    q0.wait_used(&mem, 1);
    let mut write_sts = [0xffu8; 1];
    mem.read_bytes(sts, &mut write_sts).unwrap();
    assert_eq!(write_sts[0], 0);

    bus.reset_all();
    blk_h.reenable_pci();
    mem.write_bytes(RAM_BASE, &vec![0u8; 0x2_0000.min(ram_size)]).unwrap();
    verify_virtio_blk_after_reset(&blk_h, &blk_backend, &mem);
    bus.reset_all();
}
