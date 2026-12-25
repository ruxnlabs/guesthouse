// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Mac's opt-in list lives outside the machine (and its imports and snapshots).
use super::{App, MachineEntry, bundle, bundle::Receipt, enabled, run, viewer};
use crate::actions::work;
use crate::args::OsmoseOpen;
use guesthouse_core::app_windows::shortcut_id;
use guesthouse_core::share::{
    DriveReport, drive_report,
    folders::{Mode, NAMES},
};
use guesthouse_ui::TabId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

static LIST_LOCK: Mutex<()> = Mutex::new(());

const MAX_BYTES: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 128;

#[derive(Serialize, Deserialize)]
struct List {
    machine: String,
    inode: u64,
    programs: BTreeMap<String, Receipt>,
}

fn location(support: &Path, id: &str) -> PathBuf {
    support.join(format!("osmose-{}.json", shortcut_id(id)))
}

impl List {
    fn read(support: &Path, id: &str) -> io::Result<Self> {
        let path = location(support, id);
        let inode = support.join("Machines").join(id).symlink_metadata()?.ino();
        let file =
            match File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Ok(Self { machine: id.to_owned(), inode, programs: BTreeMap::new() });
                }
                result => result?,
            };
        if !file.metadata()?.is_file() {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![];
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(ErrorKind::InvalidData.into());
        }
        let saved: Self = serde_json::from_slice(&bytes)?;
        if saved.machine != id
            || saved.inode != inode
            || saved.programs.len() > MAX_ENTRIES
            || !saved.programs.keys().all(|key| viewer::program_key(key))
        {
            return Err(io::Error::other("These Mac shortcuts no longer match the machine."));
        }
        Ok(saved)
    }

    fn save(&self, support: &Path) -> io::Result<()> {
        let path = location(support, &self.machine);
        if self.programs.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let mut tmp = tempfile::NamedTempFile::new_in(support)?;
        serde_json::to_writer(&mut tmp, &self)?;
        if tmp.as_file().metadata()?.len() > MAX_BYTES {
            return Err(io::Error::other("The shortcut list is full."));
        }
        tmp.persist(path)?;
        Ok(())
    }

    fn change(
        &mut self,
        support: &Path,
        root: &Path,
        key: String,
        add: Option<(String, String)>,
        run: &Path,
        register: bool,
    ) -> io::Result<String> {
        let id = &self.machine;
        if let Some((name, target)) = add {
            if self.programs.contains_key(&key) || self.programs.len() >= MAX_ENTRIES {
                return Err(io::Error::other("This shortcut already exists or the list is full."));
            }
            let icon = viewer::recent_icon(run, &target, &name);
            let (receipt, has_icon) = Receipt::install(root, id, &key, &name, icon.as_deref())?;
            self.programs.insert(key, receipt.clone());
            if let Err(e) = self.save(support) {
                receipt.remove(root, id)?;
                return Err(e);
            }
            if register && !receipt.register(root, id) {
                return Ok("Added to Mac Applications. Open the shortcut in Finder to register it.".into());
            }
            Ok(if has_icon { "Added to Mac Applications." } else {
                "Added to Mac Applications. To include its Windows icon, open the program once and add it again."
            }.into())
        } else {
            if let Some(item) = self.programs.remove(&key) {
                remove(item, root, id)?;
                self.save(support)?;
            }
            Ok("Removed from Mac Applications.".into())
        }
    }
}

