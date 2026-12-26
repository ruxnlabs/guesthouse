// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Session controller bridging `AdaptivePacer` to the Cocoa `CADisplayLink` and Metal presenter.

use crate::ffi::{
    GHScreenUIPtr, cstr, gh_screen_prefs_bool, gh_screen_presenter_set_vrr_min_duration,
    gh_screen_ui_set_vrr_rate, mach_absolute_time,
};
use crate::pipeline::Timebase;
use crate::pipeline::vrr::{AdaptivePacer, VrrMode, VrrUpdate};
use crate::sizing::ScreenPrefs;
use std::sync::Mutex;

pub(super) struct VrrController {
    pacer: Mutex<AdaptivePacer>,
}

impl VrrController {
    pub fn new() -> Self {
        let mode = VrrMode::from_env_value(std::env::var("GUESTHOUSE_SCREEN_VRR").ok().as_deref());
        let pref = read_adaptive_pref();
        Self { pacer: Mutex::new(AdaptivePacer::new(mode, pref, 60.0)) }
    }

    pub fn on_display_hz(&self, ui: GHScreenUIPtr, max_hz: i32) {
        let upd = self.pacer.lock().unwrap().set_display_max_hz(max_hz as f32);
        apply(ui, upd);
    }

    pub fn on_frame(&self, ui: GHScreenUIPtr, host_time: u64, tb: Timebase) {
        let upd = self.pacer.lock().unwrap().record_frame_ticks(host_time, tb);
        apply(ui, upd);
    }

    pub fn reset(&self, ui: GHScreenUIPtr) {
        let upd = {
            let mut pacer = self.pacer.lock().unwrap();
            pacer.reset_cadence();
            pacer.set_pref_enabled(read_adaptive_pref())
        };
        apply(ui, upd);
    }

    /// Refreshes the user preference, relaxes idle cadence, and returns active target Hz for stats.
    pub fn on_second_tick(&self, ui: GHScreenUIPtr, tb: Timebase) -> Option<f32> {
        let pref = read_adaptive_pref();
        let now_ticks = unsafe { mach_absolute_time() };
        let (pref_upd, idle_upd) = {
            let mut pacer = self.pacer.lock().unwrap();
            let u1 = pacer.set_pref_enabled(pref);
            let u2 = pacer.check_idle_ticks(now_ticks, tb);
            (u1, u2)
        };
        apply(ui, pref_upd);
        apply(ui, idle_upd);
        idle_upd.target.active.then_some(idle_upd.target.preferred_hz)
    }
}

fn read_adaptive_pref() -> bool {
    let suite = ScreenPrefs::shared_suite().map(cstr);
    let sp = suite.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    unsafe { gh_screen_prefs_bool(sp, cstr(ScreenPrefs::ADAPTIVE_PACING_KEY).as_ptr(), true) }
}

fn apply(ui: GHScreenUIPtr, upd: VrrUpdate) {
    if upd.min_duration_changed {
        unsafe { gh_screen_presenter_set_vrr_min_duration(ui, upd.target.min_duration_secs) };
    }
    if upd.display_link_changed {
        unsafe { gh_screen_ui_set_vrr_rate(ui, upd.target.preferred_hz, upd.target.active) };
    }
}
