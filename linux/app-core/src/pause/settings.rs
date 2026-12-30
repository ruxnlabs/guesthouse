//! Per-machine pause automation settings, stored in `pause.json` beside `machine.json` so older
//! builds can still read `machine.json` without failing on unknown fields.

use crate::actions::{CONTINUE_TASK, PAUSE_TASK, SLEEP_WORD};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Machine, load_all};
use crate::pause::{for_sleep, refusal};
use crate::processes::still_running;
use crate::settings::write_json;
use crate::slots;
use crate::tasks::{State, launch, launch_if, status};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::process::Child;
use std::time::{Duration, Instant};

const SETTINGS_FILE: &str = "pause.json";
pub const DEFAULT_IDLE_MINUTES: u32 = 30;
pub const MIN_IDLE_MINUTES: u32 = 5;
pub const MAX_IDLE_MINUTES: u32 = 1440;
const PAUSE_POLL: Duration = Duration::from_millis(25);
/// How often a woken PC looks at the machines whose pause it went to sleep in the middle of.
const WAKE_POLL: Duration = Duration::from_millis(250);

/// What closing the machine's screen or quitting the app does to a running machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnClose {
    #[default]
    Default,
    Keep,
    Pause,
    Shutdown,
}

impl OnClose {
    pub const ALL: [Self; 4] = [Self::Default, Self::Keep, Self::Pause, Self::Shutdown];

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Keep => "keep",
            Self::Pause => "pause",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Keep => "Keep Running",
            Self::Pause => "Pause",
            Self::Shutdown => "Shut Down",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text.to_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "keep" => Ok(Self::Keep),
            "pause" => Ok(Self::Pause),
            "shutdown" | "shut-down" => Ok(Self::Shutdown),
            _ => Err(Failure::new("on-close must be default, keep, pause or shutdown.")),
        }
    }
}

/// What the detached idle watcher does once a machine has been idle for `idle_minutes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleAction {
    #[default]
    Off,
    Pause,
    Shutdown,
}

impl IdleAction {
    pub const ALL: [Self; 3] = [Self::Off, Self::Pause, Self::Shutdown];

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pause => "pause",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text.to_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "pause" => Ok(Self::Pause),
            "shutdown" | "shut-down" => Ok(Self::Shutdown),
            _ => Err(Failure::new("idle-action must be off, pause or shutdown.")),
        }
    }
}

fn default_idle_minutes() -> u32 {
    DEFAULT_IDLE_MINUTES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseSettings {
    #[serde(default)]
    pub on_close: OnClose,
    #[serde(default)]
    pub pause_on_sleep: bool,
    #[serde(default)]
    pub idle_action: IdleAction,
    #[serde(default = "default_idle_minutes")]
    pub idle_minutes: u32,
}

impl Default for PauseSettings {
    fn default() -> Self {
        Self {
            on_close: OnClose::Default,
            pause_on_sleep: false,
            idle_action: IdleAction::Off,
            idle_minutes: DEFAULT_IDLE_MINUTES,
        }
    }
}

fn settings_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(SETTINGS_FILE)
}

/// Reads this machine's pause automation settings, defaulting if no file exists or it is unreadable.
pub fn read_settings(context: &Context, machine: &Machine) -> PauseSettings {
    let Ok(bytes) = fs::read(settings_file(context, machine)) else {
        return PauseSettings::default();
    };
    let mut parsed: PauseSettings = serde_json::from_slice(&bytes).unwrap_or_default();
    parsed.idle_minutes = parsed.idle_minutes.clamp(MIN_IDLE_MINUTES, MAX_IDLE_MINUTES);
    parsed
}

/// Saves this machine's pause automation settings beside `machine.json`.
pub fn write_settings(context: &Context, machine: &Machine, settings: &PauseSettings) -> Result<()> {
    crate::lease::end_for_choice(context, machine)?;
    let mut clean = *settings;
    clean.idle_minutes = clean.idle_minutes.clamp(MIN_IDLE_MINUTES, MAX_IDLE_MINUTES);
    let path = settings_file(context, machine);
    if clean == PauseSettings::default() {
        match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => return Ok(()),
        }
    }
    write_json(&path, &clean)
}

