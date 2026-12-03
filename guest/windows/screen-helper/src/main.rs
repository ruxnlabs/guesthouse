//! A Windows guest's session helper for the Windows host's viewer. It runs in the signed-in user's
//! session (started at logon), listens on the guest's session port (`wire::SESSION_PORT`, beside the
//! display driver's `GUEST_PORT`), and for each viewer that connects: has Windows draw everything
//! again, so the display driver has a frame to send (Windows gives an indirect display frames only
//! when something changes); puts the viewer's keyboard and pointer into the session; and sizes the
//! driver's monitor to the viewer's window. It has no window of its own (no console either); it
//! logs to `%ProgramData%\Guesthouse\screen-helper.log`.

// No console window in the user's session.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod display;
#[cfg(windows)]
mod inject;
#[cfg(windows)]
mod listen;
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
        std::fs::File::create(folder.join("screen-helper.log")).ok()
    })
    .as_ref()
}

#[cfg(windows)]
fn main() {
    use guesthouse_frames_core::wire::SESSION_PORT;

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
    std::thread::spawn(|| {
        for wait in [0, 300, 1000] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            redraw();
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

/// Has every window and the desktop draw again.
#[cfg(windows)]
fn redraw() {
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
