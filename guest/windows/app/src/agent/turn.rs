//! Whose turn it is. A hand-over (`handover.ps1`) stops the service, and tries a new program as a second one,
//! which ends their agents by force. So no agent may have anything of the host's to do from before that until
//! the agent that stays is the one that listens.
//!
//! Three files in the program's folder say so, where only administrators can make any, each open for whoever
//! has it alone. An agent has `agent.lock` while it may take something from the host, and the hand-over
//! `handover.lock` while none may. The agent that waits for the hand-over's end has the port, turns everyone
//! away there and has `waiting.lock`. Windows closes and deletes them with whoever has them, however that ends,
//! so nothing is left to wait for.
//!
//! The hand-over goes on once it could open `agent.lock` too and an agent waits, and not otherwise. An agent
//! of a program from before these files has none of them, so the first one alone says nothing about it. That
//! no agent waits does: one like that has the port as long as it is there.
//!
//! An agent that is asked to go does so at the first moment in which nothing runs for the host, and is started
//! again by the service. One that never has such a moment makes one: it takes nothing new after a while. The
//! one from before the files ends by itself at such a moment too, as its program's file is another by then.

use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

/// How long a hand-over waits for a moment in which nothing runs, before what is new has to wait instead. It
/// is less than `$BusySeconds` in `handover.ps1`, so that what runs by then has some time to end.
const QUIET_WITHIN: Duration = Duration::from_secs(45);
/// How often an agent that may not begin looks whether it may.
const LOOK: Duration = Duration::from_millis(100);

/// Whether an agent is to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// It goes on.
    Stay,
    /// It ends once nothing runs for the host.
    WhenIdle,
    /// As before, and it takes nothing new until then.
    Now,
}

/// What an agent that serves does about a hand-over, or about a new program in its place.
#[derive(Default)]
pub struct Leaving {
    asked_at: Option<Instant>,
}

impl Leaving {
    /// `is_asked` is that a hand-over waits, and `has_changed` that the program is another.
    pub fn way(&mut self, is_asked: bool, has_changed: bool) -> Way {
        // A hand-over that gave up counts for nothing with the next.
        self.asked_at = is_asked.then(|| self.asked_at.unwrap_or_else(Instant::now));
        match self.asked_at {
            Some(at) if at.elapsed() >= QUIET_WITHIN => Way::Now,
            Some(_) => Way::WhenIdle,
            None if has_changed => Way::WhenIdle,
            None => Way::Stay,
        }
    }
}

/// Closes the connection of everyone who comes while `is_so`, with nothing read. The port is open meanwhile,
/// which is what the hand-over looks for.
pub fn turn_away(listener: &TcpListener, mut is_so: impl FnMut() -> bool) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    while is_so() {
        while listener.accept().is_ok() {}
        thread::sleep(LOOK);
    }
    listener.set_nonblocking(false)
}

#[cfg(windows)]
pub use files::Turn;

#[cfg(windows)]
mod files {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    /// This agent's side of the files.
    pub struct Turn {
        agent: PathBuf,
        handover: PathBuf,
        waiting: PathBuf,
        /// `agent.lock`, for as long as this agent serves.
        held: Option<File>,
        /// `waiting.lock`, for as long as it waits.
        waits: Option<File>,
    }

    impl Turn {
        pub fn new(folder: &Path) -> Self {
            let [agent, handover, waiting] =
                ["agent.lock", "handover.lock", "waiting.lock"].map(|name| folder.join(name));
            Self { agent, handover, waiting, held: None, waits: None }
        }

        /// Whether a hand-over has its file open. One that is only there was left by a power cut.
        pub fn is_asked(&self) -> bool {
            match File::open(&self.handover) {
                Ok(left) => {
                    drop(left);
                    let _ = fs::remove_file(&self.handover);
                    false
                }
                Err(error) => is_shut(&error),
            }
        }

