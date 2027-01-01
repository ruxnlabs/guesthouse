//! The agent in a guest: whether it may run here at all, and what it runs with.

use super::door::{Door, End, LINE_TIME};
use super::leave::end_when_asked;
use super::shell::Shell;
use super::turn::{Leaving, Turn, Way, turn_away};
use super::{Options, Token, Watched, release_instance_guard_if_drained, stop_serial_serving};
use crate::broker::append_log;
use crate::broker::windows::sys::{Event, JoinResult, join_within};
use crate::controller;
use crate::exec::{Served, lens, spawn_serial_listener};
use crate::stamp::now;
use crate::viewer::windows::nonce;
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::{AsRawHandle, AsRawSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HANDLE_FLAG_INHERIT,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};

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
    // Disable Lens before opening `Door` (and before `hvsock::serve`) because `Door::open` starts
    // accepting `frames1` connections immediately; only enable Lens after we own the shared guard.
    lens::set_disabled(true);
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
    // Acquire the shared v2-serial/Lens ownership guard only after handover (`Turn`) completes so
    // two full agents still hand over cleanly, while mixed-mode operation with `agent-v2` never
    // tears down or contends for the other's serial port, ETW sessions, or volatile LocalDumps.
    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(Served::default());
    let (serial_guard, listener) = match acquire_serial_guard_with_retry() {
        Ok(guard) => {
            lens::stop_leftovers();
            lens::set_disabled(false);
            let listener = spawn_serial_listener(stop.clone(), served.clone());
            (Some(guard), listener)
        }
        Err(why) => {
            lens::set_disabled(true);
            let log = options.token_file.with_file_name(crate::service::LOG_NAME);
            let line = format!(
                "{} serial v2 listener and Lens skipped because another instance owns them: {why}",
                now()
            );
            append_log(&log, &line);
            (None, None)
        }
    };
    super::hvsock::serve(door.sealed_entry());
    let mut shell = Shell::new(powershell(), folder, nonce);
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
        JoinResult::Joined(_) => None,
        JoinResult::TimedOut(handle) => Some(handle),
    });
    let drained = serial_guard.is_some() && drain_lens_on_shutdown();
    if let Some(handle) = pending_listener {
        let _ = join_within(handle, Duration::ZERO);
    }
    if let Some(guard) = serial_guard {
        release_instance_guard_if_drained(guard, drained);
    }
    shell.end();
    match end {
        End::Changed => GAVE_WAY,
        End::NoListener => CANT_LISTEN,
    }
}

/// Named event guarding single-instance ownership of the v2 serial port and Lens ETW/LocalDumps.
const SERIAL_INSTANCE_EVENT: &str = r"Global\GuesthouseAgentV2";
/// Named event signaled by `stop-agent-v2` to trigger an orderly shutdown of `agent-v2`.
const SERIAL_STOP_EVENT: &str = r"Global\GuesthouseAgentV2Stop";
/// Named manual-reset event signaled by `agent-v2` only after controller check, leftover cleanup,
/// and serial listener startup have all completed.
const SERIAL_READY_EVENT: &str = r"Global\GuesthouseAgentV2Ready";
/// Explicit DACL allowing only SYSTEM (`SY`) and local Administrators (`BA`) on the named events. An event is
/// there as long as anyone has it open, so nobody else may keep the guard from going away.
const SERIAL_EVENT_RULES: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
/// The same for the ready event, which whoever is signed in (`AU`) may also wait for (`SYNCHRONIZE`), but not
/// set or reset, so that `wait-agent-v2` needs no administrator.
const SERIAL_READY_RULES: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100000;;;AU)";

