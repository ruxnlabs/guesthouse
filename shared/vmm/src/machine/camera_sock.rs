// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pre-bound Linux Unix socket server feeding the virtual UVC 1.0 camera on xHCI Port 3.
//!
//! Separated into pre-jail `bind()` (zero threads spawned, atomic `0600` permissions) and
//! post-jail `start()` so the worker inherits strict Landlock + `vmm_strict` seccomp confinement
//! and never opens paths or creates sockets after jail entry.

use std::fs::DirBuilder;
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::machine::run_dir::RuntimePath;
use crate::os::{EventPoller, PollEvent, WakePipe};
use crate::pci::XhciPci;

/// Fixed `640x480` YUY2 frame size accepted from `--camera-sock` (`UsbUvcCamera`).
pub(crate) const CAMERA_FRAME_BYTES: usize = 640 * 480 * 2;
/// Virtual UVC camera port on `XhciPci` (`PORT_CAMERA`).
const PORT_CAMERA: u8 = 3;
/// USB 2.0 High-Speed port speed (`SPEED_HIGH`).
const SPEED_HIGH: u32 = 3;
/// Pause on transient `EMFILE`/`ENFILE` so accept errors never spin or kill the worker.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

const TOKEN_STOP: u64 = 0;
const TOKEN_LISTENER: u64 = 1;
const TOKEN_CLIENT: u64 = 2;

/// Pre-bound `--camera-sock` listener awaiting post-jail thread startup.
pub(crate) struct BoundCameraSocket {
    listener: UnixListener,
    xhci: Arc<XhciPci>,
    _path: RuntimePath,
}

/// Running post-jail camera socket worker; dropping it stops the thread and unplugs the camera.
pub(crate) struct CameraSocketWorker {
    stop: Arc<WakePipe>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Drop for CameraSocketWorker {
    fn drop(&mut self) {
        self.stop.force_wake();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("guesthouse-vmm: camera socket worker: {err}"),
                Err(_) => eprintln!("guesthouse-vmm: camera socket worker panicked"),
            }
        }
    }
}

