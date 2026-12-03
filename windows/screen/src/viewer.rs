//! A guest's screen in a window of its own, on the thread that calls [`run`]: the guest's frames
//! drawn as they come ([`crate::draw`]), each given back once the GPU has read it, and the guest
//! asked for the window's size when the person has finished resizing it. The person's keyboard and
//! mouse go to the guest ([`crate::window_input`]), and the guest's cursor is the window's own
//! ([`crate::cursor`]). The window's messages and the guest's packets are waited on together, so
//! nothing polls.

use std::time::{Duration, Instant};

use guesthouse_frames_core::guest_view::{Change, GuestView};
use guesthouse_frames_core::wire::{Mode, Packet, SESSION_PORT};
use guesthouse_frames_core::{Format, Frame};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::WindowsAndMessaging::{MsgWaitForMultipleObjects, QS_ALLINPUT};

use crate::bar;
use crate::cursor::Cursor;
use crate::d3d::Device;
use crate::display;
use crate::draw::{Draw, Picture};
use crate::guest_slots::GuestSlots;
use crate::link::Link;
use crate::measure::Measure;
use crate::pill::Content;
use crate::window::{
    TOLD, client_size, is_fullscreen, is_maximized, make_window, pump, scale, show_cursor, toggle_fullscreen,
};
use crate::window_input::Translate;

/// What a viewer saw, for its log.
pub type Report<'a> = &'a mut dyn FnMut(&str);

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

/// Shows VM `vm`'s screen in a window titled `title` until the window is closed or the guest's
/// stream ends. `width` and `height` are the window's first client size and the size the guest is
/// asked for. `measure` logs delays along the way ([`crate::measure`]); it moves the guest's
/// pointer on its own.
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
    draw.sdr_white = display::sdr_white(window);
    report(&format!("the window's monitor shows SDR white at {:.0} nits", draw.sdr_white * 80.0));
    // The bar over the picture: this machine's setting, and the window width and scale it's laid
    // out for.
    let settings =
        std::env::var_os("LOCALAPPDATA").map(|base| std::path::PathBuf::from(base).join("Guesthouse"));
    TOLD.with(|told| told.kept.set(settings.as_deref().is_some_and(|folder| bar::read_kept(folder, title))));
    let mut laid_out = (0u32, 0.0f32);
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
        let mut timeout = if key_wait {
            1
        } else {
            measure.as_ref().map_or(u32::MAX, |measure| {
                measure.wait(Instant::now()).as_millis().min(u128::from(u32::MAX - 1)) as u32
            })
        };
        // The bar's timers: the pointer resting at the top edge, or gone off the window.
        if let Some(at) = TOLD.with(|told| told.bar.borrow().next_tick()) {
            let until = at.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000);
            timeout = timeout.min(until.min(u128::from(u32::MAX - 1)) as u32);
        }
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
        let (client_width, _) = client_size(window);
        let window_scale = scale(window);
        if (client_width, window_scale) != laid_out {
            let layout = draw
                .bar_layout(client_width as f32, window_scale, title)
                .map_err(|error| format!("the bar: {error}"))?;
            if laid_out.0 == 0 {
                let pill = layout.pill;
                report(&format!("the bar: {}..{} x {}..{}", pill.left, pill.right, pill.top, pill.bottom));
            }
            TOLD.with(|told| {
                *told.layout.borrow_mut() = layout;
                told.scale.set(window_scale);
            });
            laid_out = (client_width, window_scale);
            redraw = true;
        }
        TOLD.with(|told| {
            let situation = told.situation();
            if told.bar.borrow_mut().tick(situation, Instant::now()) {
                told.bar_changed.set(true);
            }
        });
        redraw |= TOLD.with(|told| told.bar_changed.take());
        if TOLD.with(|told| told.kept_changed.take())
            && let Some(folder) = &settings
            && let Err(error) = bar::write_kept(folder, title, TOLD.with(|told| told.kept.get()))
        {
            report(&format!("saving the bar's setting: {error}"));
        }
        if TOLD.with(|told| told.settled.take() && !told.sizing.get()) {
            // The window's size, and its monitor's refresh: it may have moved to another monitor.
            let (width, height) = client_size(window);
            draw.sdr_white = display::sdr_white(window);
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
                            "ring {}: {} slots of {}x{} (DXGI format {}) made in guest process {}",
                            wanted.generation,
                            wanted.slots,
                            wanted.width,
                            wanted.height,
                            wanted.dxgi_format,
                            wanted.process_id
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
        // Until the guest's picture comes, the bar shows and says so.
        let has_picture = current.is_some();
        if TOLD.with(|told| told.has_picture.replace(has_picture)) != has_picture {
            redraw = true;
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
                let shown = TOLD.with(|told| told.bar_shown().then(|| told.layout.borrow().clone()));
                let content = Content {
                    name: title,
                    hint: hint(),
                    hover: TOLD.with(|told| told.hover.get()),
                    fullscreen: is_fullscreen(),
                    maximized: is_maximized(window),
                };
                let bar = shown.as_ref().map(|layout| (layout, &content));
                draw.show(picture, bar).map_err(|error| drawing_failed(&draw, error))?;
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
            if translate.is_fullscreen_key(raw) {
                toggle_fullscreen(window);
                continue;
            }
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

/// What the bar's hint says: where the keys go.
fn hint() -> &'static str {
    TOLD.with(|told| match (told.has_picture.get(), told.focused.get()) {
        (false, _) => "Waiting for the screen",
        (true, true) => "Keys go to the guest until you switch away",
        (true, false) => "Click the screen to send it keys",
    })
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
