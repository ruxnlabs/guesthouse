//! Pure-Rust program identity for Wayland app windows: per-window `xdg_toplevel::set_app_id`,
//! launcher entry generation, and async icon fetching from the guest helper.

use guesthouse_app_core::app_windows::launcher::{self, Program};
use guesthouse_app_core::app_windows::{App, Cell, Launch, Request, connect_side};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::text::base64_decode;
use guesthouse_daemon::slot::Slot;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

const ICON_SIDE: u32 = 96;

static IDENTITY: OnceLock<Arc<Identity>> = OnceLock::new();

pub struct Identity {
    context: Arc<Context>,
    machine: Machine,
    slot: Option<Slot>,
    apps: Mutex<Vec<App>>,
    seen: Mutex<BTreeMap<String, Seen>>,
    asked: Mutex<BTreeSet<String>>,
}

#[derive(Clone)]
struct Seen {
    key: String,
    name: String,
    cell: String,
}

pub fn init(context: Arc<Context>, machine: Machine, slot: Option<Slot>) {
    let identity = Arc::new(Identity {
        context,
        machine,
        slot,
        apps: Mutex::default(),
        seen: Mutex::default(),
        asked: Mutex::default(),
    });
    if IDENTITY.set(identity.clone()).is_ok() {
        std::thread::spawn(move || identity.fetch_apps());
    }
}

pub fn describe(id: &str) -> Option<guesthouse_app_core::app_windows::open_windows::OpenProgram> {
    IDENTITY.get()?.describe(id)
}

pub fn app_id_for(cell: &Cell) -> Option<String> {
    IDENTITY.get()?.app_id_for(cell)
}

impl Identity {
    fn log(&self, text: &str) {
        let _ = write_log(&self.context, &format!("app windows identity: {text}"));
    }

    fn describe(&self, id: &str) -> Option<guesthouse_app_core::app_windows::open_windows::OpenProgram> {
        let seen = self.seen.lock().ok()?.get(id).cloned()?;
        let program = program_of(&seen.key, &seen.name, &self.apps.lock().ok()?);
        Some(guesthouse_app_core::app_windows::open_windows::OpenProgram {
            key: seen.key,
            name: program.name,
            windows: 0,
            icon: launcher::icon_path(&self.context, id),
        })
    }

    fn app_id_for(self: &Arc<Self>, cell: &Cell) -> Option<String> {
        let key = program_key(cell);
        let seen = Seen { key, name: cell.name.clone(), cell: cell.id.clone() };
        self.write_for(&seen)
    }

    fn write_for(self: &Arc<Self>, seen: &Seen) -> Option<String> {
        let program = program_of(&seen.key, &seen.name, &self.apps.lock().ok()?);
        let id = launcher::app_id(&self.machine, &program.exe);
        match launcher::ensure_for_window(&self.context, &self.machine, &program) {
            Ok(id) => {
                self.seen.lock().ok()?.insert(id.clone(), seen.clone());
                let has_icon = program.icon.is_some() || launcher::icon_of(&self.context, &id).is_some();
                if !has_icon {
                    self.ask_icon(&id, &seen.cell);
                }
                Some(id)
            }
            Err(failure) => {
                self.log(&format!("no launcher entry for {id}: {failure}"));
                None
            }
        }
    }

    fn ask_icon(self: &Arc<Self>, id: &str, cell: &str) {
        if !self.asked.lock().is_ok_and(|mut asked| asked.insert(id.to_owned())) {
            return;
        }
        let (me, id, cell) = (self.clone(), id.to_owned(), cell.to_owned());
        std::thread::spawn(move || match me.fetch_icon(&cell) {
            Ok(png) => {
                if let Some(seen) = me.seen.lock().ok().and_then(|seen| seen.get(&id).cloned()) {
                    me.write_with_icon(&seen, png);
                }
            }
            Err(why) => {
                me.log(&format!("no icon for {id}: {why}"));
                if let Ok(mut asked) = me.asked.lock() {
                    asked.remove(&id);
                }
            }
        });
    }

    fn fetch_icon(&self, cell: &str) -> Result<Vec<u8>, String> {
        let mut link = connect_side(&self.context, &self.machine, self.slot).map_err(|f| f.to_string())?;
        link.wait_ready().map_err(|f| f.to_string())?;
        let patience = self.context.app_windows.timing.apps_request;
        let answer = link
            .client
            .ask(Request::Icon { id: cell.to_owned(), size: ICON_SIDE }, patience)
            .map_err(|f| f.to_string())?;
        if !answer.ok {
            return Err(answer.error);
        }
        answer
            .icon
            .as_deref()
            .and_then(base64_decode)
            .ok_or_else(|| "the helper sent no picture".to_owned())
            .and_then(|png| {
                if launcher::valid_icon(&png) {
                    Ok(png)
                } else {
                    Err("the helper's picture is not a small PNG".to_owned())
                }
            })
    }

    fn write_with_icon(&self, seen: &Seen, png: Vec<u8>) {
        let Ok(apps) = self.apps.lock() else { return };
        let mut program = program_of(&seen.key, &seen.name, &apps);
        program.icon = Some(png);
        if let Err(failure) = launcher::ensure_for_window(&self.context, &self.machine, &program) {
            self.log(&format!("the icon could not be written: {failure}"));
        }
    }

