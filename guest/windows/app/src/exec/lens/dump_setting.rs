//! Has Windows write a dump of the command's programs when they crash, for as long as a capture runs.
//!
//! Windows writes none by itself, and without one nothing says where a program crashed. An administrator who
//! set that up keeps the setting as it is. Otherwise a key of the agent's own is there meanwhile. It says that no
//! program gets a dump, except for those with a key of their own in it, which go by the names of the command's
//! programs. So another program that crashes then leaves nothing behind, unless it has one of these names.
//!
//! The dumps are small ones, in the user's own folder, and Windows keeps the last [`MOST_DUMPS`] of a program.
//! The key is gone after a restart of Windows, and the next agent takes away what one left that was ended by force.
//! Only what an agent made is taken away: a setting that somebody adds to the key meanwhile stays until the restart.

use crate::broker::windows::rendezvous::Key;
use crate::broker::windows::sys::{narrow, wide};
use crate::exec::control::lock;
use std::io::{Error, Result};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, KEY_SET_VALUE,
    REG_OPTION_VOLATILE, RRF_RT_REG_DWORD, RegDeleteKeyW, RegDeleteValueW, RegEnumKeyExW, RegGetValueW,
    RegQueryInfoKeyW,
};

/// Where an administrator says that dumps are to be written, and to which folder.
pub const LOCAL_DUMPS: &str = r"SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps";
/// The value that makes the key the agent's, with the number of the agent's process.
const MARK: &str = "GuesthouseAgent";
const COUNT: &str = "DumpCount";
const KIND: &str = "DumpType";
/// A dump of the threads and their stacks, without the rest of the memory.
const SMALL: u32 = 1;
const MOST_DUMPS: u32 = 10;
/// The most programs of one command that get a key.
const MOST_PROGRAMS: usize = 256;
/// The longest name a key has, in UTF-16 units, with the nul.
const LONGEST_NAME: usize = 256;

/// How many captures use the key now.
static USED_BY: Mutex<usize> = Mutex::new(0);

const WINDOWS_OWN: Place = Place { root: HKEY_LOCAL_MACHINE, path: LOCAL_DUMPS };

/// Takes away what an agent left that was ended by force. Only the one agent that serves may call this.
pub fn clear_leftover() {
    let used_by = lock(&USED_BY);
    if *used_by == 0 {
        WINDOWS_OWN.clean();
    }
}

/// One capture's part in the key, which goes with the last of them.
pub struct DumpLease {
    /// The programs that have a key, in lower case. It is empty where an administrator's setting counts.
    programs: Vec<String>,
    is_own: bool,
}

impl DumpLease {
    pub fn take() -> Result<Self> {
        let mut used_by = lock(&USED_BY);
        let is_own = WINDOWS_OWN.make(std::process::id())?;
        *used_by += usize::from(is_own);
        Ok(Self { programs: Vec::new(), is_own })
    }

    /// Has Windows write a dump when a program of this name crashes, such as `game.exe`.
    pub fn watch(&mut self, program: &str) {
        let program = program.to_ascii_lowercase();
        if !self.is_own || self.programs.len() >= MOST_PROGRAMS || self.programs.contains(&program) {
            return;
        }
        let _used_by = lock(&USED_BY);
        if WINDOWS_OWN.add(&program).is_ok() {
            self.programs.push(program);
        }
    }
}

impl Drop for DumpLease {
    fn drop(&mut self) {
        if !self.is_own {
            return;
        }
        let mut used_by = lock(&USED_BY);
        *used_by -= 1;
        // An agent that came after this one may have it by now.
        if *used_by == 0 && WINDOWS_OWN.mark() == Some(std::process::id()) {
            WINDOWS_OWN.clean();
        }
    }
}

/// A key of the registry that is as Windows reads the setting.
struct Place {
    root: HKEY,
    path: &'static str,
}

