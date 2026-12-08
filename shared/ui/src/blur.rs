//! Blur behind the window through `ext-background-effect-v1`, the standard Wayland protocol GNOME's
//! Mutter (51 and later) and KWin offer. GPUI 0.2.2 asks for blur only through KDE's
//! `org_kde_kwin_blur`, so on GNOME a Frosted Glass window would be see-through with nothing blurred.
//!
//! This talks to the compositor on GPUI's own Wayland connection, through a second `wayland-client`
//! connection object over the same `wl_display` with an event queue of its own, and names GPUI's
//! `wl_surface` by its pointer. The blur region is double-buffered: it is applied by GPUI's next
//! commit of the surface, which follows the frame that set it.
//!
//! Where the compositor speaks KDE's protocol and not this one, GPUI's own request does the work;
//! on X11 there is nothing to ask.

use gpui::{Bounds, Pixels, Window};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::{
    self, Capability, ExtBackgroundEffectManagerV1,
};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur::OrgKdeKwinBlur;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager;

/// What the blur covers: the window's own rectangle inside its shadow, with round corners, in the
/// surface's logical pixels. `None` takes the blur away.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub radius: i32,
}

impl Shape {
    pub fn new(bounds: Bounds<Pixels>, radius: Pixels) -> Self {
        let n = |p: Pixels| f32::from(p).round() as i32;
        Self {
            x: n(bounds.origin.x),
            y: n(bounds.origin.y),
            width: n(bounds.size.width),
            height: n(bounds.size.height),
            radius: n(radius),
        }
    }

    /// The rectangles whose union is the shape: the middle, and bands that step in at each corner.
    pub fn rects(&self) -> Vec<(i32, i32, i32, i32)> {
        let r = self.radius.min(self.width / 2).min(self.height / 2).max(0);
        let mut out = vec![(self.x, self.y + r, self.width, self.height - 2 * r)];
        const BAND: i32 = 2;
        let mut y = 0;
        while y < r {
            let h = BAND.min(r - y);
            // How far the corner's arc is from the side at the middle of this band.
            let dy = r as f32 - (y as f32 + h as f32 / 2.0);
            let inset = (r as f32 - (r as f32 * r as f32 - dy * dy).max(0.0).sqrt()).round() as i32;
            let w = self.width - 2 * inset;
            out.push((self.x + inset, self.y + y, w, h));
            out.push((self.x + inset, self.y + self.height - y - h, w, h));
            y += h;
        }
        out
    }
}

/// KDE's blur protocol, which GPUI uses itself where it is offered.
pub const KDE_BLUR: &str = "org_kde_kwin_blur_manager";

struct State {
    blur_capable: bool,
}

enum BackendBlur {
    Ext(ExtBackgroundEffectSurfaceV1),
    Kde { manager: OrgKdeKwinBlurManager, surface: WlSurface, blur: Option<OrgKdeKwinBlur> },
}

struct Blur {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    backend: BackendBlur,
    shown: Option<Shape>,
}

/// A window's ask for blur, kept with the window's view. Empty until the first frame; then `None`
/// inside where there is nothing to ask (X11, no protocol, or KDE's, which GPUI asks itself).
///
/// It is never dropped as it is: GPUI's display may be gone by the time the view is (the Linux app
/// runs a new GPUI application for each window it opens), and dropping a connection object touches
/// its display. Its few objects are left to the connection, which frees them as it closes.
#[derive(Default)]
pub struct BlurRequest(Option<Option<Blur>>);

impl Drop for BlurRequest {
    fn drop(&mut self) {
        if let Some(Some(blur)) = self.0.take() {
            std::mem::forget(blur);
        }
    }
}

impl BlurRequest {
    /// Asks for blur behind `shape`, or none. Cheap when nothing changed.
    pub fn update(&mut self, window: &Window, shape: Option<Shape>) {
        let blur = self.0.get_or_insert_with(|| Blur::new(window));
        if let Some(blur) = blur.as_mut() {
            blur.show(shape);
        }
    }
}

/// Whether the compositor this process talks to offers `ext-background-effect-v1`.
pub fn offered(globals: &[String]) -> bool {
    globals.iter().any(|name| name == ExtBackgroundEffectManagerV1::interface().name)
}

