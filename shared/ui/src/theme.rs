//! Color themes, user-customizable palettes, and backdrop modes for the shared GPUI interface.

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use gpui::{Rgba, WindowAppearance, WindowBackgroundAppearance, rgba};
use serde::{Deserialize, Serialize};

/// Base theme preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeFlavor {
    /// Follow the operating system's light or dark appearance.
    #[default]
    System,
    /// Deep OLED dark palette.
    Dark,
    /// Clean light palette.
    Light,
    /// User-defined hex color palette.
    Custom,
}

impl ThemeFlavor {
    /// Short human label shown in Settings and theme pickers.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::Custom => "Custom",
        }
    }

    /// Parses a flavor id used by actions or persisted preferences (including legacy names).
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "system" => Some(Self::System),
            "dark" | "espresso" | "mocha" | "macchiato" => Some(Self::Dark),
            "light" | "latte" => Some(Self::Light),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// User-defined custom theme hex colors persisted in preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomThemeColors {
    pub bg: String,
    pub surface: String,
    pub text: String,
    pub accent: String,
}

impl CustomThemeColors {
    /// Default OLED dark starter hex palette.
    pub fn dark_preset() -> Self {
        Self {
            bg: "#050507".into(),
            surface: "#111116".into(),
            text: "#f2f4f8".into(),
            accent: "#89b4fa".into(),
        }
    }

    /// Light starter hex palette.
    pub fn light_preset() -> Self {
        Self {
            bg: "#eff1f5".into(),
            surface: "#ffffff".into(),
            text: "#4c4f69".into(),
            accent: "#1e66f5".into(),
        }
    }
}

impl Default for CustomThemeColors {
    fn default() -> Self {
        Self::dark_preset()
    }
}

