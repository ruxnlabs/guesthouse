// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One Hyper-V synthetic Ethernet adapter. The host supplies a nonblocking
//! frame port and schedules the work, so neither the protocol nor the device
//! needs a socket, a hypervisor handle or an OS-specific wait primitive.

mod nvsp;
mod oid;
mod rndis;

use std::sync::Mutex;

use super::vmbus::{VmbusChannelConfig, VmbusChannelHandle, VmbusDevice, VmbusGuid};
use crate::error::VmmError;
use nvsp::Session;

const NETWORK: VmbusGuid =
    VmbusGuid::from_fields(0xf861_5163, 0xdf3e, 0x46c5, [0x91, 0x3f, 0xf2, 0xd2, 0xf9, 0x65, 0xed, 0x0e]);
const ETHERNET_HEADER: usize = 14;

/// Only the host's network backend decides where a frame may go.
pub trait FramePort {
    /// False means the same frame must be tried again once space is available.
    fn transmit(&mut self, frame: &[u8]) -> bool;
    fn receive(&mut self, frame: &mut Vec<u8>) -> bool;
    fn connected(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Work {
    /// Discard traffic from the previous guest outside the device lock, then call again.
    ResetPort,
    Again,
    Wait,
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    reset: bool,
    paused: bool,
}

pub struct NetVsp {
    mac: [u8; 6],
    mtu: u16,
    wake: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
}

impl NetVsp {
    pub fn new(mac: [u8; 6], mtu: u16, wake: impl Fn() + Send + Sync + 'static) -> Result<Self, VmmError> {
        if !(576..=1500).contains(&mtu) {
            return Err(VmmError::bad_argument("netvsp needs an MTU in 576..=1500"));
        }
        Ok(Self { mac, mtu, wake: Box::new(wake), state: Mutex::default() })
    }

    pub fn set_paused(&self, paused: bool) {
        self.state.lock().unwrap().paused = paused;
        (self.wake)();
    }

    /// Called by one worker. A bounded turn lets pause and channel close
    /// take the lock even when the guest continuously refills the ring.
    pub fn service(&self, port: &mut impl FramePort) -> Result<Work, VmmError> {
        let mut state = self.state.lock().unwrap();
        if state.paused {
            return Ok(Work::Wait);
        }
        if std::mem::take(&mut state.reset) {
            return Ok(Work::ResetPort);
        }
        let Some(session) = &mut state.session else { return Ok(Work::Wait) };
        let result = session.run(port);
        if result.is_err() {
            // A failed signal can follow publication. Never retry a packet
            // whose ownership may already have passed to the guest.
            state.session = None;
        }
        result
    }
}

impl VmbusDevice for NetVsp {
    fn name(&self) -> &'static str {
        "netvsp"
    }

    fn config(&self) -> VmbusChannelConfig {
        // Keep the PnP identity stable across boots and distinct for the private link.
        let mut instance =
            VmbusGuid::from_fields(0x7143_2109, 0x077c, 0x44be, [0x95, 0x61, 0, 0, 0, 0, 0, 0]);
        instance.0[10..].copy_from_slice(&self.mac);
        VmbusChannelConfig {
            class_id: NETWORK,
            instance_id: instance,
            channel_flags: 0,
            mmio_size_mb: 0,
            user_data: [0; 120],
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, _: &[u8; 120]) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap();
        state.session = Some(Session::new(channel, self.mac, self.mtu));
        state.reset = true;
        drop(state);
        (self.wake)();
        Ok(())
    }

    fn on_close(&self) {
        let mut state = self.state.lock().unwrap();
        state.session = None;
        state.reset = false;
        drop(state);
        (self.wake)();
    }

    fn on_notify(&self, _: &VmbusChannelHandle) {
        (self.wake)();
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..)?.first_chunk().copied()?))
}

fn words(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|x| x.to_le_bytes()).collect()
}
