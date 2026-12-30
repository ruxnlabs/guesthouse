//! Cross-window guest drag routing and host-to-guest drop positioning for `AppWindowsHub`.
//!
//! Wayland keeps an implicit pointer grab on the originating surface while a mouse button is held,
//! so normal `wl_pointer::Motion` events never name a second app window. Once a left-button drag
//! moves outside Window A's bounds while another app window is open, we start a `wl_data_device`
//! drag carrying a private MIME type so the compositor delivers `Enter`, `Motion`, `Leave`, and
//! `Drop` on whichever guest window lies under the pointer, while keeping guest LMB held.

use super::dispatch::BLUR_AFTER;
use super::hub::AppWindowsHub;
use super::view::ViewRole;
use crate::session::files_worker::{ESCAPE_EVDEV, FileEvent};
use crate::wayland::clipboard::WaylandDataEvent;
use std::collections::HashMap;
use std::time::Instant;
use wayland_client::protocol::{
    wl_data_device,
    wl_data_device_manager::DndAction,
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
};
use wayland_client::{Connection, Proxy, QueueHandle};

/// Private MIME type offered by an internal cross-window guest drag.
pub const MIME_GUEST_DRAG: &str = "application/x-guesthouse-guest-drag";

/// Logical-pixel overshoot outside Window A before promoting an LMB drag to a Wayland data-device
/// drag. Absorbs 1-3 px jitter on scrollbars or screen-edge borders while still triggering
/// immediately when crossing into an adjacent tiled window.
pub const DRAG_EXIT_MARGIN: f64 = 4.0;

/// User-data marker for `WlDataSource` created by internal guest drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestDragSource;

/// Whether a pointer move outside Window A should promote into a Wayland cross-window drag.
#[allow(clippy::too_many_arguments)]
pub fn should_start_guest_drag(
    lmb_down: bool,
    compositor_dragging: bool,
    drag_active: bool,
    is_secure: bool,
    has_other_target: bool,
    width: i32,
    height: i32,
    x: f64,
    y: f64,
) -> bool {
    if !lmb_down || compositor_dragging || drag_active || is_secure || !has_other_target {
        return false;
    }
    if width <= 0 || height <= 0 {
        return false;
    }
    x < -DRAG_EXIT_MARGIN
        || y < -DRAG_EXIT_MARGIN
        || x >= f64::from(width) + DRAG_EXIT_MARGIN
        || y >= f64::from(height) + DRAG_EXIT_MARGIN
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PressOrigin {
    sid: u32,
    serial: u32,
    x: f64,
    y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ActiveDrag {
    source_id: u32,
    origin_sid: u32,
    origin_pos: (f64, f64),
    origin_alive: bool,
    target: Option<(u32, f64, f64)>,
    entered_other: bool,
}

/// Action to execute on the guest input device when an internal drag cancels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CancelOutcome {
    /// If the pointer previously entered another window and left it before cancelling, pull the
    /// guest pointer back to the originating window before releasing LMB so nothing drops there.
    pub restore_point: Option<(u32, f64, f64)>,
    pub release_lmb: bool,
}

/// Pure state machine for cross-window guest drag routing (tested without a Wayland display).
#[derive(Debug, Default)]
pub struct DragState {
    press: Option<PressOrigin>,
    active: Option<ActiveDrag>,
    finishing_source_id: Option<u32>,
}

impl DragState {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn note_lmb_press(&mut self, sid: u32, serial: u32, x: f64, y: f64) {
        self.press = Some(PressOrigin { sid, serial, x, y });
    }

    pub fn clear_lmb_press(&mut self) {
        self.press = None;
    }

    pub fn press_for(&self, sid: u32) -> Option<(u32, f64, f64)> {
        self.press.filter(|p| p.sid == sid).map(|p| (p.serial, p.x, p.y))
    }

    pub fn begin(&mut self, source_id: u32, origin_sid: u32, origin_pos: (f64, f64)) {
        self.active = Some(ActiveDrag {
            source_id,
            origin_sid,
            origin_pos,
            origin_alive: true,
            target: None,
            entered_other: false,
        });
    }

    pub fn on_enter(&mut self, sid: u32, x: f64, y: f64) -> Option<(u32, f64, f64)> {
        let active = self.active.as_mut()?;
        active.target = Some((sid, x, y));
        if sid != active.origin_sid {
            active.entered_other = true;
        }
        Some((sid, x, y))
    }

    pub fn on_motion(&mut self, x: f64, y: f64) -> Option<(u32, f64, f64)> {
        let active = self.active.as_mut()?;
        let (sid, tx, ty) = active.target.as_mut()?;
        *tx = x;
        *ty = y;
        Some((*sid, x, y))
    }

    pub fn on_leave(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.target = None;
        }
    }

    /// Completes the guest drag on `wl_data_device::Event::Drop`.
    /// Returns the final `(sid, x, y)` where LMB should be released.
    pub fn on_drop(&mut self, wait_for_finished: bool) -> Option<(u32, f64, f64)> {
        let active = self.active.take()?;
        self.press = None;
        if wait_for_finished {
            self.finishing_source_id = Some(active.source_id);
        }
        active.target
    }

    /// Handles `wl_data_source::Event::Cancelled` or `DndFinished` for `source_id`.
    pub fn on_source_ended(&mut self, source_id: u32, cancelled: bool) -> Option<CancelOutcome> {
        if self.finishing_source_id == Some(source_id) {
            self.finishing_source_id = None;
            return None;
        }
        let active = self.active.filter(|a| a.source_id == source_id)?;
        self.active = None;
        self.press = None;
        let restore_point =
            if cancelled && active.entered_other && active.target.is_none() && active.origin_alive {
                Some((active.origin_sid, active.origin_pos.0, active.origin_pos.1))
            } else {
                None
            };
        Some(CancelOutcome { restore_point, release_lmb: true })
    }

    /// Resets any active drag if the compositor resumed normal pointer delivery without ending it.
    pub fn reset_active(&mut self) -> bool {
        self.press = None;
        self.active.take().is_some()
    }

    pub fn on_surface_closed(&mut self, sid: u32) {
        if self.press.is_some_and(|p| p.sid == sid) {
            self.press = None;
        }
        if let Some(active) = self.active.as_mut() {
            if active.origin_sid == sid {
                active.origin_alive = false;
            }
            if active.target.is_some_and(|(tsid, _, _)| tsid == sid) {
                active.target = None;
            }
        }
    }
}

