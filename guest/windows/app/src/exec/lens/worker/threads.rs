//! The stacks of the threads of live processes.
//!
//! A thread is only held while its stack is read. Images are loaded before the first one is, and names are
//! looked up once all of them go on.

use super::super::ask::{MAX_PROCESSES, MAX_THREADS_PER_PROCESS};
use super::super::clock::unix_ms;
use super::super::hang::CapturedThread;
use super::super::processes::{each_thread, image_path_of, modules_of};
use super::super::symbols::{ModuleMap, module_basename};
use super::dbghelp::{DbgHelp, Symbols};
use super::stack::{Registers, walk};
use crate::broker::windows::sys::Owned;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenThread, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ, ResumeThread, SuspendThread,
    THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

const THREAD_ACCESS: u32 = THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION;

/// A process whose threads were looked at, and what is needed to name what was found.
struct Taken<'a> {
    pid: u32,
    proc_name: String,
    symbols: Symbols<'a>,
    /// The session goes by its handle, so it is closed after that, as fields are dropped in this order.
    _process: Owned,
    modules: ModuleMap,
    threads: Vec<(u32, Vec<u64>)>,
}

pub fn threads_of(api: &DbgHelp, pids: &[u32], hold_until_ms: u64, search_path: &str) -> Vec<CapturedThread> {
    // Of all processes first, so that the stacks are of about the same moment.
    let taken: Vec<_> = pids
        .iter()
        .take(MAX_PROCESSES)
        .filter_map(|&pid| take(api, pid, hold_until_ms, search_path))
        .collect();
    taken.into_iter().flat_map(named).collect()
}

fn take<'a>(api: &'a DbgHelp, pid: u32, hold_until_ms: u64, search_path: &str) -> Option<Taken<'a>> {
    // SAFETY: a plain call, whose handle is owned right away.
    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    let process = Owned::new(process).ok()?;
    let mut symbols = Symbols::open(api, process.raw(), search_path)?;
    let mut modules = ModuleMap::default();
    for (base, size, path) in modules_of(pid) {
        symbols.load(base, size, &path);
        modules.insert(base, size, &path);
    }
    let mut ids = Vec::new();
    each_thread(|thread, owner| {
        if owner == pid && ids.len() < MAX_THREADS_PER_PROCESS {
            ids.push(thread);
        }
    });
    // Looked at again before each thread, as loading the images can have taken most of the time.
    let in_time = ids.into_iter().take_while(|_| unix_ms() < hold_until_ms);
    let threads = in_time.map(|id| (id, stack_of(&symbols, id))).collect();
    let proc_name = module_basename(&image_path_of(pid).unwrap_or_default());
    Some(Taken { pid, proc_name, symbols, _process: process, modules, threads })
}

fn named(taken: Taken<'_>) -> Vec<CapturedThread> {
    let (symbols, modules) = (&taken.symbols, &taken.modules);
    let addrs: Vec<u64> = taken.threads.iter().flat_map(|(_, addrs)| addrs.iter().copied()).collect();
    symbols.load_pdbs(&addrs, modules);
    let name = |&addr: &u64| symbols.name_of(addr, modules).unwrap_or_else(|| modules.format_offset(addr));
    let threads = taken.threads.iter().map(|(tid, addrs)| CapturedThread {
        pid: taken.pid,
        proc_name: taken.proc_name.clone(),
        tid: *tid,
        frames: addrs.iter().map(name).collect(),
    });
    threads.collect()
}

fn stack_of(symbols: &Symbols<'_>, id: u32) -> Vec<u64> {
    // SAFETY: a plain call, whose handle is owned right away.
    let Ok(thread) = Owned::new(unsafe { OpenThread(THREAD_ACCESS, 0, id) }) else { return Vec::new() };
    let Some(held) = Held::hold(thread.raw()) else { return Vec::new() };
    let addrs = Registers::of_thread(held.0)
        .map_or_else(Vec::new, |registers| walk(symbols, held.0, registers, None));
    drop(held);
    addrs
}

/// A thread that is suspended, until this is dropped.
struct Held(HANDLE);

impl Held {
    fn hold(thread: HANDLE) -> Option<Self> {
        // SAFETY: the thread is open with the right to suspend it.
        (unsafe { SuspendThread(thread) } != u32::MAX).then_some(Self(thread))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: the thread's handle is open for longer than this lives.
        unsafe { ResumeThread(self.0) };
    }
}
