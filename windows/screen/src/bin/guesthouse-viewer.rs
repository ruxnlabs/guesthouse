//! A guest's screen in a window of its own, as the Guesthouse service starts it for one machine:
//! in the user's session, as the user with the VM group added and cut down to medium integrity
//! (lab, `layer4.md`, "The viewer's rights in the product"). It can't connect to the VM itself, so
//! the service connects the guest's sockets and hands them over on standard input
//! (`guesthouse_hcs::hvsock::handoff`). For a Linux guest it registers as the VM's display
//! process, which its token allows, so the guest's buffers arrive in it. It logs to
//! `%LOCALAPPDATA%\Guesthouse\viewer-NAME.log`.

// No console: the guest's window is the only one.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use guesthouse_hcs::hvsock::HvStream;
    use guesthouse_hcs::hvsock::handoff::Handoff;
    use guesthouse_screen_windows::link::Link;
    use guesthouse_screen_windows::{vail, viewer};
    use std::io::{Read, Write};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };

    let mut bytes = Vec::new();
    let read = std::io::stdin().read_to_end(&mut bytes);
    let handoff = match read.map_err(|error| error.to_string()).and_then(|_| Handoff::decode(&bytes)) {
        Ok(handoff) => handoff,
        Err(_) => return std::process::ExitCode::FAILURE,
    };
    let folder =
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let folder = folder.join("Guesthouse");
    let _ = std::fs::create_dir_all(&folder);
    let safe: String =
        handoff.name.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let mut log = std::fs::File::create(folder.join(format!("viewer-{safe}.log"))).ok();
    let mut report = |line: &str| {
        if let Some(log) = &mut log {
            let _ = writeln!(log, "{line}");
        }
    };
    // SAFETY: sets this process's own DPI handling before any window is made.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // A Linux guest's buffers arrive in the registered process, put there by the VM's worker; a
    // Windows guest needs none.
    report(&format!("the VM's worker let in: {:?}", vail::allow_worker(handoff.vm)));
    report(&format!(
        "register: {:?}",
        vail::register(handoff.vm).map_err(|status| format!("{status:#010x}"))
    ));
    let screen = match HvStream::from_shared(&handoff.screen)
        .map_err(|error| error.to_string())
        .and_then(Link::from_stream)
    {
        Ok(screen) => screen,
        Err(error) => {
            report(&format!("ended: the screen's socket: {error}"));
            return std::process::ExitCode::FAILURE;
        }
    };
    let helper = handoff
        .helper
        .as_deref()
        .and_then(|shared| HvStream::from_shared(shared).ok())
        .and_then(|stream| Link::from_stream(stream).ok());
    let connection = viewer::Connection { screen, helper };
    match viewer::run(handoff.vm, connection, &handoff.name, 1600, 900, false, &mut report) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            report(&format!("ended: {error}"));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the viewer runs on a Windows host");
}
