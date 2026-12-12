//! Keeps the tray icon in sight on Windows 11, once. Windows 11 hides a new icon behind the
//! taskbar's arrow and keeps a key for each under `HKCU\Control Panel\NotifyIconSettings`; its
//! IsPromoted DWORD at 1 shows it. That is undocumented, so: only once, the first time our key
//! appears; remembered in `HKCU\Software\Guesthouse\GuestApp` as Promoted=1, so an icon the person
//! hides later stays hidden; and nothing at all where the key isn't (Windows 10).

use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, RegEnumKeyExW};

use super::handles::Owned;
use super::log;
use super::registry::{self, open, read_dword, read_text, set_dword};
use crate::parse;

const ICONS_KEY: &str = r"Control Panel\NotifyIconSettings";
const PROMOTED: &str = "Promoted";
/// How many of the tray's looks (10 s apart) to wait for Windows to write our icon's key.
const TRIES: u32 = 60;

/// Where the promotion stands, for the tray's timer.
pub struct Promoter {
    done: bool,
    tries: u32,
}

impl Promoter {
    pub fn new() -> Promoter {
        let done = read_dword(HKEY_CURRENT_USER, registry::APP_KEY, PROMOTED) == Some(1);
        if done {
            log::say("tray: the icon was promoted before; leaving it as the person has it");
        }
        Promoter { done, tries: 0 }
    }

    /// One look, after the icon is in.
    pub fn step(&mut self) {
        if self.done {
            return;
        }
        self.tries += 1;
        let Some(icons) = open(HKEY_CURRENT_USER, ICONS_KEY, KEY_READ) else {
            log::say("tray: no NotifyIconSettings (Windows 10?); nothing to promote");
            self.done = true;
            return;
        };
        match ours(&icons) {
            Some(name) => {
                let set = open(icons.raw(), &name, KEY_SET_VALUE)
                    .is_some_and(|key| set_dword(key.raw(), "IsPromoted", 1));
                let remembered = remember();
                log::say(&format!(
                    "tray: promoting the icon (NotifyIconSettings\\{name}): {}, remembered: {remembered}",
                    if set { "done" } else { "Windows refused" }
                ));
                self.done = true;
            }
            None if self.tries >= TRIES => {
                log::say("tray: Windows wrote no NotifyIconSettings key for the icon; not promoting it");
                self.done = true;
            }
            None => {}
        }
    }
}

/// The subkey whose ExecutablePath is this exe.
fn ours(icons: &Owned) -> Option<String> {
    let exe = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    let program_files = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".to_owned());
    let program_files_x86 =
        std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".to_owned());
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut length = name.len() as u32;
        // SAFETY: the name holds `length` characters; the rest is not asked for.
        let error = unsafe {
            RegEnumKeyExW(
                icons.raw(),
                index,
                name.as_mut_ptr(),
                &mut length,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if error != 0 {
            return None;
        }
        let name = String::from_utf16_lossy(&name[..length as usize]);
        if read_text(icons.raw(), &name, "ExecutablePath")
            .is_some_and(|path| parse::same_exe(&path, &exe, &program_files, &program_files_x86))
        {
            return Some(name);
        }
    }
    None
}

fn remember() -> bool {
    registry::set_app_dword(PROMOTED, 1)
}