/// Parses `#RRGGBB` or `RRGGBB` into a 24-bit RGB integer.
pub fn parse_hex_rgb(input: &str) -> Option<u32> {
    let trimmed = input.trim().strip_prefix('#').unwrap_or(input.trim());
    if trimmed.len() != 6 || !trimmed.is_ascii() {
        return None;
    }
    u32::from_str_radix(trimmed, 16).ok()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn blend_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xff) as f32;
        let cb = ((b >> shift) & 0xff) as f32;
        (ca + (cb - ca) * t).round().clamp(0.0, 255.0) as u32
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn luma(rgb: u32) -> f32 {
    let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (rgb & 0xff) as f32 / 255.0;
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Primary accent color for built-in Dark/Light palettes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccentColor {
    #[default]
    Blue,
    Mauve,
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
    /// Opaque surface without blur.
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
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl BackdropMode {
    /// Maps the backdrop choice to GPUI's native window background mode.
    ///
    /// On Linux, translucent modes use `Transparent` rather than GPUI's `Blurred`: GPUI 0.2.2
    /// attaches `org_kde_kwin_blur` without a region, which blurs the transparent shadow inset
    /// around the window on KDE Plasma. `blur.rs` instead requests blur clipped to the inner
    /// rounded rectangle through `ext-background-effect-v1` or `org_kde_kwin_blur::set_region`.
    pub fn window_background(self) -> WindowBackgroundAppearance {
        match self {
            #[cfg(target_os = "linux")]
            Self::FrostedGlass | Self::Subtle => WindowBackgroundAppearance::Transparent,
            #[cfg(not(target_os = "linux"))]
            Self::FrostedGlass | Self::Subtle => WindowBackgroundAppearance::Blurred,
            Self::Solid => WindowBackgroundAppearance::Opaque,
        }
    }
}

/// Resolves `ThemeFlavor::System` into `Dark` or `Light` using OS appearance.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn resolve_flavor(flavor: ThemeFlavor, os: WindowAppearance) -> ThemeFlavor {
    match flavor {
        ThemeFlavor::System => match os {
            WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeFlavor::Light,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeFlavor::Dark,
        },
        explicit => explicit,
    }
}

/// Concrete RGBA colors computed from the active flavor, accent, backdrop, and optional custom colors.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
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
    /// An inset box under a card, as the Activity Log's: darker than the card in Dark, lighter grey
    /// in Light, so its text reads in both.
    pub well_bg: Rgba,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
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

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const DARK: FlavorTokens = FlavorTokens {
    is_dark: true,
    mantle: 0x050507,
    base: 0x09090c,
    card: 0x111116,
    surface0: 0x191920,
    surface1: 0x24242e,
    text: 0xf2f4f8,
    subtext: 0xc8ccd8,
    muted: 0x9095a5,
    blue: 0x89b4fa,
    mauve: 0xcba6f7,
    lavender: 0xb4befe,
    green: 0xa6e3a1,
    amber: 0xf9e2af,
    red: 0xf38ba8,
    on_accent: 0x050507,
};

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const LIGHT: FlavorTokens = FlavorTokens {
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

/// Converts 24-bit RGB + 0..1 alpha into a GPUI [`Rgba`].
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn with_alpha(rgb: u32, alpha: f32) -> Rgba {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    rgba((rgb << 8) | a)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Palette {
    /// Builds a resolved palette for the selected flavor, accent, backdrop, custom colors, and OS appearance.
    pub fn build(
        flavor: ThemeFlavor,
        accent: AccentColor,
        backdrop: BackdropMode,
        custom: &CustomThemeColors,
        os: WindowAppearance,
    ) -> Self {
        let resolved = resolve_flavor(flavor, os);
        let custom_tokens;
        let (t, accent_rgb): (&FlavorTokens, u32) = match resolved {
            ThemeFlavor::Light => (
                &LIGHT,
                match accent {
                    AccentColor::Blue => LIGHT.blue,
                    AccentColor::Mauve => LIGHT.mauve,
                    AccentColor::Lavender => LIGHT.lavender,
                },
            ),
            ThemeFlavor::Dark | ThemeFlavor::System => (
                &DARK,
                match accent {
                    AccentColor::Blue => DARK.blue,
                    AccentColor::Mauve => DARK.mauve,
                    AccentColor::Lavender => DARK.lavender,
                },
            ),
            ThemeFlavor::Custom => {
                let base = parse_hex_rgb(&custom.bg).unwrap_or(DARK.mantle);
                let is_dark = luma(base) < 0.5;
                let ref_tok = if is_dark { &DARK } else { &LIGHT };
                let card = parse_hex_rgb(&custom.surface).unwrap_or(ref_tok.card);
                let text = parse_hex_rgb(&custom.text).unwrap_or(ref_tok.text);
                let custom_accent = parse_hex_rgb(&custom.accent).unwrap_or(ref_tok.blue);
                let mantle = blend_rgb(base, if is_dark { 0x000000 } else { 0xd0d4de }, 0.25);
                custom_tokens = FlavorTokens {
                    is_dark,
                    mantle,
                    base,
                    card,
                    surface0: blend_rgb(card, text, 0.08),
                    surface1: blend_rgb(card, text, 0.16),
                    text,
                    subtext: blend_rgb(text, base, 0.28),
                    muted: blend_rgb(text, base, 0.50),
                    blue: custom_accent,
                    mauve: custom_accent,
                    lavender: custom_accent,
                    green: ref_tok.green,
                    amber: ref_tok.amber,
                    red: ref_tok.red,
                    on_accent: if luma(custom_accent) < 0.55 { 0xffffff } else { 0x050507 },
                };
                (&custom_tokens, custom_accent)
            }
        };

        let (sidebar_a, main_a, card_a, surf0_a, modal_a) = match (backdrop, t.is_dark) {
            (BackdropMode::FrostedGlass, true) => (0.78, 0.82, 0.76, 0.80, 0.90),
            (BackdropMode::FrostedGlass, false) => (0.74, 0.80, 0.76, 0.78, 0.90),
            // About halfway between Frosted and Solid in what shows through, judged over a busy
            // wallpaper with real blur: at 0.91/0.94/0.92 it looked Solid.
            (BackdropMode::Subtle, true) => (0.86, 0.89, 0.86, 0.87, 0.96),
            (BackdropMode::Subtle, false) => (0.86, 0.90, 0.88, 0.88, 0.96),
            (BackdropMode::Solid, _) => (1.0, 1.0, 1.0, 1.0, 1.0),
        };

        // A sheet, a dialog, the palette and a menu are opaque on Linux and macOS: nothing blurs
        // inside the window there, so at 0.90 the page under a sheet read through its rows.
        let modal_a = if cfg!(any(target_os = "linux", target_os = "macos")) { 1.0 } else { modal_a };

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
            // Dark's is the 0x050507cc the Activity Log was drawn with.
            well_bg: with_alpha(t.mantle, 0.8),
            text: with_alpha(t.text, 1.0),
            subtext: with_alpha(t.subtext, 1.0),
            muted: with_alpha(t.muted, 1.0),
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
                if t.is_dark { 0x040406 } else { 0x1e2030 },
                if t.is_dark { 0.58 } else { 0.36 },
            ),
            hover_bg: with_alpha(hover_rgb, hover_a),
        }
    }
}

/// The family fixed-width text is drawn in (a command to copy, a recipe's script), resolved once. On
/// Linux it is the desktop's own choice, GNOME's `monospace-font-name`, as fontconfig finds it here,
/// and fontconfig's monospace when that setting names nothing installed. GPUI takes no generic
/// family name, so "monospace" itself would draw in the usual face.
pub fn monospace_family() -> &'static str {
    static FAMILY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FAMILY.get_or_init(resolve_monospace)
}

