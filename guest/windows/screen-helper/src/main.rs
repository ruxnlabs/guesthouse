//! A Windows guest's session helper for the Windows host's viewer. Started at boot as the system by
//! a scheduled task with `--follow-session`, it listens for the viewer and passes its packets to a
//! copy of itself in the console session, as the system ([`system`]), so it reaches the sign-in
//! screen and UAC prompts too and outlives a sign-in or a switch of user; it listens on the guest's session port (`wire::SESSION_PORT`, beside the
//! display driver's `GUEST_PORT`), and for each viewer that connects: has Windows give the display
//! driver frames ([`nudge`]); puts the viewer's keyboard and pointer into the session; and sizes the
//! driver's monitor to the viewer's window. It has no window of its own (no console either); it
//! logs to `%ProgramData%\Guesthouse\screen-helper.log`, and what follows the session to
//! `screen-helper-session.log`.

// No console window in the user's session.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod display;
#[cfg(windows)]
mod inject;
#[cfg(windows)]
mod listen;
#[cfg(windows)]
mod nudge;
#[cfg(windows)]
mod system;
// No Windows in it, so it builds and tests everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
mod place;

/// A line in the log, kept short.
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
        // Added to, not started anew: a helper is started for each viewer and each session.
        std::fs::OpenOptions::new().create(true).append(true).open(folder.join(name)).ok()
    })
    .as_ref()
}

#[cfg(windows)]
fn main() {
    use guesthouse_frames_core::wire::SESSION_PORT;

    let has = |wanted: &str| std::env::args().any(|argument| argument == wanted);
    // Pixels, not scaled units: the pointer goes where the picture's pixel is.
    // SAFETY: sets this process's own DPI handling before any window or query.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    };
    if has(system::SERVE) {
        // One viewer's packets on standard input, clipboard replies on standard output.
        serve(std::io::stdin(), std::io::stdout());
        return;
    }
    let listener = match listen::Listener::bind(SESSION_PORT) {
        Ok(listener) => listener,
        Err(error) => {
            log!("screen helper: can't listen on the session port: {error}");
            std::process::exit(1);
        }
    };
    let following = has(system::FOLLOW_SESSION);
    log!(
        "screen helper: waiting for a viewer{}",
        if following { ", following the console session" } else { "" }
    );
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
        let sender = stream.sender();
        let serve_it = move || {
            if following {
                system::relay(stream, sender, &|line| log!("screen helper: {line}"));
            } else {
                serve(stream, sender);
            }
        };
        serving = Some((closer, std::thread::spawn(serve_it)));
    }
}

/// One viewer, until its stream ends: its packets straight from the socket, or from the helper
/// that follows the session, on standard input.
#[cfg(windows)]
fn serve(mut stream: impl std::io::Read, writer: impl std::io::Write + Send + 'static) {
    use guesthouse_frames_core::wire::{Packet, Reassembly, coalesce};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    // What finding the monitor costs here, as it was once paid on every pointer move.
    let start = std::time::Instant::now();
    let found = display::our_monitor().is_some();
    log!("screen helper: a viewer came (monitor found {found} in {:?})", start.elapsed());
    // New windows open on the main display, which the viewer's has to be.
    system::follow_input_desktop();
    if let Some(said) = display::make_main() {
        log!("screen helper: {said}");
    }
    // The driver asks for its ring on one frame and fills it on a later one.
    nudge::frames_soon();
    let echo = Arc::new(Mutex::new(clipboard::EchoGuard::new(clipboard::sequence_number())));
    let writer = Arc::new(Mutex::new(writer));
    let done = Arc::new(AtomicBool::new(false));
    let desktop_done = Arc::clone(&done);
    // When Windows moves to another desktop (the sign-in screen, a UAC prompt, and back), the
    // driver is given a new surface and needs its frames again.
    std::thread::spawn(move || {
        let mut was = None;
        while !desktop_done.load(Ordering::Relaxed) {
            system::follow_input_desktop();
            let now = system::desktop_name();
            if now != was {
                log!("screen helper: on the {} desktop", now.as_deref().unwrap_or("unknown"));
                if was.is_some() {
                    nudge::frames_soon();
                }
                was = now;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
    let poll_done = Arc::clone(&done);
    let poll_echo = Arc::clone(&echo);
    let poll_writer = Arc::clone(&writer);
    std::thread::spawn(move || {
        while !poll_done.load(Ordering::Relaxed) {
            system::follow_input_desktop();
            let seq = clipboard::sequence_number();
            let should_read =
                poll_echo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).should_read(seq);
            if should_read && let Ok(text) = clipboard::get_text() {
                let to_send = poll_echo
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_for_host(seq, text);
                if let Some(text) = to_send {
                    let encoded = Packet::Clipboard(text).encode();
                    let mut out = poll_writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if out.write_all(&encoded).is_err() || out.flush().is_err() {
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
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
                    nudge::frames_soon();
                }
                Packet::Clipboard(text) => match clipboard::set_text(&text) {
                    Ok(()) => {
                        let seq = clipboard::sequence_number();
                        echo.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .note_from_host(text, seq);
                    }
                    Err(error) => log!("screen helper: clipboard: {error}"),
                },
                _ => {}
            }
        }
        if let Some(error) = broken {
            log!("screen helper: the stream: {error}");
            break;
        }
    }
    done.store(true, Ordering::Relaxed);
    injector.release_all();
    log!("screen helper: the viewer went");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the screen helper runs in a Windows guest");
}
