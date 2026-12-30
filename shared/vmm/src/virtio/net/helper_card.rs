// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The virtio network card (`1af4:1041`) of a Linux or Windows host, for guests that have no Guesthouse-Bus driver.
//!
//! Its frames go to the net helper and nowhere else, over the same rings Guesthouse-Net uses. The helper has the
//! NAT, the bridge, the forwards and every rule about what a guest may reach, so this card has none of its
//! own and opens no socket: a frame the helper doesn't take is not sent.
//!
//! One thread serves both queues, and a vCPU only ever wakes it. A reset waits for that thread to let go of
//! guest memory, which takes no longer than one frame, and never for the helper.

use std::fmt;
use std::io::{self, Write as _};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use guesthouse_bus_host::net::{FramePush, NetHelperFrameBridge};
#[cfg(target_os = "linux")]
use guesthouse_bus_host::net::{TxOffload, complete_partial_checksum, complete_tcp_checksum};

use super::{PCI_CLASS_NET_ETHERNET, VIRTIO_ID_NET, VIRTIO_NET_F_MAC, VIRTIO_NET_F_MTU, VIRTIO_NET_F_STATUS};
#[cfg(target_os = "linux")]
use super::{VIRTIO_NET_F_CSUM, VIRTIO_NET_F_GUEST_CSUM, VIRTIO_NET_HDR_F_NEEDS_CSUM};
use super::{VIRTIO_NET_HDR_LEN, VIRTIO_NET_S_LINK_UP, read_tx_chain_into};
use crate::mem::GuestMemory;
use crate::virtio::VIRTIO_COMMON_FEATURES;
use crate::virtio::pci::{VirtioActivateContext, VirtioDevice, VirtioInterrupt};
use crate::virtio::queue::{Descriptor, Virtqueue};

#[cfg(target_os = "linux")]
#[path = "helper_card/offload.rs"]
mod offload;

#[cfg_attr(target_os = "linux", path = "helper_card/unix.rs")]
#[cfg_attr(windows, path = "helper_card/windows.rs")]
pub(crate) mod wake;

#[cfg(windows)]
pub use wake::NET_HELPER;
use wake::Wake;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
const QUEUE_SIZE: u16 = 256;
/// Frames taken from one side before the other has its turn.
const BATCH: usize = 64;
/// What a guest expects of a card that names no MTU. Older Windows drivers don't know the feature.
const USUAL_MTU: u16 = 1500;
/// A guest can break its rings as often as it likes, and must not fill the host's log with it.
const MAX_COMPLAINTS: u32 = 4;

/// What a guest's driver handed over when it was ready.
struct Driver {
    rx: Virtqueue,
    tx: Virtqueue,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    /// The count of resets it came after.
    resets: u64,
    #[cfg(target_os = "linux")]
    guest_csum: bool,
    #[cfg(target_os = "linux")]
    host_csum: bool,
}

#[derive(Default)]
struct State {
    next: Option<Driver>,
    resets: u64,
    /// The thread may touch guest memory.
    serving: bool,
    end: bool,
}

struct Shared {
    bridge: NetHelperFrameBridge,
    wake: Wake,
    state: Mutex<State>,
    let_go: Condvar,
    /// The thread is to let go of the queues it has.
    stop: AtomicBool,
    helper_gone: AtomicBool,
    complaints: AtomicU32,
}

/// While there is one, the thread may touch guest memory. Whoever takes the queues away waits for its end, which
/// also comes if the thread panics.
struct Serving<'a>(&'a Shared);

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        self.0.state().serving = false;
        self.0.let_go.notify_all();
    }
}

/// Writes a line to the log. `eprintln!` panics where nobody reads it any more, and a panic ends the VMM.
pub(crate) fn say(line: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "guesthouse-vmm: {line}");
}

