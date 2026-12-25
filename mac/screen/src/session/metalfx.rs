// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Viewer-side MetalFX Spatial upscaling preference sync and stats indicator.

use super::ScreenSession;
use crate::ffi::{
    cstr, gh_screen_metalfx_supported, gh_screen_prefs_bool, gh_screen_presenter_metalfx_active,
    gh_screen_presenter_set_metalfx,
};
use crate::sizing::ScreenPrefs;
use std::sync::atomic::Ordering;

pub(super) fn resolve_enabled(env_override: Option<&str>, pref: bool, supported: bool) -> bool {
    if !supported {
        return false;
    }
    match env_override.map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => pref,
    }
}

pub(super) fn read_enabled() -> bool {
    let supported = unsafe { gh_screen_metalfx_supported() };
    let suite = ScreenPrefs::shared_suite().map(cstr);
    let sp = suite.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    let pref = unsafe { gh_screen_prefs_bool(sp, cstr(ScreenPrefs::METALFX_KEY).as_ptr(), false) };
    let env = std::env::var("GUESTHOUSE_SCREEN_METALFX").ok();
    resolve_enabled(env.as_deref(), pref, supported)
}

pub(super) fn sync(session: &ScreenSession) -> bool {
    let enabled = read_enabled();
    let prev = session.metalfx.swap(enabled, Ordering::AcqRel);
    unsafe { gh_screen_presenter_set_metalfx(session.ui, enabled) };
    if prev != enabled {
        let mut m = session.metal.0.lock().unwrap();
        if m.gpu_slots.shown.is_some() {
            m.redraw = true;
            session.metal.1.notify_one();
        }
    }
    enabled
}

pub(super) fn append_stats(session: &ScreenSession, stats_text: &mut String) {
    if unsafe { gh_screen_presenter_metalfx_active(session.ui) } {
        stats_text.push_str("\nMetalFX Spatial");
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_enabled;

    #[test]
    fn metalfx_env_and_support_resolution_behaves_predictably() {
        assert!(!resolve_enabled(None, false, true));
        assert!(resolve_enabled(None, true, true));
        assert!(resolve_enabled(Some("1"), false, true));
        assert!(!resolve_enabled(Some("0"), true, true));
        assert!(!resolve_enabled(Some("1"), true, false));
    }
}
