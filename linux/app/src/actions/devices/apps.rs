//! The Apps tab: app windows for a Windows machine. The GTK app's `settings/apps.rs`, without GTK.
//! What the page says for each state is `guesthouse_app_core::app_windows::page`'s, as there.
//!
//! Everything that reads or writes is a job: the switch's file, whether the running machine has the
//! way in to its helper, the launcher's entries and their icons, the look at the guest's programs, and
//! the rows made of them with their pictures. A job reads them when the tab shows, when the machine
//! starts or stops, after a change, when a look that can wait is due again, and a moment after an Open.

use super::DevicesMsg;
use crate::app::{App, Message};
use guesthouse_app_core::app_windows::launcher::{self, valid_icon};
use guesthouse_app_core::app_windows::modes::{end_helper, terminate};
use guesthouse_app_core::app_windows::page::{self, Body, Found, Look, Row, Situation};
use guesthouse_app_core::app_windows::{is_on, running_machine_has_forward, set_on};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::headless::{Opening, ViewerProcess, look, open_program};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::tasks::{State, Status, slot_of};
use guesthouse_app_core::{Failure, screen, slots};
use guesthouse_ui::areas::placement::{CardId, tab_of};
use guesthouse_ui::{UiImage, png_image};
use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// Ticks before a look that can wait asks again: three more each time, fifteen at most.
const RETRY_FIRST: u32 = 3;
const RETRY_MOST: u32 = 15;
/// Ticks after an Open before the windows are counted again, as a window takes a moment to show.
const COUNT_AFTER_OPEN: u32 = 3;
/// Looks that may fail before the page says so, while it still shows what the last one listed.
const QUIET_RETRIES: u32 = 2;

/// What a read found, for one machine.
#[derive(Debug, Clone, Default)]
pub struct AppsShown {
    pub machine: String,
    pub on: bool,
    pub forward: Option<bool>,
    pub state: State,
    pub entries: usize,
    pub rows: Vec<Row>,
    /// The pictures of the rows' icons, by app id, made on the job's thread.
    pub images: HashMap<String, Arc<UiImage>>,
    pub found: Option<Found>,
}

impl AppsShown {
    pub fn situation(&self) -> Situation {
        Situation { on: self.on, state: self.state, has_forward: self.forward }
    }

    pub fn body(&self) -> Body {
        page::body(&self.situation())
    }
}

/// What the tab keeps between messages.
#[derive(Debug, Default)]
pub struct AppsState {
    pub shown: Option<AppsShown>,
    reading: bool,
    /// The machine and its state and busyness at the last read: a change reads again.
    asked_for: Option<(String, State, bool)>,
    /// Something changed that a read shows.
    dirty: bool,
    /// The guest is to be asked for its programs at the next read.
    ask: bool,
    /// What the last look left the page saying, and whether it asks again by itself.
    pub problem: Option<(String, bool)>,
    pub looking: bool,
    retries: u32,
    /// Ticks until the next read asks the guest again.
    wait: Option<u32>,
    pub show_all: bool,
    /// The app ids whose Open was pressed and hasn't finished.
    pub opening: HashSet<String>,
    /// The switch is being written.
    pub switching: bool,
    /// The last problem written to the log, so that one that stays is written once.
    logged: Option<String>,
}

/// What a read came to.
pub struct AppsRead {
    shown: AppsShown,
    /// The guest was asked, and what it said if it didn't list them.
    looked: Option<Option<Look>>,
}

