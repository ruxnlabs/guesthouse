//! What Windows says of the processes a command started. The agent asks for some of it itself, as it needs
//! no look into a file for that.

use super::symbols::module_basename;
use crate::broker::windows::sys::{Owned, narrow};
use crate::exec::command::is_console_host;
use crate::exec::job::system_folder;
use windows_sys::Win32::Foundation::{FALSE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
    TH32CS_SNAPMODULE32, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};

/// The longest path of a program that is asked for, in UTF-16 units.
const MAX_IMAGE_PATH: usize = 1024;

/// Ask as soon as the job reports a child. If it has already gone,
/// there is no evidence for attributing earlier faults to this PID.
pub fn birth_or_arrival(pid: u32) -> u64 {
    let arrival = super::clock::query_qpc();
    creation(pid).unwrap_or(arrival)
}

pub fn creation(pid: u32) -> Option<u64> {
    use super::clock::{creation_qpc, filetime_ticks_to_unix_ns, guest_now_ns, query_qpc, query_qpc_freq};
    use windows_sys::Win32::Foundation::FILETIME;
    // SAFETY: this process handle is owned immediately and kept through GetProcessTimes.
    let process = Owned::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }).ok()?;
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: all four outputs point to distinct, writable timestamps.
    if unsafe { GetProcessTimes(process.raw(), &mut start, &mut end, &mut kernel, &mut user) } == FALSE {
        return None;
    }
    let ticks = (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime);
    creation_qpc(filetime_ticks_to_unix_ns(ticks), guest_now_ns(), query_qpc(), query_qpc_freq())
}

/// The path of the program a process runs.
pub fn image_path_of(pid: u32) -> Option<String> {
    // SAFETY: a plain call, whose handle is owned right away.
    let process = Owned::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }).ok()?;
    let mut path = vec![0u16; MAX_IMAGE_PATH];
    let mut len = path.len() as u32;
    // SAFETY: the process is open, and the buffer has room for `len` units.
    let is_known = unsafe {
        QueryFullProcessImageNameW(process.raw(), PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len) != FALSE
    };
    is_known.then(|| String::from_utf16_lossy(&path[..(len as usize).min(path.len())]))
}

/// The command's own of these processes, which the worker and the consoles' processes are not, each with the path
/// of its program if Windows says it.
pub fn of_the_command(pids: Vec<u32>, worker: u32) -> Vec<(u32, Option<String>)> {
    let system = system_folder().unwrap_or_default();
    let is_console = |image: &str| {
        !system.is_empty() && is_console_host(image, &system)
            || module_basename(image).eq_ignore_ascii_case("conhost.exe")
    };
    let others = pids.into_iter().filter(|&pid| pid != 0 && pid != worker);
    let named = others.map(|pid| (pid, image_path_of(pid)));
    named.filter(|(_, image)| !image.as_deref().is_some_and(is_console)).collect()
}

/// Calls `each` with the number and the process of every thread there is.
pub fn each_thread(mut each: impl FnMut(u32, u32)) {
    // SAFETY: a plain call, whose handle is owned right away.
    let taken = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    let Ok(taken) = Owned::new(taken) else { return };
    let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
    // SAFETY: the snapshot is open, and the entry says its own size.
    let mut is_there = unsafe { Thread32First(taken.raw(), &mut entry) } != FALSE;
    while is_there {
        each(entry.th32ThreadID, entry.th32OwnerProcessID);
        // SAFETY: as above.
        is_there = unsafe { Thread32Next(taken.raw(), &mut entry) } != FALSE;
    }
}

/// Snapshots loaded modules (`(base, size, full_exe_path)`) for a live process via Toolhelp.
pub fn modules_of(pid: u32) -> Vec<(u64, u64, String)> {
    let mut out = Vec::new();
    // SAFETY: read-only module snapshot for `pid`.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return out;
    }
    let Ok(snap) = Owned::new(snap) else { return out };
    // SAFETY: zeroed `MODULEENTRY32W` is a valid C struct layout.
    let mut entry: MODULEENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<MODULEENTRY32W>() as u32;
    // SAFETY: `entry.dwSize` is initialized and `snap` is open.
    if unsafe { Module32FirstW(snap.raw(), &mut entry) } != FALSE {
        loop {
            let exe = narrow(&entry.szExePath);
            let path = if !exe.is_empty() { exe } else { narrow(&entry.szModule) };
            if !entry.modBaseAddr.is_null() && entry.modBaseSize > 0 {
                out.push((entry.modBaseAddr as u64, u64::from(entry.modBaseSize), path));
            }
            // SAFETY: `snap` is open.
            if unsafe { Module32NextW(snap.raw(), &mut entry) } == FALSE {
                break;
            }
        }
    }
    out
}
