//! A token for another program's window to take the focus with, as GTK hands one to the screen it
//! starts. GPUI 0.2.2 asks `xdg_activation_v1` only for its own window and gives the app no token,
//! so a screen the app starts or asks forward could only say it is ready.
//!
//! As `blur.rs` does, this talks on GPUI's own Wayland connection through a second connection object
//! with its own event queue. It binds the seat itself, so that its own pointer and keyboard hear the
//! same clicks and keys GPUI does, each with the serial the compositor wants as proof that the user
//! asked: a token made with the serial of the click on Open Screen lets the screen come forward.
//!
//! The other way round, a token the app was handed brings its own window forward: a second start
//! of the app passes on the desktop's `XDG_ACTIVATION_TOKEN`, without which Wayland's desktops only
//! mark the window as wanting attention.
//!
//! The same serial sets the clipboard (`clipboard.rs`): GPUI 0.2.2 sets it with the serial of the last
//! key press only, which a Copy button's click doesn't have, so the compositor refused it.

use gpui::Window;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1::{self, XdgActivationTokenV1};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

#[derive(Default)]
pub(crate) struct State {
    /// The latest press's serial: a mouse button's or a key's.
    serial: Option<u32>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    token: Option<String>,
    /// The clipboard's sources set and not yet replaced (`clipboard.rs`).
    pub(crate) sources: usize,
}

struct Activation {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: XdgActivationV1,
    seat: WlSeat,
    surface: WlSurface,
    selection: Option<crate::clipboard::Selection>,
}

/// The window's tokens, kept with its view. Empty until the first frame; then `None` inside where
/// there is no `xdg_activation_v1` (X11, or a compositor without it).
///
/// Never dropped as it is, for the reason `BlurRequest` isn't: GPUI's display may be gone first.
#[derive(Default)]
pub struct ActivationAsk(Option<Option<Activation>>);

impl Drop for ActivationAsk {
    fn drop(&mut self) {
        if let Some(Some(activation)) = self.0.take() {
            std::mem::forget(activation);
        }
    }
}

impl ActivationAsk {
    /// Starts hearing the window's input, so that a token can carry the latest serial. Cheap after
    /// the first call.
    pub fn prepare(&mut self, window: &Window) {
        let ready = self.0.get_or_insert_with(|| Activation::new(window));
        if let Some(activation) = ready.as_mut() {
            let _ = activation.queue.dispatch_pending(&mut activation.state);
        }
    }

    /// A token for a window of `app_id` to come forward with, from the window's latest input.
    pub fn token(&mut self, window: &Window, app_id: &str) -> Option<String> {
        self.prepare(window);
        self.0.as_mut()?.as_mut()?.token(app_id)
    }

    /// Brings the window forward with `token`, the desktop's, as another program was given it: a
    /// second start of the app. False where it can't (X11, no `xdg_activation_v1`), for GPUI's own
    /// ask to do what it can. The compositor decides; a token it doesn't take changes nothing.
    pub fn activate(&mut self, window: &Window, token: &str) -> bool {
        self.prepare(window);
        let Some(Some(activation)) = self.0.as_mut() else { return false };
        activation.manager.activate(token.to_owned(), &activation.surface);
        activation.connection.flush().is_ok()
    }

    /// Puts `text` on the clipboard with the serial of the latest press. False where it can't (X11,
    /// no press yet, no data device), for GPUI's own call to do what it can.
    pub fn copy(&mut self, window: &Window, text: &str) -> bool {
        self.prepare(window);
        let Some(Some(activation)) = self.0.as_mut() else { return false };
        let (Some(serial), Some(selection)) = (activation.state.serial, activation.selection.as_ref()) else {
            return false;
        };
        selection.set(&activation.queue.handle(), text, serial);
        activation.state.sources += 1;
        let _ = activation.connection.flush();
        true
    }

