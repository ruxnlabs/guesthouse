// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One Hyper-V socket is one VMBus byte pipe. The host supplies the
//! nonblocking stream and runs bounded turns outside the VMBus callbacks.

mod pipe;
#[cfg(test)]
mod tests;

use std::io::{self, Read, Write};
use std::sync::Mutex;

use super::vmbus::{VMBUS_SOCKET_FLAGS, VmbusChannelConfig, VmbusChannelHandle, VmbusDevice, VmbusGuid};
use crate::error::VmmError;
use pipe::{Pipe, Tail};

/// Guesthouse's Windows services use the Hyper-V vsock GUID template.
/// Only the Plan 9 client in the guest can initiate a connection to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Agent,
    Clipboard,
    Session,
    Share,
}

impl Service {
    pub const fn id(self) -> VmbusGuid {
        let port = match self {
            Self::Agent => 8765,
            Self::Clipboard => 8766,
            Self::Session => 0x4749, // guesthouse_frames_core::wire::SESSION_PORT
            Self::Share => 50001,    // guesthouse_hcs::schema::PLAN9_WINDOWS_PORT
        };
        VmbusGuid::from_fields(port, 0xfacb, 0x11e6, [0xbd, 0x58, 0x64, 0, 0x6a, 0x79, 0x86, 0xd3])
    }
}

/// Both directions can shut down independently.
pub trait Stream: Read + Write {
    fn shutdown_write(&self) -> io::Result<()>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Work {
    Opening,
    Closed,
    /// The guest closed the channel without ending its byte stream.
    Truncated,
    Again,
    Wait {
        read: bool,
        write: bool,
        /// A write to the guest or the last FIN is still outstanding.
        draining: bool,
        progress: bool,
        half_closed: bool,
    },
}

#[derive(Default)]
enum State {
    #[default]
    Offered,
    Open(Box<Pipe>),
    Closing(Tail),
    Closed,
}

pub struct HvSocket {
    service: Service,
    endpoint: VmbusGuid,
    wake: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
}

impl HvSocket {
    pub fn new(service: Service, endpoint: VmbusGuid, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self { service, endpoint, wake: Box::new(wake), state: Mutex::default() }
    }

    pub fn is_open(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Open(_))
    }

    pub fn is_closed(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Closed)
    }

    pub fn service(&self, stream: &mut impl Stream) -> Result<Work, VmmError> {
        let mut state = self.state.lock().unwrap();
        match &mut *state {
            State::Offered => Ok(Work::Opening),
            State::Closed => Ok(Work::Closed),
            State::Open(pipe) => pipe.run(stream),
            State::Closing(tail) => {
                let result = tail.flush(stream);
                if matches!(result, Ok(Work::Closed | Work::Truncated) | Err(_)) {
                    *state = State::Closed;
                }
                result
            }
        }
    }
}

impl VmbusDevice for HvSocket {
    fn name(&self) -> &'static str {
        "hvsock"
    }

    fn config(&self) -> VmbusChannelConfig {
        // Byte pipe (type zero), parent partition, no container or silo.
        const GUEST_ACCEPT: usize = 4;
        const VERSION: usize = 6;
        const RS5: u32 = 1;
        let mut user_data = [0; 120];
        user_data[GUEST_ACCEPT] = u8::from(self.service != Service::Share);
        user_data[VERSION..VERSION + 4].copy_from_slice(&RS5.to_le_bytes());
        VmbusChannelConfig {
            class_id: self.service.id(),
            instance_id: self.endpoint,
            channel_flags: VMBUS_SOCKET_FLAGS,
            mmio_size_mb: 0,
            user_data,
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, _: &[u8; 120]) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::Offered) {
            return Err(VmmError::Busy);
        }
        *state = State::Open(Box::new(Pipe::new(channel)));
        drop(state);
        (self.wake)();
        Ok(())
    }

    fn on_guest_closing(&self) {
        let mut state = self.state.lock().unwrap();
        if let State::Open(pipe) = &*state {
            *state = pipe.take_tail().map_or(State::Closed, State::Closing);
        }
    }

    fn on_close(&self) {
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::Closing(_)) {
            *state = State::Closed;
        }
        drop(state);
        (self.wake)();
    }

    fn on_reset(&self) {
        *self.state.lock().unwrap() = State::Closed;
        (self.wake)();
    }

    fn on_notify(&self, _: &VmbusChannelHandle) {
        (self.wake)();
    }
}
