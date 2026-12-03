//! A Linux guest's screen in a window, copy-free (`guesthouse_screen_windows::viewer`): registers
//! as the VM's display process, connects to the guest's presenter, and draws its frames until the
//! window is closed. Prints what it saw.
//!
//! `view VM-RUNTIME-GUID [WIDTH HEIGHT] [--as-worker] [--measure]`. `--as-worker` borrows the VM's
//! worker's token to register, which needs an elevated administrator. `--measure` logs delays every
//! five seconds, and moves the guest's pointer on its own to do it.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use guesthouse_hcs::hvsock::parse_guid;
    use guesthouse_screen_windows::{vail, viewer};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };

    let arguments: Vec<String> = std::env::args().collect();
    let Some(vm) = arguments.get(1).and_then(|text| parse_guid(text)) else {
        eprintln!("usage: view VM-RUNTIME-GUID [WIDTH HEIGHT] [--as-worker]");
        return std::process::ExitCode::FAILURE;
    };
    let number =
        |at: usize, default: u32| arguments.get(at).and_then(|text| text.parse().ok()).unwrap_or(default);
    let (width, height) = (number(2, 1280), number(3, 800));
    // SAFETY: sets this process's own DPI handling before any window is made.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let registered = if arguments.iter().any(|argument| argument == "--as-worker") {
        vail::register_as_worker(vm)
    } else {
        vail::register(vm).map_err(|status| format!("{status:#010x}"))
    };
    println!("register: {registered:?}");
    let mut report = |line: &str| println!("{line}");
    let measure = arguments.iter().any(|argument| argument == "--measure");
    let connection = match viewer::Connection::connect(vm) {
        Ok(connection) => connection,
        Err(error) => {
            println!("ended: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match viewer::run(vm, connection, "Guest screen", width, height, measure, &mut report) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            println!("ended: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("view runs on a Windows host");
}
