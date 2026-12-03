//! The guest's sockets as the service hands them over on the viewer's standard input
//! (`guesthouse_hcs::hvsock::handoff`): the first record as the viewer starts, then one for each
//! socket that answers later, read on a thread of its own that wakes the window's thread with an
//! event, as [`crate::link`] does for the guest's packets.

use std::io::Read;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use guesthouse_hcs::hvsock::HvStream;
use guesthouse_hcs::hvsock::handoff::Handoff;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use crate::link::{Event, Link};

/// Records still to come.
pub struct Later {
    records: Receiver<Result<Handoff, String>>,
    arrived: Arc<Event>,
}

impl Later {
    /// Reads `input`'s further records on a thread of its own until it closes.
    pub fn read(mut input: impl Read + Send + 'static) -> Result<Self, String> {
        // SAFETY: a new auto-reset event, owned by `Event`.
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|error| error.to_string())?;
        let arrived = Arc::new(Event(event));
        let (sender, records) = channel();
        let wake = Arc::clone(&arrived);
        std::thread::Builder::new()
            .name("hand-over reader".into())
            .spawn(move || {
                loop {
                    let record = match Handoff::read_record(&mut input) {
                        Ok(Some(record)) => Ok(record),
                        Ok(None) => break,
                        Err(error) => Err(error),
                    };
                    let broken = record.is_err();
                    if sender.send(record).is_err() {
                        break;
                    }
                    // SAFETY: the event lives while `wake` does.
                    let _ = unsafe { SetEvent(wake.0) };
                    if broken {
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { records, arrived })
    }

    /// Set when a record has come; [`Later::take`] then has it.
    pub fn arrived(&self) -> HANDLE {
        self.arrived.0
    }

    pub fn take(&self) -> Vec<Result<Handoff, String>> {
        self.records.try_iter().collect()
    }
}

/// A socket handed over, read as the guest's packets.
pub fn link(shared: &[u8]) -> Result<Link, String> {
    HvStream::from_shared(shared).map_err(|error| error.to_string()).and_then(Link::from_stream)
}
