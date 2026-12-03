//! A guest's screen in a window of its own, on the thread that calls [`run`]: the guest's frames
//! drawn as they come ([`crate::draw`]), each given back once the GPU has read it, and the guest
//! asked for the window's size when the person has finished resizing it. The person's keyboard and
//! mouse go to the guest ([`crate::window_input`]), and the guest's cursor is the window's own
//! ([`crate::cursor`]). The window's messages and the guest's packets are waited on together, so
//! nothing polls.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use guesthouse_frames_core::guest_view::{Change, GuestView};
use guesthouse_frames_core::wire::{Mode, Packet, SESSION_PORT};
use guesthouse_frames_core::{Format, Frame};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ScreenToClient, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DispatchMessageW, GetClientRect, IDC_ARROW, LoadCursorW, MSG, MsgWaitForMultipleObjects, PM_REMOVE,
    PeekMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassExW, SIZE_MAXIMIZED, SIZE_MINIMIZED,
    TranslateMessage, WINDOW_EX_STYLE, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_PAINT, WM_QUIT,
    WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HCURSOR, HTCLIENT, SetCursor, SetForegroundWindow, WM_KILLFOCUS, WM_SETCURSOR,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WindowFromPoint,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::cursor::Cursor;
use crate::d3d::Device;
use crate::display;
use crate::draw::{Draw, Picture};
use crate::guest_slots::GuestSlots;
use crate::link::Link;
use crate::measure::Measure;
use crate::window_input::{Raw, Translate, raw_from_message};

/// What the window's procedure tells the loop.
#[derive(Default)]
struct Told {
    /// The client area changed size.
    resized: Cell<bool>,
    /// The person let go of the window's edge, or maximised or restored it.
    settled: Cell<bool>,
    /// The window wants drawing again.
    repaint: Cell<bool>,
    /// Inside a drag of the window's edge.
    sizing: Cell<bool>,
    /// The person's input since the loop last looked.
    input: RefCell<Vec<Raw>>,
    /// The cursor over the picture: the guest's, none while the guest hides it, or the arrow
    /// before the guest has sent one.
    cursor: Cell<Option<HCURSOR>>,
    cursor_hidden: Cell<bool>,
}

thread_local! {
    static TOLD: Told = Told::default();
}

/// What a viewer saw, for its log.
pub type Report<'a> = &'a mut dyn FnMut(&str);

/// Shows VM `vm`'s screen in a window titled `title` until the window is closed or the guest's
/// stream ends. `width` and `height` are the window's first client size and the size the guest is
/// asked for. `measure` logs delays along the way ([`crate::measure`]); it moves the guest's
/// pointer on its own.
/// The guest's sockets: its screen (a Linux guest's presenter, a Windows guest's display driver)
/// and a Windows guest's session helper.
pub struct Connection {
    pub screen: Link,
    pub helper: Option<Link>,
}

impl Connection {
    /// Connects to both itself, which needs an administrator (the lab's examples); the product's
    /// service connects them and hands them over.
    pub fn connect(vm: u128) -> Result<Self, String> {
        let screen = Link::connect(vm)?;
        // A Linux guest has no helper, and says so quickly.
        let helper = Link::connect_to(vm, SESSION_PORT, Duration::from_millis(500)).ok();
        Ok(Self { screen, helper })
    }
}

