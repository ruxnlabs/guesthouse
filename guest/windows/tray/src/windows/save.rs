//! Save report: the diagnostics and the logs' tails (src/report.rs) written to the host's shared
//! folder when a drive is mapped to it, so the host has it at once, or else to the Desktop. Names
//! are those report.ps1 takes out: this computer's, the signed-in user's and the local accounts'.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::NetworkManagement::NetManagement::{
    FILTER_NORMAL_ACCOUNT, MAX_PREFERRED_LENGTH, NetApiBufferFree, NetUserEnum, UF_ACCOUNTDISABLE,
    USER_INFO_1,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

use super::gather;
use crate::facts::Facts;
use crate::report::{self, LogText};
use crate::{diagnostics, parse};

/// How much of a log's end is read: far more than its last lines need.
const MOST_BYTES: u64 = 8 * 1024 * 1024;

/// Saves a report, from fresh facts when none are given. Where it went, or why it didn't.
pub fn save(facts: Option<&Facts>) -> Result<PathBuf, String> {
    let fresh;
    let facts = match facts {
        Some(facts) => facts,
        None => {
            fresh = gather::gather();
            &fresh
        }
    };
    let folder = gather::data_folder();
    let mut logs: Vec<(&str, LogText)> = report::LOGS
        .iter()
        .map(|(name, relative)| (*name, read_tail(&Path::new(&folder).join(relative), false)))
        .collect();
    logs.push((report::REMOTE_NAME, read_tail(Path::new(report::REMOTE_LOG), true)));
    let text = report::text(&diagnostics::text(facts), &logs, &names());

    let name = file_name();
    let mut tried = Vec::new();
    for place in places(facts) {
        let path = place.join(&name);
        match std::fs::write(&path, text.as_bytes()) {
            Ok(()) => return Ok(path),
            Err(error) => tried.push(format!("{}: {error}", place.display())),
        }
    }
    Err(if tried.is_empty() { "There was no folder to save it in.".to_owned() } else { tried.join("; ") })
}

/// Diagnostics as Copy diagnostics puts them on the clipboard: with the same names taken out.
pub fn redacted(text: &str) -> String {
    report::redact(text, &names())
}

/// The shared folder's drive first, then the Desktop.
fn places(facts: &Facts) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(drive) = facts.share_drive() {
        out.push(PathBuf::from(format!(r"{}\", drive.trim_end_matches('\\'))));
    }
    if let Some(desktop) = desktop() {
        out.push(desktop);
    }
    out
}

fn desktop() -> Option<PathBuf> {
    let mut path = null_mut();
    // SAFETY: the path is Windows' to free, below, whatever the answer.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT as u32, null_mut(), &mut path) };
    let found = (result >= 0 && !path.is_null()).then(|| {
        // SAFETY: a nul-ended string from the call.
        let length = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
        PathBuf::from(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path, length) }))
    });
    // SAFETY: as above; null is fine.
    unsafe { CoTaskMemFree(path.cast()) };
    found
}

fn file_name() -> String {
    // SAFETY: written by the call.
    let mut now = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut now) };
    report::file_name(now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond)
}

/// A log's last lines; remoteman's only its lines about pictures.
fn read_tail(path: &Path, remote: bool) -> LogText {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LogText::Missing,
        Err(_) => return LogText::Unreadable,
    };
    let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    let start = length.saturating_sub(MOST_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return LogText::Unreadable;
    }
    // From the middle of a UTF-16 log: start on a whole character, with the mark it lost.
    if start > 0 && bytes.len() > 1 && bytes.iter().skip(1).step_by(2).take(64).all(|&b| b == 0) {
        let mut marked = vec![0xff, 0xfe];
        marked.extend_from_slice(&bytes[(start % 2) as usize..]);
        bytes = marked;
    }
    let text = report::decode(&bytes);
    LogText::Read(if remote { report::remote_lines(&text) } else { report::tail(&text, report::MOST_LINES) })
}

/// This computer's name, the signed-in user's, and the enabled local accounts', as report.ps1's.
fn names() -> Vec<(&'static str, String)> {
    let computer = std::env::var("COMPUTERNAME").ok();
    let mut accounts: Vec<String> = std::env::var("USERNAME").ok().into_iter().collect();
    accounts.extend(local_accounts());
    report::names(computer.as_deref(), &accounts)
}

/// The enabled local accounts.
fn local_accounts() -> Vec<String> {
    let mut buffer: *mut u8 = null_mut();
    let (mut read, mut total) = (0u32, 0u32);
    // SAFETY: this computer; all at once; the buffer is freed below.
    let status = unsafe {
        NetUserEnum(
            std::ptr::null(),
            1,
            FILTER_NORMAL_ACCOUNT,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut read,
            &mut total,
            null_mut(),
        )
    };
    let mut out = Vec::new();
    if status == 0 && !buffer.is_null() {
        // SAFETY: `read` USER_INFO_1s at the buffer.
        let users = unsafe { std::slice::from_raw_parts(buffer.cast::<USER_INFO_1>(), read as usize) };
        for user in users.iter().filter(|user| user.usri1_flags & UF_ACCOUNTDISABLE == 0) {
            if user.usri1_name.is_null() {
                continue;
            }
            // SAFETY: a nul-ended name inside the buffer.
            let length = (0..).take_while(|&i| unsafe { *user.usri1_name.add(i) } != 0).count();
            let units = unsafe { std::slice::from_raw_parts(user.usri1_name, length) };
            out.push(parse::wide_text(units));
        }
    }
    if !buffer.is_null() {
        // SAFETY: NetUserEnum's own buffer.
        unsafe { NetApiBufferFree(buffer.cast()) };
    }
    out
}