impl Place {
    /// Makes the key this agent's, unless it is an administrator's, which stays as it is.
    fn make(&self, agent: u32) -> Result<bool> {
        let (key, is_new) = Key::open(self.root, self.path, None, REG_OPTION_VOLATILE, 0)?;
        if !is_new && self.mark().is_none() {
            return Ok(false);
        }
        let made = key.set_number(MARK, agent).and_then(|()| key.set_number(COUNT, 0));
        if made.is_err() && is_new {
            drop(key);
            let _ = delete_key(self.root, self.path);
        }
        made.map(|()| true)
    }

    /// Gives a program a key of its own. It is made from the key that is there, as Windows would make that one
    /// again if somebody took it away, and then it would be nobody's.
    fn add(&self, program: &str) -> Result<()> {
        let all = Key::existing(self.root, self.path, KEY_CREATE_SUB_KEY | KEY_QUERY_VALUE)?;
        let Some(agent) = number(all.raw(), "", MARK) else {
            return Err(Error::other("the setting is not the agent's any more"));
        };
        let (key, is_new) = Key::open(all.raw(), program, None, REG_OPTION_VOLATILE, 0)?;
        if !is_new && number(all.raw(), program, MARK).is_none() {
            return Ok(());
        }
        key.set_number(MARK, agent)?;
        key.set_number(KIND, SMALL)?;
        key.set_number(COUNT, MOST_DUMPS)
    }

    /// The number of the agent that made the key, and nothing if none did.
    fn mark(&self) -> Option<u32> {
        number(self.root, self.path, MARK)
    }

    /// Takes away what an agent made, and the key itself if nothing else is in it.
    fn clean(&self) {
        let access = KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE | KEY_SET_VALUE;
        let Ok(all) = Key::existing(self.root, self.path, access) else { return };
        if number(all.raw(), "", MARK).is_none() {
            return;
        }
        for program in names_in(&all) {
            if number(all.raw(), &program, MARK).is_some() {
                let _ = delete_key(all.raw(), &program);
            }
        }
        if number(all.raw(), "", COUNT) == Some(0) {
            delete_value(&all, COUNT);
        }
        delete_value(&all, MARK);
        if is_empty(&all) {
            drop(all);
            let _ = delete_key(self.root, self.path);
        }
    }
}

/// The names of the keys in this one.
fn names_in(key: &Key) -> Vec<String> {
    let mut names = Vec::new();
    loop {
        let mut name = [0u16; LONGEST_NAME];
        let mut len = name.len() as u32;
        // SAFETY: the key is open, and the name is written into a buffer of the length given.
        let error = unsafe {
            RegEnumKeyExW(
                key.raw(),
                names.len() as u32,
                name.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if error != ERROR_SUCCESS {
            return names;
        }
        names.push(narrow(&name));
    }
}

/// Whether there is neither a key nor a value in this one.
fn is_empty(key: &Key) -> bool {
    let (mut keys, mut values) = (0, 0);
    // SAFETY: the key is open, and the two counts are written during the call.
    let error = unsafe {
        RegQueryInfoKeyW(
            key.raw(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut keys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut values,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    error == ERROR_SUCCESS && keys == 0 && values == 0
}

/// Deletes a key with its values. Windows deletes none that has another key in it.
fn delete_key(root: HKEY, path: &str) -> Result<()> {
    let path = wide(path);
    // SAFETY: the path ends with a nul.
    match unsafe { RegDeleteKeyW(root, path.as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        error => Err(Error::from_raw_os_error(error as i32)),
    }
}

fn delete_value(key: &Key, name: &str) {
    let name = wide(name);
    // SAFETY: the key is open, and the name ends with a nul.
    unsafe { RegDeleteValueW(key.raw(), name.as_ptr()) };
}

fn number(root: HKEY, path: &str, name: &str) -> Option<u32> {
    let (path, name) = (wide(path), wide(name));
    let mut number = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: both names end with a nul, and the call writes no more than the number's size.
    let error = unsafe {
        RegGetValueW(
            root,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut number).cast(),
            &mut size,
        )
    };
    (error == ERROR_SUCCESS).then_some(number)
}

#[cfg(test)]
#[path = "dump_setting_tests.rs"]
mod tests;
