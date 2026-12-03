//! A Windows guest's session helper for the Windows host's viewer. It runs as the system in the
//! console session ([`system`]: started at boot by a scheduled task with `--follow-session`, which
//! keeps one running there), so it reaches the sign-in screen and UAC prompts too; it listens on the guest's session port (`wire::SESSION_PORT`, beside the
//! display driver's `GUEST_PORT`), and for each viewer that connects: has Windows draw everything
//! again, so the display driver has a frame to send (Windows gives an indirect display frames only
//! when something changes); puts the viewer's keyboard and pointer into the session; and sizes the
//! driver's monitor to the viewer's window. It has no window of its own (no console either); it
//! logs to `%ProgramData%\Guesthouse\screen-helper.log`, and what follows the session to
//! `screen-helper-session.log`.

// No console window in the user's session.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod display;
#[cfg(windows)]
mod inject;
#[cfg(windows)]
mod listen;
#[cfg(windows)]
mod system;
// No Windows in it, so it builds and tests everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
mod place;

/// A line in the log, kept short: the file is started anew at each start.
#[cfg(windows)]
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write;
        if let Some(file) = log_file() {
            let _ = writeln!(&*file, $($arg)*);
        }
    }};
}

#[cfg(windows)]
fn log_file() -> Option<&'static std::fs::File> {
    static FILE: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    FILE.get_or_init(|| {
        let folder = std::path::Path::new(&std::env::var_os("ProgramData")?).join("Guesthouse");
        std::fs::create_dir_all(&folder).ok()?;
        let following = std::env::args().any(|argument| argument == system::FOLLOW_SESSION);
        let name = if following { "screen-helper-session.log" } else { "screen-helper.log" };
        std::fs::File::create(folder.join(name)).ok()
    })
    .as_ref()
}

#[cfg(windows)]
fn main() {
    use guesthouse_frames_core::wire::SESSION_PORT;

    if std::env::args().any(|argument| argument == system::FOLLOW_SESSION) {
        log!("screen helper: following the console session");
        system::follow_session(&|line| log!("screen helper: {line}"));
    }

    // Pixels, not scaled units: the pointer goes where the picture's pixel is.
    // SAFETY: sets this process's own DPI handling before any window or query.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    };
    let listener = match listen::Listener::bind(SESSION_PORT) {
        Ok(listener) => listener,
        Err(error) => {
            log!("screen helper: can't listen on the session port: {error}");
            std::process::exit(1);
        }
    };
    log!("screen helper: waiting for a viewer");
    // When Windows moves to another desktop (the sign-in screen, a UAC prompt, and back), the
    // display driver is given a new surface and asks for its ring on one frame and fills it on the
    // next; a still secure desktop gives no next frame, so the picture stopped. Each move gets the
    // redraws a new viewer gets.
    std::thread::spawn(|| {
        let mut was = None;
        loop {
            system::follow_input_desktop();
            let now = system::desktop_name();
            if now != was {
                log!("screen helper: on the {} desktop", now.as_deref().unwrap_or("unknown"));
                if was.is_some() {
                    redraw_soon();
                }
                was = now;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
    // The viewer being served. A new one takes over: the old one's stream is shut, so its window
    // closes, and nothing is left waiting behind it.
    let mut serving: Option<(listen::Closer, std::thread::JoinHandle<()>)> = None;
    loop {
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(error) => {
                log!("screen helper: accept: {error}");
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
        };
        if let Some((closer, thread)) = serving.take() {
            closer.close();
            let _ = thread.join();
        }
        let closer = stream.closer();
        serving = Some((closer, std::thread::spawn(move || serve(stream))));
    }
}

/// One viewer, until its stream ends.
#[cfg(windows)]
fn serve(mut stream: listen::Stream) {
    use guesthouse_frames_core::wire::{Packet, Reassembly, coalesce};
    use std::io::Read;

    // What finding the monitor costs here, as it was once paid on every pointer move.
    let start = std::time::Instant::now();
    let found = display::our_monitor().is_some();
    log!("screen helper: a viewer came (monitor found {found} in {:?})", start.elapsed());
    // The driver asks for its ring on one frame and opens it on the next: two redraws, the second
    // once the viewer has had time to make the ring.
    redraw_soon();
    let mut injector = inject::Injector::default();
    let mut incoming = Reassembly::default();
    let mut bytes = vec![0u8; 64 * 1024];
    loop {
        let read = match stream.read(&mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        incoming.feed(&bytes[..read]);
        let mut packets = Vec::new();
        let broken = loop {
            match incoming.take() {
                Ok(Some(packet)) => packets.push(packet),
                Ok(None) => break None,
                Err(error) => break Some(error),
            }
        };
        // Onto the desktop that takes input now: the sign-in screen or a UAC prompt is another one.
        system::follow_input_desktop();
        // Moves that came together go in as their last: when this falls behind the person's hand,
        // it catches up in one step instead of replaying every place the pointer passed.
        for packet in coalesce::latest_moves(packets) {
            match packet {
                Packet::Input(input) => injector.take(input),
                Packet::Mode(mode) => {
                    let said = display::size(mode.width, mode.height, mode.refresh_millihertz);
                    log!("screen helper: {}x{} asked: {said}", mode.width, mode.height);
                    injector.forget_monitor();
                    redraw();
                }
                _ => {}
            }
        }
        if let Some(error) = broken {
            log!("screen helper: the stream: {error}");
            break;
        }
    }
    injector.release_all();
    log!("screen helper: the viewer went");
}

/// Has Windows draw everything three times on a thread of its own: the display driver asks for
/// its ring on one frame and opens it on the next, once the viewer has had time to make it.
#[cfg(windows)]
fn redraw_soon() {
    std::thread::spawn(|| {
        for wait in [0, 300, 1000] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            redraw();
        }
    });
}

/// Has every window and the desktop draw again.
#[cfg(windows)]
fn redraw() {
    system::follow_input_desktop();
    use windows_sys::Win32::Graphics::Gdi::{
        RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    };
    // SAFETY: the desktop as a whole, with no rectangle or region.
    unsafe {
        RedrawWindow(
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW | RDW_FRAME,
        )
    };
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the screen helper runs in a Windows guest");
}
