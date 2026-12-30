// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native Rust `pvg-fwd` PCIe graphics & Kosmodrom transport device (`00:10.0`) speaking the
//! exact 32-byte wire protocol of `guesthouse-pvg-host`, `pvg.ko`, and `kosmfb.rom`.

mod kosm;
mod proto;
mod transport;

use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use proto::*;
use transport::{PvgFwdShared, ReplyState, create_io_poller, pvg_fwd_io_loop, recv_msg_exact, send_msg_raw};

use crate::layout::INTID_PCIE_INTA;
use crate::mem::GuestMemory;
use crate::os::{create_nonblocking_pipe, disable_sigpipe, verify_peer_euid, wake_raw_fd};
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice};
use crate::pci::msi::{MSI_CAP_SIZE, MsiState};
use crate::traits::{IrqSink, Stage2Mapper};

/// Default bounded timeout for synchronous `pvg-fwd` helper RPCs and socket writes.
pub const PVG_FWD_RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Resume holds every vCPU parked until the clock has been published.
const CLOCK_ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// PCI Class `0x038000` (`PCI_CLASS_DISPLAY_OTHER`).
const PCI_CLASS_DISPLAY_OTHER: u32 = 0x03_80_00;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
const MSI_CAP_OFFSET: u16 = 0x40;

const PVG_FWD_MOST_BAR_BYTES: u64 = 16 * 1024 * 1024;
const PVG_FWD_KOSM_REGS: usize = 0x48 / 8;
const PVG_FWD_KOSM_MAGIC: u32 = 0x3152_4b4b; // "KKR1" (kosm_device_page.magic)
const PVG_FWD_KOSM_HELPER_STATE_OFF: u64 = 12;
const PVG_FWD_KOSM_HELPER_GONE: u32 = 2;
const PVG_FWD_KOSM_SLEEPING_OFF: u64 = 128; // kosm_device_page.helper_sleeping

struct PvgFwdRegs {
    kosm_reg: [u64; PVG_FWD_KOSM_REGS],
    kosm_status: u32,
    fb_mode: u32,
    fb_on: u32,
    fb_select: u32,
    fb_page: u32,
    fb_length: u32,
    fb_depth: u32,
    fb_shown: bool,
    hostmem_gpa: u64,
    mapped_bar2_ipa: Option<u64>,
}

/// Native Rust `pvg-fwd` PCIe device (`00:10.0`) bridging guest Kosmodrom / PVG registers,
/// BAR 2 shared hostmem, early UEFI GOP framebuffer, and `kosmfb.rom` to `guesthouse-pvg-host`.
pub struct PvgFwdPci {
    bdf: PciBdf,
    kosm_only: bool,
    header: [u8; 64],
    bars: Vec<BarDef>,
    rom: Vec<u8>,
    rom_size: u32,
    stream: UnixStream,
    clock_ack: bool,
    doorbell_write: Option<OwnedFd>,
    hostmem: Option<GuestMemory>,
    hostmem_size: u64,
    stage2: Arc<dyn Stage2Mapper>,
    clock_offset: ClockOffsetFn,
    regs: Mutex<PvgFwdRegs>,
    /// Held from the change or read of `hostmem_gpa` through enqueueing it,
    /// so the last address on the wire is current. Taken before `regs` and `shared.tx`.
    hostmem_gpa_order: Mutex<()>,
    shared: Arc<PvgFwdShared>,
    rpc_timeout: Duration,
    wake_write: OwnedFd,
    io_thread: Option<JoinHandle<()>>,
    defer_socket_close: AtomicBool,
}

