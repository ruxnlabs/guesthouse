// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Connect synthetic adapters to the same helper rings as virtio-net.
//! The worker does the transfers and resets. The control thread stops the clock during a pause.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use guesthouse_bus_host::net::{FramePush, NetHelperFrameBridge};

use super::MachineConfig;
use crate::devices::netvsp::{FramePort, NetVsp, Work};
use crate::devices::vmbus::VmbusBridge;
use crate::os::{EventPoller, PollEvent, WakePipe};

const DRIVER: u64 = 1;
const HELPER: u64 = 2;

pub(crate) fn attach(cfg: &MachineConfig, bus: &VmbusBridge) -> Result<Vec<Card>, String> {
    let mut cards = Vec::new();
    if cfg.net_card != crate::machine::NetCard::HyperV {
        return Ok(cards);
    }
    let first = (&cfg.net_helper_sock, Some(cfg.mac), "--net-helper-sock");
    let link = (&cfg.link_net_helper_sock, cfg.link_net_mac, "--link-net-helper-sock");
    for (helper, mac, flag) in [first, link] {
        let (Some(helper), Some(mac)) = (helper, mac) else { continue };
        let bridge = NetHelperFrameBridge::connect_unwatched(
            &cfg.run_dir,
            helper,
            mac,
            u32::from(cfg.mtu),
            cfg.net_host_loopback,
        )
        .map_err(|e| format!("connect {flag} {}: {e}", helper.display()))?;
        let wake = Arc::new(WakePipe::new().map_err(|e| format!("netvsp wake: {e}"))?);
        let kick = Arc::clone(&wake);
        let device = Arc::new(NetVsp::new(mac, cfg.mtu, move || kick.wake()).map_err(|e| e.to_string())?);
        bus.register_device(device.clone()).map_err(|e| format!("register netvsp: {e}"))?;
        let shared = Arc::new(Shared { bridge, device, wake, stop: AtomicBool::new(false) });
        cards.push(Card { shared, worker: Mutex::default() });
    }
    Ok(cards)
}

pub(crate) struct Card {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct Shared {
    bridge: NetHelperFrameBridge,
    device: Arc<NetVsp>,
    wake: Arc<WakePipe>,
    stop: AtomicBool,
}

pub(crate) struct Control(Arc<Shared>);

impl Control {
    pub(crate) fn set_paused(&self, paused: bool) {
        self.0.device.set_paused(paused);
        self.0.bridge.hold_guest(paused);
    }
}

impl Card {
    pub(crate) fn control(&self) -> Control {
        Control(self.shared.clone())
    }

    #[cfg(test)]
    pub fn device(&self) -> Arc<NetVsp> {
        Arc::clone(&self.shared.device)
    }

    pub fn start(&self) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap();
        if worker.is_none() {
            let shared = Arc::clone(&self.shared);
            let poller = EventPoller::new()?;
            poller.register(shared.wake.read_raw(), DRIVER, true, false)?;
            let fd = shared.bridge.wake_fd().ok_or_else(|| io::Error::other("no net helper wake"))?;
            poller.register(fd, HELPER, true, false)?;
            *worker = Some(thread::Builder::new().name("netvsp".into()).spawn(move || {
                if let Err(e) = shared.run(&poller) {
                    eprintln!("guesthouse-vmm: netvsp worker stopped: {e}");
                }
            })?);
        }
        Ok(())
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.force_wake();
        if let Some(thread) = self.worker.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

struct Port<'a> {
    bridge: &'a NetHelperFrameBridge,
    connected: bool,
}

impl FramePort for Port<'_> {
    fn transmit(&mut self, frame: &[u8]) -> bool {
        self.bridge.push_frame(frame) != FramePush::Full
    }

    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        self.bridge.recv_frame(frame)
    }

    fn connected(&self) -> bool {
        self.connected
    }
}

impl Shared {
    fn run(&self, poller: &EventPoller) -> io::Result<()> {
        let mut events = [PollEvent::default(); 2];
        let mut port = Port { bridge: &self.bridge, connected: true };
        let mut armed = false;
        let mut complaints = 0;
        while !self.stop.load(Ordering::Acquire) {
            match self.device.service(&mut port) {
                Ok(Work::ResetPort) => {
                    if port.connected {
                        self.bridge.reset();
                    }
                    armed = false;
                    continue;
                }
                Ok(Work::Again) => {
                    armed = false;
                    continue;
                }
                Ok(Work::Wait) if !armed => {
                    // Recheck both RX and any blocked TX after arming. Either
                    // might have changed while notifications were suppressed.
                    self.bridge.arm_rx_irq();
                    armed = true;
                    continue;
                }
                Err(e) if complaints < 4 => {
                    complaints += 1;
                    eprintln!("guesthouse-vmm: netvsp waiting for the guest to reopen its channel: {e}");
                }
                _ => {}
            }
            armed = false;
            let count = match poller.wait(&mut events, None) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            for event in &events[..count] {
                if event.token == DRIVER {
                    self.wake.drain();
                } else if event.token == HELPER && !self.bridge.take_wakes() {
                    port.connected = false;
                    if let Some(fd) = self.bridge.wake_fd() {
                        poller.deregister(fd)?;
                    }
                }
            }
        }
        Ok(())
    }
}