/// Applies a machine's `on_close` action if it is currently running and idle (not busy/installing).
/// Returns the launched task name if an action was started.
pub fn apply_on_close(context: &Context, machine: &Machine) -> Option<&'static str> {
    if machine.installing {
        return None;
    }
    let found = status(context, machine);
    if found.state != State::Running || found.busy {
        return None;
    }
    let action = match read_settings(context, machine).on_close {
        OnClose::Default | OnClose::Keep => return None,
        OnClose::Pause => {
            if refusal(context, machine).is_some() {
                return None;
            }
            PAUSE_TASK
        }
        OnClose::Shutdown => "stop",
    };
    match launch(context, action, machine, &[], None) {
        Ok(_) => {
            let _ = crate::log::write_log(context, &format!("{}: on-close started {action}", machine.name));
            Some(action)
        }
        Err(error) => {
            let _ = crate::log::write_log(
                context,
                &format!("{}: on-close could not start {action}: {error}", machine.name),
            );
            None
        }
    }
}

/// Pauses every running machine opted into `pause_on_sleep`, and returns once each is held, its disks
/// flushed and its daemon parked, or at `deadline`, as the PC sleeps then whatever is still going. No pause
/// begins after that. Each pause notes that it is the sleep's, for [`continue_after_sleep`].
pub fn pause_for_sleep(context: &Context, deadline: Instant) {
    let (machines, _) = load_all(context);
    let mut children: Vec<(Machine, Child)> = Vec::new();
    for machine in machines {
        if machine.installing || !read_settings(context, &machine).pause_on_sleep {
            continue;
        }
        if refusal(context, &machine).is_some() {
            continue;
        }
        let found = status(context, &machine);
        if found.state != State::Running || found.busy {
            continue;
        }
        let line = |text: &str| {
            let _ = crate::log::write_log(context, &format!("{}: {text}", machine.name));
        };
        if Instant::now() >= deadline {
            line("this PC sleeps before the machine could be paused");
            continue;
        }
        // Another launch can take its time, and by then the PC may be awake again or have another VM there.
        let still = || Instant::now() < deadline && found.qemu.is_some_and(|vm| still_running(context, vm));
        match launch_if(context, PAUSE_TASK, &machine, &[SLEEP_WORD.to_owned()], None, found.qemu, still) {
            Ok((_, child)) => {
                line("pausing before this PC sleeps");
                children.push((machine, child));
            }
            Err(error) => line(&format!("could not pause before sleep: {error}")),
        }
    }
    for (machine, mut child) in children {
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = crate::log::write_log(
                    context,
                    &format!("{}: this PC sleeps before the machine was all paused", machine.name),
                );
                break;
            }
            std::thread::sleep(PAUSE_POLL);
        }
    }
}

/// Continues each machine the PC's sleep paused, and no other: what the user paused stays so. A pause the
/// sleep cut into goes on now, and is looked at until it is over, however long that takes, for as long as
/// this is `wanted`.
pub fn continue_after_sleep(context: &Context, wanted: impl Fn() -> bool) {
    let mut left = load_all(context).0;
    while wanted() {
        left.retain(|machine| !is_settled(context, machine, &wanted));
        if left.is_empty() {
            return;
        }
        std::thread::sleep(WAKE_POLL);
    }
}