fn remove(item: Receipt, root: &Path, id: &str) -> io::Result<()> {
    match item.remove(root, id) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn root(app: &App) -> io::Result<PathBuf> {
    // A test library must never publish to the login user's Applications folder.
    if app.custom_support_dir {
        return app.support_dir.canonicalize();
    }
    std::env::home_dir().ok_or_else(|| io::Error::other("Cannot find the home folder."))
}

pub(super) fn choices(app: &App, id: &str) -> BTreeMap<String, String> {
    List::read(&app.support_dir, id)
        .map(|list| list.programs.into_iter().map(|(key, item)| (key, item.name)).collect())
        .unwrap_or_default()
}

pub fn change(app: &mut App, entry: &MachineEntry, machine: String, key: String, add: bool) {
    if !enabled(entry) || entry.machine.id != machine || !viewer::program_key(&key) {
        return;
    }
    let program = if add {
        let program = match key.strip_prefix("menu:") {
            Some(id) => app
                .areas
                .apps
                .pages
                .get(&machine)
                .and_then(|p| p.programs.iter().find(|p| p.id == id))
                .map(|p| (p.name.clone(), p.target.clone())),
            None => super::BUILTINS
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, name)| (name.to_string(), key.clone())),
        };
        if program.is_none() {
            app.set_toast("Refresh the Windows Start menu before adding this shortcut.", true);
            return;
        }
        program
    } else {
        None
    };
    let support = app.support_dir.clone();
    let register = !app.custom_support_dir;
    let root = root(app);
    let run = run(app, &machine);
    work::run(
        app,
        work::Key::Machine(machine.clone()),
        work::Kind::MacShortcut,
        move || {
            let _guard = LIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut list = List::read(&support, &machine)?;
            list.change(&support, &root?, key, program, &run, register)
        },
        |app, result| match result {
            Ok(message) => app.set_toast(message, false),
            Err(e) => app.set_toast(format!("Could not change the Mac shortcut. {e}"), true),
        },
    );
}

// Read the receipt before the machine moves to the Trash. A failed move changes nothing.
pub fn cleanup(app: &App, id: &str) -> impl FnOnce(&mut App) + use<> {
    let list = {
        let _guard = LIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        List::read(&app.support_dir, id)
    };
    move |app| {
        let result = list.and_then(|mut list| {
            let _guard = LIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if list.programs.is_empty() {
                return Ok(());
            }
            let root = root(app)?;
            let mut problem = None;
            for item in std::mem::take(&mut list.programs).into_values() {
                if let Err(e) = remove(item, &root, &list.machine) {
                    problem = Some(e);
                }
            }
            // Revoke the grant even when a shortcut was manually moved or replaced.
            list.save(&app.support_dir)?;
            problem.map_or(Ok(()), Err)
        });
        if let Err(e) = result {
            app.set_toast(format!("Could not remove all Mac shortcuts. {e}"), true);
        }
    }
}

pub fn launch(app: &mut App, machine: String, program: String) {
    launch_open(app, OsmoseOpen { machine, program, files: Vec::new() });
}

