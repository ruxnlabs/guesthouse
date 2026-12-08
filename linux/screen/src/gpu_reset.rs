//! What the screen does when the GPU is reset under it (`VK_ERROR_DEVICE_LOST`).
//!
//! When the Vulkan presenter loses its device, the process restarts itself in place with a note so
//! the new process reopens the same machine (and fullscreen state) without looping if the card is
//! failing repeatedly.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The note the old process leaves the new one.
pub const VARIABLE: &str = "GUESTHOUSE_RESTARTED";
/// A process that loses the GPU this soon after it was started over stays as it is.
const SOONEST_AGAIN: Duration = Duration::from_secs(60);
/// How long the new process waits for the old one's name to leave the session bus.
const NAME_WAIT: Duration = Duration::from_secs(3);
const NAME_LOOK_EVERY: Duration = Duration::from_millis(50);
const THIS_PROGRAM: &str = "/proc/self/exe";

/// What the old process hands the new one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restart {
    /// Seconds since 1970 when the old process gave up.
    pub at: u64,
    /// The machine whose screen was open.
    pub screen: Option<String>,
    pub fullscreen: bool,
}

impl Restart {
    pub fn value(&self) -> String {
        format!("{} {} {}", self.at, u8::from(self.fullscreen), self.screen.as_deref().unwrap_or(""))
    }

    pub fn from_value(value: &str) -> Option<Self> {
        let mut parts = value.splitn(3, ' ');
        let at = parts.next()?.parse().ok()?;
        let fullscreen = match parts.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let screen = parts.next().filter(|id| !id.is_empty()).map(str::to_owned);
        Some(Self { at, screen, fullscreen })
    }

    /// Whether losing the GPU at `now` is too soon after this start to start over again.
    pub fn too_recent_for(&self, now: u64) -> bool {
        now.saturating_sub(self.at) < SOONEST_AGAIN.as_secs()
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// Starts the screen again in this process, with `note` for the new one.
pub fn start_over(context: &Context, note: &Restart, earlier: Option<&Restart>, left_out: &[&str]) {
    if earlier.is_some_and(|earlier| earlier.too_recent_for(note.at)) {
        let _ = write_log(
            context,
            "screen: lost the GPU again just after starting over, so the screen stays as it is",
        );
        return;
    }
    let _ = write_log(context, "screen: lost the GPU (VK_ERROR_DEVICE_LOST), starting over");
    let error = command(note, env::args_os(), left_out).exec();
    let _ = write_log(context, &format!("screen: couldn't start over: {error}"));
}

fn command(note: &Restart, arguments: impl Iterator<Item = OsString>, left_out: &[&str]) -> Command {
    let mut arguments = arguments;
    let mut command = Command::new(THIS_PROGRAM);
    if let Some(name) = arguments.next() {
        command.arg0(name);
    }
    command
        .args(arguments.filter(|argument| !left_out.iter().any(|out| argument == out)))
        .env(VARIABLE, note.value());
    command
}

/// Waits briefly for the old process's name to leave the session bus.
pub fn wait_for_the_name(name: &str) {
    let Ok(bus) = zbus::blocking::Connection::session() else { return };
    let started = Instant::now();
    while started.elapsed() < NAME_WAIT {
        let owned: bool = bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(name,),
            )
            .ok()
            .and_then(|reply| reply.body().deserialize().ok())
            .unwrap_or(false);
        if !owned {
            return;
        }
        thread::sleep(NAME_LOOK_EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_goes_across_whole() {
        let note = Restart { at: 1_795_000_000, screen: Some("Windows 11 Pro".into()), fullscreen: true };
        assert_eq!(Restart::from_value(&note.value()), Some(note));
        let bare = Restart { at: 7, screen: None, fullscreen: false };
        assert_eq!(bare.value(), "7 0 ");
        assert_eq!(Restart::from_value(&bare.value()), Some(bare));
        assert_eq!(Restart::from_value("soon 1 a"), None);
        assert_eq!(Restart::from_value("7 yes a"), None);
        assert_eq!(Restart::from_value(""), None);
    }

    #[test]
    fn a_second_loss_within_a_minute_stays() {
        let started_over = Restart { at: 1000, ..Restart::default() };
        assert!(started_over.too_recent_for(1059));
        assert!(!started_over.too_recent_for(1060));
    }

    #[test]
    fn the_new_process_is_this_one_with_its_arguments_but_not_the_login_one() {
        let note = Restart { at: 5, screen: Some("vm".into()), fullscreen: false };
        let arguments = ["guesthouse", "--at-login", "--other"].map(OsString::from);
        let command = command(&note, arguments.into_iter(), &["--at-login"]);
        assert_eq!(command.get_program(), THIS_PROGRAM);
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--other"]);
        let set: Vec<_> = command.get_envs().collect();
        assert_eq!(set, [(std::ffi::OsStr::new(VARIABLE), Some(std::ffi::OsStr::new("5 0 vm")))]);
    }
}