/// Continues this machine if it is the sleep's to continue, and says whether there is no more to wait for.
fn is_settled(context: &Context, machine: &Machine, wanted: &impl Fn() -> bool) -> bool {
    let found = status(context, machine);
    let held = found.state == State::Paused && for_sleep(context, machine, found.slot.map(slots::number));
    if found.busy {
        return !held && found.action != PAUSE_TASK;
    }
    if !held {
        return true;
    }
    let slot = found.slot.map(slots::number);
    let still = || {
        wanted()
            && found.qemu.is_some_and(|vm| still_running(context, vm))
            && for_sleep(context, machine, slot)
    };
    let said =
        match launch_if(context, CONTINUE_TASK, machine, &[SLEEP_WORD.to_owned()], slot, found.qemu, still) {
            Ok(_) => "continuing after this PC woke".to_owned(),
            // Another task came first, and is waited for.
            Err(_) if status(context, machine).busy => return false,
            Err(error) => format!("could not continue after wake: {error}"),
        };
    let _ = crate::log::write_log(context, &format!("{}: {said}", machine.name));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Kind;
    use crate::testing::{Scratch, scratch_context};

    fn plain_machine(context: &Context) -> Machine {
        let m = Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") };
        m.save(context).unwrap();
        m
    }

    fn with_vm_running(context: &Context, machine: &Machine) {
        context.make_run_folder(None).unwrap();
        let qemu = context.paths.qemu.display().to_string();
        let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        let disk = format!("file={},format=qcow2", machine.disk);
        crate::processes::stand_in::fake_process(context, 40, &[&qemu, "-qmp", &monitor, &disk], &[], "");
    }

    #[test]
    fn settings_round_trip_and_clamp_minutes_and_remove_default_file() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = plain_machine(&context);
        assert_eq!(read_settings(&context, &machine), PauseSettings::default());

        let custom = PauseSettings {
            on_close: OnClose::Pause,
            pause_on_sleep: true,
            idle_action: IdleAction::Pause,
            idle_minutes: 2,
        };
        write_settings(&context, &machine, &custom).unwrap();
        let read = read_settings(&context, &machine);
        assert_eq!(read.on_close, OnClose::Pause);
        assert!(read.pause_on_sleep);
        assert_eq!(read.idle_action, IdleAction::Pause);
        assert_eq!(read.idle_minutes, MIN_IDLE_MINUTES);

        write_settings(&context, &machine, &PauseSettings::default()).unwrap();
        assert!(!settings_file(&context, &machine).exists());
    }

    #[test]
    fn parses_on_close_and_idle_action_words() {
        for value in OnClose::ALL {
            assert_eq!(OnClose::parse(value.name()).unwrap(), value);
        }
        assert_eq!(OnClose::parse("shut-down").unwrap(), OnClose::Shutdown);
        assert!(OnClose::parse("bogus").is_err());

        for value in IdleAction::ALL {
            assert_eq!(IdleAction::parse(value.name()).unwrap(), value);
        }
        assert_eq!(IdleAction::parse("shut-down").unwrap(), IdleAction::Shutdown);
        assert!(IdleAction::parse("bogus").is_err());
    }

    #[test]
    fn apply_on_close_launches_pause_only_when_running_and_configured() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = plain_machine(&context);
        scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");

        // Off machine does nothing even with Pause configured.
        write_settings(
            &context,
            &machine,
            &PauseSettings { on_close: OnClose::Pause, ..PauseSettings::default() },
        )
        .unwrap();
        assert_eq!(apply_on_close(&context, &machine), None);

        // Running machine with Keep does nothing.
        with_vm_running(&context, &machine);
        write_settings(
            &context,
            &machine,
            &PauseSettings { on_close: OnClose::Keep, ..PauseSettings::default() },
        )
        .unwrap();
        assert_eq!(apply_on_close(&context, &machine), None);

        // Running machine with Pause launches pause task.
        write_settings(
            &context,
            &machine,
            &PauseSettings { on_close: OnClose::Pause, ..PauseSettings::default() },
        )
        .unwrap();
        assert_eq!(apply_on_close(&context, &machine), Some(PAUSE_TASK));
    }

    /// A running machine that pauses with the PC, and a task program that does this.
    fn sleeper(scratch: &Scratch, task: &str) -> (Context, Machine) {
        let context = scratch_context(scratch);
        let machine = plain_machine(&context);
        let on = PauseSettings { pause_on_sleep: true, ..PauseSettings::default() };
        write_settings(&context, &machine, &on).unwrap();
        with_vm_running(&context, &machine);
        scratch.program("program/guesthouse-task", &format!("#!/bin/sh\n{task}\n"));
        (context, machine)
    }

    fn asked_for(scratch: &Scratch) -> (Context, Machine, PathBuf) {
        let asked = scratch.path("asked");
        let (context, machine) = sleeper(scratch, &format!("echo \"$@\" >> {}", asked.display()));
        (context, machine, asked)
    }

    fn said_in(asked: &std::path::Path, lines: usize) -> String {
        let end = Instant::now() + Duration::from_secs(5);
        let read = || fs::read_to_string(asked).unwrap_or_default();
        while read().lines().count() < lines && Instant::now() < end {
            std::thread::sleep(PAUSE_POLL);
        }
        read()
    }

    #[test]
    fn a_sleep_waits_for_the_end_of_a_pause_but_never_past_its_deadline() {
        const LONG: Duration = Duration::from_secs(20);
        const SHORT: Duration = Duration::from_millis(150);
        for (task, wait, least, most) in [
            ("sleep 0.4", LONG, Duration::from_millis(400), LONG),
            ("exec sleep 3", SHORT, SHORT, Duration::from_secs(2)),
        ] {
            let scratch = Scratch::new();
            let (context, _) = sleeper(&scratch, task);
            let began = Instant::now();
            pause_for_sleep(&context, began + wait);
            let took = began.elapsed();
            assert!(took >= least && took < most, "{task}: {took:?}");
        }
    }

    #[test]
    fn a_pause_for_sleep_says_so_and_none_begins_after_the_deadline() {
        let scratch = Scratch::new();
        let (context, _, asked) = asked_for(&scratch);
        pause_for_sleep(&context, Instant::now());
        assert!(!asked.exists());
        pause_for_sleep(&context, Instant::now() + Duration::from_secs(10));
        assert_eq!(said_in(&asked, 1), format!("{PAUSE_TASK} lab {SLEEP_WORD}\n"));
    }

    /// The pause of the sleep did not come about, and the user paused the machine before the PC slept.
    #[test]
    fn a_wake_leaves_alone_what_the_user_paused() {
        let scratch = Scratch::new();
        let (context, machine, asked) = asked_for(&scratch);
        crate::pause::write_note(&context, &machine).unwrap();
        assert_eq!(status(&context, &machine).state, State::Paused);
        continue_after_sleep(&context, || true);
        assert!(!asked.exists());
        crate::pause::write_sleep_note(&context, &machine).unwrap();
        continue_after_sleep(&context, || true);
        assert_eq!(said_in(&asked, 1), format!("{CONTINUE_TASK} lab {SLEEP_WORD}\n"));
    }

    #[test]
    fn a_wake_lets_a_pause_it_finds_at_work_end_and_then_continues_the_machine() {
        use crate::tasks::{TaskRecord, start_of, write_task};
        const PAUSING: u32 = 41;
        let scratch = Scratch::new();
        let (context, machine, asked) = asked_for(&scratch);
        crate::processes::stand_in::fake_process(&context, PAUSING, &["guesthouse-task"], &[], "");
        let working = TaskRecord {
            action: PAUSE_TASK.to_owned(),
            machine: machine.id.clone(),
            pid: PAUSING,
            started: start_of(&context, PAUSING),
            ..TaskRecord::default()
        };
        write_task(&context, None, &working).unwrap();
        // Another sleep, or the app's end, ends the wait.
        let looks = std::cell::Cell::new(0);
        let twice = || looks.replace(looks.get() + 1) < 2;
        continue_after_sleep(&context, twice);
        assert_eq!(looks.get(), 3);
        std::thread::scope(|scope| {
            let wake = scope.spawn(|| continue_after_sleep(&context, || true));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!wake.is_finished() && !asked.exists(), "the pause is still at work");
            crate::pause::write_sleep_note(&context, &machine).unwrap();
            write_task(&context, None, &TaskRecord { pid: 0, started: None, ..working.clone() }).unwrap();
            wake.join().unwrap();
        });
        assert_eq!(said_in(&asked, 1), format!("{CONTINUE_TASK} lab {SLEEP_WORD}\n"));
    }

    /// Another start keeps both from beginning, and by then what they were for is over.
    #[test]
    fn neither_a_pause_nor_a_continue_begins_once_it_is_no_longer_wanted() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const HELD_UP: Duration = Duration::from_millis(250);
        let scratch = Scratch::new();
        let (context, machine, asked) = asked_for(&scratch);
        let held_up = |run: &(dyn Fn() + Sync), meanwhile: &dyn Fn()| {
            let folder = fs::File::open(&context.paths.runtime).unwrap();
            folder.lock().unwrap();
            std::thread::scope(|scope| {
                let running = scope.spawn(run);
                std::thread::sleep(HELD_UP);
                meanwhile();
                drop(folder);
                running.join().unwrap();
            });
            assert!(!asked.exists(), "{}", fs::read_to_string(&asked).unwrap_or_default());
        };
        let another_vm = || {
            fs::remove_dir_all(context.processes.join("40")).unwrap();
            let qemu = context.paths.qemu.display().to_string();
            let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
            let disk = format!("file={},format=qcow2", machine.disk);
            let words = [&*qemu, "-qmp", &monitor, &disk];
            crate::processes::stand_in::fake_process(&context, 42, &words, &[], "");
        };
        // Past the deadline, and with another VM of the machine there.
        held_up(&|| pause_for_sleep(&context, Instant::now() + HELD_UP / 3), &|| {});
        held_up(&|| pause_for_sleep(&context, Instant::now() + HELD_UP * 40), &another_vm);
        // Another sleep came, and the user made the pause their own.
        crate::pause::write_sleep_note(&context, &machine).unwrap();
        let wanted = AtomicBool::new(true);
        held_up(&|| continue_after_sleep(&context, || wanted.load(Ordering::Relaxed)), &|| {
            wanted.store(false, Ordering::Relaxed);
        });
        held_up(&|| continue_after_sleep(&context, || true), &|| {
            crate::pause::write_note(&context, &machine).unwrap();
        });
        crate::pause::write_sleep_note(&context, &machine).unwrap();
        continue_after_sleep(&context, || true);
        assert_eq!(said_in(&asked, 1), format!("{CONTINUE_TASK} lab {SLEEP_WORD}\n"));
    }
}
