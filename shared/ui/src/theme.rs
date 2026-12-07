//! Catppuccin color palettes and backdrop modes for the shared GPUI interface.

use gpui::{Rgba, WindowAppearance, WindowBackgroundAppearance, rgba};
use serde::{Deserialize, Serialize};

/// Base Catppuccin flavor preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeFlavor {
    /// Follow the operating system's light or dark appearance.
    #[default]
    System,
    /// Deep dark Espresso palette (default dark theme).
    Espresso,
    /// Dark Mocha palette.
    Mocha,
    /// Medium-dark Macchiato palette.
    Macchiato,
    /// Light Latte palette.
    Latte,
}

impl ThemeFlavor {
    /// Short human label shown in Settings and theme pickers.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Espresso => "Espresso",
            Self::Mocha => "Mocha",
            Self::Macchiato => "Macchiato",
            Self::Latte => "Latte",
        }
    }

    /// Parses a flavor id used by actions or preferences.
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "system" => Some(Self::System),
            "espresso" => Some(Self::Espresso),
            "mocha" => Some(Self::Mocha),
            "macchiato" => Some(Self::Macchiato),
            "latte" => Some(Self::Latte),
            _ => None,
        }
    }
}

/// Primary accent color within the Catppuccin palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccentColor {
    /// Catppuccin Blue.
    #[default]
    Blue,
    /// Catppuccin Mauve.
    Mauve,
    /// Catppuccin Lavender.
    Lavender,
}

impl AccentColor {
    /// Short human label shown in theme pickers.
    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Mauve => "Mauve",
            Self::Lavender => "Lavender",
        }
    }
}

/// Window backdrop translucency level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackdropMode {
    /// Blurred frosted glass backdrop over desktop wallpaper.
    #[default]
    FrostedGlass,
    /// Blurred backdrop with higher surface opacity.
    Subtle,
    /// Opaque Catppuccin surface without blur.
    Solid,
}

impl BackdropMode {
    /// Short human label shown in theme pickers.
    pub fn label(self) -> &'static str {
        match self {
            Self::FrostedGlass => "Frosted Glass",
            Self::Subtle => "Subtle",
            Self::Solid => "Solid",
        }
    }

    /// Maps the backdrop choice to GPUI's native window background mode.
    pub fn window_background(self) -> WindowBackgroundAppearance {
        match self {
            Self::FrostedGlass | Self::Subtle => WindowBackgroundAppearance::Blurred,
            Self::Solid => WindowBackgroundAppearance::Opaque,
        }
    }
}

/// Resolves `ThemeFlavor::System` into a concrete Catppuccin palette using OS appearance.
pub fn resolve_flavor(flavor: ThemeFlavor, os: WindowAppearance) -> ThemeFlavor {
    match flavor {
        ThemeFlavor::System => match os {
            WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeFlavor::Latte,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeFlavor::Espresso,
        },
        explicit => explicit,
    }
}

/// Concrete RGBA colors computed from a resolved flavor, accent, and backdrop mode.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub is_dark: bool,
    pub sidebar_bg: Rgba,
    pub main_bg: Rgba,
    pub card_bg: Rgba,
    pub modal_bg: Rgba,
    pub surface0: Rgba,
    pub surface1: Rgba,
    pub border: Rgba,
    pub border_strong: Rgba,
    pub text: Rgba,
    pub subtext: Rgba,
    pub muted: Rgba,
    pub accent: Rgba,
    pub accent_bg: Rgba,
    pub on_accent: Rgba,
    pub green: Rgba,
    pub green_bg: Rgba,
    pub amber: Rgba,
    pub amber_bg: Rgba,
    pub red: Rgba,
    pub red_bg: Rgba,
    pub modal_scrim: Rgba,
    pub hover_bg: Rgba,
}

