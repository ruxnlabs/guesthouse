//! What the app does when the GPU is reset under it. GPUI draws through wgpu and makes its device
//! again by itself in the same process: each frame after a loss it tries once, and says so through
//! the `log` crate, to which it gives no other sign. Where it keeps failing (the card isn't back, or
//! what is left can't draw the window) the app starts itself over in place, once, and comes back on
//! the machine it showed, as it did when a lost device was a panic and as the GTK app's
//! `gpu_reset.rs` does. Every machine runs on its own and the app's state is on disk. Each screen is
//! a process of its own and restarts itself.
//!
//! So this is the process's logger: it hears GPUI's words for a loss and for a try that failed, and
//! lets every other record go. GPUI's words are its 0.3.0's (`gpui_renderer_wgpu`'s `wgpu_context.rs`,
//! the Linux platform's `draw`); a GPUI that says it otherwise leaves the app without the start over
//! and with GPUI's own tries.
//!
//! A GPU fault is never caused on purpose here. A debug build has a stand-in instead (`stand_in`):
//! GPUI's own words through `log`, which go the same way.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The note the old process leaves the new one: when it gave up, and the machine it showed.
pub const VARIABLE: &str = "GUESTHOUSE_APP_RESTARTED";
/// A process that loses the GPU this soon after it was started over stays down: the card may be
/// failing for good, and starting over and over helps nobody.
const SOONEST_AGAIN: Duration = Duration::from_secs(60);
/// What GPUI says, under a target of its own, when its device is lost and when a try to make it
/// again failed.
const LOST: &str = "wgpu device lost";
const NOT_BACK: &str = "GPU recovery failed";
const GPUI_TARGET: &str = "gpui";
/// The tries GPUI gets before the app starts over. Each waits 350 ms before it tries, so this is
/// some four seconds of a window that draws nothing.
const TRIES: u32 = 10;
/// In a debug build, `GUESTHOUSE_STAND_IN_GPU_LOSS=SECONDS` loses a pretend GPU that long after the
/// start: GPUI's words for a loss and for `TRIES` failed tries. The variable is not passed on, so the
/// start over keeps its GPU.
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

/// What one of GPUI's records means here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// Not about a lost device.
    Nothing,
    /// A device was lost: GPUI's tries are counted from here.
    Lost,
    /// A try failed, and GPUI will try again.
    NotBack,
    /// A try failed and it was the last one waited for.
    GiveUp,
}

/// Reads a record's target and words, with `failed` the tries that failed since the last loss.
pub fn hear(target: &str, words: &str, failed: &AtomicU32) -> Heard {
    if !target.starts_with(GPUI_TARGET) {
        return Heard::Nothing;
    }
    if words.starts_with(LOST) {
        failed.store(0, Ordering::Relaxed);
        return Heard::Lost;
    }
    if !words.starts_with(NOT_BACK) {
        return Heard::Nothing;
    }
    // Once only: GPUI keeps trying, and saying so, where the app stays.
    if failed.fetch_add(1, Ordering::Relaxed) + 1 == TRIES { Heard::GiveUp } else { Heard::NotBack }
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

struct Watch {
    context: Context,
    earlier: Option<Restart>,
    shown: Arc<Mutex<Option<String>>>,
    left_out: &'static [&'static str],
    failed: AtomicU32,
}

impl log::Log for Watch {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with(GPUI_TARGET)
    }

    fn log(&self, record: &log::Record) {
        let context = &self.context;
        match hear(record.target(), &record.args().to_string(), &self.failed) {
            Heard::Nothing | Heard::NotBack => {}
            Heard::Lost => {
                let _ = write_log(
                    context,
                    "app: the GPU was lost, as after a reset; the window asks for it again",
                );
            }
            Heard::GiveUp => {
                let note =
                    Restart { at: now(), machine: self.shown.lock().ok().and_then(|shown| shown.clone()) };
                if self.earlier.as_ref().is_some_and(|earlier| earlier.too_recent_for(note.at)) {
                    let _ = write_log(
                        context,
                        "app: the GPU isn't back just after starting over, so the app keeps asking as it is",
                    );
                    return;
                }
                let _ = write_log(context, "app: the GPU isn't back for the window, so the app starts over");
                let error = command(&note, std::env::args_os(), self.left_out).exec();
                let _ = write_log(context, &format!("app: couldn't start over: {error}"));
            }
        }
    }

    fn flush(&self) {}
}

/// Hears GPUI's records from here on, so that a device that doesn't come back starts the app over.
/// `earlier` is the note this process was started with; `shown` is the machine the window shows, kept
/// by the controller. A start at login isn't repeated: its machines are running.
pub fn watch(
    context: &Context,
    earlier: Option<Restart>,
    shown: Arc<Mutex<Option<String>>>,
    left_out: &'static [&'static str],
) {
    let watch = Watch { context: context.clone(), earlier, shown, left_out, failed: AtomicU32::new(0) };
    if log::set_boxed_logger(Box::new(watch)).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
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
        log::error!(target: "gpui_renderer_wgpu::wgpu_context", "{LOST}: reason=Unknown, message={STAND_IN_VARIABLE}");
        for _ in 0..TRIES {
            log::warn!(target: "gpui_platform_linux::linux::wayland::window", "{NOT_BACK}, will retry on next frame: {STAND_IN_VARIABLE}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTEXT: &str = "gpui_renderer_wgpu::wgpu_context";
    const WINDOW: &str = "gpui_platform_linux::linux::wayland::window";

    #[test]
    fn the_tenth_failed_try_after_a_loss_gives_up_once() {
        let failed = AtomicU32::new(0);
        assert_eq!(hear(CONTEXT, "wgpu device lost: reason=Unknown, message=reset", &failed), Heard::Lost);
        let not_back = "GPU recovery failed, will retry on next frame: no adapter";
        for _ in 1..TRIES {
            assert_eq!(hear(WINDOW, not_back, &failed), Heard::NotBack);
        }
        assert_eq!(hear(WINDOW, not_back, &failed), Heard::GiveUp);
        assert_eq!(hear(WINDOW, not_back, &failed), Heard::NotBack);
    }

    #[test]
    fn a_new_loss_counts_the_tries_from_nothing() {
        let failed = AtomicU32::new(0);
        let not_back = "GPU recovery failed, will retry on next frame: no adapter";
        for _ in 1..TRIES {
            assert_eq!(hear(WINDOW, not_back, &failed), Heard::NotBack);
        }
        assert_eq!(hear(CONTEXT, "wgpu device lost: reason=Unknown, message=", &failed), Heard::Lost);
        assert_eq!(hear(WINDOW, not_back, &failed), Heard::NotBack);
    }

    #[test]
    fn other_records_and_other_crates_words_are_nothing() {
        let failed = AtomicU32::new(0);
        assert_eq!(
            hear(CONTEXT, "GPU error during frame (failure 1 of 10): out of memory", &failed),
            Heard::Nothing
        );
        assert_eq!(hear("naga::front", "wgpu device lost: reason=Unknown", &failed), Heard::Nothing);
        assert_eq!(hear(WINDOW, "GPU device lost, recreating context...", &failed), Heard::Nothing);
        assert_eq!(failed.load(Ordering::Relaxed), 0);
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