    fn fetch_apps(self: &Arc<Self>) {
        let Ok(mut link) = connect_side(&self.context, &self.machine, self.slot) else { return };
        if let Err(failure) = link.wait_ready() {
            return self.log(&format!("the Start menu was not asked: {failure}"));
        }
        let patience = self.context.app_windows.timing.apps_request;
        match link.client.ask(Request::Apps { icons: true }, patience) {
            Ok(answer) if answer.ok => {
                if let Ok(mut apps) = self.apps.lock() {
                    *apps = answer.apps.unwrap_or_default();
                }
            }
            Ok(answer) => {
                return self.log(&format!("the helper would not list its programs: {}", answer.error));
            }
            Err(failure) => return self.log(&format!("the helper did not list its programs: {failure}")),
        }
        let seen: Vec<Seen> =
            self.seen.lock().map(|seen| seen.values().cloned().collect()).unwrap_or_default();
        for seen in seen {
            self.write_for(&seen);
        }
    }
}

pub fn program_key(cell: &Cell) -> String {
    if cell.app.is_empty() { cell.exe.clone() } else { cell.app.clone() }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_lowercase()
}

pub fn program_of(key: &str, name: &str, apps: &[App]) -> Program {
    let found = apps
        .iter()
        .filter(|app| {
            !app.target.is_empty()
                && if key.contains(['\\', '/']) || launcher::is_aumid(key) {
                    launcher::normal_key(&app.target) == launcher::normal_key(key)
                } else {
                    file_name(&app.target) == file_name(key)
                }
        })
        .min_by_key(|app| app.minor);
    match found {
        Some(app) => Program {
            name: app.name.clone(),
            exe: key.to_owned(),
            launch: Launch::App(app.id.clone()),
            icon: base64_decode(&app.icon).filter(|png| !png.is_empty()),
        },
        None => {
            let named = name.trim();
            let name = if named.is_empty() {
                let wanted = file_name(key);
                let stem = wanted.strip_suffix(".exe").unwrap_or(&wanted);
                let mut made = stem.to_owned();
                if let Some(first) = made.get(..1) {
                    made = first.to_uppercase() + &made[1..];
                }
                made
            } else {
                named.to_owned()
            };
            Program {
                name,
                exe: key.to_owned(),
                launch: Launch::Path { path: launcher::launch_path(key), args: String::new() },
                icon: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str, target: &str, minor: bool) -> App {
        App { id: id.into(), name: name.into(), target: target.into(), icon: "iVBORw0KGgo=".into(), minor }
    }

    #[test]
    fn a_window_takes_its_name_and_icon_from_the_start_menu_program_that_starts_it() {
        let apps = [
            app("Accessories/Paint Help", "Paint Help", r"C:\Windows\System32\mspaint.exe", true),
            app("Accessories/Paint", "Paint", r"C:\Windows\System32\mspaint.exe", false),
        ];
        let program = program_of("MSPaint.exe", "", &apps);
        assert_eq!(program.name, "Paint");
        assert_eq!(program.launch, Launch::App("Accessories/Paint".into()));
        assert_eq!(program.icon.as_deref(), Some(&b"\x89PNG\r\n\x1a\n"[..]));
    }

    #[test]
    fn a_program_with_no_shortcut_is_named_from_its_file_and_has_no_icon() {
        let program = program_of("calculator.exe", "", &[app("A/B", "B", r"C:\b.exe", false)]);
        assert_eq!((program.name.as_str(), program.icon), ("Calculator", None));
        assert_eq!(program.launch, Launch::Path { path: "calculator.exe".into(), args: String::new() });
    }

    #[test]
    fn a_window_that_says_what_it_is_gets_its_own_name_and_a_store_app_its_own_id() {
        let machine = Machine::new("work", "Office PC", "/d", "/v");
        let calculator = program_of("aumid:Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", "Calculator", &[]);
        let notepad = program_of("aumid:Microsoft.WindowsNotepad_8wekyb3d8bbwe!App", "Notepad", &[]);
        assert_eq!((calculator.name.as_str(), notepad.name.as_str()), ("Calculator", "Notepad"));
        let (a, b) = (launcher::app_id(&machine, &calculator.exe), launcher::app_id(&machine, &notepad.exe));
        assert_ne!(a, b);
        assert!(a.starts_with("guesthouse-work-microsoft-windowscalculator-"), "{a}");
    }

    #[test]
    fn a_copy_of_a_program_in_another_folder_is_another_program_and_the_same_path_one_program() {
        let machine = Machine::new("work", "Office PC", "/d", "/v");
        let id = |path: &str| launcher::app_id(&machine, &program_of(path, "Winver", &[]).exe);
        assert_ne!(id(r"C:\Windows\System32\winver.exe"), id(r"C:\Users\me\custom\winver.exe"));
        assert_eq!(id(r"C:\Windows\System32\winver.exe"), id(r"c:/windows/system32/WINVER.EXE"));
    }

    #[test]
    fn a_window_and_the_start_menu_entry_of_its_program_get_one_app_id() {
        let machine = Machine::new("work", "Office PC", "/d", "/v");
        let apps = [app("Accessories/Paint", "Paint", r"C:\Windows\System32\mspaint.exe", false)];
        let window = program_of(r"c:\windows\system32\mspaint.exe", "Paint (guest's words)", &apps);
        assert_eq!(window.name, "Paint");
        let page = guesthouse_app_core::app_windows::program_of(&apps[0], None);
        assert_eq!(launcher::app_id(&machine, &window.exe), launcher::app_id(&machine, &page.exe));
    }
}