/// Wayland objects and tracking state for internal guest drags and host file drops.
#[derive(Default)]
pub struct GuestDrag {
    pub state: DragState,
    active_source: Option<WlDataSource>,
    finishing_source: Option<WlDataSource>,
    current_offer: Option<WlDataOffer>,
    pending_offers: HashMap<u32, (WlDataOffer, Vec<String>)>,
    /// Surface and surface-local coordinates of an active host->guest file drag.
    pub host_dnd_target: Option<(u32, f64, f64)>,
}

impl GuestDrag {
    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    fn destroy_current_offer(&mut self) {
        if let Some(offer) = self.current_offer.take() {
            offer.destroy();
        }
    }

    fn destroy_all_wayland(&mut self) {
        self.destroy_current_offer();
        if let Some(src) = self.active_source.take() {
            src.destroy();
        }
        if let Some(src) = self.finishing_source.take() {
            src.destroy();
        }
        for (_, (offer, _)) in self.pending_offers.drain() {
            offer.destroy();
        }
        self.host_dnd_target = None;
    }
}

impl Drop for GuestDrag {
    fn drop(&mut self) {
        self.destroy_all_wayland();
    }
}

impl AppWindowsHub {
    pub(super) fn has_other_drag_target(&self, origin_sid: u32) -> bool {
        self.views
            .iter()
            .any(|(&sid, view)| sid != origin_sid && !matches!(view.role, ViewRole::Secure { .. }))
    }

    fn is_valid_drag_target(&self, sid: u32) -> bool {
        self.views.get(&sid).is_some_and(|view| !matches!(view.role, ViewRole::Secure { .. }))
    }

