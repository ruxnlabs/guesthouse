//! The agent in a guest: whether it may run here at all, and what it runs with.

use super::door::{Door, End, LINE_TIME};
use super::leave::end_when_asked;
use super::shell::Shell;
use super::turn::{Leaving, Turn, Way, turn_away};
use super::{Options, Token, Watched};
use crate::broker::append_log;
use crate::broker::windows::sys::{JoinResult, join_within};
use crate::controller;
use crate::exec::{Served, lens, spawn_serial_listener};
use crate::stamp::now;
use crate::viewer::windows::nonce;
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

/// How the agent ends. The service, which starts it again, tells them apart.
pub(super) const GAVE_WAY: i32 = 0;
const CANT_LISTEN: i32 = 1;
const NO_TOKEN: i32 = 2;
const NO_CONTROLLER: i32 = 3;

/// One look at Windows' list of devices can fail, early in a start for one.
const CONTROLLER_LOOKS: u32 = 5;
const BETWEEN_LOOKS: Duration = Duration::from_secs(2);
/// How long an agent that gives way has for its last word to the host's broker, and how often it looks. One
/// that waits for a host's first word has none to say.
const LAST_WORD: Duration = Duration::from_millis(500);
const BETWEEN_WORDS: Duration = Duration::from_millis(10);

/// Runs the agent until another is to take its place; the exit code. On a PC that starts the same Windows
/// nothing of ours may listen, so the controller comes first. The port comes last, as to the hand-over
/// an agent that listens is one that works. During a hand-over it does no more than that.
pub fn run(options: &Options) -> i32 {
    if !options.any_machine && !has_controller() {
        eprintln!("this is no VM of Guesthouse's: its serial controller is not there");
        return NO_CONTROLLER;
    }
    let Some(token) = Token::read(&options.token_file) else {
        eprintln!("there is no token in {}", options.token_file.display());
        return NO_TOKEN;
    };
    let Ok(own) = std::env::current_exe() else {
        eprintln!("the file of this program was not found");
        return CANT_LISTEN;
    };
    let mut watched = options.restart_on_change.then(|| Watched::new(&own));
    let folder = own.parent().unwrap_or(Path::new(r"C:\")).to_owned();
    let (mut turn, mut leaving) = (Turn::new(&folder), Leaving::default());
    let door = TcpListener::bind((options.listen_address, options.port)).and_then(|listener| {
        turn_away(&listener, || turn.has_to_wait())?;
        Door::open(listener, options.host_address, token, LINE_TIME, nonce)
    });
    let door = match door {
        Ok(door) => door,
        Err(why) => {
            eprintln!("the agent can't listen on port {}: {why}", options.port);
            return CANT_LISTEN;
        }
    };
    // This is the one agent that serves now, so whatever Lens has running is nobody's.
    lens::stop_leftovers();
    super::hvsock::serve(door.sealed_entry());
    let mut shell = Shell::new(powershell(), folder, nonce);
    // The host's broker has a port of its own, which needs no token: only the host can have its other end.
    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(Served::default());
    let listener = spawn_serial_listener(stop.clone(), served.clone());
    if let Err(why) = end_when_asked(served.clone(), door.latch()) {
        let log = options.token_file.with_file_name(crate::service::LOG_NAME);
        let line = format!("{} the agent can't be asked to end, so it will be ended by force: {why}", now());
        append_log(&log, &line);
    }
    let end = door.serve(
        |script| shell.run(script),
        || {
            turn.keep();
            let way = leaving.way(turn.is_asked(), watched.as_mut().is_some_and(Watched::has_changed));
            served.refuse_new(way == Way::Now);
            way
        },
        || served.end_if_idle(),
    );
    // Disable new Lens captures immediately at shutdown entry, before waiting for the last word.
    lens::set_disabled(true);
    // With nothing running for the broker the listener ends by itself, after a last word.
    let until = Instant::now().checked_add(LAST_WORD);
    while served.is_over() && listener.as_ref().is_some_and(|it| !it.is_finished()) {
        let Some(remaining) = until.map(|until| until.saturating_duration_since(Instant::now())) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(BETWEEN_WORDS));
    }
    // The next agent can only have the port once this one lets go of it. Nothing runs for the broker any more
    // unless the listener on the network is gone, and then it is ended first, which has a limit of its own.
    stop.store(true, Ordering::SeqCst);
    let pending_listener = listener.and_then(|handle| match join_within(handle, SERIAL_LISTENER_JOIN_WAIT) {
        JoinResult::Joined(ok) => {
            if !ok {
                eprintln!("serial listener ended unexpectedly during shutdown");
            }
            None
        }
        JoinResult::TimedOut(handle) => Some(handle),
    });
    let _ = drain_lens_on_shutdown();
    if let Some(handle) = pending_listener {
        let _ = join_within(handle, Duration::ZERO);
    }
    shell.end();
    match end {
        End::Changed => GAVE_WAY,
        End::NoListener => CANT_LISTEN,
    }
}

const SERIAL_LISTENER_JOIN_WAIT: Duration = Duration::from_secs(2);
const SERIAL_DRAIN_WITHIN: Duration = Duration::from_secs(12);
const SERIAL_DUMP_CLEANUP_WAIT: Duration = Duration::from_millis(500);
const SERIAL_ETW_JOIN_WAIT: Duration = Duration::from_secs(1);

fn drain_lens_on_shutdown() -> bool {
    let drained = lens::drain(SERIAL_DRAIN_WITHIN);
    if !drained {
        lens::force_cleanup_on_shutdown(SERIAL_DUMP_CLEANUP_WAIT, SERIAL_ETW_JOIN_WAIT);
    }
    drained
}

fn has_controller() -> bool {
    (0..CONTROLLER_LOOKS).any(|look| {
        if look > 0 {
            thread::sleep(BETWEEN_LOOKS);
        }
        controller::here() == Some(true)
    })
}

/// Windows' own PowerShell by its whole path: SYSTEM is not to run what somebody put in the way of a
/// search.
fn powershell() -> PathBuf {
    let windows = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Keeps a connection from the programs that are started while it is open. Windows gives an accepted one
/// to all of them, and they would hold it open after the agent has closed it.
pub fn keep_from_children(stream: &TcpStream) {
    // SAFETY: the socket is open for as long as the stream is borrowed.
    unsafe { SetHandleInformation(stream.as_raw_socket() as _, HANDLE_FLAG_INHERIT, 0) };
}