impl PvgFwdPci {
    /// Connect to `guesthouse-pvg-host` at `config.socket_path` (with short retry/backoff while
    /// the helper starts up), verify peer UID, and complete the initial
    /// `HELLO` / `RANGE` / `READY` / `DOORBELL` / `HOSTMEM` / `CLOCK` handshake.
    pub fn connect(
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
    ) -> io::Result<Self> {
        let start = Instant::now();
        let stream = loop {
            match UnixStream::connect(&config.socket_path) {
                Ok(s) => break s,
                Err(err)
                    if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                        && start.elapsed() < config.connect_timeout =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        };
        // Authenticate peer UID strictly BEFORE sending Guest RAM / hostmem FDs over SCM_RIGHTS.
        verify_peer_euid(stream.as_raw_fd())?;
        Self::from_stream_with_rpc_timeout(
            stream,
            config,
            mem,
            irq_sink,
            stage2,
            clock_offset,
            PVG_FWD_RPC_TIMEOUT,
        )
    }

    /// Perform the `pvg-fwd` protocol handshake over an already-connected [`UnixStream`]
    /// (also used by unit tests with `UnixStream::pair()`).
    pub fn from_stream(
        stream: UnixStream,
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
    ) -> io::Result<Self> {
        Self::from_stream_with_rpc_timeout(
            stream,
            config,
            mem,
            irq_sink,
            stage2,
            clock_offset,
            PVG_FWD_RPC_TIMEOUT,
        )
    }

    /// Perform the `pvg-fwd` protocol handshake over an already-connected [`UnixStream`] using
    /// an explicit bounded timeout for handshake I/O, socket writes, and synchronous RPCs.
    pub fn from_stream_with_rpc_timeout(
        mut stream: UnixStream,
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
        rpc_timeout: Duration,
    ) -> io::Result<Self> {
        let mut hostmem_size = config.hostmem_size;
        if hostmem_size != 0 {
            if !config.kosm_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "pvg-fwd: hostmem_size requires kosm_only",
                ));
            }
            if !hostmem_size.is_power_of_two()
                || !(PVG_FWD_HOSTMEM_MIN..=PVG_FWD_HOSTMEM_MAX).contains(&hostmem_size)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "pvg-fwd: hostmem_size 0x{hostmem_size:x} must be a power of 2 in 256 MiB..=16 GiB"
                    ),
                ));
            }
        }

        let rom = match (&config.rom_bytes, &config.rom_path) {
            (Some(bytes), _) => bytes.clone(),
            (None, Some(path)) => std::fs::read(path)?,
            (None, None) => Vec::new(),
        };
        let rom_size = if rom.is_empty() {
            0
        } else {
            let rounded = rom.len().max(4096).next_power_of_two();
            u32::try_from(rounded)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pvg-fwd: Option ROM too large"))?
        };

        disable_sigpipe(stream.as_raw_fd());
        stream.set_write_timeout(Some(rpc_timeout))?;
        stream.set_read_timeout(Some(rpc_timeout))?;

        // 1. HELLO (protocol 1, 1 guest RAM range).
        send_msg_raw(
            &stream,
            PvgFwdMessage { kind: PVG_FWD_HELLO, arg: PVG_FWD_PROTOCOL, a: 1, b: 0, c: 0 },
            None,
        )?;

        // 2. RANGE (Guest RAM GPA, size, file offset 0 + SCM_RIGHTS fd).
        send_msg_raw(
            &stream,
            PvgFwdMessage { kind: PVG_FWD_RANGE, arg: 0, a: mem.base_ipa(), b: mem.size() as u64, c: 0 },
            Some(mem.fd()),
        )?;

        // 3. Receive READY from `guesthouse-pvg-host`.
        let ready = recv_msg_exact(&mut stream)?;
        if ready.kind != PVG_FWD_READY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pvg-fwd: expected READY (0x82), got 0x{:x}", ready.kind),
            ));
        }

        let mut fb_mode = 0u32;
        if (ready.c & PVG_FWD_KOSM_ONLY_BIT) != 0 {
            if !config.kosm_only || (ready.c & PVG_FWD_KOSM_READY_BIT) == 0 || ready.b != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pvg-fwd: graphics process offers Kosmodrom alone, incompatible with device config",
                ));
            }
            let width = (ready.a & 0xffff_ffff) as u32;
            let height = (ready.a >> 32) as u32;
            if width > 0 && height > 0 && width <= 16384 && height <= 16384 {
                fb_mode = (height << 16) | width;
            }
        } else {
            if config.kosm_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pvg-fwd: kosm_only=true, but graphics process was not started with --kosm-only",
                ));
            }
            if !ready.a.is_power_of_two()
                || ready.a < 4096
                || ready.a > PVG_FWD_MOST_BAR_BYTES
                || !ready.b.is_power_of_two()
                || ready.b < 4096
                || ready.b > PVG_FWD_MOST_BAR_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("pvg-fwd: invalid READY BAR sizes (0x{:x}, 0x{:x})", ready.a, ready.b),
                ));
            }
        }

        // Gate BAR 2 hostmem against READY flag and host HVF IPA width (patch 0029).
        if hostmem_size != 0 {
            if (ready.c & PVG_FWD_KOSM_HOSTMEM_BIT) == 0 {
                eprintln!("pvg-fwd: disabling hostmem_size (graphics process does not support hostmem)");
                hostmem_size = 0;
            } else if config.max_ipa_bits < 40 {
                eprintln!(
                    "pvg-fwd: disabling hostmem_size (host HVF max IPA size {} < 40 bits)",
                    config.max_ipa_bits
                );
                hostmem_size = 0;
            }
        }

        let mut bars = Vec::with_capacity(3);
        if !config.kosm_only {
            bars.push(BarDef { index: PVG_FWD_BAR_DEVICE, size: ready.a, kind: BarKind::Mem32 });
            bars.push(BarDef { index: PVG_FWD_BAR_MAPPER, size: ready.b, kind: BarKind::Mem32 });
        }

        let mut kosm = false;
        let mut kosm_status = 0u32;
        let mut vectors = PVG_FWD_VECTORS;
        let mut doorbell_write = None;
        let mut hostmem = None;

        if (ready.c & PVG_FWD_KOSM_READY_BIT) != 0 {
            // 4. Send DOORBELL pipe read end to `guesthouse-pvg-host`.
            let (db_read, db_write) = create_nonblocking_pipe()?;
            send_msg_raw(
                &stream,
                PvgFwdMessage { kind: PVG_FWD_DOORBELL, ..Default::default() },
                Some(std::os::fd::AsFd::as_fd(&db_read)),
            )?;
            drop(db_read);
            doorbell_write = Some(db_write);

            // 5. Optionally allocate BAR 2 shared hostmem and send HOSTMEM fd.
            if hostmem_size != 0 {
                let hm_size = usize::try_from(hostmem_size).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "pvg-fwd: hostmem_size overflows usize")
                })?;
                let hm = GuestMemory::new_shm(0, hm_size)?;
                send_msg_raw(
                    &stream,
                    PvgFwdMessage { kind: PVG_FWD_HOSTMEM, a: hostmem_size, ..Default::default() },
                    Some(hm.fd()),
                )?;
                bars.push(BarDef {
                    index: PVG_FWD_BAR_HOSTMEM,
                    size: hostmem_size,
                    kind: BarKind::Mem64 { prefetchable: true },
                });
                hostmem = Some(hm);
            }

            // 6. Send initial CLOCK offset at startup.
            let initial_clock = clock_offset();
            send_msg_raw(
                &stream,
                PvgFwdMessage { kind: PVG_FWD_CLOCK, a: initial_clock, ..Default::default() },
                None,
            )?;

            bars.push(BarDef {
                index: PVG_FWD_BAR_KOSM,
                size: PVG_FWD_KOSM_BAR_SIZE,
                kind: BarKind::Mem64 { prefetchable: false },
            });
            kosm = true;
            kosm_status = PVG_FWD_KOSM_STATUS_READY;
            vectors = PVG_FWD_KOSM_VECTORS;
        }

        // Standard PCI Type 0 header.
        let (vendor_id, device_id) = if config.kosm_only {
            (PVG_FWD_KOSM_VENDOR_ID, PVG_FWD_KOSM_DEVICE_ID)
        } else {
            (PVG_FWD_VENDOR_ID, PVG_FWD_DEVICE_ID)
        };
        let intx_intid = INTID_PCIE_INTA + (u32::from(config.bdf.dev) % 4);
        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&vendor_id.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&device_id.to_le_bytes());
        header[0x06..0x08].copy_from_slice(&PCI_STATUS_CAP_LIST.to_le_bytes());
        header[0x08] = 0x00; // rev
        header[0x09] = (PCI_CLASS_DISPLAY_OTHER & 0xff) as u8;
        header[0x0a] = ((PCI_CLASS_DISPLAY_OTHER >> 8) & 0xff) as u8;
        header[0x0b] = ((PCI_CLASS_DISPLAY_OTHER >> 16) & 0xff) as u8;
        header[0x0e] = 0x00; // header type 0 (PciBus sets bit 7 when 00:10.1 is attached)
        header[0x34] = MSI_CAP_OFFSET as u8;
        header[0x3c] = intx_intid as u8;
        header[0x3d] = 0x01; // INTA#

        // After the handshake only the I/O thread touches the wire.
        stream.set_nonblocking(true)?;
        let shared_stream = stream.try_clone()?;
        let socket = stream.try_clone()?;
        let msi = Arc::new(MsiState::new(vectors).with_devid(config.bdf.requester_id()));
        let shared = Arc::new(PvgFwdShared {
            kosm,
            intx_intid,
            intx_disabled: AtomicBool::new(false),
            lost_started: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            kosm_set: AtomicBool::new(false),
            devpage_gpa: AtomicU64::new(0),
            msi,
            irq_sink,
            mem,
            stream: shared_stream,
            tx: Mutex::default(),
            reply_lock: Mutex::new(ReplyState::default()),
            reply_cv: Condvar::new(),
        });

        let (wake_read, wake_write) = create_nonblocking_pipe()?;
        let poller = create_io_poller(socket.as_raw_fd(), wake_read.as_raw_fd())?;
        let io_shared = Arc::clone(&shared);
        let io_thread = thread::Builder::new()
            .name("pvg-fwd-io".to_string())
            .spawn(move || pvg_fwd_io_loop(poller, socket, wake_read, &io_shared, rpc_timeout))?;

        Ok(Self {
            bdf: config.bdf,
            kosm_only: config.kosm_only,
            header,
            bars,
            rom,
            rom_size,
            stream,
            clock_ack: ready.c & PVG_FWD_KOSM_CLOCK_ACK_BIT != 0,
            doorbell_write,
            hostmem,
            hostmem_size,
            stage2,
            clock_offset,
            regs: Mutex::new(PvgFwdRegs {
                kosm_reg: [0; PVG_FWD_KOSM_REGS],
                kosm_status,
                fb_mode,
                fb_on: 0,
                fb_select: 0,
                fb_page: 0,
                fb_length: 0,
                fb_depth: 0,
                fb_shown: false,
                hostmem_gpa: 0,
                mapped_bar2_ipa: None,
            }),
            hostmem_gpa_order: Mutex::new(()),
            shared,
            rpc_timeout,
            wake_write,
            io_thread: Some(io_thread),
            defer_socket_close: AtomicBool::new(false),
        })
    }

    /// Notify `pvg-fwd` of VM pause/resume transitions (`0033-pvg-fwd-clock-resume.patch`).
    ///
    /// When resuming a configured Kosmodrom device, resends `PVG_FWD_CLOCK` with the updated
    /// `vtimer_offset` so helper GPU timestamp calibration stays locked to guest virtual time.
    pub fn vm_state_change(&self, running: bool) {
        if !running || !self.shared.kosm || self.is_gone() || !self.shared.kosm_set.load(Ordering::Acquire) {
            return;
        }
        let mut clock = self.clock_message();
        if self.clock_ack {
            clock.arg = PVG_FWD_CLOCK_FLAG_ACK;
            self.call_with_timeout(clock, self.rpc_timeout.min(CLOCK_ACK_TIMEOUT), false);
        } else {
            self.send_async(clock);
        }
    }

    /// Whether the peer `guesthouse-pvg-host` connection has closed.
    pub fn is_gone(&self) -> bool {
        self.shared.gone.load(Ordering::Acquire)
    }

    /// Active BAR 2 hostmem aperture size in bytes (`0` if disabled).
    pub const fn hostmem_size(&self) -> u64 {
        self.hostmem_size
    }

    /// Whether Kosmodrom transport (BAR 4 + doorbell + 4 MSI vectors) is active.
    pub fn has_kosm(&self) -> bool {
        self.shared.kosm
    }

    /// Lock-free Kosmodrom BAR 4 Page 0 doorbell kick.
    ///
    /// `guesthouse-pvg-host` drains all available ring entries upon wake and uses Dekker
    /// synchronization on `kosm_device_page.helper_sleeping` (offset +128): it writes `1`,
    /// executes a `SeqCst` fence, re-checks every ring head, and only then blocks in `poll()`.
    /// Once the device page is live (`magic == KOSM_MAGIC`), if `helper_sleeping == 0` we skip
    /// the redundant pipe `libc::write` syscall with zero risk of lost wakeups (`PERF-06`).
    #[inline]
    fn ring_kosm_doorbell(&self) {
        let Some(ref db) = self.doorbell_write else {
            return;
        };
        if self.shared.kosm_set.load(Ordering::Acquire) {
            let page = self.shared.devpage_gpa.load(Ordering::Acquire);
            if page != 0 {
                fence(Ordering::SeqCst);
                if self.shared.mem.read_u32_le(page) == Some(PVG_FWD_KOSM_MAGIC)
                    && self.shared.mem.read_u32_le(page.wrapping_add(PVG_FWD_KOSM_SLEEPING_OFF)) == Some(0)
                {
                    return;
                }
            }
        }
        wake_raw_fd(db.as_raw_fd());
    }

    fn send_async(&self, msg: PvgFwdMessage) -> bool {
        self.send_batch(&[msg])
    }

    fn send_batch(&self, messages: &[PvgFwdMessage]) -> bool {
        if self.shared.gone.load(Ordering::Acquire) {
            return false;
        }
        let queued = self.shared.tx.lock().unwrap().enqueue(messages);
        match queued {
            Ok(true) => wake_raw_fd(self.wake_write.as_raw_fd()),
            Ok(false) => {}
            Err(()) => {
                self.shared.mark_lost();
                return false;
            }
        }
        true
    }

    fn call(&self, msg: PvgFwdMessage) -> u64 {
        self.call_with_timeout(msg, self.rpc_timeout, true)
    }

    fn call_with_timeout(&self, msg: PvgFwdMessage, timeout: Duration, retire_on_timeout: bool) -> u64 {
        // One deadline covers waiting behind a previous RPC (or an abandoned resume ACK),
        // socket backpressure and the reply. A resume wait stays bounded without killing a
        // helper that was merely busy on its control socket; normal RPCs still retire the
        // connection after `self.rpc_timeout`.
        let deadline = Instant::now() + timeout;
        let mut rep = self.shared.reply_lock.lock().unwrap();
        let mut sent = false;
        loop {
            if sent && let Some(value) = rep.reply.take() {
                rep.in_flight = false;
                self.shared.reply_cv.notify_all();
                return value;
            }
            if rep.gone || self.is_gone() || self.shared.shutting_down.load(Ordering::Acquire) {
                if sent {
                    rep.in_flight = false;
                    self.shared.reply_cv.notify_all();
                }
                return 0;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if retire_on_timeout {
                    // A late untagged REPLY must never satisfy the next request.
                    rep.gone = true;
                    rep.in_flight = false;
                    drop(rep);
                    self.shared.mark_lost();
                    return 0;
                }
                if sent {
                    // Leave the connection alive and have the I/O thread discard this
                    // single late REPLY before any future RPC may send.
                    rep.in_flight = false;
                    rep.abandoned_replies = rep.abandoned_replies.saturating_add(1);
                    self.shared.reply_cv.notify_all();
                    return 0;
                }
                // Another RPC (or an earlier abandoned ACK) still occupies the reply slot.
                // Fall back to an unflagged fire-and-forget message so the updated clock still
                // arrives in FIFO order without adding another expected reply.
                drop(rep);
                let mut unflagged = msg;
                unflagged.arg = 0;
                let _ = self.send_async(unflagged);
                return 0;
            }
            if !sent && !rep.in_flight && rep.abandoned_replies == 0 {
                rep.in_flight = true;
                drop(rep);
                if !self.send_async(msg) {
                    let mut rep = self.shared.reply_lock.lock().unwrap();
                    rep.in_flight = false;
                    self.shared.reply_cv.notify_all();
                    return 0;
                }
                sent = true;
                rep = self.shared.reply_lock.lock().unwrap();
            } else {
                rep = self.shared.reply_cv.wait_timeout(rep, left).unwrap().0;
            }
        }
    }

    fn clock_message(&self) -> PvgFwdMessage {
        PvgFwdMessage { kind: PVG_FWD_CLOCK, a: (self.clock_offset)(), ..Default::default() }
    }

    fn hostmem_gpa_message(&self, gpa: u64) -> PvgFwdMessage {
        PvgFwdMessage { kind: PVG_FWD_HOSTMEM_GPA, a: gpa, b: self.hostmem_size, ..Default::default() }
    }

    /// Returns whether BAR 2 is out of Stage-2. If not, `mapped` keeps its address for the next try.
    fn unmap_bar2_locked(&self, mapped: &mut Option<u64>) -> bool {
        if let (Some(old_ipa), Some(hm)) = (*mapped, &self.hostmem)
            && let Err(err) = self.stage2.unmap(old_ipa, hm.size())
        {
            eprintln!("pvg-fwd: failed to unmap BAR 2 hostmem at 0x{old_ipa:x}: {err}");
            return false;
        }
        *mapped = None;
        true
    }

    /// Put BAR 2 at `ipa` in Stage-2 and nowhere else. Returns whether it is there.
    fn map_bar2_locked(&self, hm: &GuestMemory, mapped: &mut Option<u64>, ipa: u64) -> bool {
        // It still is if an unmap failed and the guest then brought the BAR back.
        if *mapped == Some(ipa) {
            return true;
        }
        if !self.unmap_bar2_locked(mapped) {
            return false;
        }
        if let Err(err) = self.stage2.map(hm.host_ptr(), ipa, hm.size(), true) {
            eprintln!("pvg-fwd: failed to map BAR 2 hostmem at 0x{ipa:x}: {err}");
            return false;
        }
        *mapped = Some(ipa);
        true
    }

    /// Mark the device as entering VMM teardown so subsequent `reset()` skips blocking helper
    /// RPCs and any in-flight RPC waiter wakes immediately.
    pub fn begin_shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        let _rep = self.shared.reply_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.reply_cv.notify_all();
    }

    /// Unmap BAR 2 hostmem while the HVF VM is still live and return a cloned handle to
    /// `host.sock` so `guesthouse-vmm` can keep the socket open until process exit (matching
    /// QEMU teardown so `guesthouse-pvg-host` does not exit before `guesthouse-vmm` finishes
    /// `hv_vm_destroy()`).
    pub fn defer_socket_close_for_exit(&self) -> Option<UnixStream> {
        self.begin_shutdown();
        self.defer_socket_close.store(true, Ordering::Release);
        if let Ok(mut regs) = self.regs.lock() {
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
        }
        self.stream.try_clone().ok()
    }
}