impl Blur {
    fn new(window: &Window) -> Option<Self> {
        // GPUI picks its platform by this; its X11 window panics when asked for its handles.
        if gpui::guess_compositor() != "Wayland" {
            return None;
        }
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else { return None };
        let RawWindowHandle::Wayland(surface) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
            return None;
        };
        // SAFETY: GPUI's `wl_display`, which lives as long as GPUI's platform, longer than any window
        // and so than this, which goes with the window's thread. In guest mode the connection is not
        // closed when this is dropped.
        let backend = unsafe {
            wayland_backend::client::Backend::from_foreign_display(display.display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 1..=4, ()).ok()?;
        // SAFETY: the window's `wl_surface`, GPUI's, valid for as long as the window, which this
        // goes with; the id is checked against the interface.
        let surface_id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(
                WlSurface::interface(),
                surface.surface.as_ptr().cast(),
            )
        }
        .ok()?;
        let surface = WlSurface::from_id(&connection, surface_id).ok()?;

        // Prefer standard ext-background-effect-v1 (GNOME 51+, Plasma 6.2+); fall back to KDE's
        // org_kde_kwin_blur_manager with an explicit rounded region so blur never bleeds into the
        // transparent client-side shadow border.
        if let Ok(manager) = globals.bind::<ExtBackgroundEffectManagerV1, _, _>(&qh, 1..=1, ()) {
            let effect = manager.get_background_effect(&surface, &qh, ());
            let mut state = State { blur_capable: false };
            queue.roundtrip(&mut state).ok()?;
            return Some(Self {
                connection,
                queue,
                state,
                compositor,
                backend: BackendBlur::Ext(effect),
                shown: None,
            });
        }
        let manager: OrgKdeKwinBlurManager = globals.bind(&qh, 1..=1, ()).ok()?;
        let state = State { blur_capable: true };
        Some(Self {
            connection,
            queue,
            state,
            compositor,
            backend: BackendBlur::Kde { manager, surface, blur: None },
            shown: None,
        })
    }

    fn show(&mut self, shape: Option<Shape>) {
        let _ = self.queue.dispatch_pending(&mut self.state);
        let shape = shape.filter(|_| self.state.blur_capable);
        if shape == self.shown {
            return;
        }
        let qh = self.queue.handle();
        match &mut self.backend {
            BackendBlur::Ext(effect) => match shape {
                Some(shape) => {
                    let region = self.compositor.create_region(&qh, ());
                    for (x, y, w, h) in shape.rects() {
                        region.add(x, y, w, h);
                    }
                    effect.set_blur_region(Some(&region));
                    region.destroy();
                }
                None => effect.set_blur_region(None),
            },
            BackendBlur::Kde { manager, surface, blur } => match shape {
                Some(shape) => {
                    let region = self.compositor.create_region(&qh, ());
                    for (x, y, w, h) in shape.rects() {
                        region.add(x, y, w, h);
                    }
                    let obj = blur.get_or_insert_with(|| manager.create(surface, &qh, ()));
                    obj.set_region(Some(&region));
                    obj.commit();
                    region.destroy();
                }
                None => {
                    manager.unset(surface);
                    if let Some(old) = blur.take() {
                        old.release();
                    }
                }
            },
        }
        let _ = self.connection.flush();
        self.shown = shape;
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

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags: WEnum::Value(flags) } = event {
            state.blur_capable = flags.contains(Capability::Blur);
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ExtBackgroundEffectSurfaceV1);
delegate_noop!(State: ignore OrgKdeKwinBlurManager);
delegate_noop!(State: ignore OrgKdeKwinBlur);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_square_window_is_one_rectangle() {
        let s = Shape { x: 10, y: 10, width: 800, height: 600, radius: 0 };
        assert_eq!(s.rects(), vec![(10, 10, 800, 600)]);
    }

    #[test]
    fn round_corners_step_in_and_cover_the_middle() {
        let s = Shape { x: 0, y: 0, width: 100, height: 80, radius: 12 };
        let rects = s.rects();
        assert_eq!(rects[0], (0, 12, 100, 56));
        // The top band is the narrowest, and nothing leaves the window.
        let top = rects.iter().find(|r| r.1 == 0).unwrap();
        assert!(top.0 > 0 && top.0 + top.2 <= 100);
        assert!(rects.iter().all(|&(x, y, w, h)| x >= 0 && y >= 0 && x + w <= 100 && y + h <= 80));
        // Every row from top to bottom is covered once the bands are in.
        let rows: i32 = rects.iter().map(|r| r.3).sum();
        assert_eq!(rows, 80);
    }
}