/// Each second, on the Apps tab of a Windows machine.
pub fn tick(app: &mut App) {
    let Some(entry) = app.current() else { return };
    if tab_of(CardId::Apps) != Some(app.tab) || !app.window.open || entry.machine.kind != Kind::Windows {
        app.areas.devices.apps.asked_for = None;
        return;
    }
    let (machine, status) = (entry.machine.clone(), entry.status.clone());
    let apps = &mut app.areas.devices.apps;
    let now = (machine.id.clone(), status.state, status.busy);
    if apps.asked_for.as_ref().is_some_and(|(id, ..)| *id != machine.id) {
        // Another machine: what was shown, asked and opened was the other's.
        *apps = AppsState::default();
    }
    if let Some(wait) = apps.wait.as_mut() {
        *wait = wait.saturating_sub(1);
        if *wait == 0 {
            apps.wait = None;
            apps.ask = true;
            apps.dirty = true;
        }
    }
    let moved = apps.asked_for.as_ref() != Some(&now);
    if apps.reading || !(moved || apps.dirty) {
        return;
    }
    if moved && apps.asked_for.is_none() {
        // The tab was opened: the guest is asked afresh, as the GTK page asked when it was mapped.
        apps.ask = true;
    }
    apps.asked_for = Some(now);
    apps.dirty = false;
    apps.reading = true;
    // Asking the guest can start its helper and write its key: never in a look-only run.
    let ask = (std::mem::take(&mut apps.ask)
        || apps.shown.as_ref().is_none_or(|shown| shown.found.is_none()))
        && !app.look_only;
    apps.looking = ask;
    let found = apps.shown.as_ref().and_then(|shown| shown.found.clone());
    app.jobs.spawn(format!("apps {}", machine.id), move |context| {
        Message::Devices(DevicesMsg::Apps(Box::new(read(context, &machine, &status, ask, found))))
    });
}

/// Reads what the tab shows: on a job's thread.
fn read(context: &Context, machine: &Machine, status: &Status, ask: bool, found: Option<Found>) -> AppsRead {
    let on = is_on(context, machine);
    let running = status.state == State::Running;
    let forward = (running && on)
        .then(|| running_machine_has_forward(context, machine, status.slot.map(slots::number)))
        .flatten();
    let situation = Situation { on, state: status.state, has_forward: forward };
    let body = page::body(&situation);
    let entries = if matches!(body, Body::SwitchedOff | Body::Waiting(_)) {
        Vec::new()
    } else {
        launcher::list(context, machine)
    };
    let (found, looked) = match body {
        // A look that fails keeps what the last one listed, as a viewer that starts over under it
        // drops the helper's connection for a moment: the list does not go blank for that.
        Body::Ask if ask => match look(context, machine) {
            Look::Listed(found) => (Some(found), Some(None)),
            other => (found, Some(Some(other))),
        },
        Body::Ask => (found, None),
        _ => (None, None),
    };
    let icon_of = |app_id: &str| launcher::icon_of(context, app_id);
    let rows = match (&found, body) {
        (Some(found), Body::Ask) => {
            page::rows_found(machine, &found.apps, Some(&found.windows), &entries, &icon_of)
        }
        (_, Body::SwitchedOff | Body::Waiting(_)) => Vec::new(),
        _ => page::rows_launcher(machine, &entries, &icon_of),
    };
    // The icons came from the guest and are not trusted: each is checked before it is made a picture.
    let images = rows
        .iter()
        .filter_map(|row| {
            let png = row.icon.as_ref().filter(|png| valid_icon(png))?;
            Some((row.app_id.clone(), png_image(png.clone())))
        })
        .collect();
    let shown = AppsShown {
        machine: machine.id.clone(),
        on,
        forward,
        state: status.state,
        entries: entries.len(),
        rows,
        images,
        found,
    };
    AppsRead { shown, looked }
}

pub fn took(app: &mut App, read: AppsRead) {
    let name = app.entry(&read.shown.machine).map(|entry| entry.machine.name.clone()).unwrap_or_default();
    let apps = &mut app.areas.devices.apps;
    apps.reading = false;
    if apps.asked_for.as_ref().is_none_or(|(id, ..)| *id != read.shown.machine) {
        return;
    }
    let body = read.shown.body();
    apps.looking = false;
    match read.looked {
        Some(None) => {
            apps.problem = None;
            apps.logged = None;
            apps.retries = 0;
        }
        Some(Some(look)) => {
            let problem = page::look_problem(&name, &look);
            let asks_again = problem.as_ref().is_some_and(|(_, again)| *again);
            // With the last list still shown, a look that asks again by itself is not said at once.
            let quiet = asks_again && read.shown.found.is_some() && apps.retries < QUIET_RETRIES;
            apps.problem = if quiet { None } else { problem };
            if let Some((text, _)) = &apps.problem
                && apps.logged.as_ref() != Some(text)
            {
                apps.logged = Some(text.clone());
                let line = format!("apps page: {text}");
                app.jobs.spawn("log apps page", move |context| {
                    let _ = write_log(context, &line);
                    Message::Devices(DevicesMsg::Logged)
                });
            }
            apps.retries += 1;
            if asks_again {
                apps.wait = Some((RETRY_FIRST * apps.retries).min(RETRY_MOST));
            }
        }
        None => {}
    }
    if body != Body::Ask {
        apps.problem = None;
        apps.retries = 0;
        apps.wait = None;
    }
    apps.shown = Some(read.shown);
}

