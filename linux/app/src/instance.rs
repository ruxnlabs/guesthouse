//! One app per session. The first process holds a lock in the app's runtime folder and listens on a
//! socket beside it; a second start finds the lock taken, says on the socket what it was started for
//! (the window, a machine's settings, a report) with the desktop's activation token, and ends.
//!
//! The lock is the kernel's, so it goes with the process however it ends, and a socket left by a
//! process that died is replaced by the next first one. Neither needs a session bus.

use guesthouse_app_core::context::make_private_folder;
use guesthouse_app_core::screen::app_request::AppRequest;
use guesthouse_basics::capped_line::read_capped_line;
use rustix::fs::{FlockOperation, flock};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const LOCK_FILE: &str = "app.lock";
const SOCKET_FILE: &str = "app.sock";
/// A line is a word, a machine's id and a token: far less than this.
const MOST_LINE: usize = 4096;
/// The first process takes the lock a moment before it listens, so a second start that comes in
/// between tries again for a while.
const CONNECT_WAIT: Duration = Duration::from_secs(3);
const CONNECT_AGAIN: Duration = Duration::from_millis(50);
const PRIVATE: u32 = 0o600;

/// What a second start asks of the app that runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub request: AppRequest,
    /// The desktop's token for a window to take the focus with, as the second start was given it.
    pub token: Option<String>,
}

impl Asked {
    fn line(&self) -> String {
        let (word, machine) = match &self.request {
            AppRequest::Window => ("window", ""),
            AppRequest::Settings(id) => ("settings", id.as_str()),
            AppRequest::Report => ("report", ""),
        };
        format!("{word}\t{machine}\t{}\n", self.token.as_deref().unwrap_or(""))
    }

    fn from_line(line: &str) -> Option<Self> {
        let mut parts = line.trim_end_matches('\n').split('\t');
        let (word, machine, token) = (parts.next()?, parts.next()?, parts.next()?);
        let request = match (word, machine) {
            ("window", "") => AppRequest::Window,
            ("settings", id) if !id.is_empty() => AppRequest::Settings(id.to_owned()),
            ("report", "") => AppRequest::Report,
            _ => return None,
        };
        let token = (!token.is_empty()).then(|| token.to_owned());
        Some(Self { request, token })
    }
}

/// The first process's hold on being the app.
pub struct Instance {
    _lock: File,
    listener: UnixListener,
    socket: PathBuf,
}

pub enum Claim {
    First(Instance),
    /// Another process is the app.
    Running,
}

/// Takes being the app in `runtime`, or finds that another process has.
pub fn claim(runtime: &Path) -> io::Result<Claim> {
    make_private_folder(runtime)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(PRIVATE)
        .open(runtime.join(LOCK_FILE))?;
    if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(Claim::Running);
    }
    let socket = runtime.join(SOCKET_FILE);
    // One left by a process that ended without taking it away.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    Ok(Claim::First(Instance { _lock: lock, listener, socket }))
}

/// Tells the app that runs what this start was for.
pub fn send(runtime: &Path, asked: &Asked) -> io::Result<()> {
    let socket = runtime.join(SOCKET_FILE);
    let until = Instant::now() + CONNECT_WAIT;
    let mut stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() >= until => return Err(error),
            Err(_) => thread::sleep(CONNECT_AGAIN),
        }
    };
    stream.write_all(asked.line().as_bytes())
}

impl Instance {
    /// Hears each second start on a thread of its own, for as long as the process runs. Gives the
    /// socket's path, for the app to take away as it ends: the thread is still listening then.
    pub fn listen(self, heard: impl Fn(Asked) + Send + 'static) -> PathBuf {
        let socket = self.socket.clone();
        thread::Builder::new()
            .name("app-instance".into())
            .spawn(move || {
                let Instance { _lock, listener, socket: _ } = &self;
                for stream in listener.incoming().flatten() {
                    let mut reader = BufReader::new(stream);
                    if let Ok(Some(line)) = read_capped_line(&mut reader, MOST_LINE)
                        && let Some(asked) = Asked::from_line(&line)
                    {
                        heard(asked);
                    }
                }
            })
            .expect("spawn the single-instance listener");
        socket
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scratch(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("guesthouse-instance-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn each_ask_goes_across_whole() {
        let asks = [
            Asked { request: AppRequest::Window, token: None },
            Asked { request: AppRequest::Window, token: Some("gnome-shell/Guesthouse/1234-0".into()) },
            Asked { request: AppRequest::Settings("w11".into()), token: Some("t".into()) },
            Asked { request: AppRequest::Report, token: None },
        ];
        for asked in asks {
            assert_eq!(Asked::from_line(&asked.line()), Some(asked));
        }
        assert_eq!(Asked::from_line("settings\t\t\n"), None);
        assert_eq!(Asked::from_line("delete\tw11\t\n"), None);
        assert_eq!(Asked::from_line("window"), None);
    }

    #[test]
    fn a_second_claim_finds_the_first_and_is_heard_by_it() {
        let runtime = scratch("second");
        let Claim::First(first) = claim(&runtime).unwrap() else { panic!("the first claim is the app") };
        assert!(matches!(claim(&runtime).unwrap(), Claim::Running));
        let (heard, hears) = mpsc::channel();
        first.listen(move |asked| heard.send(asked).unwrap());
        let asked = Asked { request: AppRequest::Settings("w11".into()), token: Some("tok".into()) };
        send(&runtime, &asked).unwrap();
        assert_eq!(hears.recv_timeout(Duration::from_secs(5)).unwrap(), asked);
        let _ = std::fs::remove_dir_all(&runtime);
    }

    #[test]
    fn a_socket_left_behind_is_replaced() {
        let runtime = scratch("left");
        make_private_folder(&runtime).unwrap();
        std::fs::write(runtime.join(SOCKET_FILE), "").unwrap();
        assert!(matches!(claim(&runtime).unwrap(), Claim::First(_)));
        let _ = std::fs::remove_dir_all(&runtime);
    }
}
