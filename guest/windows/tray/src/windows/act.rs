//! What the buttons and the tray's menu do: open the shared folder or a log, put text on the
//! clipboard, and restart the agent's service, which only an administrator may, through Windows'
//! consent prompt.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

use super::gather::SERVICE;
use super::wide;

/// The System32 folder, so nothing in a folder on PATH stands in for Windows' own programs.
fn system32() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    format!(r"{}\System32", root.trim_end_matches('\\'))
}

/// Opens Explorer on a drive, as `Z:`.
pub fn open_folder(drive: &str) -> bool {
    let target = format!(r"{}\", drive.trim_end_matches('\\'));
    shell("open", &target, None, SW_SHOWNORMAL, null_mut())
}

/// Opens Explorer on a file's folder with the file chosen, as after Save report.
pub fn show_in_folder(path: &std::path::Path) -> bool {
    use std::os::windows::process::CommandExt;
    // Explorer reads `/select,"path"` itself, not as C's quoting has it.
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    std::process::Command::new(format!(r"{}\explorer.exe", root.trim_end_matches('\\')))
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .is_ok()
}

/// Opens one of Windows' own settings pages or apps by its URI, as `ms-settings:display`. Only the
/// app's own constant URIs come here.
pub fn open_uri(uri: &str) -> bool {
    shell("open", uri, None, SW_SHOWNORMAL, null_mut())
}

/// Opens Explorer on a folder by its path.
pub fn open_path(path: &str) -> bool {
    shell("open", path, None, SW_SHOWNORMAL, null_mut())
}

/// Opens a log in Notepad.
pub fn open_log(path: &str) -> bool {
    std::process::Command::new(format!(r"{}\notepad.exe", system32())).arg(path).spawn().is_ok()
}

/// Restarts the agent's service in an elevated PowerShell, which Windows asks the person's consent
/// for. `Restart-Service` waits for the service to stop before starting it, which `sc.exe stop`
/// doesn't. False when the prompt was declined or nothing started.
pub fn restart_service(owner: HWND) -> bool {
    let powershell = format!(r"{}\WindowsPowerShell\v1.0\powershell.exe", system32());
    let arguments = format!(
        "-NoProfile -NonInteractive -WindowStyle Hidden -Command Restart-Service -Name {SERVICE} -Force"
    );
    shell("runas", &powershell, Some(&arguments), SW_HIDE, owner)
}

fn shell(verb: &str, file: &str, arguments: Option<&str>, show: i32, owner: HWND) -> bool {
    let (verb, file) = (wide(verb), wide(file));
    let arguments = arguments.map(wide);
    // SAFETY: each text ends with a nul and outlives the call.
    let result = unsafe {
        ShellExecuteW(
            owner,
            verb.as_ptr(),
            file.as_ptr(),
            arguments.as_ref().map_or(null(), |a| a.as_ptr()),
            null(),
            show,
        )
    };
    // Above 32 is success; the declined prompt is one of the errors below it.
    result as usize > 32
}

/// Puts text on the clipboard. False when another program held it throughout.
pub fn copy_text(text: &str) -> bool {
    let units: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = units.len() * 2;
    let mut opened = false;
    for _ in 0..10 {
        // SAFETY: no owner window: the clipboard is this thread's until closed.
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    if !opened {
        return false;
    }
    let done = put(&units, bytes);
    // SAFETY: opened above.
    unsafe { CloseClipboard() };
    done
}

fn put(units: &[u16], bytes: usize) -> bool {
    // SAFETY: the clipboard is open on this thread. The memory goes to the clipboard on success and
    // is freed here otherwise.
    unsafe {
        if EmptyClipboard() == 0 {
            return false;
        }
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if memory.is_null() {
            return false;
        }
        let at = GlobalLock(memory);
        if at.is_null() {
            GlobalFree(memory);
            return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr().cast::<u8>(), at.cast::<u8>(), bytes);
        GlobalUnlock(memory);
        if SetClipboardData(u32::from(CF_UNICODETEXT), memory).is_null() {
            GlobalFree(memory);
            return false;
        }
    }
    true
}