/// See the [module](self).
pub struct HelperNetCard {
    mac: [u8; 6],
    mtu: u16,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl HelperNetCard {
    /// Connects to the net helper listening on `helper_socket`. No thread runs before [`Self::start_worker`],
    /// so the process can still confine itself after this.
    #[cfg(target_os = "linux")]
    pub fn connect(
        run_dir: &Path,
        helper_socket: &Path,
        mac: [u8; 6],
        mtu: u16,
        host_loopback: bool,
    ) -> io::Result<Self> {
        let bridge = NetHelperFrameBridge::connect_unwatched_offload(
            run_dir,
            helper_socket,
            mac,
            u32::from(mtu),
            host_loopback,
        )?;
        Self::over(bridge, mac, mtu)
    }

    fn over(bridge: NetHelperFrameBridge, mac: [u8; 6], mtu: u16) -> io::Result<Self> {
        let shared = Shared {
            wake: Wake::new(&bridge)?,
            bridge,
            state: Mutex::default(),
            let_go: Condvar::new(),
            stop: AtomicBool::new(false),
            helper_gone: AtomicBool::new(false),
            complaints: AtomicU32::new(0),
        };
        Ok(Self { mac, mtu, shared: Arc::new(shared), thread: Mutex::default() })
    }

    pub fn start_worker(&self) -> io::Result<()> {
        let mut thread = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if thread.is_none() {
            let shared = Arc::clone(&self.shared);
            *thread = Some(thread::Builder::new().name("virtio-net".to_owned()).spawn(move || shared.run())?);
        }
        Ok(())
    }
}

impl Drop for HelperNetCard {
    fn drop(&mut self) {
        self.shared.release().end = true;
        self.shared.kick();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

impl VirtioDevice for HelperNetCard {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_NET
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_NET_ETHERNET
    }

    fn device_features(&self) -> u64 {
        let mtu = if self.mtu == USUAL_MTU { 0 } else { VIRTIO_NET_F_MTU };
        // There is no control queue, so the guest can't turn GUEST_CSUM off again. Linux needs that for an XDP
        // program in the driver, and only takes a generic one (`xdpgeneric`) here.
        #[cfg(target_os = "linux")]
        let offload = VIRTIO_NET_F_CSUM
            | if self.shared.bridge.rx_csum_valid_in_shm() { VIRTIO_NET_F_GUEST_CSUM } else { 0 };
        #[cfg(not(target_os = "linux"))]
        let offload = 0;
        VIRTIO_COMMON_FEATURES | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | mtu | offload
    }

    fn num_queues(&self) -> u16 {
        2
    }

    fn queue_max_size(&self, _queue: u16) -> u16 {
        QUEUE_SIZE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let link = if self.shared.helper_gone.load(Ordering::Acquire) { 0 } else { VIRTIO_NET_S_LINK_UP };
        let mut config = [0u8; 12];
        config[0..6].copy_from_slice(&self.mac);
        config[6..8].copy_from_slice(&link.to_le_bytes());
        config[8..10].copy_from_slice(&1u16.to_le_bytes());
        config[10..12].copy_from_slice(&self.mtu.to_le_bytes());
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        for (n, byte) in data.iter_mut().enumerate() {
            *byte = config.get(offset.saturating_add(n)).copied().unwrap_or(0);
        }
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        let mut queues = ctx.queues.into_iter();
        let (Some(rx), Some(tx)) = (queues.next(), queues.next()) else { return };
        let mut state = self.shared.release();
        let resets = state.resets;
        state.next = Some(Driver {
            rx,
            tx,
            mem: ctx.mem,
            interrupt: ctx.interrupt,
            resets,
            #[cfg(target_os = "linux")]
            guest_csum: (ctx.features & VIRTIO_NET_F_GUEST_CSUM) != 0,
            #[cfg(target_os = "linux")]
            host_csum: (ctx.features & VIRTIO_NET_F_CSUM) != 0,
        });
        self.shared.stop.store(false, Ordering::Release);
        drop(state);
        self.shared.kick();
    }

    fn notify_queue(&self, _queue: u16) {
        self.shared.kick();
    }

    fn reset(&self) {
        drop(self.shared.release());
    }

    #[cfg(target_os = "linux")]
    fn queue_ioevent_fd(&self, queue: u16) -> Option<crate::os::RawObject> {
        matches!(queue, RX_QUEUE | TX_QUEUE).then(|| self.shared.wake.raw_fd())
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kick(&self) {
        self.wake.kick();
    }

    /// Takes the queues from the thread, which has let go of guest memory when this returns.
    fn release(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.next = None;
        state.resets += 1;
        self.stop.store(true, Ordering::Release);
        self.kick();
        while state.serving {
            state = self.let_go.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state
    }

    fn run(&self) {
        loop {
            let mut state = self.state();
            if state.end {
                return;
            }
            let next = state.next.take();
            drop(state);
            let Some(mut driver) = next else {
                self.wait();
                continue;
            };
            // Nothing of the traffic before a reset may reach the driver after it. The helper can take its
            // time over this, so nobody waits for it: a driver that has gone by then is not served.
            wake::reset(&self.bridge, || self.state().resets == driver.resets);
            let mut state = self.state();
            if state.resets != driver.resets {
                continue;
            }
            state.serving = true;
            drop(state);
            let _serving = Serving(self);
            self.serve(&mut driver);
        }
    }

    /// Sleeps until a vCPU or the helper wants something. `true` when the helper has just gone.
    fn wait(&self) -> bool {
        let connected = !self.helper_gone.load(Ordering::Acquire);
        if !self.wake.wait(connected.then_some(&self.bridge)) || self.bridge.take_wakes() {
            return false;
        }
        self.helper_gone.store(true, Ordering::Release);
        say(format_args!("the net helper has gone, so the guest's network card has no link"));
        true
    }

    fn serve(&self, driver: &mut Driver) {
        let mut descs = Vec::with_capacity(16);
        let mut sending = Outgoing::default();
        let mut incoming = Incoming::default();
        while !self.stop.load(Ordering::Acquire) {
            let sent = self.send(driver, &mut sending, &mut descs);
            let received = self.receive(driver, &mut incoming, &mut descs);

            // Whatever came between the last look and here has to be seen before the sleep.
            self.bridge.arm_rx_irq();
            driver.tx.arm_notification(&driver.mem);
            let arrived = incoming.held || self.bridge.has_rx_frames();
            if arrived {
                // Only a guest out of buffers has to say when it has more.
                driver.rx.arm_notification(&driver.mem);
            }
            let retry = sending.held.is_some() && !std::mem::replace(&mut sending.retried, true);
            if sent == BATCH
                || received == BATCH
                || retry
                || (sending.held.is_none() && driver.tx.has_avail(&driver.mem))
                || (arrived && driver.rx.has_avail(&driver.mem))
            {
                continue;
            }
            sending.retried = false;
            if self.wait() {
                driver.interrupt.notify_config();
            }
        }
    }

    /// Takes the guest's frames to the helper. With no room there, the next one is kept and the guest's
    /// queue is left to fill, which slows the guest down instead of losing its frames.
    fn send(&self, driver: &mut Driver, sending: &mut Outgoing, descs: &mut Vec<Descriptor>) -> usize {
        #[cfg(target_os = "linux")]
        let host_csum = driver.host_csum;
        let Driver { tx, mem, interrupt, .. } = driver;
        let old_used = tx.next_used;
        let mut taken = 0;
        let helper_alive = !self.helper_gone.load(Ordering::Acquire);
        #[cfg(target_os = "linux")]
        let mut batch = None;
        while taken < BATCH && !self.stop.load(Ordering::Acquire) {
            let head = match sending.held.take() {
                Some(head) => head,
                None => {
                    let Some(head) = self.take_chain(tx, mem, descs, "send") else { break };
                    sending.len = read_tx_chain_into(mem, descs, &mut sending.frame).unwrap_or(0);
                    head
                }
            };
            let raw = &mut sending.frame[..sending.len];
            #[cfg(target_os = "linux")]
            let push = if !helper_alive {
                FramePush::Sent
            } else if let Some((hdr_bytes, frame)) = raw.split_at_mut_checked(VIRTIO_NET_HDR_LEN) {
                let hdr: &[u8; VIRTIO_NET_HDR_LEN] = (&*hdr_bytes).try_into().unwrap();
                match offload::parse_tx_header(hdr, frame.len(), host_csum) {
                    Some(mut meta) => {
                        let csum_ok = if meta.flags != 0
                            && !offload::is_outer_tcp_or_udp_csum(frame, meta.csum_start, meta.csum_offset)
                        {
                            // Inner/non-outer partial checksum (VXLAN, GRE, IPIP, PPPoE, ICMPv6,
                            // custom offset): complete at the exact guest-requested position before
                            // handing to the helper, and clear NEEDS_CSUM in `hdr_bytes` so a
                            // backpressure retry stays idempotent.
                            if complete_partial_checksum(frame, meta.csum_start, meta.csum_offset).is_ok() {
                                hdr_bytes[0] &= !VIRTIO_NET_HDR_F_NEEDS_CSUM;
                                meta = TxOffload::default();
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        };
                        if csum_ok {
                            batch.get_or_insert_with(|| self.bridge.tx_batch()).push_with_offload(frame, meta)
                        } else {
                            FramePush::Invalid
                        }
                    }
                    None => FramePush::Invalid,
                }
            } else {
                FramePush::Invalid
            };
            #[cfg(not(target_os = "linux"))]
            let push = if !helper_alive {
                FramePush::Sent
            } else {
                let frame = raw.get(VIRTIO_NET_HDR_LEN..).unwrap_or_default();
                self.bridge.push_frame(frame)
            };
            if push == FramePush::Full {
                sending.held = Some(head);
                break;
            }
            tx.push_used_no_notify(mem, head, 0);
            sending.retried = false;
            taken += 1;
            #[cfg(target_os = "linux")]
            if let Some(b) = batch.as_mut()
                && taken & 15 == 0
            {
                // Publish mid-batch so the helper drains in parallel instead of idling until all 64
                // frames are copied.
                b.flush();
            }
        }
        #[cfg(target_os = "linux")]
        drop(batch);
        if tx.should_notify_since(mem, old_used) {
            interrupt.notify_queue(TX_QUEUE);
        }
        taken
    }

    fn receive(&self, driver: &mut Driver, incoming: &mut Incoming, descs: &mut Vec<Descriptor>) -> usize {
        if !incoming.held && !self.bridge.has_rx_frames() {
            return 0;
        }
        #[cfg(target_os = "linux")]
        let guest_csum = driver.guest_csum;
        let Driver { rx, mem, interrupt, .. } = driver;
        let old_used = rx.next_used;
        let mut taken = 0;
        #[cfg(target_os = "linux")]
        let mut batch = None;
        #[cfg(target_os = "linux")]
        let shm_csum_omitted = self.bridge.rx_csum_valid_in_shm();
        while taken < BATCH && !self.stop.load(Ordering::Acquire) {
            if !incoming.held {
                #[cfg(target_os = "linux")]
                let got = match batch
                    .get_or_insert_with(|| self.bridge.rx_batch())
                    .recv_into(&mut incoming.frame)
                {
                    Some(len) => {
                        incoming.len = len;
                        true
                    }
                    None => false,
                };
                #[cfg(not(target_os = "linux"))]
                let got = if self.bridge.recv_frame(&mut incoming.frame) {
                    incoming.len = incoming.frame.len();
                    true
                } else {
                    false
                };
                if !got {
                    break;
                }
            }
            incoming.held = true;
            let Some(head) = self.take_chain(rx, mem, descs, "receive") else { break };
            incoming.held = false;
            taken += 1;
            let room: u64 = descs.iter().filter(|desc| desc.write).map(|desc| u64::from(desc.len)).sum();
            if room < (VIRTIO_NET_HDR_LEN + incoming.len) as u64 {
                // A frame that doesn't fit is lost and not cut short, and the buffer is there for the next.
                rx.next_avail = rx.next_avail.wrapping_sub(1);
                continue;
            }
            let frame = &mut incoming.frame[..incoming.len];
            #[cfg(target_os = "linux")]
            let rx_partial_csum = if shm_csum_omitted {
                if guest_csum {
                    offload::prepare_rx_tcp_partial_csum(frame)
                } else {
                    complete_tcp_checksum(frame);
                    None
                }
            } else {
                None
            };
            #[cfg(not(target_os = "linux"))]
            let rx_partial_csum: Option<(u16, u16)> = None;
            let written = write_frame(mem, descs, frame, rx_partial_csum).unwrap_or(0);
            rx.push_used_no_notify(mem, head, written);
            #[cfg(target_os = "linux")]
            if let Some(b) = batch.as_mut()
                && taken & 15 == 0
            {
                // Release freed RX ring/arena space mid-batch so the helper keeps filling in
                // parallel without overflowing its deferred egress queue.
                b.flush();
            }
        }
        #[cfg(target_os = "linux")]
        drop(batch);
        if rx.should_notify_since(mem, old_used) {
            interrupt.notify_queue(RX_QUEUE);
        }
        taken
    }

    /// The next chain the guest made available. A ring that makes no sense is left alone until the guest
    /// resets the card, also for a chain that only breaks the rules.
    fn take_chain(
        &self,
        queue: &mut Virtqueue,
        mem: &GuestMemory,
        descs: &mut Vec<Descriptor>,
        name: &str,
    ) -> Option<u16> {
        if !queue.ready {
            return None;
        }
        let waits = queue.has_avail(mem);
        let head = queue.pop_avail_into(mem, descs);
        if head.is_some() || !waits {
            return head;
        }
        queue.ready = false;
        if self.complaints.fetch_add(1, Ordering::Relaxed) < MAX_COMPLAINTS {
            say(format_args!(
                "the guest broke the {name} queue of its network card, which waits for a reset"
            ));
        }
        None
    }
}

/// A frame on its way from the guest.
#[derive(Default)]
struct Outgoing {
    /// Grow-only buffer with the virtio header before the Ethernet frame.
    frame: Vec<u8>,
    /// Valid byte prefix of `frame`.
    len: usize,
    /// The chain of a frame the helper has no room for yet.
    held: Option<u16>,
    /// The helper was asked again after it was told to say when it has room.
    retried: bool,
}

/// A frame on its way to the guest.
#[derive(Default)]
struct Incoming {
    frame: Vec<u8>,
    len: usize,
    /// The guest has no buffer for it yet.
    held: bool,
}

/// Writes a frame behind its virtio header into a chain with room for both, and says how much that was.
fn write_frame(
    mem: &GuestMemory,
    descs: &[Descriptor],
    frame: &[u8],
    partial_csum: Option<(u16, u16)>,
) -> Option<u32> {
    let mut header = [0u8; VIRTIO_NET_HDR_LEN];
    #[cfg(target_os = "linux")]
    if let Some((csum_start, csum_offset)) = partial_csum {
        header[0] = VIRTIO_NET_HDR_F_NEEDS_CSUM;
        header[6..8].copy_from_slice(&csum_start.to_le_bytes());
        header[8..10].copy_from_slice(&csum_offset.to_le_bytes());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = partial_csum;
    // `num_buffers`, which is 1 also for a driver that didn't ask for merged buffers.
    header[10..12].copy_from_slice(&1u16.to_le_bytes());
    let mut parts = [&header[..], frame];
    for desc in descs.iter().filter(|desc| desc.write) {
        let (mut at, mut room) = (desc.addr, desc.len as usize);
        for part in &mut parts {
            let (now, later) = part.split_at(part.len().min(room));
            mem.write_bytes(at, now)?;
            at = at.checked_add(now.len() as u64)?;
            room -= now.len();
            *part = later;
        }
    }
    u32::try_from(header.len() + frame.len()).ok()
}

#[cfg(test)]
#[path = "helper_card/test_guest.rs"]
pub(crate) mod test_guest;
#[cfg(all(test, target_os = "linux"))]
#[path = "helper_card_tests.rs"]
mod tests;
#[cfg(all(test, windows))]
#[path = "helper_card/windows_tests.rs"]
pub(crate) mod tests;
