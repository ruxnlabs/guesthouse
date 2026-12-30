//! The dump that Windows Error Reporting wrote of a crashed process, if it is set up to write any.

use super::super::ask::DumpTold;
use super::super::crash::{DumpFile, choose_dump};
use super::super::symbols::PathAttrKind;
use super::dbghelp::DbgHelp;
use super::dump_stack::stack_in;
use super::files::{inspect_win_path_attr, is_local_folder, open_local_file};
use crate::broker::windows::sys::{narrow, wide};
use std::time::{Duration, SystemTime};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
};

/// Where an administrator says that dumps are to be written, and to which folder.
const LOCAL_DUMPS: &str = r"SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps";
const DUMP_FOLDER: &str = "DumpFolder";
/// The folder if none is said.
const USUAL_FOLDER: &str = r"%LOCALAPPDATA%\CrashDumps";
/// The longest path of a folder, in UTF-16 units.
const MAX_FOLDER: usize = 1024;
/// The most files of a folder that are looked at, and the largest dump that is read.
const MAX_FILES: usize = 256;
const MAX_DUMP_BYTES: u64 = 128 * 1024 * 1024;

/// The newest dump of one of these processes that was written since then.
pub fn dump_of(api: Option<&DbgHelp>, pids: &[u32], since_ms: u64, search_path: &str) -> Option<DumpTold> {
    let since = SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(since_ms))?;
    let folder = dump_folder().filter(|folder| is_local_folder(folder))?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).ok()?.flatten().take(MAX_FILES) {
        let path = entry.path().to_str().map(str::to_owned);
        let Some(path) = path.filter(|path| inspect_win_path_attr(path) == PathAttrKind::RegularFile) else {
            continue;
        };
        if let Ok(written) = entry.metadata().and_then(|about| about.modified()) {
            files.push(DumpFile { path, written });
        }
    }
    let (path, pid, image) = choose_dump(&files, pids, since, SystemTime::now())?;
    let file = open_local_file(&path)?;
    if !(1..=MAX_DUMP_BYTES).contains(&file.metadata().ok()?.len()) {
        return None;
    }
    let stack = api.and_then(|api| stack_in(api, file, search_path));
    let (exception_code, proc_name, frames) = match stack {
        Some(stack) => (stack.exception_code, stack.proc_name, stack.frames),
        None => (None, None, Vec::new()),
    };
    Some(DumpTold { path, pid, proc_name: proc_name.unwrap_or(image), exception_code, frames })
}

/// `None` if Windows writes no dumps. A folder in the user's own is found as this runs with their environment.
fn dump_folder() -> Option<String> {
    let (key, name) = (wide(LOCAL_DUMPS), wide(DUMP_FOLDER));
    let mut folder = vec![0u16; MAX_FOLDER];
    let mut size = size_of_val(&folder[..]) as u32;
    // SAFETY: both names end with a nul, and the buffer has room for `size` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
            std::ptr::null_mut(),
            folder.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let said = (read == ERROR_SUCCESS).then(|| narrow(&folder)).filter(|folder| !folder.is_empty());
    let folder = expanded(said.as_deref().unwrap_or(USUAL_FOLDER))?;
    Some(folder.trim_end_matches('\\').to_owned())
}

fn expanded(text: &str) -> Option<String> {
    let (text, mut whole) = (wide(text), vec![0u16; MAX_FOLDER]);
    // SAFETY: the text ends with a nul, and the buffer has room for as many units as is said.
    let len = unsafe { ExpandEnvironmentStringsW(text.as_ptr(), whole.as_mut_ptr(), whole.len() as u32) };
    (1..=whole.len()).contains(&(len as usize)).then(|| narrow(&whole))
}