/// Maps host Mac file paths into quoted Windows paths inside the machine's configured shared root(s).
/// Refuses files or symlinks resolving outside the shared folder / enabled Mac Folders.
pub(crate) fn map_guest_files(
    entry: &MachineEntry,
    machines_dir: &Path,
    home: Option<&Path>,
    files: &[String],
) -> Result<String, String> {
    let m = &entry.machine;
    let drive = match drive_report(machines_dir, &m.id) {
        Some(DriveReport::Connected(letter)) => letter,
        _ => m.share_drive.unwrap_or('Z'),
    };
    let mut roots: Vec<(PathBuf, Option<&'static str>)> = Vec::new();
    if let Some(folder) = m.shared_folder.as_deref().filter(|s| !s.is_empty()) {
        if let Ok(canon) = fs::canonicalize(folder) {
            roots.push((canon, None));
        }
    } else if m.mac_folders.enabled
        && let Some(home) = home
        && let Ok(canon_home) = fs::canonicalize(home)
    {
        for (name, mode) in NAMES.into_iter().zip(m.mac_folders.modes) {
            if mode == Mode::Hidden {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(canon_home.join(name)) {
                roots.push((canon, Some(name)));
            }
        }
    }
    if roots.is_empty() {
        return Err(
            "Turn on a shared folder or Mac Folders in Network & Sharing to open Mac files in Windows apps."
                .into(),
        );
    }
    let mut quoted = Vec::with_capacity(files.len());
    for raw in files {
        let canon = fs::canonicalize(raw).map_err(|_| {
            "That file could not be opened. Check that it still exists on your Mac.".to_string()
        })?;
        let mapped = roots.iter().find_map(|(root, prefix)| {
            let rel = canon.strip_prefix(root).ok()?;
            let mut parts: Vec<String> = Vec::new();
            if let Some(name) = prefix {
                parts.push((*name).to_string());
            }
            for comp in rel.components() {
                let Component::Normal(seg) = comp else { return None };
                let s = seg.to_str()?;
                if s.is_empty() || s.contains(['"', '\\']) || s.chars().any(char::is_control) {
                    return None;
                }
                parts.push(s.to_owned());
            }
            if parts.is_empty() {
                return None;
            }
            Some(format!(r#""{drive}:\{}""#, parts.join(r"\")))
        });
        let Some(win_path) = mapped else {
            return Err(
                "Move this file into the machine's shared folder or an enabled Mac Folder to open it in Windows."
                    .into(),
            );
        };
        quoted.push(win_path);
    }
    let joined = quoted.join(" ");
    if !viewer::valid_launch_args(&joined) {
        return Err("Too many or unsupported file paths to open at once.".into());
    }
    Ok(joined)
}

pub fn launch_open(app: &mut App, open: OsmoseOpen) {
    let Some(entry) = app.machines.iter().find(|e| shortcut_id(&e.machine.id) == open.machine).cloned()
    else {
        app.shell.activate_app();
        app.set_toast(
            "This Windows machine is no longer in Guesthouse. Remove the shortcut from Applications.",
            true,
        );
        return;
    };
    let id = &entry.machine.id;
    app.show_machine(id);
    app.tab = TabId::Apps;
    if !enabled(&entry) {
        app.shell.activate_app();
        app.set_toast("Osmose is turned off for this machine.", true);
        return;
    }
    let Some(key) = List::read(&app.support_dir, id)
        .ok()
        .and_then(|list| list.programs.into_keys().find(|k| shortcut_id(k) == open.program))
    else {
        app.shell.activate_app();
        app.set_toast("This Windows program is no longer in Mac Applications. Add it again in Osmose.", true);
        return;
    };
    if entry.is_busy() && !entry.is_running() && !matches!(entry.state.as_str(), "starting" | "paused") {
        app.shell.activate_app();
        app.set_toast("Wait until Windows is running or resume the machine, then try again.", true);
        return;
    }
    if entry.state == "paused" && !run(app, id).join("apps.sock").exists() {
        app.shell.activate_app();
        app.set_toast("Restart this machine to enable Osmose.", true);
        return;
    }
    let cmd = if open.files.is_empty() {
        key
    } else {
        let home = std::env::home_dir();
        match map_guest_files(&entry, &app.machines_dir(), home.as_deref(), &open.files) {
            Ok(args) => match viewer::format_launch_command(&key, &args) {
                Some(cmd) => cmd,
                None => {
                    app.shell.activate_app();
                    app.set_toast("Could not prepare those file paths for Windows.", true);
                    return;
                }
            },
            Err(msg) => {
                app.shell.activate_app();
                app.set_toast(msg, true);
                return;
            }
        }
    };
    super::open(app, &entry, cmd);
}

/// Refreshes installed shortcuts lacking a crisp Retina Windows icon once cached icons exist.
pub(crate) fn sync_icons_now(
    support: &Path,
    root: &Path,
    machine: &str,
    run_dir: &Path,
    targets: &HashMap<String, String>,
    register: bool,
) -> io::Result<usize> {
    let _guard = LIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = List::read(support, machine)?;
    let mut updated = 0usize;
    for (key, receipt) in &mut list.programs {
        if receipt.has_icon && receipt.icon_version >= bundle::ICON_VERSION {
            continue;
        }
        let target = targets.get(key).map(String::as_str).unwrap_or(key.as_str());
        let Some(icon) = viewer::recent_icon(run_dir, target, &receipt.name) else {
            continue;
        };
        if receipt.refresh_icon(root, machine, key, &icon).unwrap_or(false) {
            if register {
                let _ = receipt.register(root, machine);
            }
            updated += 1;
        }
    }
    if updated > 0 {
        list.save(support)?;
    }
    Ok(updated)
}

pub fn sync_icons(app: &App, machine: &str) {
    let Ok(root_dir) = root(app) else { return };
    let support = app.support_dir.clone();
    let run_dir = run(app, machine);
    let register = !app.custom_support_dir;
    let mut targets: HashMap<String, String> =
        super::BUILTINS.iter().map(|(k, _)| ((*k).to_string(), (*k).to_string())).collect();
    if let Some(page) = app.areas.apps.pages.get(machine) {
        for p in &page.programs {
            targets.insert(format!("menu:{}", p.id), p.target.clone());
        }
    }
    let machine = machine.to_owned();
    std::thread::spawn(move || {
        let _ = sync_icons_now(&support, &root_dir, &machine, &run_dir, &targets, register);
    });
}