    /// Answers what the clipboard's readers asked since the last look. Whether a source is still
    /// set, so that the window keeps looking while one is.
    pub fn serve(&mut self) -> bool {
        let Some(Some(activation)) = self.0.as_mut() else { return false };
        let _ = activation.queue.dispatch_pending(&mut activation.state);
        let _ = activation.connection.flush();
        activation.state.sources > 0
    }
}

impl Activation {
    fn new(window: &Window) -> Option<Self> {
        // GPUI's X11 window panics when asked for its handles.
        if gpui::guess_compositor() != "Wayland" {
            return None;
        }
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else { return None };
        let RawWindowHandle::Wayland(surface) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
            return None;
        };
        // SAFETY: GPUI's `wl_display`, which outlives the window and so this (see `blur.rs`).
        let backend = unsafe {
            wayland_backend::client::Backend::from_foreign_display(display.display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
        let qh = queue.handle();
        let manager: XdgActivationV1 = globals.bind(&qh, 1..=1, ()).ok()?;
        let seat: WlSeat = globals.bind(&qh, 1..=7, ()).ok()?;
        // SAFETY: the window's `wl_surface`, GPUI's, valid for as long as the window; the id is
        // checked against the interface.
        let surface_id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(
                WlSurface::interface(),
                surface.surface.as_ptr().cast(),
            )
        }
        .ok()?;
        let surface = WlSurface::from_id(&connection, surface_id).ok()?;
        let selection = crate::clipboard::Selection::new(&globals, &seat, &qh);
        let mut state = State::default();
        // The seat says what it has, and the pointer and keyboard are made as it does.
        queue.roundtrip(&mut state).ok()?;
        Some(Self { connection, queue, state, manager, seat, surface, selection })
    }

    fn token(&mut self, app_id: &str) -> Option<String> {
        let _ = self.queue.dispatch_pending(&mut self.state);
        let qh = self.queue.handle();
        let token = self.manager.get_activation_token(&qh, ());
        if let Some(serial) = self.state.serial {
            token.set_serial(serial, &self.seat);
        }
        token.set_surface(&self.surface);
        token.set_app_id(app_id.to_owned());
        token.commit();
        self.state.token = None;
        // The compositor answers the commit before the roundtrip's own answer.
        for _ in 0..3 {
            if self.queue.roundtrip(&mut self.state).is_err() || self.state.token.is_some() {
                break;
            }
        }
        token.destroy();
        let _ = self.connection.flush();
        self.state.token.take()
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // A pointer or keyboard can go and come back (a mouse unplugged or asleep, a remote desktop's
        // own): the old object hears nothing more, so it is let go and a new one made when the seat
        // has one again. Kept, the token carried no serial after the first time, and the screen only
        // said it was ready (seen in a headless GNOME Shell, whose pointer comes with each remote
        // input session).
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(has) } = event {
            match (has.contains(Capability::Pointer), state.pointer.take()) {
                (true, Some(pointer)) => state.pointer = Some(pointer),
                (true, None) => state.pointer = Some(seat.get_pointer(qh, ())),
                (false, Some(pointer)) if pointer.version() >= 3 => pointer.release(),
                (false, _) => {}
            }
            match (has.contains(Capability::Keyboard), state.keyboard.take()) {
                (true, Some(keyboard)) => state.keyboard = Some(keyboard),
                (true, None) => state.keyboard = Some(seat.get_keyboard(qh, ())),
                (false, Some(keyboard)) if keyboard.version() >= 3 => keyboard.release(),
                (false, _) => {}
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // A press: the compositor takes the serial of the press that began the click, not of its
        // release, which is when the click is heard.
        if let wl_pointer::Event::Button {
            serial,
            state: WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = event
        {
            state.serial = Some(serial);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            serial, state: WEnum::Value(wl_keyboard::KeyState::Pressed), ..
        } = event
        {
            state.serial = Some(serial);
        }
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            state.token = Some(token);
        }
    }
}

delegate_noop!(State: ignore XdgActivationV1);
