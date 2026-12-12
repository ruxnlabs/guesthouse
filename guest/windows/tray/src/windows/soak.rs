//! `--soak N`: the tray's work N times over, as a day in the tray would do it some 8640 times, with
//! the process's handles, GDI and USER objects and private bytes before and after. Anything that
//! leaks shows as a count that grows with N.

use std::mem::{size_of, zeroed};

use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
};

use super::{gather, icons::Icons, programs, readiness, save, timeline};
use crate::notices::Watch;
use crate::{diagnostics, report, verdict};

struct Counts {
    handles: u32,
    gdi: u32,
    user: u32,
    private_kib: usize,
    working_kib: usize,
    /// The app's own wrapped handles still held (src/windows/handles.rs).
    held: isize,
}

fn counts() -> Counts {
    // SAFETY: this process's own pseudo-handle, which needs no closing; plain structs written by the calls.
    unsafe {
        let process = GetCurrentProcess();
        let mut handles = 0;
        GetProcessHandleCount(process, &mut handles);
        let mut memory: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        memory.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        GetProcessMemoryInfo(
            process,
            (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            memory.cb,
        );
        Counts {
            handles,
            gdi: GetGuiResources(process, GR_GDIOBJECTS),
            user: GetGuiResources(process, GR_USEROBJECTS),
            private_kib: memory.PrivateUsage / 1024,
            working_kib: memory.WorkingSetSize / 1024,
            held: super::handles::HELD.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

fn line(when: &str, counts: &Counts) -> String {
    format!(
        "{when}: handles {}, GDI objects {}, USER objects {}, private {} KiB, working set {} KiB, wrapped handles held {}",
        counts.handles, counts.gdi, counts.user, counts.private_kib, counts.working_kib, counts.held
    )
}

/// `only` limits each round to one part: `gather`, `text`, `icons`, `programs` (the Programs tab's
/// query opened, read and closed), `readiness` or `timeline` (a change recorded).
pub fn soak(rounds: u32, only: Option<&str>) -> i32 {
    let part = |name: &str| only.is_none_or(|only| only.eq_ignore_ascii_case(name));
    // One round first, so what is made once and kept (the encoders, COM, the DLLs) is in "before".
    let mut watch = Watch::default();
    let kept = gather::gather();
    if part("timeline") {
        timeline::start(&kept);
    }
    let mut round = |at: u64| {
        if let Some(only) = only
            && gather::gather_one(only)
        {
            return;
        }
        let facts = if part("gather") { gather::gather() } else { kept.clone() };
        if part("text") {
            let _ = verdict::headline(&facts);
            let _ = verdict::problems(&facts);
            let _ = watch.look(&facts, at);
            let text = diagnostics::text(&facts);
            let _ = save::redacted(&text);
            let _ = report::tail(&text, 10);
        }
        if part("icons") {
            drop(Icons::load());
        }
        if part("programs") {
            // DXGI on its own too: Windows' GPU counters may not be there (Wine hasn't them).
            let _ = programs::dxgi_adapters();
            if let Some(mut gpu) = programs::Gpu::open() {
                let _ = gpu.look();
            }
        }
        if part("readiness") {
            let _ = crate::readiness::checks(&readiness::read(Some(&facts)));
        }
        if part("timeline") {
            let mut changed = facts.clone();
            changed.helpers = changed.helpers.map(|h| crate::facts::Helpers { clipboard: !h.clipboard, ..h });
            timeline::record(&facts, &changed);
            let _ = timeline::newest(50);
        }
    };
    round(0);
    if part("programs") {
        println!("DXGI adapters: {:?}", programs::dxgi_adapters().values().collect::<Vec<_>>());
    }
    let before = counts();
    println!("{}", line("before", &before));
    for at in 1..=u64::from(rounds) {
        round(at * 10);
    }
    let after = counts();
    println!("{}", line(&format!("after {rounds} rounds"), &after));
    0
}
