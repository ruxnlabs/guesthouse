// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Viewer-side Metal VSync (`displaySyncEnabled`) preference sync and env override.

use crate::ffi::{GHScreenUIPtr, cstr, gh_screen_prefs_bool, gh_screen_presenter_set_vsync};
use crate::sizing::ScreenPrefs;

pub(super) fn resolve_enabled(env_override: Option<&str>, pref: bool) -> bool {
    match env_override.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => pref,
    }
}

pub(super) fn read_enabled() -> bool {
    let suite = ScreenPrefs::shared_suite().map(cstr);
    let sp = suite.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    let pref = unsafe { gh_screen_prefs_bool(sp, cstr(ScreenPrefs::VSYNC_KEY).as_ptr(), false) };
    let env = std::env::var("GUESTHOUSE_SCREEN_VSYNC").ok();
    resolve_enabled(env.as_deref(), pref)
}

pub(super) fn sync(ui: GHScreenUIPtr) -> bool {
    let enabled = read_enabled();
    unsafe { gh_screen_presenter_set_vsync(ui, enabled) };
    enabled
}

#[cfg(test)]
mod tests {
    use super::resolve_enabled;

    #[test]
    fn vsync_env_override_and_pref_fallback() {
        assert!(!resolve_enabled(None, false));
        assert!(resolve_enabled(None, true));
        assert!(resolve_enabled(Some("1"), false));
        assert!(resolve_enabled(Some("true"), false));
        assert!(resolve_enabled(Some(" ON "), false));
        assert!(!resolve_enabled(Some("0"), true));
        assert!(!resolve_enabled(Some("false"), true));
        assert!(!resolve_enabled(Some(" OFF "), true));
        assert!(resolve_enabled(Some("invalid"), true));
    }
}