struct FlavorTokens {
    is_dark: bool,
    mantle: u32,
    base: u32,
    card: u32,
    surface0: u32,
    surface1: u32,
    text: u32,
    subtext: u32,
    muted: u32,
    blue: u32,
    mauve: u32,
    lavender: u32,
    green: u32,
    amber: u32,
    red: u32,
    on_accent: u32,
}

const ESPRESSO: FlavorTokens = FlavorTokens {
    is_dark: true,
    mantle: 0x050507,
    base: 0x09090c,
    card: 0x111116,
    surface0: 0x191920,
    surface1: 0x24242e,
    text: 0xf2f4f8,
    subtext: 0xb8bcc8,
    muted: 0x7c808e,
    blue: 0x89b4fa,
    mauve: 0xcba6f7,
    lavender: 0xb4befe,
    green: 0xa6e3a1,
    amber: 0xf9e2af,
    red: 0xf38ba8,
    on_accent: 0x050507,
};

const MOCHA: FlavorTokens = FlavorTokens {
    is_dark: true,
    mantle: 0x181825,
    base: 0x1e1e2e,
    card: 0x262738,
    surface0: 0x313244,
    surface1: 0x45475a,
    text: 0xcdd6f4,
    subtext: 0xa6adc8,
    muted: 0x7f849c,
    blue: 0x89b4fa,
    mauve: 0xcba6f7,
    lavender: 0xb4befe,
    green: 0xa6e3a1,
    amber: 0xf9e2af,
    red: 0xf38ba8,
    on_accent: 0x11111b,
};

const MACCHIATO: FlavorTokens = FlavorTokens {
    is_dark: true,
    mantle: 0x1e2030,
    base: 0x24273a,
    card: 0x2b2f45,
    surface0: 0x363a4f,
    surface1: 0x494d64,
    text: 0xcad3f5,
    subtext: 0xa5adcb,
    muted: 0x8087a2,
    blue: 0x8aadf4,
    mauve: 0xc6a0f6,
    lavender: 0xb7bdf8,
    green: 0xa6da95,
    amber: 0xeed49f,
    red: 0xed8796,
    on_accent: 0x181926,
};

const LATTE: FlavorTokens = FlavorTokens {
    is_dark: false,
    mantle: 0xe6e9ef,
    base: 0xeff1f5,
    card: 0xffffff,
    surface0: 0xdce0e8,
    surface1: 0xccd0da,
    text: 0x4c4f69,
    subtext: 0x5c5f77,
    muted: 0x6c6f85,
    blue: 0x1e66f5,
    mauve: 0x8839ef,
    lavender: 0x7287fd,
    green: 0x40a02b,
    amber: 0xdf8e1d,
    red: 0xd20f39,
    on_accent: 0xffffff,
};

fn with_alpha(rgb: u32, alpha: f32) -> Rgba {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    rgba((rgb << 8) | a)
}