#[cfg(target_os = "linux")]
fn resolve_monospace() -> String {
    use std::process::Command;
    let output = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output().ok().filter(|out| out.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    // 'SF Mono 11': the name without its quotes and its size.
    let chosen = output("gsettings", &["get", "org.gnome.desktop.interface", "monospace-font-name"])
        .map(|line| {
            let name = line.trim_matches('\'');
            name.rsplit_once(' ')
                .filter(|(_, size)| size.parse::<f32>().is_ok())
                .map_or(name, |(name, _)| name)
                .to_owned()
        })
        .filter(|name| !name.is_empty() && !name.contains(','));
    let pattern = chosen.map_or_else(|| "monospace".to_owned(), |name| format!("{name},monospace"));
    output("fc-match", &["-f", "%{family[0]}", &pattern])
        .filter(|family| !family.is_empty())
        .unwrap_or_else(|| "monospace".to_owned())
}

#[cfg(target_os = "macos")]
fn resolve_monospace() -> String {
    "SF Mono".to_owned()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resolve_monospace() -> String {
    "Consolas".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flavor_ids_and_hex_parse() {
        assert_eq!(ThemeFlavor::from_id("system"), Some(ThemeFlavor::System));
        assert_eq!(ThemeFlavor::from_id("dark"), Some(ThemeFlavor::Dark));
        assert_eq!(ThemeFlavor::from_id("espresso"), Some(ThemeFlavor::Dark));
        assert_eq!(ThemeFlavor::from_id("light"), Some(ThemeFlavor::Light));
        assert_eq!(ThemeFlavor::from_id("latte"), Some(ThemeFlavor::Light));
        assert_eq!(ThemeFlavor::from_id("custom"), Some(ThemeFlavor::Custom));
        assert_eq!(ThemeFlavor::from_id("unknown"), None);
        assert_eq!(AccentColor::Blue.label(), "Blue");
        assert_eq!(BackdropMode::FrostedGlass.label(), "Frosted Glass");
        assert_eq!(parse_hex_rgb("#89b4fa"), Some(0x89b4fa));
        assert_eq!(parse_hex_rgb("112233"), Some(0x112233));
        assert_eq!(parse_hex_rgb("#123"), None);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn system_flavor_follows_os_appearance() {
        assert_eq!(resolve_flavor(ThemeFlavor::System, WindowAppearance::Light), ThemeFlavor::Light);
        assert_eq!(resolve_flavor(ThemeFlavor::System, WindowAppearance::VibrantDark), ThemeFlavor::Dark);
        assert_eq!(resolve_flavor(ThemeFlavor::Custom, WindowAppearance::Light), ThemeFlavor::Custom);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn sheets_are_opaque_over_a_see_through_window_on_linux() {
        for backdrop in [BackdropMode::FrostedGlass, BackdropMode::Subtle] {
            for flavor in [ThemeFlavor::Dark, ThemeFlavor::Light] {
                let p = Palette::build(
                    flavor,
                    AccentColor::Blue,
                    backdrop,
                    &CustomThemeColors::default(),
                    WindowAppearance::Dark,
                );
                assert_eq!(p.modal_bg.a, 1.0);
                assert!(p.card_bg.a < 1.0);
            }
        }
    }

    #[test]
    fn frosted_dark_maintains_legible_opacity() {
        let custom = CustomThemeColors::default();
        let p = Palette::build(
            ThemeFlavor::Dark,
            AccentColor::Blue,
            BackdropMode::FrostedGlass,
            &custom,
            WindowAppearance::Dark,
        );
        assert!(p.is_dark);
        assert!(p.sidebar_bg.a >= 0.75);
        assert!(p.main_bg.a >= 0.80);

        let solid = Palette::build(
            ThemeFlavor::Light,
            AccentColor::Mauve,
            BackdropMode::Solid,
            &custom,
            WindowAppearance::Light,
        );
        assert!(!solid.is_dark);
        assert_eq!(solid.main_bg.a, 1.0);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn custom_theme_parses_hex_and_infers_dark_or_light() {
        assert_eq!(parse_hex_rgb("#89b4fa"), Some(0x89b4fa));
        assert_eq!(parse_hex_rgb("112233"), Some(0x112233));
        assert_eq!(parse_hex_rgb("#123"), None);

        let light_custom = CustomThemeColors {
            bg: "#fafafa".into(),
            surface: "#ffffff".into(),
            text: "#111111".into(),
            accent: "#ff5500".into(),
        };
        let p = Palette::build(
            ThemeFlavor::Custom,
            AccentColor::Blue,
            BackdropMode::Solid,
            &light_custom,
            WindowAppearance::Dark,
        );
        assert!(!p.is_dark);
        assert_eq!(p.accent, with_alpha(0xff5500, 1.0));
    }
}