    /// Starts an internal Wayland drag when LMB moves outside Window A while another window is open.
    pub(super) fn maybe_start_guest_drag(
        &mut self,
        sid: u32,
        x: f64,
        y: f64,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let Some(view) = self.views.get(&sid) else { return false };
        let is_secure = matches!(view.role, ViewRole::Secure { .. });
        let (width, height) = (view.width, view.height);
        let origin = view.surface.clone();
        if !should_start_guest_drag(
            self.buttons_down.contains("left"),
            self.dragging,
            self.guest_drag.is_active(),
            is_secure,
            self.has_other_drag_target(sid),
            width,
            height,
            x,
            y,
        ) {
            return false;
        }
        let Some((serial, press_x, press_y)) = self.guest_drag.state.press_for(sid) else {
            return false;
        };
        let (Some(mgr), Some(dev)) = (self.data_mgr.clone(), self.data.device.clone()) else {
            return false;
        };
        // Flush the clamped edge position to Window A before Wayland takes the DnD grab, so
        // scrollbars and text-selection auto-scroll reach the edge even if the pointer stops over
        // the desktop.
        self.move_guest_pointer_now(sid, x, y);
        if let Some(old) = self.guest_drag.active_source.take() {
            old.destroy();
        }
        let src = mgr.create_data_source(qh, GuestDragSource);
        src.offer(MIME_GUEST_DRAG.to_owned());
        if src.version() >= 3 {
            src.set_actions(DndAction::Copy | DndAction::Move);
        }
        dev.start_drag(Some(&src), &origin, None, serial);
        let source_id = src.id().protocol_id();
        self.guest_drag.active_source = Some(src);
        self.guest_drag.state.begin(source_id, sid, (press_x, press_y));
        true
    }

    pub(super) fn finish_stale_guest_drag(&mut self) {
        let was_active = self.guest_drag.state.reset_active();
        if was_active {
            self.guest_drag.destroy_current_offer();
            if let Some(src) = self.guest_drag.active_source.take() {
                src.destroy();
            }
            self.set_guest_left_button(false);
        }
    }

    pub(super) fn cancel_guest_drag(&mut self) {
        self.guest_drag.state.reset_active();
        self.guest_drag.destroy_current_offer();
        if let Some(src) = self.guest_drag.active_source.take() {
            src.destroy();
        }
        if let Some(src) = self.guest_drag.finishing_source.take() {
            src.destroy();
        }
        self.guest_drag.host_dnd_target = None;
    }

    fn flush_pending_offer_to_data(&mut self, conn: &Connection, oid: u32, want_clip: bool) {
        if let Some((offer, mimes)) = self.guest_drag.pending_offers.remove(&oid) {
            let _ =
                self.data.on_device_event(conn, wl_data_device::Event::DataOffer { id: offer }, want_clip);
            for mime_type in mimes {
                self.data.on_offer_event(oid, wl_data_offer::Event::Offer { mime_type });
            }
        }
    }

    pub(super) fn on_data_offer_event(&mut self, offer: &WlDataOffer, ev: wl_data_offer::Event) {
        let oid = offer.id().protocol_id();
        if let Some((_, mimes)) = self.guest_drag.pending_offers.get_mut(&oid) {
            if let wl_data_offer::Event::Offer { mime_type } = ev {
                mimes.push(mime_type);
            }
            return;
        }
        self.data.on_offer_event(oid, ev);
    }

