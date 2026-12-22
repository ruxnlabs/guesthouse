//! The viewer's connections to the machine's frames and input, and each new frame on every window.

use super::dispatch::apply_hover_cursor;
use super::hub::AppWindowsHub;
use crate::frames::dmabuf_feedback;
use crate::frames::slot_hold::HeldFrame;
use crate::frames::socket_frames::SocketFrames;
use crate::frames::{CursorUpdate, FrameSource};
use calloop::generic::Generic;
use calloop::{Interest, Mode, PostAction};
use guesthouse_app_core::app_windows::{Size, modes};
use guesthouse_app_core::input::{Guest, INPUT_SOCKET, TABLET};
use std::time::Instant;

impl AppWindowsHub {
    pub(super) fn ensure_connections(&mut self) {
        if modes::screen_open(&self.context, self.run_slot).unwrap_or(false) {
            if modes::screen_open_settled(&self.context, self.run_slot) {
                self.running = false;
            }
            return;
        }
        if self.guest_input.as_ref().is_some_and(|g| !g.alive()) {
            self.guest_input = None;
            self.guest_tablet_primed = false;
        }
        if self.guest_input.is_none()
            && let Ok(g) = Guest::connect(&self.run_folder.join(INPUT_SOCKET))
        {
            self.guest_input = Some(g);
            self.guest_tablet_primed = false;
        }
        if !self.guest_tablet_primed
            && let Some(g) = self.guest_input.as_mut()
            && g.knows_mice()
        {
            g.point_with(TABLET);
            g.flush();
            self.guest_tablet_primed = true;
        }
        if self.gpu_socket.as_ref().is_some_and(|s| !s.alive()) {
            if self.gpu_socket.as_ref().is_some_and(SocketFrames::sync_rejected) {
                self.sync_allowed = false;
                self.log("frames: daemon does not support explicit sync; reconnecting with implicit sync");
            }
            if let Some(tok) = self.socket_fd_token.take() {
                self.loop_handle.remove(tok);
            }
            self.gpu_socket = None;
        }
        if self.gpu_socket.is_none() {
            let rate = self.outputs.values().map(|o| o.refresh_mhz).max().unwrap_or(60_000);
            let peak = self.colour.peak_nits_for(None);
            let offered = dmabuf_feedback::offered_formats(&self.default_tranches);
            // Multiple app-window surfaces share each `HeldFrame` simultaneously (and re-commit on
            // configure/crop changes), so they cannot share a single per-frame DRM syncobj release
            // timeline point. Keep zero-copy tiled dmabufs with implicit sync + `BufferHolds`
            // refcounting until every surface has released its `wl_buffer`.
            if let Ok(sock) = SocketFrames::connect(
                &self.run_folder,
                offered,
                rate,
                peak,
                self.memory_frames,
                self.wants_tiles,
                false,
                Some(self.release_ping.clone()),
            ) {
                self.gpu_socket = Some(sock);
                self.register_socket_wake();
            }
        }
    }

    pub(super) fn register_socket_wake(&mut self) {
        if let Some(tok) = self.socket_fd_token.take() {
            self.loop_handle.remove(tok);
        }
        let dup = self
            .gpu_socket
            .as_ref()
            .and_then(|s| s.wake_fd())
            .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0).ok());
        if let Some(dup) = dup
            && let Ok(tok) = self.loop_handle.insert_source(
                Generic::new(dup, Interest::READ, Mode::Level),
                |_, _, h: &mut Self| {
                    h.pump_frames();
                    Ok(PostAction::Continue)
                },
            )
        {
            self.socket_fd_token = Some(tok);
        }
    }

    pub(super) fn pump_frames(&mut self) {
        if let Some(sock) = self.gpu_socket.as_mut() {
            sock.keep_up();
            if !sock.alive() && modes::screen_open(&self.context, self.run_slot).unwrap_or(false) {
                self.running = false;
                return;
            }
        }
        let now = Instant::now();
        let unlisted: Vec<_> = self.views.values_mut().filter_map(|v| v.own.settle_unlisted(now)).collect();
        unlisted.iter().for_each(|note| self.log(&note.text));
        // Fallback tiled -> linear -> memory if any OwnSurface had dmabuf failure.
        if self.views.values().any(|v| v.own.dmabuf_failed) {
            if let Some(tok) = self.socket_fd_token.take() {
                self.loop_handle.remove(tok);
            }
            for v in self.views.values_mut() {
                v.own.dmabuf_failed = false;
                v.own.release_all();
            }
            if self.wants_tiles {
                self.log("frames: compositor refused tiled dmabuf; falling back to linear dmabuf");
                self.wants_tiles = false;
                self.gpu_socket = None;
                self.ensure_connections();
            } else if !self.memory_frames {
                self.log("frames: compositor refused linear dmabuf; falling back to memory frames");
                self.memory_frames = true;
                self.gpu_socket = None;
                self.ensure_connections();
            }
        }

        if let Some(rs) = self.gpu_socket.as_mut().and_then(FrameSource::take_ring_sync) {
            if let Some(mgr) = &self.syncobj_mgr {
                let qh = self.qh.clone();
                for view in self.views.values_mut() {
                    view.own.import_sync_timelines(mgr, &rs, &qh);
                }
            }
            self.ring_sync = Some(rs);
        }

        if let Some(upd) = self.gpu_socket.as_mut().and_then(FrameSource::take_cursor_update) {
            match upd {
                CursorUpdate::Hidden => self.seat.set_guest_cursor(None, true),
                CursorUpdate::Picture(pic) => self.seat.set_guest_cursor(Some(pic), false),
            }
            if let Some(sid) = self.seat.pointer_surface_id {
                let (x, y) = (self.seat.pointer_x, self.seat.pointer_y);
                let qh = self.qh.clone();
                apply_hover_cursor(self, sid, x, y, &qh);
            }
        }

        let t0 = Instant::now();
        if let Some(slot) = self.gpu_socket.as_mut().and_then(FrameSource::newest_slot) {
            let held = HeldFrame::new(slot);
            let (fw, fh) = held.size();
            self.screen_size = Size { w: fw, h: fh };
            self.latest_frame = Some(held);
            let sids: Vec<u32> = self.views.keys().copied().collect();
            for sid in sids {
                self.redraw_view(sid);
            }
            self.frames_sent += 1;
            self.bench.record_recv_to_commit(t0.elapsed());
        }
    }

    pub(super) fn redraw_view(&mut self, sid: u32) {
        let (Some(frame), Some(comp)) = (&self.latest_frame, self.compositor.clone()) else {
            return;
        };
        let sdr_nits = self.gpu_socket.as_ref().and_then(FrameSource::sdr_white_nits);
        let shm = self.shm.clone();
        let dm = self.dmabuf.clone();
        let pres = self.presentation.clone();
        let qh = self.qh.clone();
        if let Some(view) = self.views.get_mut(&sid) {
            view.show_frame(
                frame,
                self.screen_size,
                &comp,
                shm.as_ref(),
                dm.as_ref(),
                pres.as_ref(),
                &self.colour,
                sdr_nits,
                &qh,
            );
        }
    }
}