pub fn run(
    vm: u128,
    connection: Connection,
    title: &str,
    width: u32,
    height: u32,
    measure: bool,
    report: Report,
) -> Result<(), String> {
    let device = Device::on_largest_card().map_err(|error| format!("d3d11: {error}"))?;
    report(&format!("drawing on {}", device.adapter));
    let window = make_window(title, width, height).map_err(|error| format!("the window: {error}"))?;
    let mut draw = Draw::new(&device, window).map_err(|error| format!("the swap chain: {error}"))?;
    let Connection { screen: mut link, mut helper } = connection;
    // A Windows guest's session helper: the keyboard, the pointer and the window's size go there,
    // as only the user's session can use them. It's there from the start: a Windows guest's driver
    // sends its first frame only once Windows draws, which the helper has it do when a viewer comes.
    if helper.is_some() {
        report("the guest's session helper is connected");
    }
    let xrgb = Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 };
    let argb = Format { fourcc: u32::from_le_bytes(*b"AR24"), modifier: 0 };
    let refresh = display::refresh_millihertz(window);
    report(&format!("the window's monitor refreshes at {:.3} Hz", f64::from(refresh) / 1000.0));
    let mut asked = Mode { width, height, refresh_millihertz: refresh };
    let mut view = GuestView::new(vec![xrgb, argb], refresh.max(1), Some(asked));
    let mut pictures: Vec<Option<Picture>> = Vec::new();
    // A Windows guest's ring, which this side makes, and the one before it while its frames are
    // still out; and whether the frame to draw waits for the guest to let go of its slot.
    let mut guest_slots: Option<GuestSlots> = None;
    let mut old_slots: Option<GuestSlots> = None;
    let mut key_wait = false;
    // The frame on screen, held (not given back) so it can be drawn again when the window changes;
    // and frames no longer on screen, each with the fence value of the last draw that may read it,
    // given back once the GPU passes it. A frame given back may have its buffer freed by the guest
    // (seen: a GPU fault on the host when a released buffer was drawn after a guest's new ring),
    // so a frame is never drawn after it goes back.
    let mut current: Option<Frame> = None;
    let mut retiring: Vec<(u64, Frame)> = Vec::new();
    let mut counted = (0u64, Instant::now());
    let mut translate = Translate::default();
    let mut measure = measure.then(|| Measure::new(qpc_frequency()));
    let mut guest_cursor: Option<Cursor> = None;
    // The size of the picture last drawn, which the pointer's place is reckoned in.
    let mut picture_size: Option<(u32, u32)> = None;
    send(&mut view, &mut link, &mut helper, report)?;
    loop {
        // SAFETY: waits on two events this owns and the thread's messages.
        let timeout = if key_wait {
            1
        } else {
            measure.as_ref().map_or(u32::MAX, |measure| {
                measure.wait(Instant::now()).as_millis().min(u128::from(u32::MAX - 1)) as u32
            })
        };
        unsafe {
            MsgWaitForMultipleObjects(Some(&[link.arrived(), draw.passed]), false, timeout, QS_ALLINPUT)
        };
        if !pump() {
            return Ok(());
        }
        let mut redraw = TOLD.with(|told| told.repaint.take());
        if TOLD.with(|told| told.resized.take()) {
            draw.fit().map_err(|error| format!("resizing the swap chain: {error}"))?;
            redraw = true;
        }
        if TOLD.with(|told| told.settled.take() && !told.sizing.get()) {
            // The window's size, and its monitor's refresh: it may have moved to another monitor.
            let (width, height) = client_size(window);
            let mode = Mode { width, height, refresh_millihertz: display::refresh_millihertz(window) };
            if width > 0 && height > 0 && mode != asked {
                report(&format!(
                    "asking the guest for {width}x{height} at {:.3} Hz",
                    f64::from(mode.refresh_millihertz) / 1000.0
                ));
                view.resize(mode);
                asked = mode;
            }
        }
        for packet in link.take() {
            match view.take(packet?) {
                Ok(Change::Buffers { generation, handles }) => {
                    pictures = handles.iter().map(|handle| open(&draw, &device, *handle, report)).collect();
                    let opened = pictures.iter().flatten().count();
                    report(&format!("ring {generation}: {} buffers, {opened} opened", handles.len()));
                    retiring.extend(current.take().map(|frame| (draw.last_value(), frame)));
                }
                Ok(Change::MakeSlots(wanted)) => match GuestSlots::make(&device, &draw, vm, wanted) {
                    Ok((made, handles)) => {
                        report(&format!(
                            "ring {}: {} slots of {}x{} made in guest process {}",
                            wanted.generation, wanted.slots, wanted.width, wanted.height, wanted.process_id
                        ));
                        view.slots_made(wanted, handles);
                        old_slots = guest_slots.replace(made);
                        retiring.extend(current.take().map(|frame| (draw.last_value(), frame)));
                    }
                    Err(error) => report(&format!("the guest's ring: {error}")),
                },
                Ok(Change::NoPicture) => {
                    retiring.extend(current.take().map(|frame| (draw.last_value(), frame)));
                    redraw = true;
                }
                Ok(Change::Cursor(picture)) => match Cursor::from_picture(&picture) {
                    Ok(made) => {
                        TOLD.with(|told| told.cursor.set(Some(made.0)));
                        // The old one goes once the window has the new one.
                        show_cursor(window);
                        drop(guest_cursor.replace(made));
                    }
                    Err(error) => report(&format!("the guest's cursor: {error}")),
                },
                Ok(Change::CursorMoved(moved)) => {
                    if let Some(measure) = &mut measure {
                        measure.cursor_moved(Instant::now());
                    }
                    if TOLD.with(|told| told.cursor_hidden.replace(!moved.visible)) == moved.visible {
                        show_cursor(window);
                    }
                }
                Ok(_) => {}
                Err(refused) => report(&format!("refused a packet: {refused:?}")),
            }
        }
        let mut replaced = None;
        let mut arrived = None;
        if let Some(frame) = view.next_frame() {
            replaced = current.replace(frame);
            counted.0 += 1;
            redraw = true;
            arrived = Some(qpc_now());
            if let Some(measure) = &mut measure {
                measure.frame_arrived(Instant::now());
            }
        }
        redraw |= std::mem::take(&mut key_wait);
        if redraw {
            let made_here = |frame: &Frame| {
                guest_slots.as_ref().is_some_and(|slots| slots.wanted.generation == frame.generation)
            };
            let mine = current.as_ref().is_some_and(made_here);
            let picture = match current {
                // A slot of the ring this side made is drawn only once the guest has let go of it.
                Some(frame) if mine => guest_slots.as_mut().and_then(|slots| slots.take(frame.slot)),
                Some(frame) => pictures.get(frame.slot as usize).and_then(Option::as_ref),
                None => None,
            };
            if mine && picture.is_none() {
                key_wait = true;
            } else {
                if let Some(picture) = picture {
                    picture_size = Some((picture.width, picture.height));
                }
                draw.show(picture).map_err(|error| drawing_failed(&draw, error))?;
                if let (Some(measure), Some(arrived), Some(count)) =
                    (&mut measure, arrived, draw.present_count())
                {
                    measure.presented(count, arrived);
                }
            }
        }
        if let Some(measure) = &mut measure {
            if let Some((count, vblank)) = draw.on_screen() {
                measure.on_screen(count, vblank);
            }
            if let Some(input) = measure.tick(Instant::now(), picture_size.map(|size| draw.place(size))) {
                view.input(input);
            }
            for line in measure.report(Instant::now()) {
                report(&line);
            }
        }
        // The frame drawn over goes back once the GPU is past every draw that may read it: the
        // guest gets its buffer back as soon as the next frame is on screen.
        retiring.extend(replaced.map(|frame| (draw.last_value(), frame)));
        let passed = draw.passed_value();
        let (done, waiting): (Vec<_>, Vec<_>) = retiring.drain(..).partition(|(value, _)| *value <= passed);
        retiring = waiting;
        for (_, frame) in done {
            for slots in [&mut guest_slots, &mut old_slots].into_iter().flatten() {
                if slots.wanted.generation == frame.generation {
                    slots.give_back(frame.slot);
                }
            }
            view.shown(frame);
        }
        if let Some((value, _)) = retiring.first() {
            draw.wake_at(*value).map_err(|error| format!("the fence: {error}"))?;
        }
        let place = picture_size.map(|size| draw.place(size));
        for raw in TOLD.with(|told| told.input.take()) {
            for input in translate.take(raw, place) {
                view.input(input);
            }
        }
        send(&mut view, &mut link, &mut helper, report)?;
        if counted.1.elapsed() >= Duration::from_secs(5) {
            let rate = counted.0 as f64 / counted.1.elapsed().as_secs_f64();
            report(&format!("{rate:.1} frames a second"));
            counted = (0, Instant::now());
        }
    }
}

