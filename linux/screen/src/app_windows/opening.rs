//! Pure Wayland + `tiny-skia` progress dialog for `guesthouse --app NAME PROGRAM`.

use super::launch::{Request, start_viewer};
use crate::bar_paint::Painter;
use crate::theme;
use crate::wayland::shm_pool::{ShmBufferTag, ShmPool};
use calloop::EventLoop;
use calloop::signals::{Signal, Signals};
use calloop_wayland_source::WaylandSource;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::headless::{Opening, open_program};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::settings::read_prefs;
use guesthouse_basics::theme::ThemePalette;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_pointer::{self, ButtonState, WlPointer},
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

const DIALOG_W: i32 = 420;
const DIALOG_H: i32 = 190;

enum ProgressMsg {
    Line(String),
    Done(Result<(), String>),
}

struct LineForwarder(calloop::channel::Sender<ProgressMsg>);

impl Write for LineForwarder {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let s = String::from_utf8_lossy(buf).trim().to_owned();
        if !s.is_empty() {
            let _ = self.0.send(ProgressMsg::Line(s));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct OpeningDialog {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    wm_base: Option<XdgWmBase>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    surface: Option<WlSurface>,
    xdg_surface: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    shm_pool: ShmPool,
    painter: Painter,
    palette: ThemePalette,
    title: String,
    body: String,
    error: Option<String>,
    spinner_phase: f32,
    px: f64,
    py: f64,
    running: bool,
    exit_ok: bool,
    configured: bool,
}

delegate_noop!(OpeningDialog: ignore WlCompositor);
delegate_noop!(OpeningDialog: ignore WlShm);
delegate_noop!(OpeningDialog: ignore WlShmPool);
delegate_noop!(OpeningDialog: ignore WlSurface);

impl Dispatch<WlRegistry, ()> for OpeningDialog {
    fn event(
        s: &mut Self,
        reg: &WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_compositor" => s.compositor = Some(reg.bind(name, version.min(6), qh, ())),
                "wl_shm" => s.shm = Some(reg.bind(name, version.min(1), qh, ())),
                "xdg_wm_base" => s.wm_base = Some(reg.bind(name, version.min(6), qh, ())),
                "wl_seat" if s.seat.is_none() => s.seat = Some(reg.bind(name, version.min(7), qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for OpeningDialog {
    fn event(
        s: &mut Self,
        seat: &WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = ev
            && c.contains(Capability::Pointer)
            && s.pointer.is_none()
        {
            s.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for OpeningDialog {
    fn event(
        s: &mut Self,
        _: &WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                s.px = surface_x;
                s.py = surface_y;
            }
            wl_pointer::Event::Button {
                serial,
                button: 0x110,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } => {
                if s.error.is_some() && s.px >= (DIALOG_W - 130) as f64 && s.py >= (DIALOG_H - 50) as f64 {
                    s.running = false;
                } else if let (Some(tl), Some(seat)) = (&s.toplevel, &s.seat) {
                    tl._move(seat, serial);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for OpeningDialog {
    fn event(
        _: &mut Self,
        wm: &XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for OpeningDialog {
    fn event(
        s: &mut Self,
        xdg: &XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xdg.ack_configure(serial);
            s.configured = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for OpeningDialog {
    fn event(
        s: &mut Self,
        _: &XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = ev {
            s.running = false;
        }
    }
}

impl Dispatch<WlBuffer, ShmBufferTag> for OpeningDialog {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        ev: wl_buffer::Event,
        tag: &ShmBufferTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            tag.busy.store(false, Ordering::Release);
        }
    }
}

impl OpeningDialog {
    fn paint(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let (Some(surf), Some(shm)) = (&self.surface, &self.shm) else { return };
        let body = self.error.as_deref().unwrap_or(&self.body);
        let btn = self.error.as_ref().map(|_| "Close");
        let phase = self.error.is_none().then_some(self.spinner_phase);
        if let Some(pm) = self.painter.paint_opening_dialog(
            &self.title,
            body,
            btn,
            &self.palette,
            DIALOG_W as f32,
            DIALOG_H as f32,
            1.0,
            phase,
        ) && let Some(buf) = self.shm_pool.upload_pixmap(shm, qh, &pm)
        {
            surf.attach(Some(&buf), 0, 0);
            surf.damage_buffer(0, 0, DIALOG_W, DIALOG_H);
            surf.commit();
        }
    }
}

/// Runs `guesthouse --app` with a pure Wayland progress dialog. Returns `None` if Wayland is unavailable.
pub fn run(context: Arc<Context>, request: Request) -> Option<ExitCode> {
    let conn = Connection::connect_to_env().ok()?;
    let mut event_loop: EventLoop<'static, OpeningDialog> = EventLoop::try_new().ok()?;
    let handle = event_loop.handle();
    let mut queue = conn.new_event_queue::<OpeningDialog>();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let palette = theme::palette_from_prefs(&read_prefs(&context));
    let mut state = OpeningDialog {
        compositor: None,
        shm: None,
        wm_base: None,
        seat: None,
        pointer: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        shm_pool: ShmPool::new(),
        painter: Painter::new(),
        palette,
        title: format!("Opening {}", request.program),
        body: format!("Starting {}…", request.machine),
        error: None,
        spinner_phase: 0.0,
        px: 0.0,
        py: 0.0,
        running: true,
        exit_ok: false,
        configured: false,
    };

    queue.roundtrip(&mut state).ok()?;
    let (comp, wm) = (state.compositor.clone()?, state.wm_base.clone()?);
    let surf = comp.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surf, &qh, ());
    let tl = xdg.get_toplevel(&qh, ());
    tl.set_title(state.title.clone());
    tl.set_app_id(guesthouse_app_core::screen::WINDOW_APP_ID.to_owned());
    tl.set_min_size(DIALOG_W, DIALOG_H);
    tl.set_max_size(DIALOG_W, DIALOG_H);
    surf.commit();
    state.surface = Some(surf);
    state.xdg_surface = Some(xdg);
    state.toplevel = Some(tl);
    queue.roundtrip(&mut state).ok()?;

    WaylandSource::new(conn.clone(), queue).insert(handle.clone()).ok()?;
    if let Ok(sigs) = Signals::new(&[Signal::SIGINT, Signal::SIGTERM]) {
        let _ = handle.insert_source(sigs, |_, _, s: &mut OpeningDialog| s.running = false);
    }

    let (tx, rx) = calloop::channel::channel::<ProgressMsg>();
    let _ = handle.insert_source(rx, |ev, _, s: &mut OpeningDialog| {
        if let calloop::channel::Event::Msg(msg) = ev {
            match msg {
                ProgressMsg::Line(line) => s.body = line,
                ProgressMsg::Done(Ok(())) => {
                    s.exit_ok = true;
                    s.running = false;
                }
                ProgressMsg::Done(Err(err)) => {
                    s.title = "Could not open app".to_owned();
                    s.error = Some(err);
                }
            }
        }
    });

    thread::spawn(move || {
        let opening =
            Opening { machine: &request.machine, program: &request.program, start_menu: request.start_menu };
        let mut out = LineForwarder(tx.clone());
        let res = open_program(&context, &opening, &mut start_viewer, &mut out).map_err(|f| {
            let _ = write_log(&context, &format!("guesthouse --app {}: {f}", request.machine));
            f.to_string()
        });
        let _ = tx.send(ProgressMsg::Done(res));
    });

    while state.running {
        let _ = event_loop.dispatch(Some(Duration::from_millis(50)), &mut state);
        if state.error.is_none() {
            state.spinner_phase = (state.spinner_phase + 0.25) % std::f32::consts::TAU;
        }
        state.paint(&qh);
        let _ = conn.flush();
    }

    Some(if state.exit_ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}
