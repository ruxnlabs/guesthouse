//! The Hyper-V socket to a guest's screen, in the shared wire's packets: a thread of its own reads
//! and parses them and wakes the window's thread with an event; the window's thread writes.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

use guesthouse_frames_core::wire::{GUEST_PORT, Packet, Reassembly};
use guesthouse_hcs::hvsock::HvStream;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

/// An event both threads hold, closed when the last lets go.
pub(crate) struct Event(pub(crate) HANDLE);

// SAFETY: an event handle may be set and waited on from any thread.
unsafe impl Send for Event {}
// SAFETY: as above; nothing here changes the handle.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's own.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub struct Link {
    stream: HvStream,
    packets: Receiver<Result<Packet, String>>,
    arrived: Arc<Event>,
}

impl Link {
    /// Connects to the guest's screen and starts reading it.
    pub fn connect(vm: u128) -> Result<Self, String> {
        Self::connect_to(vm, GUEST_PORT, Duration::from_secs(5))
    }

    /// Connects to another of the guest's ports, as a Windows guest's session helper's.
    pub fn connect_to(vm: u128, port: u32, patience: Duration) -> Result<Self, String> {
        let stream = HvStream::connect(vm, port, patience)
            .map_err(|error| format!("connecting to the guest's port {port}: {error}"))?;
        Self::from_stream(stream)
    }

    /// A connection made elsewhere: the service connects the guest's sockets and hands them to
    /// the viewer, which may not connect to a VM itself.
    pub fn from_stream(stream: HvStream) -> Result<Self, String> {
        // SAFETY: a new auto-reset event, owned by `Event`.
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|error| error.to_string())?;
        let arrived = Arc::new(Event(event));
        let (sender, packets) = channel();
        let mut reader = stream.clone();
        let wake = Arc::clone(&arrived);
        thread::Builder::new()
            .name("guest screen reader".into())
            .spawn(move || {
                let mut incoming = Reassembly::default();
                let mut bytes = vec![0u8; 64 * 1024];
                let ended = loop {
                    let read = match reader.read(&mut bytes) {
                        Ok(0) => break "the guest closed the stream".to_owned(),
                        Ok(read) => read,
                        Err(error) => break format!("reading: {error}"),
                    };
                    incoming.feed(&bytes[..read]);
                    let mut broken = None;
                    loop {
                        match incoming.take() {
                            Ok(Some(packet)) => {
                                if sender.send(Ok(packet)).is_err() {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                broken = Some(format!("the stream: {error}"));
                                break;
                            }
                        }
                    }
                    // SAFETY: the event lives while `wake` does.
                    let _ = unsafe { SetEvent(wake.0) };
                    if let Some(broken) = broken {
                        break broken;
                    }
                };
                let _ = sender.send(Err(ended));
                // SAFETY: as above.
                let _ = unsafe { SetEvent(wake.0) };
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { stream, packets, arrived })
    }

    /// Set when packets have come; [`Link::take`] then has them.
    pub fn arrived(&self) -> HANDLE {
        self.arrived.0
    }

    /// The packets that have come, and an `Err` once the stream has ended.
    pub fn take(&self) -> Vec<Result<Packet, String>> {
        self.packets.try_iter().collect()
    }

    pub fn send(&mut self, packets: Vec<Packet>) -> std::io::Result<()> {
        for packet in packets {
            self.stream.write_all(&packet.encode())?;
        }
        Ok(())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Ends the reader's blocking read; it then finds the channel gone and returns.
        self.stream.close();
    }
}
