//! Resolves the shared `ThemePalette` and desktop window-button layout for the screen viewer.

use crate::bus;
use guesthouse_app_core::settings::Fields;
use guesthouse_basics::screen_bar::Hit;
use guesthouse_basics::theme::{AccentColor, BackdropMode, CustomThemeColors, ThemeFlavor, ThemePalette};
use serde_json::Value;

/// Reads user theme preferences and OS appearance into the shared `ThemePalette`.
pub fn palette_from_prefs(prefs: &Fields) -> ThemePalette {
    let string = |key: &str| prefs.get(key).and_then(Value::as_str);
    let flavor = string("theme_flavor").and_then(ThemeFlavor::from_id).unwrap_or(ThemeFlavor::System);
    let accent = string("theme_accent").and_then(AccentColor::from_id).unwrap_or(AccentColor::Blue);
    let backdrop =
        string("theme_backdrop").and_then(BackdropMode::from_id).unwrap_or(BackdropMode::FrostedGlass);
    let default_custom = CustomThemeColors::default();
    let custom = CustomThemeColors {
        bg: string("custom_theme_bg").unwrap_or(&default_custom.bg).to_owned(),
        surface: string("custom_theme_surface").unwrap_or(&default_custom.surface).to_owned(),
        text: string("custom_theme_text").unwrap_or(&default_custom.text).to_owned(),
        accent: string("custom_theme_accent").unwrap_or(&default_custom.accent).to_owned(),
    };
    let os_is_dark = bus::portal_prefers_dark();
    ThemePalette::build(flavor, accent, backdrop, &custom, os_is_dark, true)
}

/// Parses a desktop decoration layout string (`left:right`) into the window control buttons to put
/// on the pill bar, omitting `Maximize` while in fullscreen.
pub fn window_buttons(layout: Option<&str>, fullscreen: bool) -> Vec<Hit> {
    let raw = layout.filter(|s| !s.trim().is_empty()).unwrap_or(":minimize,maximize,close");
    let mut out = Vec::new();
    for part in raw.split(':') {
        for item in part.split(',') {
            match item.trim() {
                "minimize" => out.push(Hit::Minimize),
                "maximize" if !fullscreen => out.push(Hit::Maximize),
                "close" => out.push(Hit::Close),
                _ => {}
            }
        }
    }
    if out.is_empty() {
        out.push(Hit::Close);
    }
    out
}

/// Full button order for the Linux screen pill: Capture, Fullscreen, More, then window controls.
pub fn pill_buttons(layout: Option<&str>, fullscreen: bool) -> Vec<Hit> {
    let mut buttons = vec![Hit::Capture, Hit::Fullscreen, Hit::More];
    buttons.extend(window_buttons(layout, fullscreen));
    buttons
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_leaves_out_maximize_button() {
        assert_eq!(
            window_buttons(Some("icon:minimize,maximize,close"), true),
            vec![Hit::Minimize, Hit::Close]
        );
        assert_eq!(
            window_buttons(Some("close,maximize,minimize:menu"), true),
            vec![Hit::Close, Hit::Minimize]
        );
        assert_eq!(window_buttons(Some("appmenu:close"), false), vec![Hit::Close]);
        assert_eq!(window_buttons(Some(":maximize"), true), vec![Hit::Close]);
    }
}