/// What the view has to say: the keyboard, the pointer and the window's size to a Windows guest's
/// session helper when there is one, everything else (and all of it for a Linux guest) to the
/// guest's screen.
fn send(
    view: &mut GuestView,
    link: &mut Link,
    helper: &mut Option<Link>,
    report: Report,
) -> Result<(), String> {
    let (for_helper, for_guest): (Vec<Packet>, Vec<Packet>) = view
        .outgoing()
        .into_iter()
        .partition(|packet| helper.is_some() && matches!(packet, Packet::Input(_) | Packet::Mode(_)));
    link.send(for_guest).map_err(|error| format!("writing to the guest: {error}"))?;
    if let Some(session) = helper
        && let Err(error) = session.send(for_helper)
    {
        report(&format!("the session helper went: {error}"));
        *helper = None;
    }
    Ok(())
}

/// Puts the cursor the window should have now on screen, if the pointer is over the window.
fn show_cursor(window: HWND) {
    let mut at = POINT::default();
    // SAFETY: reads the pointer's place and the window under it.
    unsafe {
        if GetCursorPos(&mut at).is_err() || WindowFromPoint(at) != window {
            return;
        }
        let _ = ScreenToClient(window, &mut at);
    }
    let (width, height) = client_size(window);
    if at.x >= 0 && at.y >= 0 && (at.x as u32) < width && (at.y as u32) < height {
        set_window_cursor();
    }
}

fn set_window_cursor() {
    let (cursor, hidden) = TOLD.with(|told| (told.cursor.get(), told.cursor_hidden.get()));
    // SAFETY: a cursor this thread made, or the system's arrow.
    unsafe {
        match cursor {
            Some(_) if hidden => SetCursor(None),
            Some(cursor) => SetCursor(Some(cursor)),
            None => SetCursor(LoadCursorW(None, IDC_ARROW).ok()),
        };
    }
}