/// The switch: written on a job, and when it goes off, the guest's helper is ended too, so that the
/// guest's windows are as Windows had them. A viewer that runs ends by itself as it sees it off.
pub fn switch(app: &mut App, machine: &Machine) {
    let apps = &mut app.areas.devices.apps;
    let Some(shown) = apps.shown.as_ref().filter(|shown| shown.machine == machine.id) else { return };
    if apps.switching {
        return;
    }
    let on = !shown.on;
    apps.switching = true;
    let machine = machine.clone();
    app.jobs.spawn(format!("app windows {}", machine.id), move |context| {
        let done = set_on(context, &machine, on).map_err(|failure| failure.0);
        if done.is_ok()
            && !on
            && let Some(slot) = slot_of(context, &machine)
        {
            end_helper(context, &machine, slot);
        }
        Message::Devices(DevicesMsg::AppsSwitched(done))
    });
}

pub fn switched(app: &mut App, done: Result<(), String>) {
    let apps = &mut app.areas.devices.apps;
    apps.switching = false;
    match done {
        Ok(()) => {
            apps.problem = None;
            apps.retries = 0;
            apps.wait = None;
            apps.ask = true;
            apps.dirty = true;
            if let Some(shown) = apps.shown.as_mut() {
                shown.found = None;
            }
        }
        Err(problem) => app.problem(problem),
    }
}

/// Try Again: asks at once, a look that waits included.
pub fn try_again(app: &mut App) {
    let apps = &mut app.areas.devices.apps;
    apps.problem = None;
    apps.retries = 0;
    apps.wait = None;
    apps.ask = true;
    apps.dirty = true;
    apps.looking = true;
}

fn row(app: &App, machine: &Machine, app_id: &str) -> Option<Row> {
    let shown = app.areas.devices.apps.shown.as_ref().filter(|shown| shown.machine == machine.id)?;
    shown.rows.iter().find(|row| row.app_id == app_id).cloned()
}

/// Puts a program in this desktop's launcher, or takes it out, on a job.
pub fn launcher(app: &mut App, machine: &Machine, app_id: &str, add: bool) {
    let Some(row) = row(app, machine, app_id) else { return };
    let machine = machine.clone();
    app.jobs.spawn(format!("launcher {}", machine.id), move |context| {
        let done = if add {
            launcher::add(context, &machine, &row.to_program()).map(|_| ())
        } else {
            launcher::remove(context, &machine, &row.app_id).map(|_| ())
        };
        Message::Devices(DevicesMsg::LauncherChanged(done.map_err(|failure| failure.0)))
    });
}

pub fn launcher_changed(app: &mut App, done: Result<(), String>) {
    if let Err(problem) = done {
        app.problem(problem);
    }
    app.areas.devices.apps.dirty = true;
}

/// Does what `guesthouse --app` does: starts the machine if it is off, starts the program, and sees
/// that one viewer shows the machine's windows. The screen and the app windows are two modes of one
/// machine, so an open screen is closed first; app windows that are open already are left as they
/// are, and the program goes to their viewer. It can take minutes, and a failure is told.
pub fn open(app: &mut App, machine: &Machine, app_id: &str) {
    let Some(row) = row(app, machine, app_id) else { return };
    if !app.areas.devices.apps.opening.insert(app_id.to_owned()) {
        return;
    }
    let machine = machine.clone();
    let (id, name) = (machine.id.clone(), machine.name.clone());
    app.jobs.spawn(format!("open app {id}"), move |context| {
        let done = (|| {
            let slot = slot_of(context, &machine);
            if screen::close_screen_for_app_windows(context, &id, slot).is_err() {
                return Err(format!("The screen of {name} did not close, so the app was not opened."));
            }
            let opening = Opening { machine: &id, program: &row.program, start_menu: row.start_menu };
            let mut start = |machine: &Machine| start_viewer(context, machine);
            open_program(context, &opening, &mut start, &mut std::io::sink()).map_err(|failure| failure.0)
        })();
        Message::Devices(DevicesMsg::AppOpened(row.app_id.clone(), done))
    });
}

