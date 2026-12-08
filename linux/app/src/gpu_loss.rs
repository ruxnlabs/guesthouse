//! What the app does when the GPU is reset under it. GPUI draws with Vulkan through blade, and blade
//! panics when the device is lost ("GPU has crashed", from `VK_ERROR_DEVICE_LOST`); a lost device
//! never draws again in that process. Every machine runs on its own and the app's state is on disk,
//! so the app starts itself over in place, once, and comes back on the machine it showed, as the GTK
//! app's `gpu_reset.rs` does. Each screen is a process of its own and restarts itself.
//!
//! A GPU fault is never caused on purpose here. A debug build has a stand-in instead (`stand_in`):
//! blade's own words in a panic, which goes through the same hook. GPUI's frame wait can also hang on
//! a reset GPU without panicking (read in its source), which this does not catch.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::panic;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The note the old process leaves the new one: when it gave up, and the machine it showed.
pub const VARIABLE: &str = "GUESTHOUSE_APP_RESTARTED";
/// A process that loses the GPU this soon after it was started over stays down: the card may be
/// failing for good, and starting over and over helps nobody.
const SOONEST_AGAIN: Duration = Duration::from_secs(60);
/// What blade's panics say when the device is gone.
const LOST: [&str; 2] = ["GPU has crashed", "ERROR_DEVICE_LOST"];
/// In a debug build, `GUESTHOUSE_STAND_IN_GPU_LOSS=SECONDS` loses a pretend GPU that long after the
/// start: a panic with blade's words. The variable is not passed on, so the start over keeps its GPU.
#[cfg(debug_assertions)]
const STAND_IN_VARIABLE: &str = "GUESTHOUSE_STAND_IN_GPU_LOSS";
/// The process itself, which still runs if its file was replaced by an update.
const THIS_PROGRAM: &str = "/proc/self/exe";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restart {
    /// Seconds since 1970 when the old process gave up.
    pub at: u64,
    /// The id of the machine the window showed.
    pub machine: Option<String>,
}

impl Restart {
    pub fn value(&self) -> String {
        format!("{} {}", self.at, self.machine.as_deref().unwrap_or(""))
    }

    pub fn from_value(value: &str) -> Option<Self> {
        let (at, machine) = value.split_once(' ')?;
        let machine = (!machine.is_empty()).then(|| machine.to_owned());
        Some(Self { at: at.parse().ok()?, machine })
    }

    fn too_recent_for(&self, now: u64) -> bool {
        now.saturating_sub(self.at) < SOONEST_AGAIN.as_secs()
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// Whether a panic's words are blade losing its device.
pub fn names_a_lost_device(words: &str) -> bool {
    LOST.iter().any(|lost| words.contains(lost))
}

/// The app again, with its arguments but `left_out`, and the note.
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

/// Wraps the panic hook set so far (the log's) so a lost device starts the app over. `earlier` is the
/// note this process was started with; `shown` is the machine the window shows, kept by the
/// controller. A start at login isn't repeated: its machines are running.
pub fn watch(
    context: &Context,
    earlier: Option<Restart>,
    shown: Arc<Mutex<Option<String>>>,
    left_out: &'static [&'static str],
) {
    let context = context.clone();
    let before = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        before(info);
        let words = info.to_string();
        if !names_a_lost_device(&words) {
            return;
        }
        let note = Restart { at: now(), machine: shown.lock().ok().and_then(|shown| shown.clone()) };
        if earlier.as_ref().is_some_and(|earlier| earlier.too_recent_for(note.at)) {
            let _ = write_log(
                &context,
                "app: the GPU was lost again just after starting over, so the app stays down",
            );
            return;
        }
        let _ = write_log(&context, "app: the GPU was lost, as after a reset, so the app starts over");
        let error = command(&note, std::env::args_os(), left_out).exec();
        let _ = write_log(&context, &format!("app: couldn't start over: {error}"));
    }));
}

/// The stand-in for a lost device in a debug build, if the variable asks for one. Called before the
/// app starts any thread, as it takes the variable out of the environment.
#[cfg(debug_assertions)]
pub fn stand_in() {
    let Some(after) = std::env::var(STAND_IN_VARIABLE).ok().and_then(|seconds| seconds.parse().ok()) else {
        return;
    };
    // SAFETY: called before any other thread of the app's runs, as `main` takes out the note.
    unsafe { std::env::remove_var(STAND_IN_VARIABLE) };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(after));
        panic!("GPU has crashed, and no debug information is available ({STAND_IN_VARIABLE})");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blades_words_for_a_lost_device_are_a_loss() {
        assert!(names_a_lost_device("GPU has crashed, and no debug information is available."));
        assert!(names_a_lost_device("GPU has crashed in gpui"));
        assert!(names_a_lost_device("called `Result::unwrap()` on an `Err` value: ERROR_DEVICE_LOST"));
        assert!(!names_a_lost_device("GPU error ERROR_OUT_OF_HOST_MEMORY"));
        assert!(!names_a_lost_device("index out of bounds"));
    }

    #[test]
    fn the_note_goes_across_whole() {
        let note = Restart { at: 1_795_000_000, machine: Some("w11".into()) };
        assert_eq!(Restart::from_value(&note.value()), Some(note));
        let bare = Restart { at: 7, machine: None };
        assert_eq!(Restart::from_value(&bare.value()), Some(bare));
        assert_eq!(Restart::from_value("soon w11"), None);
        assert_eq!(Restart::from_value(""), None);
    }

    #[test]
    fn a_second_loss_within_a_minute_stays_down() {
        let started_over = Restart { at: 1000, machine: None };
        assert!(started_over.too_recent_for(1059));
        assert!(!started_over.too_recent_for(1060));
    }

    #[test]
    fn the_new_process_is_this_one_without_the_login_argument() {
        let note = Restart { at: 5, machine: Some("w11".into()) };
        let arguments = ["guesthouse", "--at-login"].map(OsString::from);
        let command = command(&note, arguments.into_iter(), &["--at-login"]);
        assert_eq!(command.get_program(), THIS_PROGRAM);
        assert_eq!(command.get_args().count(), 0);
        let set: Vec<_> = command.get_envs().collect();
        assert_eq!(set, [(std::ffi::OsStr::new(VARIABLE), Some(std::ffi::OsStr::new("5 w11")))]);
    }
}