        /// Whether this agent has to wait before it serves, which its file says for as long as it does. If not,
        /// it has the one of an agent that serves, unless Windows doesn't let it have that for another reason
        /// than a hand-over: a guest without an agent would be worse, and no hand-over goes on then.
        ///
        /// For an agent that has the port and turns everyone away: the hand-over goes on for that.
        pub fn has_to_wait(&mut self) -> bool {
            let mut waits = self.is_asked();
            if !waits {
                self.keep();
                // The hand-over has its own file before it tries this one.
                waits = self.held.is_none() && self.is_asked();
            }
            if !waits {
                self.waits = None;
            } else if self.waits.is_none() {
                self.waits = take(&self.waiting);
            }
            waits
        }

        /// Takes the file of an agent that serves if it isn't this one's yet.
        pub fn keep(&mut self) {
            if self.held.is_none() {
                self.held = take(&self.agent);
            }
        }
    }

    /// Opens a file for this process alone, which goes with it.
    fn take(path: &Path) -> Option<File> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false).share_mode(0);
        options.custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(path).ok()
    }

    fn is_shut(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn hand_over(folder: &Path, name: &str) -> io::Result<File> {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false).share_mode(0);
            options.custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(folder.join(name))
        }

        #[test]
        fn an_agent_and_a_hand_over_never_both_have_their_turn() {
            let folder = std::env::temp_dir().join(format!("guesthouse-turn-{}", std::process::id()));
            fs::create_dir_all(&folder).unwrap();
            let mut serving = Turn::new(&folder);
            assert!(!serving.has_to_wait() && serving.held.is_some() && serving.waits.is_none());
            let asking = hand_over(&folder, "handover.lock").unwrap();
            assert!(serving.is_asked());
            assert!(hand_over(&folder, "agent.lock").is_err(), "the agent still serves");
            drop(serving);
            let taken = hand_over(&folder, "agent.lock").unwrap();
            let mut next = Turn::new(&folder);
            assert!(next.has_to_wait() && next.held.is_none());
            assert!(
                next.has_to_wait() && hand_over(&folder, "waiting.lock").is_err(),
                "it says that it waits"
            );
            drop((taken, asking));
            assert!(!next.has_to_wait() && next.held.is_some());
            assert!(hand_over(&folder, "waiting.lock").is_ok(), "it serves");
            drop(next);
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 0, "they went with whoever had them");
            // As after a power cut.
            fs::write(folder.join("handover.lock"), "").unwrap();
            assert!(!Turn::new(&folder).is_asked());
            fs::remove_dir(&folder).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_hand_over_waits_for_a_quiet_moment_before_anything_new_has_to_wait() {
        let mut leaving = Leaving::default();
        assert_eq!(leaving.way(false, false), Way::Stay);
        assert_eq!(leaving.way(false, true), Way::WhenIdle);
        assert_eq!(leaving.way(true, true), Way::WhenIdle);
        leaving.asked_at = Instant::now().checked_sub(QUIET_WITHIN);
        assert_eq!(leaving.way(true, false), Way::Now);
        // It gave up, and the next one has its whole time again.
        assert_eq!(leaving.way(false, false), Way::Stay);
        assert_eq!(leaving.way(true, false), Way::WhenIdle);
    }

    #[test]
    fn whoever_comes_during_a_hand_over_is_turned_away_and_the_next_is_not() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let is_over = Arc::new(AtomicBool::new(false));
        let over = is_over.clone();
        let waiting = thread::spawn(move || {
            turn_away(&listener, || !over.load(Ordering::SeqCst)).unwrap();
            listener
        });
        for _ in 0..2 {
            let mut early = TcpStream::connect(address).unwrap();
            early.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(early.read(&mut [0]).unwrap(), 0, "it is closed");
        }
        is_over.store(true, Ordering::SeqCst);
        let listener = waiting.join().unwrap();
        let _late = TcpStream::connect(address).unwrap();
        assert!(listener.accept().is_ok());
    }
}