    pub(super) fn on_data_device_event(&mut self, conn: &Connection, ev: wl_data_device::Event) {
        let want_clip = self.clipboard.is_some();
        match ev {
            wl_data_device::Event::DataOffer { id } => {
                let oid = id.id().protocol_id();
                self.guest_drag.pending_offers.insert(oid, (id, Vec::new()));
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(ref offer) = id {
                    self.flush_pending_offer_to_data(conn, offer.id().protocol_id(), want_clip);
                }
                if let Some(ev) =
                    self.data.on_device_event(conn, wl_data_device::Event::Selection { id }, want_clip)
                {
                    self.handle_data_event(ev);
                }
            }
            wl_data_device::Event::Enter { serial, surface, x, y, id } => {
                let sid = surface.id().protocol_id();
                let is_internal = self.guest_drag.is_active()
                    && id.as_ref().is_some_and(|offer| {
                        self.guest_drag
                            .pending_offers
                            .get(&offer.id().protocol_id())
                            .is_some_and(|(_, mimes)| mimes.iter().any(|m| m == MIME_GUEST_DRAG))
                    });
                if is_internal {
                    self.guest_drag.destroy_current_offer();
                    if let Some(offer) = id {
                        let oid = offer.id().protocol_id();
                        self.guest_drag.pending_offers.remove(&oid);
                        if self.is_valid_drag_target(sid) {
                            offer.accept(serial, Some(MIME_GUEST_DRAG.to_owned()));
                            if offer.version() >= 3 {
                                offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Move);
                            }
                            self.guest_drag.current_offer = Some(offer);
                            if let Some((tsid, tx, ty)) = self.guest_drag.state.on_enter(sid, x, y) {
                                self.move_guest_pointer_now(tsid, tx, ty);
                            }
                        } else {
                            offer.accept(serial, None);
                            self.guest_drag.current_offer = Some(offer);
                            self.guest_drag.state.on_leave();
                        }
                    }
                    return;
                }
                if let Some(ref offer) = id {
                    self.flush_pending_offer_to_data(conn, offer.id().protocol_id(), want_clip);
                }
                self.guest_drag.host_dnd_target = self.is_valid_drag_target(sid).then_some((sid, x, y));
                if let Some((tsid, tx, ty)) = self.guest_drag.host_dnd_target {
                    self.move_guest_pointer_now(tsid, tx, ty);
                }
                if let Some(ev) = self.data.on_device_event(
                    conn,
                    wl_data_device::Event::Enter { serial, surface, x, y, id },
                    want_clip,
                ) {
                    self.handle_data_event(ev);
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if self.guest_drag.is_active() {
                    if let Some((sid, tx, ty)) = self.guest_drag.state.on_motion(x, y) {
                        self.move_guest_pointer_throttled(sid, tx, ty);
                    }
                    return;
                }
                let host_sid = self.guest_drag.host_dnd_target.as_mut().map(|(sid, tx, ty)| {
                    *tx = x;
                    *ty = y;
                    *sid
                });
                if let Some(sid) = host_sid {
                    self.move_guest_pointer_throttled(sid, x, y);
                }
            }
            wl_data_device::Event::Leave => {
                if self.guest_drag.is_active() {
                    self.guest_drag.destroy_current_offer();
                    self.guest_drag.state.on_leave();
                    return;
                }
                self.guest_drag.host_dnd_target = None;
                if let Some(ev) = self.data.on_device_event(conn, wl_data_device::Event::Leave, want_clip) {
                    self.handle_data_event(ev);
                }
            }
            wl_data_device::Event::Drop => {
                if self.guest_drag.is_active() {
                    let wait_finished =
                        self.guest_drag.active_source.as_ref().is_some_and(|s| s.version() >= 3);
                    let target = self.guest_drag.state.on_drop(wait_finished);
                    if let Some(src) = self.guest_drag.active_source.take() {
                        if wait_finished {
                            if let Some(old) = self.guest_drag.finishing_source.replace(src) {
                                old.destroy();
                            }
                        } else {
                            src.destroy();
                        }
                    }
                    if let Some(offer) = self.guest_drag.current_offer.take() {
                        if offer.version() >= 3 {
                            offer.finish();
                        }
                        offer.destroy();
                    }
                    if let Some((sid, tx, ty)) = target {
                        self.move_guest_pointer_now(sid, tx, ty);
                    }
                    self.set_guest_left_button(false);
                    if self.focused_surface.is_none() {
                        self.blur_at = Some(Instant::now() + BLUR_AFTER);
                    }
                    return;
                }
                if let Some((sid, tx, ty)) = self.guest_drag.host_dnd_target.take() {
                    self.move_guest_pointer_now(sid, tx, ty);
                }
                if let Some(ev) = self.data.on_device_event(conn, wl_data_device::Event::Drop, want_clip) {
                    self.handle_data_event(ev);
                }
            }
            other => {
                if let Some(ev) = self.data.on_device_event(conn, other, want_clip) {
                    self.handle_data_event(ev);
                }
            }
        }
    }

