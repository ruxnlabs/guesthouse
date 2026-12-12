//! A connected helper: commands go out with a number, and each answer comes back with its own.

use super::super::{LineReader, MOST_ANSWER, Reply, framed, parse_done};
use super::pipe::Pipe;
use std::collections::HashMap;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long a command may take to go out before the helper counts as gone: one that stops reading
/// can't hold up the agent.
const WRITE: Duration = Duration::from_millis(10000);

/// A flag threads wait for, as C#'s ManualResetEvent.
pub struct Flag {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Flag {
    pub fn new(set: bool) -> Self {
        Self { set: Mutex::new(set), changed: Condvar::new() }
    }

    pub fn set(&self) {
        *self.set.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    pub fn reset(&self) {
        *self.set.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }

    /// Waits up to the time given for it to be set; true when it is.
    pub fn wait(&self, wait: Duration) -> bool {
        let set = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        let (set, _) =
            self.changed.wait_timeout_while(set, wait, |set| !*set).unwrap_or_else(PoisonError::into_inner);
        *set
    }
}

struct State {
    /// Where the answer to each command sent goes, by its number.
    waiting: HashMap<i32, Sender<Reply>>,
    next: i32,
    works: i32,
    closed: bool,
}

pub struct HelperLink {
    pub session: i32,
    pub sid: String,
    /// The logon of the session's user.
    pub logon: i64,
    /// Set while no console's work runs in the session.
    pub ready: Flag,
    pipe: Pipe,
    writing: Mutex<()>,
    state: Mutex<State>,
}

impl HelperLink {
    pub fn new(session: i32, sid: String, logon: i64, pipe: Pipe) -> Self {
        Self {
            session,
            sid,
            logon,
            ready: Flag::new(true),
            pipe,
            writing: Mutex::new(()),
            state: Mutex::new(State { waiting: HashMap::new(), next: 0, works: 0, closed: false }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends a command, VERB REST as VERB ID REST, and waits for its answer: nothing when none comes
    /// in time or the helper goes. A wait below nothing, as C#'s sum past its most of an int made,
    /// sends the command and gives up on it.
    pub fn ask(&self, command: &str, wait_ms: i32) -> Option<Reply> {
        let (answer, answered) = channel();
        let id = {
            let mut state = self.state();
            if state.closed {
                return None;
            }
            state.next = state.next.wrapping_add(1);
            let id = state.next;
            state.waiting.insert(id, answer);
            id
        };
        let line = format!("{}\n", framed(command, id));
        let sent = {
            let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
            self.pipe.write_all(line.as_bytes(), WRITE)
        };
        let reply = if !sent {
            self.close();
            None
        } else if wait_ms < 0 {
            None
        } else {
            answered.recv_timeout(Duration::from_millis(wait_ms as u64)).ok()
        };
        self.state().waiting.remove(&id);
        reply
    }

    /// Whether the helper went, or was replaced: nothing sent on the link reaches it.
    pub fn closed(&self) -> bool {
        self.state().closed
    }

    /// The console's work begins in the session, and requests to it wait, or it ends. A link that
    /// closed has no work begun: false.
    pub fn begin_work(&self) -> bool {
        let mut state = self.state();
        if state.closed {
            return false;
        }
        state.works += 1;
        self.ready.reset();
        true
    }

    pub fn end_work(&self) {
        let mut state = self.state();
        state.works -= 1;
        if state.works <= 0 || state.closed {
            self.ready.set();
        }
    }

    /// Reads answers until the helper goes: "done ID CODE OUTPUT".
    pub fn pump(&self, mut reader: LineReader<Pipe>) {
        while let Some(line) = reader.read_line(None, MOST_ANSWER) {
            let Some((id, reply)) = parse_done(&line) else { continue };
            if let Some(answer) = self.state().waiting.get(&id) {
                let _ = answer.send(reply);
            }
        }
        self.close();
    }

    pub fn close(&self) {
        {
            let mut state = self.state();
            if state.closed {
                return;
            }
            state.closed = true;
            // Each ask waiting hears that no answer comes.
            state.waiting.clear();
        }
        self.ready.set();
        self.pipe.close();
    }
}
