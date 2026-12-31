//! How the service has its agent end, as when Windows shuts down. The agent has a last word for the host then,
//! which one that is ended by force has not ([`Served::leave`]).
//!
//! The agent makes an event that is named for its process, and the service sets it. The two may be of different
//! versions: an agent from before this has no event and is ended by force, and with a service from before this
//! nobody sets it.

use super::door::Latch;
use crate::broker::windows::sys::Event;
use crate::exec::{Served, lens};
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// How long the service waits for an agent that it asked. Windows gives all services together five seconds
/// when it shuts down, and an agent that isn't gone by then is ended by force as before.
pub const LEAVES_WITHIN: Duration = Duration::from_secs(3);
/// How long what runs for the host has to come to its own end. The desktop session is over by the time that
/// Windows ends its services, and with it all that ran there.
const QUIET_WITHIN: Duration = Duration::from_secs(1);
/// How long the end of all that and the last word may take then.
const LAST_WORD: Duration = Duration::from_millis(1500);
const _: () = assert!(QUIET_WITHIN.as_millis() + LAST_WORD.as_millis() < LEAVES_WITHIN.as_millis());

fn event_name(process: u32) -> String {
    format!(r"Global\GuesthouseAgentLeaves-{process}")
}

/// Has this agent's process end as soon as the service says so, with whatever it is at.
pub fn end_when_asked(served: Arc<Served>, door: Latch) -> io::Result<()> {
    let asked = Event::with_name(&event_name(std::process::id()))?;
    thread::Builder::new().name("agent leaves".to_owned()).spawn(move || {
        if asked.wait() {
            lens::set_disabled(true);
            // The host comes this way while it has no broker.
            door.close();
            served.leave(QUIET_WITHIN, LAST_WORD);
            std::process::exit(super::windows::GAVE_WAY);
        }
    })?;
    Ok(())
}

/// Asks the agent with this process to end. An error if it can't be asked, as one from before this.
pub fn ask(process: u32) -> io::Result<()> {
    Event::open(&event_name(process))?.try_set()
}
