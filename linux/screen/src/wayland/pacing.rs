//! Paces picture commits on the compositor's frame callbacks.
//!
//! Committing each guest frame the moment it arrives loses a frame whenever two land before one
//! repaint: the compositor shows only the second (`wp_presentation_feedback.discarded`). Guest and
//! desktop run on separate clocks, so at equal rates their phases drift and this recurs (R9700 guest
//! at 240 Hz into GNOME at 240 Hz: 0.7% of frames, evenly spaced arrivals). Holding the next frame
//! until the compositor says it used the last one (`wl_surface.frame`) shows both, one refresh
//! apart; a frame is lost only when three arrive within one refresh.

use super::WaylandScreen;
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle};

/// The longest a frame waits for a callback when the refresh isn't known yet (two 60 Hz frames).
const DEFAULT_WAIT: Duration = Duration::from_millis(34);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameDoneTag {
    pub owner: u32,
    pub serial: u64,
}

#[derive(Debug, Default)]
pub struct FramePacer {
    serial: u64,
    waiting_since: Option<Instant>,
    refresh: Option<Duration>,
}

impl FramePacer {
    /// Asks for the callback of the commit about to be made on `surface`.
    pub fn request<D>(&mut self, owner: u32, surface: &WlSurface, qh: &QueueHandle<D>)
    where
        D: Dispatch<WlCallback, FrameDoneTag> + 'static,
    {
        self.serial += 1;
        surface.frame(qh, FrameDoneTag { owner, serial: self.serial });
        self.waiting_since = Some(Instant::now());
    }

    /// The compositor used the commit that asked for `serial`; an older callback changes nothing.
    pub fn done(&mut self, serial: u64) {
        if serial == self.serial {
            self.waiting_since = None;
        }
    }

    pub fn set_refresh(&mut self, refresh_ns: u32) {
        if refresh_ns > 0 {
            self.refresh = Some(Duration::from_nanos(u64::from(refresh_ns)));
        }
    }

    /// Whether a new frame may be committed now. A compositor that sends no callbacks (a hidden
    /// window) is waited for at most two refreshes, so the picture never stalls on it.
    pub fn ready(&self, now: Instant) -> bool {
        let limit = self.refresh.map_or(DEFAULT_WAIT, |r| r * 2);
        self.waiting_since.is_none_or(|since| now.duration_since(since) >= limit)
    }
}

impl WaylandScreen {
    /// True while the picture surface waits for the callback of its last commit: the next frame
    /// stays in the ring, and the newest is taken when the callback comes. Vulkan presents pace
    /// themselves through their swapchain.
    pub(super) fn holding_for_frame_callback(&self, now: Instant) -> bool {
        !self.use_vulkan && self.own_surface.as_ref().is_some_and(|own| !own.pacer.ready(now))
    }
}

impl Dispatch<WlCallback, FrameDoneTag> for WaylandScreen {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        tag: &FrameDoneTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(own) = &mut state.own_surface
            && own.owner == tag.owner
        {
            own.pacer.done(tag.serial);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_the_newest_callback_only() {
        let mut p = FramePacer { serial: 2, waiting_since: Some(Instant::now()), refresh: None };
        assert!(!p.ready(Instant::now()));
        p.done(1);
        assert!(!p.ready(Instant::now()), "an older commit's callback must not release the wait");
        p.done(2);
        assert!(p.ready(Instant::now()));
    }

    #[test]
    fn gives_up_after_two_refreshes() {
        let start = Instant::now();
        let mut p = FramePacer { serial: 1, waiting_since: Some(start), refresh: None };
        p.set_refresh(4_166_667);
        assert!(!p.ready(start + Duration::from_millis(8)));
        assert!(p.ready(start + Duration::from_millis(9)));
        p.set_refresh(0);
        assert!(p.ready(start + Duration::from_millis(9)), "a zero refresh keeps the known one");
    }
}