impl BoundCameraSocket {
    /// Bind `path` atomically with mode `0600` before entering strict confinement.
    pub(crate) fn bind(path: &Path, xhci: Arc<XhciPci>) -> io::Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let (listener, inode) =
            crate::arch::x86_64::serial::bind_socket_0600(path, true, |stage| UnixListener::bind(stage))?;
        let guard = RuntimePath::socket(path, inode);
        listener.set_nonblocking(true)?;
        Ok(Self { listener, xhci, _path: guard })
    }

    /// Spawn the post-jail quiescent epoll loop feeding complete YUY2 frames to xHCI Port 3.
    pub(crate) fn start(self) -> io::Result<CameraSocketWorker> {
        let stop = Arc::new(WakePipe::new()?);
        let poller = EventPoller::new()?;
        poller.register(stop.read_raw(), TOKEN_STOP, true, false)?;
        poller.register(self.listener.as_raw_fd(), TOKEN_LISTENER, true, false)?;
        let worker = thread::Builder::new().name("xhci-camera".into()).spawn(move || self.serve(poller))?;
        Ok(CameraSocketWorker { stop, worker: Some(worker) })
    }

    fn serve(self, poller: EventPoller) -> io::Result<()> {
        let mut events = [PollEvent::default(); 3];
        let mut client: Option<UnixStream> = None;
        // Single fixed-size frame buffer bounds socket reads and memory regardless of sender input.
        let mut buf = vec![0u8; CAMERA_FRAME_BYTES];
        let mut used = 0usize;

        loop {
            let ready = match poller.wait(&mut events, None) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => other?,
            };
            for event in &events[..ready] {
                match event.token {
                    TOKEN_STOP => return Ok(()),
                    TOKEN_LISTENER => {
                        let stream = match self.listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::Interrupted
                                        | ErrorKind::WouldBlock
                                        | ErrorKind::ConnectionAborted
                                ) =>
                            {
                                continue;
                            }
                            Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                                thread::sleep(ACCEPT_BACKOFF);
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        if client.is_some() || crate::os::verify_peer_euid(stream.as_raw_fd()).is_err() {
                            continue;
                        }
                        if stream.set_nonblocking(true).is_err() {
                            continue;
                        }
                        if poller.register(stream.as_raw_fd(), TOKEN_CLIENT, true, false).is_err() {
                            continue;
                        }
                        self.xhci.set_port_connected(PORT_CAMERA, Some(SPEED_HIGH));
                        client = Some(stream);
                        used = 0;
                    }
                    _ => {
                        let Some(stream) = client.as_mut() else { continue };
                        // At most one bounded read per poll wakeup so a flooding peer can never
                        // starve shutdown on `TOKEN_STOP`.
                        match stream.read(&mut buf[used..]) {
                            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                                continue;
                            }
                            Err(_) | Ok(0) => {
                                let _ = poller.deregister(stream.as_raw_fd());
                                client = None;
                                used = 0;
                                self.disconnect();
                            }
                            Ok(n) => {
                                used += n;
                                if used == CAMERA_FRAME_BYTES {
                                    let frame = std::mem::replace(&mut buf, vec![0u8; CAMERA_FRAME_BYTES]);
                                    self.xhci.push_camera_frame(frame);
                                    used = 0;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn disconnect(&self) {
        self.xhci.set_port_connected(PORT_CAMERA, None);
        self.xhci.clear_camera_stream();
    }
}

impl Drop for BoundCameraSocket {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::mem::GuestMemory;
    use crate::pci::XhciConfig;
    use crate::pci::bus::{PciBdf, PciDevice};
    use crate::storage::held_disk::until;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    const PORT3_PORTSC: u64 = 0x440 + 2 * 0x10;
    const PORTSC_CCS: u32 = 1 << 0;
    const PORTSC_SPEED_SHIFT: u32 = 10;
    const PORTSC_SPEED_MASK: u32 = 0xf << PORTSC_SPEED_SHIFT;

    fn test_xhci() -> Arc<XhciPci> {
        let mem = Arc::new(GuestMemory::new(0x10_0000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let cfg = XhciConfig { bdf: PciBdf::new(0, 6, 0), intx_intid: 35, ..Default::default() };
        Arc::new(XhciPci::new(cfg, mem, irq).unwrap())
    }

    fn port3_connected(xhci: &XhciPci) -> bool {
        let portsc = xhci.bar_read(0, PORT3_PORTSC, 4) as u32;
        (portsc & PORTSC_CCS) != 0
    }

    fn port3_speed(xhci: &XhciPci) -> u32 {
        let portsc = xhci.bar_read(0, PORT3_PORTSC, 4) as u32;
        (portsc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT
    }

    #[test]
    fn camera_socket_binds_0600_attaches_high_speed_rejects_second_client_and_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("camera.sock");
        let xhci = test_xhci();
        assert!(!port3_connected(&xhci));

        let bound = BoundCameraSocket::bind(&sock, Arc::clone(&xhci)).unwrap();
        let mode = std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let worker = bound.start().unwrap();

        // First client connects -> xHCI Port 3 attaches at USB 2.0 High Speed.
        let mut first = UnixStream::connect(&sock).unwrap();
        until("camera port did not connect", || port3_connected(&xhci));
        assert_eq!(port3_speed(&xhci), SPEED_HIGH);

        // Second concurrent client is rejected (closed by server) without disturbing the first.
        let mut second = UnixStream::connect(&sock).unwrap();
        second.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut probe = [0u8; 1];
        assert_eq!(second.read(&mut probe).unwrap(), 0, "second camera client must be closed");
        assert!(port3_connected(&xhci));

        // Complete frame + trailing partial frame followed by disconnect detaches cleanly.
        let frame = vec![0x5au8; CAMERA_FRAME_BYTES];
        first.write_all(&frame).unwrap();
        first.write_all(&[0xaa; 1024]).unwrap();
        drop(first);
        until("camera port did not disconnect on EOF", || !port3_connected(&xhci));

        // A later client can reconnect and re-attach Port 3.
        let mut third = UnixStream::connect(&sock).unwrap();
        until("camera port did not reconnect", || port3_connected(&xhci));
        third.write_all(&frame).unwrap();
        drop(worker);
        assert!(!port3_connected(&xhci), "dropping worker must unplug camera port");
        assert!(!sock.exists(), "socket path should be cleaned up on drop");
    }

    #[test]
    fn flooding_camera_client_never_starves_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("camera.sock");
        let xhci = test_xhci();
        let worker = BoundCameraSocket::bind(&sock, Arc::clone(&xhci)).unwrap().start().unwrap();

        let mut flooder = UnixStream::connect(&sock).unwrap();
        until("camera port did not connect", || port3_connected(&xhci));
        let stop_flood = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_flood);
        let sender = thread::spawn(move || {
            let chunk = vec![0x33u8; 64 * 1024];
            while !stop_flag.load(Ordering::Relaxed) {
                if flooder.write_all(&chunk).is_err() {
                    break;
                }
            }
        });

        thread::sleep(Duration::from_millis(20));
        let started = Instant::now();
        drop(worker);
        assert!(started.elapsed() < Duration::from_secs(2), "flood starved camera worker shutdown");
        stop_flood.store(true, Ordering::Relaxed);
        let _ = sender.join();
        assert!(!port3_connected(&xhci));
    }

    #[test]
    fn camera_socket_delivers_exact_yuy2_frame_over_xhci_bulk_in() {
        use crate::layout::RAM_BASE;

        const OP_USBCMD: u64 = 0x40;
        const OP_CRCR_LO: u64 = 0x58;
        const OP_DCBAAP_LO: u64 = 0x70;
        const RT_IR0_BASE: u64 = 0x1020;
        const DBOFF: u64 = 0x2000;
        const CMD_RING: u64 = RAM_BASE + 0x10000;
        const DCBAA: u64 = RAM_BASE + 0x11000;
        const ERST: u64 = RAM_BASE + 0x12000;
        const EVT_RING: u64 = RAM_BASE + 0x13000;
        const DEV_CTX: u64 = RAM_BASE + 0x14000;
        const IN_CTX: u64 = RAM_BASE + 0x15000;
        const EP0_RING: u64 = RAM_BASE + 0x16000;
        const EP1_IN_RING: u64 = RAM_BASE + 0x17000;
        const FRAME_GPA: u64 = RAM_BASE + 0x30000;

        let write_trb = |mem: &GuestMemory, addr: u64, param: u64, status: u32, control: u32| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&param.to_le_bytes());
            raw[8..12].copy_from_slice(&status.to_le_bytes());
            raw[12..16].copy_from_slice(&control.to_le_bytes());
            mem.write_bytes(addr, &raw).unwrap();
        };
        let read_trb = |mem: &GuestMemory, addr: u64| -> (u64, u32, u32) {
            let mut raw = [0u8; 16];
            mem.read_bytes(addr, &mut raw).unwrap();
            (
                u64::from_le_bytes(raw[0..8].try_into().unwrap()),
                u32::from_le_bytes(raw[8..12].try_into().unwrap()),
                u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            )
        };

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("camera.sock");
        let mem = Arc::new(GuestMemory::new(0x10_0000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let xhci = Arc::new(
            XhciPci::new(
                XhciConfig { bdf: PciBdf::new(0, 6, 0), intx_intid: 35, ..Default::default() },
                Arc::clone(&mem),
                irq,
            )
            .unwrap(),
        );
        let _worker = BoundCameraSocket::bind(&sock, Arc::clone(&xhci)).unwrap().start().unwrap();

        // Start xHCI controller and event ring.
        let mut erst = [0u8; 16];
        erst[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
        erst[8..12].copy_from_slice(&64u32.to_le_bytes());
        mem.write_bytes(ERST, &erst).unwrap();
        xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
        xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | 1);
        xhci.bar_write(0, RT_IR0_BASE + 0x08, 4, 1);
        xhci.bar_write(0, RT_IR0_BASE + 0x10, 8, ERST);
        xhci.bar_write(0, RT_IR0_BASE, 4, 2);
        xhci.bar_write(0, OP_USBCMD, 4, 0x05);

        let mut client = UnixStream::connect(&sock).unwrap();
        until("camera port did not connect", || port3_connected(&xhci));

        // Reset Port 3, EnableSlot, AddressDevice, ConfigureEndpoint (EP1 IN, DCI 3).
        xhci.bar_write(0, PORT3_PORTSC, 4, (1 << 9) | (1 << 4));
        let mut evt_off = 0u64;
        while (read_trb(&mem, EVT_RING + evt_off).2 & 1) != 0 {
            evt_off += 16;
        }
        let mut cmd_off = 0u64;
        let mut push_cmd = |param: u64, control: u32| -> (u32, u8) {
            write_trb(&mem, CMD_RING + cmd_off, param, 0, control | 1);
            cmd_off += 16;
            xhci.bar_write(0, DBOFF, 4, 0);
            let (_, status, ctrl) = read_trb(&mem, EVT_RING + evt_off);
            assert_ne!(ctrl & 1, 0);
            evt_off += 16;
            ((status >> 24) & 0xff, (ctrl >> 24) as u8)
        };
        let (cc, slot) = push_cmd(0, 9 << 10); // TRB_ENABLE_SLOT
        assert_eq!((cc, slot), (1, 1));
        mem.write_bytes(DCBAA + 8, &DEV_CTX.to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX, &[0u8; 0x400]).unwrap();
        mem.write_bytes(IN_CTX + 0x04, &0x03u32.to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX + 0x24, &(u32::from(PORT_CAMERA) << 16).to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX + 0x44, &(512u32 << 16).to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX + 0x48, &(EP0_RING | 1).to_le_bytes()).unwrap();
        assert_eq!(push_cmd(IN_CTX, (11 << 10) | (u32::from(slot) << 24)).0, 1); // TRB_ADDRESS_DEVICE

        mem.write_bytes(IN_CTX, &[0u8; 0x400]).unwrap();
        mem.write_bytes(IN_CTX + 0x04, &(1u32 << 3).to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX + 0x84, &(512u32 << 16).to_le_bytes()).unwrap();
        mem.write_bytes(IN_CTX + 0x88, &(EP1_IN_RING | 1).to_le_bytes()).unwrap();
        assert_eq!(push_cmd(IN_CTX, (12 << 10) | (u32::from(slot) << 24)).0, 1); // TRB_CONFIGURE_ENDPOINT

        // Park a chained Bulk IN transfer covering one full YUY2 frame + 2-byte UVC header.
        let total = (CAMERA_FRAME_BYTES + 2) as u32;
        let pieces = total.div_ceil(0x10000);
        for piece in 0..pieces {
            let at = piece * 0x10000;
            let flags = if piece + 1 < pieces { 1 << 4 } else { 1 << 5 }; // CH or IOC
            write_trb(
                &mem,
                EP1_IN_RING + u64::from(piece) * 16,
                FRAME_GPA + u64::from(at),
                (total - at).min(0x10000),
                (1 << 10) | flags | 1,
            );
        }
        xhci.bar_write(0, DBOFF + u64::from(slot) * 4, 4, 3);
        assert_eq!(read_trb(&mem, EVT_RING + evt_off).2 & 1, 0, "no frame sent yet");

        // Send a partial frame first: must not complete the transfer.
        let pattern: Vec<u8> = (0..CAMERA_FRAME_BYTES).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
        client.write_all(&pattern[..4096]).unwrap();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(read_trb(&mem, EVT_RING + evt_off).2 & 1, 0, "partial frame must not complete");

        // Finish the frame: transfer must complete with exact UVC header + payload bytes.
        client.write_all(&pattern[4096..]).unwrap();
        until("UVC Bulk IN transfer did not complete", || (read_trb(&mem, EVT_RING + evt_off).2 & 1) != 0);
        let (_, status, _) = read_trb(&mem, EVT_RING + evt_off);
        assert_eq!((status >> 24) & 0xff, 1, "expected CC_SUCCESS");
        let mut received = vec![0u8; CAMERA_FRAME_BYTES + 2];
        mem.read_bytes(FRAME_GPA, &mut received).unwrap();
        assert_eq!(received[0], 2, "UVC payload header length");
        assert_ne!(received[1] & 0x02, 0, "UVC EOF flag");
        assert_eq!(&received[2..], &pattern[..]);
    }
}