fn qpc_frequency() -> i64 {
    let mut frequency = 0;
    // SAFETY: writes the counter's frequency.
    let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
    frequency
}

fn qpc_now() -> i64 {
    let mut now = 0;
    // SAFETY: writes the counter.
    let _ = unsafe { QueryPerformanceCounter(&mut now) };
    now
}

/// A failed draw, with why the GPU dropped the device when it did.
fn drawing_failed(draw: &Draw, error: windows::core::Error) -> String {
    match draw.removed_reason() {
        Some(reason) => format!("drawing: {error}; the device was removed: {reason}"),
        None => format!("drawing: {error}"),
    }
}

fn open(draw: &Draw, device: &Device, handle: u64, report: Report) -> Option<Picture> {
    match draw.picture(device, handle) {
        Ok(picture) => {
            report(&format!(
                "buffer {handle:#x}: {}x{} format {} bind {:#x}",
                picture.width, picture.height, picture.format.0, picture.bind_flags
            ));
            Some(picture)
        }
        Err(error) => {
            report(&format!("buffer {handle:#x} didn't open: {error}"));
            None
        }
    }
}

/// Handles the thread's waiting messages. False once the window has gone.
fn pump() -> bool {
    let mut message = MSG::default();
    // SAFETY: the thread's own message queue.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    true
}

fn client_size(window: HWND) -> (u32, u32) {
    let mut client = RECT::default();
    // SAFETY: the window is this thread's.
    let _ = unsafe { GetClientRect(window, &mut client) };
    ((client.right - client.left).max(0) as u32, (client.bottom - client.top).max(0) as u32)
}

fn make_window(title: &str, width: u32, height: u32) -> windows::core::Result<HWND> {
    let class = w!("GuesthouseGuestScreen");
    // SAFETY: registers the class (again is harmless) and makes a window on this thread.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let description = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // Guesthouse's icon, which build.rs embeds as resource 1.
            hIcon: icon(instance.into(), 0),
            hIconSm: icon(instance.into(), 16),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&description);
        let mut outer = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        AdjustWindowRect(&mut outer, WS_OVERLAPPEDWINDOW, false)?;
        let title = HSTRING::from(title);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer.right - outer.left,
            outer.bottom - outer.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Started by the service, it comes to the front only as the app allowed when asked.
        let _ = SetForegroundWindow(window);
        Ok(window)
    }
}

/// The embedded icon at `size` pixels (0 for the system's large size), or none.
fn icon(
    instance: windows::Win32::Foundation::HINSTANCE,
    size: i32,
) -> windows::Win32::UI::WindowsAndMessaging::HICON {
    use windows::Win32::UI::WindowsAndMessaging::{HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW};
    let flags = if size == 0 { LR_DEFAULTSIZE | LR_SHARED } else { LR_SHARED };
    // SAFETY: loads an icon resource of this module by its number.
    unsafe { LoadImageW(Some(instance), PCWSTR(1 as *const u16), IMAGE_ICON, size, size, flags) }
        .map_or(HICON::default(), |image| HICON(image.0))
}

extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(raw) = raw_from_message(window, message, wparam, lparam) {
        TOLD.with(|told| told.input.borrow_mut().push(raw));
    }
    match message {
        // Every key goes to the guest, Alt and F10 included, so none opens the window's menu.
        windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN
        | windows::Win32::UI::WindowsAndMessaging::WM_KEYUP
        | windows::Win32::UI::WindowsAndMessaging::WM_SYSKEYDOWN
        | windows::Win32::UI::WindowsAndMessaging::WM_SYSKEYUP => LRESULT(0),
        WM_XBUTTONDOWN | WM_XBUTTONUP => LRESULT(1),
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            set_window_cursor();
            LRESULT(1)
        }
        WM_KILLFOCUS => LRESULT(0),
        WM_SIZE => {
            if wparam.0 as u32 != SIZE_MINIMIZED {
                TOLD.with(|told| {
                    told.resized.set(true);
                    if !told.sizing.get() || wparam.0 as u32 == SIZE_MAXIMIZED {
                        told.settled.set(true);
                    }
                });
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            TOLD.with(|told| {
                told.sizing.set(false);
                told.settled.set(true);
            });
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE => {
            TOLD.with(|told| told.sizing.set(true));
            LRESULT(0)
        }
        WM_PAINT => {
            // SAFETY: the window is this thread's.
            let _ = unsafe { ValidateRect(Some(window), None) };
            TOLD.with(|told| told.repaint.set(true));
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        // A monitor's mode changed: its refresh may have.
        windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE => {
            TOLD.with(|told| told.settled.set(true));
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default for everything else.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