/// Orderly shutdown timeouts for `agent-v2`: `leave` + bounded listener join + full 10 s Lens
/// finish drain + bounded `LocalDumps` cleanup wait + bounded ETW consumer fallback join stay
/// strictly below `SERIAL_STOP_WAIT` so `stop-agent-v2` (and the installer) never hard-kill an
/// orderly drain prematurely.
const SERIAL_QUIET_WITHIN: Duration = Duration::from_secs(1);
const SERIAL_LAST_WORD: Duration = Duration::from_millis(1500);
const SERIAL_LISTENER_JOIN_WAIT: Duration = Duration::from_secs(2);
const SERIAL_DRAIN_WITHIN: Duration = Duration::from_secs(12);
const SERIAL_DUMP_CLEANUP_WAIT: Duration = Duration::from_millis(500);
const SERIAL_ETW_JOIN_WAIT: Duration = Duration::from_secs(1);
const SERIAL_STOP_WAIT: Duration = Duration::from_secs(20);
const _: () = assert!(
    SERIAL_QUIET_WITHIN.as_millis()
        + SERIAL_LAST_WORD.as_millis()
        + SERIAL_LISTENER_JOIN_WAIT.as_millis()
        + SERIAL_DRAIN_WITHIN.as_millis()
        + SERIAL_DUMP_CLEANUP_WAIT.as_millis()
        + SERIAL_ETW_JOIN_WAIT.as_millis()
        < SERIAL_STOP_WAIT.as_millis()
);
const SERIAL_STOP_POLL: Duration = Duration::from_millis(50);
const SERIAL_STOP_APPEAR_WAIT: Duration = Duration::from_secs(1);
const SERIAL_STOP_APPEAR_POLL: Duration = Duration::from_millis(25);
const SERIAL_GUARD_RETRY: Duration = Duration::from_secs(1);

fn create_serial_event_with_retry(name: &str) -> std::io::Result<Event> {
    let deadline = Instant::now() + SERIAL_GUARD_RETRY;
    loop {
        match Event::with_name_and_rules(name, SERIAL_EVENT_RULES) {
            Ok(event) => return Ok(event),
            Err(err)
                if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) && Instant::now() < deadline =>
            {
                thread::sleep(SERIAL_STOP_POLL);
            }
            Err(err) => return Err(err),
        }
    }
}

fn acquire_serial_guard_with_retry() -> std::io::Result<Event> {
    create_serial_event_with_retry(SERIAL_INSTANCE_EVENT)
}