impl Drop for PvgFwdPci {
    fn drop(&mut self) {
        self.begin_shutdown();
        let unmapped = {
            let mut regs = self.regs.lock().unwrap_or_else(|e| e.into_inner());
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa)
        };
        if !unmapped {
            // Stage-2 only borrows this memory, and the guest can still reach it.
            std::mem::forget(self.hostmem.take());
        }
        // Give a healthy peer the last queued frames, with a fixed deadline
        // even if the socket stays full or is held open across hv_vm_destroy.
        self.shared.tx.lock().unwrap().close_by = Some(Instant::now() + Duration::from_millis(100));
        wake_raw_fd(self.wake_write.as_raw_fd());
        if let Some(handle) = self.io_thread.take() {
            let _ = handle.join();
        }
        if !self.defer_socket_close.load(Ordering::Acquire) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        self.shared.mark_lost();
    }
}

impl PciDevice for PvgFwdPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset < 64 {
            crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
        } else if (MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_read(offset - MSI_CAP_OFFSET, size, 0)
        } else {
            0
        }
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_write(offset - MSI_CAP_OFFSET, size, val, self.shared.irq_sink.as_ref());
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar == PVG_FWD_BAR_KOSM && self.shared.kosm {
            if offset < PVG_FWD_KOSM_PAGE {
                0
            } else if offset < PVG_FWD_KOSM_BAR_SIZE {
                self.kosm_reg_read(offset - PVG_FWD_KOSM_PAGE, size)
            } else {
                0
            }
        } else if !self.kosm_only && (bar == PVG_FWD_BAR_DEVICE || bar == PVG_FWD_BAR_MAPPER) {
            let access = u32::from(bar) | ((size as u32) << 8);
            self.call(PvgFwdMessage { kind: PVG_FWD_READ, arg: access, a: offset, b: 0, c: 0 })
        } else {
            0
        }
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar == PVG_FWD_BAR_KOSM && self.shared.kosm {
            if offset < PVG_FWD_KOSM_PAGE {
                // Page 0 doorbell: coalesced against `helper_sleeping` when devpage is live.
                self.ring_kosm_doorbell();
            } else if offset < PVG_FWD_KOSM_BAR_SIZE {
                self.kosm_reg_write(offset - PVG_FWD_KOSM_PAGE, size, val);
            }
        } else if !self.kosm_only && (bar == PVG_FWD_BAR_DEVICE || bar == PVG_FWD_BAR_MAPPER) {
            let access = u32::from(bar) | ((size as u32) << 8);
            let _ = self.call(PvgFwdMessage { kind: PVG_FWD_WRITE, arg: access, a: offset, b: val, c: 0 });
        }
    }

    fn on_bar_mapped(&self, bar: u8, ipa: u64) -> bool {
        if !self.kosm_only || bar != PVG_FWD_BAR_HOSTMEM {
            return true;
        }
        let Some(ref hm) = self.hostmem else {
            return true;
        };
        let _order = self.hostmem_gpa_order.lock().unwrap();
        let (is_there, prev, gpa) = {
            let mut regs = self.regs.lock().unwrap();
            let is_there = self.map_bar2_locked(hm, &mut regs.mapped_bar2_ipa, ipa);
            // The helper must not go on using an address that the guest has moved the BAR away from.
            let gpa = if is_there { ipa } else { 0 };
            (is_there, std::mem::replace(&mut regs.hostmem_gpa, gpa), gpa)
        };
        if prev != gpa {
            self.send_async(self.hostmem_gpa_message(gpa));
        }
        is_there
    }

    fn on_bar_unmapped(&self, bar: u8, _old_ipa: u64) -> bool {
        if !self.kosm_only || bar != PVG_FWD_BAR_HOSTMEM || self.hostmem.is_none() {
            return true;
        }
        let _order = self.hostmem_gpa_order.lock().unwrap();
        let (is_gone, prev) = {
            let mut regs = self.regs.lock().unwrap();
            let is_gone = self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
            // Even if it is still there, the guest doesn't want it there any more.
            (is_gone, std::mem::take(&mut regs.hostmem_gpa))
        };
        if prev != 0 {
            self.send_async(self.hostmem_gpa_message(0));
        }
        is_gone
    }

    fn on_command_changed(&self, command: u16) {
        self.shared.intx_disabled.store((command & PCI_COMMAND_INTX_DISABLE) != 0, Ordering::Release);
    }

    fn rom_size(&self) -> u32 {
        self.rom_size
    }

    fn rom_read(&self, offset: u64, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.rom, offset as usize, size)
    }

    fn reset(&self) {
        let shutting_down = self.shared.shutting_down.load(Ordering::Acquire);
        if !shutting_down {
            let _ = self.call(PvgFwdMessage { kind: PVG_FWD_RESET, ..Default::default() });
        }
        if let Some(ref hm) = self.hostmem {
            // Zero resident/paged-out pages before discard on guest reboot so no
            // stale BAR 2 bytes survive when MADV_FREE_REUSABLE keeps a page.
            if !shutting_down {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let _ = hm.zero_resident();
            }
            let _ = hm.discard_range(0, hm.size());
        }
        {
            let mut regs = self.regs.lock().unwrap();
            regs.hostmem_gpa = 0;
            regs.kosm_reg = [0; PVG_FWD_KOSM_REGS];
            regs.kosm_status &= PVG_FWD_KOSM_STATUS_READY;
            regs.fb_on = 0;
            regs.fb_select = 0;
            regs.fb_page = 0;
            regs.fb_length = 0;
            regs.fb_depth = 0;
            regs.fb_shown = false;
        }
        self.shared.kosm_set.store(false, Ordering::Release);
        self.shared.devpage_gpa.store(0, Ordering::Release);
        self.shared.msi.reset();
    }
}

#[cfg(test)]
mod tests;