impl Palette {
    /// Builds a resolved palette for the selected flavor, accent, backdrop, and OS appearance.
    pub fn build(
        flavor: ThemeFlavor,
        accent: AccentColor,
        backdrop: BackdropMode,
        os: WindowAppearance,
    ) -> Self {
        let resolved = resolve_flavor(flavor, os);
        let t = match resolved {
            ThemeFlavor::Mocha => &MOCHA,
            ThemeFlavor::Macchiato => &MACCHIATO,
            ThemeFlavor::Latte => &LATTE,
            ThemeFlavor::Espresso | ThemeFlavor::System => &ESPRESSO,
        };
        let accent_rgb = match accent {
            AccentColor::Blue => t.blue,
            AccentColor::Mauve => t.mauve,
            AccentColor::Lavender => t.lavender,
        };

        // Dark FrostedGlass keeps enough surface density so bright and muted text stays legible
        // over Windows acrylic compositing.
        let (sidebar_a, main_a, card_a, surf0_a, modal_a) = match (backdrop, t.is_dark) {
            (BackdropMode::FrostedGlass, true) => (0.78, 0.82, 0.76, 0.80, 0.80),
            (BackdropMode::FrostedGlass, false) => (0.74, 0.80, 0.76, 0.78, 0.86),
            (BackdropMode::Subtle, _) => (0.91, 0.94, 0.92, 0.92, 0.94),
            (BackdropMode::Solid, _) => (1.0, 1.0, 1.0, 1.0, 1.0),
        };

        let (subtext_rgb, muted_rgb) = match (backdrop, resolved) {
            (BackdropMode::FrostedGlass, ThemeFlavor::Espresso) => (0xc8ccd8, 0x9095a5),
            (BackdropMode::FrostedGlass, ThemeFlavor::Mocha) => (0xbac2de, 0x9399b2),
            (BackdropMode::FrostedGlass, ThemeFlavor::Macchiato) => (0xb8c0e0, 0x939ab7),
            _ => (t.subtext, t.muted),
        };

        let (border_rgb, border_a, border_strong_a, hover_rgb, hover_a) = if t.is_dark {
            (0xffffff, 0.10, 0.18, 0xffffff, 0.08)
        } else {
            (0x000000, 0.10, 0.18, 0x000000, 0.06)
        };

        Self {
            is_dark: t.is_dark,
            sidebar_bg: with_alpha(t.mantle, sidebar_a),
            main_bg: with_alpha(t.base, main_a),
            card_bg: with_alpha(t.card, card_a),
            modal_bg: with_alpha(t.card, modal_a),
            surface0: with_alpha(t.surface0, surf0_a),
            surface1: with_alpha(t.surface1, surf0_a),
            border: with_alpha(border_rgb, border_a),
            border_strong: with_alpha(border_rgb, border_strong_a),
            text: with_alpha(t.text, 1.0),
            subtext: with_alpha(subtext_rgb, 1.0),
            muted: with_alpha(muted_rgb, 1.0),
            accent: with_alpha(accent_rgb, 1.0),
            accent_bg: with_alpha(accent_rgb, if t.is_dark { 0.18 } else { 0.14 }),
            on_accent: with_alpha(t.on_accent, 1.0),
            green: with_alpha(t.green, 1.0),
            green_bg: with_alpha(t.green, if t.is_dark { 0.16 } else { 0.14 }),
            amber: with_alpha(t.amber, 1.0),
            amber_bg: with_alpha(t.amber, if t.is_dark { 0.16 } else { 0.14 }),
            red: with_alpha(t.red, 1.0),
            red_bg: with_alpha(t.red, if t.is_dark { 0.18 } else { 0.14 }),
            modal_scrim: with_alpha(
                if t.is_dark { 0x050507 } else { 0x1e2030 },
                if backdrop == BackdropMode::Solid { 0.56 } else if t.is_dark { 0.38 } else { 0.26 },
            ),
            hover_bg: with_alpha(hover_rgb, hover_a),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_flavor_follows_os_appearance() {
        assert_eq!(
            resolve_flavor(ThemeFlavor::System, WindowAppearance::Light),
            ThemeFlavor::Latte
        );
        assert_eq!(
            resolve_flavor(ThemeFlavor::System, WindowAppearance::VibrantDark),
            ThemeFlavor::Espresso
        );
        assert_eq!(
            resolve_flavor(ThemeFlavor::Macchiato, WindowAppearance::Light),
            ThemeFlavor::Macchiato
        );
    }

    #[test]
    fn frosted_dark_maintains_legible_opacity() {
        let p = Palette::build(
            ThemeFlavor::Espresso,
            AccentColor::Blue,
            BackdropMode::FrostedGlass,
            WindowAppearance::Dark,
        );
        assert!(p.is_dark);
        assert!(p.sidebar_bg.a >= 0.75);
        assert!(p.main_bg.a >= 0.80);

        let solid = Palette::build(
            ThemeFlavor::Latte,
            AccentColor::Mauve,
            BackdropMode::Solid,
            WindowAppearance::Light,
        );
        assert!(!solid.is_dark);
        assert_eq!(solid.main_bg.a, 1.0);
    }
}