/// Runs only the v2 virtio-serial listener (`\\.\Global\com.ruxn.guesthouse.agent.v2`), without a token
/// file, TCP listener, or Hyper-V socket.
pub fn run_serial_only(any_machine: bool) -> i32 {
    // Guard against a second instance before probing hardware or stopping leftovers so a duplicate
    // launch cannot contend with an active agent and `stop-agent-v2` can always observe startup.
    let instance = match Event::with_name_and_rules(SERIAL_INSTANCE_EVENT, SERIAL_EVENT_RULES) {
        Ok(event) => event,
        Err(why) => {
            eprintln!("another serial-only agent is already running or can't be guarded: {why}");
            return CANT_LISTEN;
        }
    };
    let ready_event = match Event::with_name_and_rules_or_there(SERIAL_READY_EVENT, SERIAL_READY_RULES) {
        Ok(event) => event,
        Err(why) => {
            eprintln!("the serial-only agent can't create its readiness event: {why}");
            return CANT_LISTEN;
        }
    };
    // Somebody who waits may still have the last agent's open, and set if that was ended by force.
    ready_event.reset();
    let stop_event = match create_serial_event_with_retry(SERIAL_STOP_EVENT) {
        Ok(event) => event,
        Err(why) => {
            eprintln!("the serial-only agent can't create its stop event: {why}");
            return CANT_LISTEN;
        }
    };
    lens::set_disabled(true);
    if !any_machine {
        match has_controller_until_stop(Some(&stop_event)) {
            ControllerCheck::Present => {}
            ControllerCheck::Stopped => {
                ready_event.reset();
                drop(ready_event);
                drop(stop_event);
                return GAVE_WAY;
            }
            ControllerCheck::Missing => {
                eprintln!("this is no VM of Guesthouse's: its serial controller is not there");
                ready_event.reset();
                drop(ready_event);
                drop(stop_event);
                return NO_CONTROLLER;
            }
        }
    }
    if stop_event.is_set() {
        ready_event.reset();
        drop(ready_event);
        drop(stop_event);
        return GAVE_WAY;
    }
    // This is the one agent that serves now, so whatever Lens has running is nobody's.
    lens::stop_leftovers();
    lens::set_disabled(false);
    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(Served::default());
    let Some(listener) = spawn_serial_listener(stop.clone(), served.clone()) else {
        lens::set_disabled(true);
        ready_event.reset();
        drop(ready_event);
        drop(stop_event);
        eprintln!("the agent can't start its serial listener");
        return CANT_LISTEN;
    };
    if stop_event.is_set() {
        ready_event.reset();
        drop(ready_event);
        let (joined, drained) = shutdown_serial_only(&served, &stop, listener, true);
        drop(stop_event);
        release_instance_guard_if_drained(instance, drained);
        return if joined && drained { GAVE_WAY } else { CANT_LISTEN };
    }
    if let Err(why) = ready_event.try_set() {
        eprintln!("the serial-only agent can't signal readiness: {why}");
        ready_event.reset();
        drop(ready_event);
        let (_, drained) = shutdown_serial_only(&served, &stop, listener, true);
        drop(stop_event);
        release_instance_guard_if_drained(instance, drained);
        return CANT_LISTEN;
    }
    let handles = [stop_event.raw(), listener.as_raw_handle()];
    // SAFETY: both handles remain open across the wait (`stop_event` and `listener` are alive).
    let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    // Clear and drop the readiness event immediately when shutting down.
    ready_event.reset();
    drop(ready_event);
    let (leave_first, wait_ok) = if woke == WAIT_OBJECT_0 {
        (true, true)
    } else if woke == WAIT_OBJECT_0 + 1 {
        (false, true)
    } else {
        (true, false)
    };
    let (joined, drained) = shutdown_serial_only(&served, &stop, listener, leave_first);
    let code = if wait_ok && joined && drained { GAVE_WAY } else { CANT_LISTEN };
    // Release the stop event before releasing `instance` (or holding it until process exit on
    // drain timeout) so `stop-agent-v2` observes cleanup completion.
    drop(stop_event);
    release_instance_guard_if_drained(instance, drained);
    code
}

fn shutdown_serial_only(
    served: &Served,
    stop: &AtomicBool,
    listener: thread::JoinHandle<()>,
    leave_first: bool,
) -> (bool, bool) {
    stop_serial_serving(served, stop, leave_first, SERIAL_QUIET_WITHIN, SERIAL_LAST_WORD);
    let mut joined = join_within(listener, SERIAL_LISTENER_JOIN_WAIT);
    let drained = drain_lens_on_shutdown();
    if let JoinResult::TimedOut(handle) = joined {
        joined = join_within(handle, Duration::ZERO);
    }
    let joined_ok = match joined {
        JoinResult::Joined(ok) => ok,
        JoinResult::TimedOut(_) => {
            eprintln!("serial listener did not finish within shutdown budget; proceeding with exit");
            false
        }
    };
    (joined_ok, drained)
}

fn drain_lens_on_shutdown() -> bool {
    let drained = lens::drain(SERIAL_DRAIN_WITHIN);
    if !drained {
        eprintln!("some Lens captures did not finish draining in time; forcing cleanup");
        lens::force_cleanup_on_shutdown(SERIAL_DUMP_CLEANUP_WAIT, SERIAL_ETW_JOIN_WAIT);
    }
    drained
}