pub fn opened(app: &mut App, app_id: &str, done: Result<(), String>) {
    let apps = &mut app.areas.devices.apps;
    apps.opening.remove(app_id);
    match done {
        Err(problem) => app.problem(problem),
        // The window takes a moment to show, and then the count is asked for again.
        Ok(()) => apps.wait = Some(COUNT_AFTER_OPEN),
    }
}

/// A viewer this app started. It goes on after the opening is done, and when it ends it is waited
/// for (`Drop`), so that no ended viewer stays a zombie of the app.
struct Started(Option<Child>);

impl ViewerProcess for Started {
    fn ended(&mut self) -> Option<String> {
        match self.0.as_mut()?.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(error) => Some(error.to_string()),
        }
    }

    fn end(&mut self) {
        if let Some(child) = &self.0 {
            let _ = terminate(child.id());
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            reap(child);
        }
    }
}

/// Waits for a child of the app on a thread of its own, so it is reaped when it ends, however long it
/// runs, and nothing waits on the UI's side.
fn reap(mut child: Child) {
    let started =
        std::thread::Builder::new().name(format!("reap {}", child.id())).spawn(move || child.wait());
    drop(started);
}

/// The screen's program as the machine's app windows viewer, as the GTK app started it: beside this
/// one, in a process group of its own and with no terminal, so that it goes on when this one ends.
fn start_viewer(context: &Context, machine: &Machine) -> guesthouse_app_core::Result<Box<dyn ViewerProcess>> {
    use std::os::unix::process::CommandExt;
    let child = Command::new(context.paths.binary(screen::PROGRAM))
        .arg("--app-windows")
        .arg(&machine.id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| Failure(format!("The app windows viewer could not be started: {error}.")))?;
    Ok(Box::new(Started(Some(child))))
}

/// A whole PNG of one colour, `side` pixels each way, for the preview's and the tests' icons: a
/// header, the rows uncompressed in one stored deflate block, and the end.
#[cfg(any(test, feature = "preview"))]
pub fn solid_png(side: u32, rgba: [u8; 4]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }
    let chunk = |name: &[u8; 4], body: &[u8]| {
        let mut checked = name.to_vec();
        checked.extend(body);
        let mut out = u32::try_from(body.len()).unwrap_or(0).to_be_bytes().to_vec();
        out.extend(&checked);
        out.extend(crc32(&checked).to_be_bytes());
        out
    };
    // Each row: no filter, then its pixels.
    let row: Vec<u8> = std::iter::once(0).chain((0..side).flat_map(|_| rgba)).collect();
    let raw = row.repeat(side as usize);
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    let length = u16::try_from(raw.len()).unwrap_or(u16::MAX);
    let mut data = vec![0x78, 0x01, 0x01];
    data.extend(length.to_le_bytes());
    data.extend((!length).to_le_bytes());
    data.extend(&raw);
    data.extend(((b << 16) | a).to_be_bytes());
    let mut header = side.to_be_bytes().to_vec();
    header.extend(side.to_be_bytes());
    header.extend([8, 6, 0, 0, 0]);
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend(chunk(b"IHDR", &header));
    png.extend(chunk(b"IDAT", &data));
    png.extend(chunk(b"IEND", &[]));
    png
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The process's state letter from /proc, or `None` once it is gone.
    fn state_of(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next())
    }

    /// A viewer the app started, which the opening no longer holds, is reaped when it ends: it is
    /// gone from /proc, not a zombie of the app.
    #[test]
    fn a_viewer_that_ends_is_reaped_and_not_left_a_zombie() {
        let child = Command::new("sleep").arg("0.2").spawn().unwrap();
        let pid = child.id();
        drop(Started(Some(child)));
        let until = Instant::now() + Duration::from_secs(5);
        while let Some(state) = state_of(pid) {
            assert!(Instant::now() < until, "the viewer stayed in state {state}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