    pub(super) fn on_guest_drag_source_event(&mut self, source: &WlDataSource, ev: wl_data_source::Event) {
        let source_id = source.id().protocol_id();
        match ev {
            wl_data_source::Event::Send { fd, .. } => {
                // Internal drags transfer data natively inside the guest; close the pipe cleanly.
                drop(fd);
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                let cancelled = matches!(ev, wl_data_source::Event::Cancelled);
                if self
                    .guest_drag
                    .finishing_source
                    .as_ref()
                    .is_some_and(|s| s.id().protocol_id() == source_id)
                    && let Some(old) = self.guest_drag.finishing_source.take()
                {
                    old.destroy();
                }
                if self.guest_drag.active_source.as_ref().is_some_and(|s| s.id().protocol_id() == source_id) {
                    self.guest_drag.destroy_current_offer();
                    if let Some(old) = self.guest_drag.active_source.take() {
                        old.destroy();
                    }
                }
                if let Some(outcome) = self.guest_drag.state.on_source_ended(source_id, cancelled) {
                    if let Some((sid, x, y)) = outcome.restore_point {
                        self.move_guest_pointer_now(sid, x, y);
                    }
                    if outcome.release_lmb {
                        self.set_guest_left_button(false);
                    }
                    if self.focused_surface.is_none() {
                        self.blur_at = Some(Instant::now() + BLUR_AFTER);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn handle_data_event(&mut self, ev: WaylandDataEvent) {
        match ev {
            WaylandDataEvent::HostText(text) => {
                if let Some(cw) = self.clipboard.as_mut() {
                    cw.host_text(text);
                }
            }
            WaylandDataEvent::HostFiles(paths) => {
                if self.clipboard.is_some()
                    && let Some(f) = &self.files
                {
                    f.send_clipboard_files(paths);
                }
            }
            WaylandDataEvent::DndMotion(_, _) => {}
            WaylandDataEvent::DndHover(paths) => {
                if let Some(f) = &self.files {
                    f.stage_drop(paths, (0.0, 0.0));
                }
            }
            WaylandDataEvent::DndDrop => {
                if let Some(f) = &self.files {
                    f.finish(None);
                }
            }
            WaylandDataEvent::DndLeave => {
                if let Some(f) = &self.files {
                    f.cancel_drop();
                }
            }
        }
    }

    pub(super) fn handle_file_event(&mut self, ev: FileEvent) {
        match ev {
            FileEvent::Toast(msg) => self.log(&format!("app windows: {msg}")),
            FileEvent::GuestClipboardFiles(offer) => {
                if let Some(cw) = self.clipboard.as_mut() {
                    cw.take_pending_for_host();
                }
                if self.focused_surface.is_some()
                    && let Some(mgr) = &self.data_mgr
                {
                    self.pending_guest_files = None;
                    let qh = self.qh.clone();
                    self.data.set_clipboard_files(mgr, self.seat.last_input_serial, offer, &qh);
                } else {
                    self.pending_guest_files = Some(offer);
                }
            }
            FileEvent::HoldPointer(_) => {}
            FileEvent::PressLeft(down) => {
                self.set_guest_left_button(down);
                self.lmb_held.store(down, std::sync::atomic::Ordering::Release);
            }
            FileEvent::TapEscape => {
                self.send_guest_key(ESCAPE_EVDEV, true);
                self.send_guest_key(ESCAPE_EVDEV, false);
            }
            FileEvent::StirPointer(_, _) => {
                if let Some((sid, x, y)) = self.guest_drag.host_dnd_target {
                    self.move_guest_pointer_now(sid, x, y);
                }
            }
            FileEvent::StartHostDrag { landing, stop, folder, ack, .. } => {
                let started = if self.buttons_down.contains("left")
                    && let (Some(mgr), Some(sid)) = (&self.data_mgr, self.focused_surface)
                    && let Some(view) = self.views.get(&sid)
                {
                    let qh = self.qh.clone();
                    let surf = view.surface.clone();
                    self.data.start_drag_out(
                        mgr,
                        &surf,
                        self.seat.last_button_press_serial,
                        landing,
                        stop,
                        folder,
                        &qh,
                    )
                } else {
                    false
                };
                let _ = ack.send(started);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_trigger_requires_lmb_other_window_and_outside_bounds() {
        // Inside Window A and within the 4px edge jitter margin: never trigger.
        assert!(!should_start_guest_drag(true, false, false, false, true, 400, 300, 10.0, 20.0));
        assert!(!should_start_guest_drag(true, false, false, false, true, 400, 300, -2.0, 20.0));
        assert!(!should_start_guest_drag(true, false, false, false, true, 400, 300, 403.0, 20.0));
        // Past the exit margin on left/top/right/bottom with another window open: trigger.
        assert!(should_start_guest_drag(true, false, false, false, true, 400, 300, -4.5, 20.0));
        assert!(should_start_guest_drag(true, false, false, false, true, 400, 300, 10.0, -5.0));
        assert!(should_start_guest_drag(true, false, false, false, true, 400, 300, 404.0, 20.0));
        assert!(should_start_guest_drag(true, false, false, false, true, 400, 300, 10.0, 304.0));
        // Single window open, compositor move/resize, no LMB, secure desktop, or already active: never trigger.
        assert!(!should_start_guest_drag(true, false, false, false, false, 400, 300, -10.0, 20.0));
        assert!(!should_start_guest_drag(true, true, false, false, true, 400, 300, -10.0, 20.0));
        assert!(!should_start_guest_drag(false, false, false, false, true, 400, 300, -10.0, 20.0));
        assert!(!should_start_guest_drag(true, false, false, true, true, 400, 300, -10.0, 20.0));
        assert!(!should_start_guest_drag(true, false, true, false, true, 400, 300, -10.0, 20.0));
    }

    #[test]
    fn cross_window_drag_routes_enter_motion_and_drop_to_target() {
        let mut st = DragState::default();
        st.note_lmb_press(1, 42, 50.0, 60.0);
        assert_eq!(st.press_for(1), Some((42, 50.0, 60.0)));
        st.begin(100, 1, (50.0, 60.0));
        assert!(st.is_active());

        // Enter Window B and move inside it.
        assert_eq!(st.on_enter(2, 12.0, 34.0), Some((2, 12.0, 34.0)));
        assert_eq!(st.on_motion(120.0, 240.0), Some((2, 120.0, 240.0)));

        // Drop in Window B returns exact drop coords and transitions active drag to finishing.
        assert_eq!(st.on_drop(true), Some((2, 120.0, 240.0)));
        assert!(!st.is_active());
        // Subsequent DndFinished for the finishing source does not double-release LMB.
        assert_eq!(st.on_source_ended(100, false), None);
    }

    #[test]
    fn cancel_after_leaving_other_window_restores_origin_before_release() {
        let mut st = DragState::default();
        st.note_lmb_press(1, 7, 25.0, 30.0);
        st.begin(200, 1, (25.0, 30.0));
        assert_eq!(st.on_enter(2, 80.0, 90.0), Some((2, 80.0, 90.0)));
        st.on_leave();

        let outcome = st.on_source_ended(200, true).expect("cancel outcome");
        assert_eq!(outcome.restore_point, Some((1, 25.0, 30.0)));
        assert!(outcome.release_lmb);
        assert!(!st.is_active());
    }

    #[test]
    fn cancel_without_entering_other_window_releases_without_jump() {
        let mut st = DragState::default();
        st.begin(300, 1, (25.0, 30.0));
        let outcome = st.on_source_ended(300, true).expect("cancel outcome");
        assert_eq!(outcome.restore_point, None);
        assert!(outcome.release_lmb);
    }

    #[test]
    fn drag_back_into_origin_and_surface_close_handled_cleanly() {
        let mut st = DragState::default();
        st.begin(400, 1, (10.0, 10.0));
        assert_eq!(st.on_enter(2, 5.0, 5.0), Some((2, 5.0, 5.0)));
        st.on_surface_closed(2);
        assert_eq!(st.on_motion(9.0, 9.0), None);
        assert_eq!(st.on_enter(1, 44.0, 55.0), Some((1, 44.0, 55.0)));
        assert_eq!(st.on_drop(false), Some((1, 44.0, 55.0)));
        assert!(!st.is_active());
    }
}