/// Signals a running `agent-v2` instance to stop cleanly and waits until its ownership guard closes.
/// Returns `0` when stopped or not running, and `1` on permission error or timeout.
pub fn stop_serial_only() -> i32 {
    let stop_event = match open_stop_event_with_startup_grace() {
        Ok(Some(event)) => event,
        Ok(None) => return GAVE_WAY,
        Err(why) => {
            eprintln!("{why}");
            return CANT_LISTEN;
        }
    };
    if let Err(err) = stop_event.try_set() {
        eprintln!("can't signal serial-only agent to stop: {err}");
        return CANT_LISTEN;
    }
    // Drop our handle immediately so the named stop event does not outlive the exiting agent.
    drop(stop_event);
    let deadline = Instant::now() + SERIAL_STOP_WAIT;
    loop {
        match Event::exists(SERIAL_INSTANCE_EVENT) {
            Ok(false) => return GAVE_WAY,
            Ok(true) if Instant::now() < deadline => thread::sleep(SERIAL_STOP_POLL),
            Ok(true) => {
                eprintln!("serial-only agent did not stop in time");
                return CANT_LISTEN;
            }
            Err(err) => {
                eprintln!("can't verify serial-only agent stopped: {err}");
                return CANT_LISTEN;
            }
        }
    }
}

fn open_stop_event_with_startup_grace() -> Result<Option<Event>, String> {
    let deadline = Instant::now() + SERIAL_STOP_APPEAR_WAIT;
    loop {
        match Event::open(SERIAL_STOP_EVENT) {
            Ok(event) => return Ok(Some(event)),
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                match Event::exists(SERIAL_INSTANCE_EVENT) {
                    Ok(false) => return Ok(None),
                    Ok(true) if Instant::now() < deadline => thread::sleep(SERIAL_STOP_APPEAR_POLL),
                    Ok(true) => {
                        return Err("serial-only agent guard exists without a stop event".to_owned());
                    }
                    Err(err) => return Err(format!("can't inspect serial-only agent guard: {err}")),
                }
            }
            Err(err) => return Err(format!("can't stop serial-only agent: {err}")),
        }
    }
}

/// Waits up to `timeout` until `agent-v2` holds its ownership guard and signals real readiness.
/// Returns `0` only when initialized and ready, and `1` on permission error, early exit, or timeout.
pub fn wait_serial_only(timeout: Duration) -> i32 {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        eprintln!("wait-agent-v2 timeout is out of range");
        return CANT_LISTEN;
    };
    let mut saw_instance = false;
    loop {
        let instance_exists = match Event::exists(SERIAL_INSTANCE_EVENT) {
            Ok(exists) => exists,
            // Only what is there can be refused.
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => true,
            Err(err) => {
                eprintln!("can't check serial-only agent status: {err}");
                return CANT_LISTEN;
            }
        };
        if instance_exists {
            saw_instance = true;
        }
        let ready = match Event::is_signaled(SERIAL_READY_EVENT) {
            Ok(ready) => ready,
            Err(err) => {
                eprintln!("can't check serial-only agent readiness: {err}");
                return CANT_LISTEN;
            }
        };
        if ready && instance_exists {
            return GAVE_WAY;
        }
        if saw_instance && !instance_exists {
            eprintln!("serial-only agent exited before becoming ready");
            return CANT_LISTEN;
        }
        if Instant::now() >= deadline {
            if !instance_exists {
                eprintln!("serial-only agent is not running");
            } else {
                eprintln!("serial-only agent did not become ready in time");
            }
            return CANT_LISTEN;
        }
        thread::sleep(SERIAL_STOP_POLL);
    }
}

enum ControllerCheck {
    Present,
    Missing,
    Stopped,
}

fn has_controller_until_stop(stop: Option<&Event>) -> ControllerCheck {
    for look in 0..CONTROLLER_LOOKS {
        if stop.is_some_and(Event::is_set) {
            return ControllerCheck::Stopped;
        }
        if look > 0 {
            match stop {
                Some(event) => {
                    if event.is_set_by(Instant::now() + BETWEEN_LOOKS) {
                        return ControllerCheck::Stopped;
                    }
                }
                None => thread::sleep(BETWEEN_LOOKS),
            }
        }
        if controller::here() == Some(true) {
            return ControllerCheck::Present;
        }
    }
    if stop.is_some_and(Event::is_set) { ControllerCheck::Stopped } else { ControllerCheck::Missing }
}

fn has_controller() -> bool {
    matches!(has_controller_until_stop(None), ControllerCheck::Present)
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
