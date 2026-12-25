// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Desktop viewer input ergonomics: modifier remapping (`Cmd -> Ctrl`, `Right Cmd -> AltGr`,
//! PC keyboard bottom-row preset) and scroll direction / speed scaling.

/// Shared `NSUserDefaults` key for mapping Command to Control in Windows/Linux guests.
pub const INPUT_CMD_SENDS_CTRL_KEY: &str = "inputCmdSendsCtrl";
/// Shared `NSUserDefaults` key for mapping Right Command to AltGr (Right Alt).
pub const INPUT_RIGHT_CMD_ALTGR_KEY: &str = "inputRightCmdAltGr";
/// Shared `NSUserDefaults` key for the PC keyboard bottom-row layout preset.
pub const INPUT_PC_KEYBOARD_KEY: &str = "inputPcKeyboard";
/// Shared `NSUserDefaults` key for macOS natural scrolling (`true` keeps host direction, `false` inverts).
pub const INPUT_NATURAL_SCROLL_KEY: &str = "inputNaturalScroll";
/// Shared `NSUserDefaults` key for scroll speed percentage (`25..=400`, `100` = 1.0x).
pub const INPUT_SCROLL_SPEED_PCT_KEY: &str = "inputScrollSpeedPct";

pub const DEFAULT_SCROLL_SPEED_PCT: i32 = 100;
pub const MIN_SCROLL_SPEED_PCT: i32 = 25;
pub const MAX_SCROLL_SPEED_PCT: i32 = 400;
pub const SCROLL_SPEED_PRESETS: [i32; 6] = [50, 75, 100, 150, 200, 300];

// macOS virtual keycodes (`kVK_*`) for bottom-row modifiers (matching `crate::keys`).
pub const KVK_LEFT_COMMAND: u16 = 0x37;
pub const KVK_RIGHT_COMMAND: u16 = 0x36;
pub const KVK_LEFT_OPTION: u16 = 0x3A;
pub const KVK_RIGHT_OPTION: u16 = 0x3D;
pub const KVK_LEFT_CONTROL: u16 = 0x3B;
pub const KVK_RIGHT_CONTROL: u16 = 0x3E;

/// Viewer-side keyboard and scroll ergonomics applied to Windows and Linux guests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputSettings {
    /// Send Left/Right Command as Left/Right Control (ignored when `pc_keyboard` is on).
    pub cmd_sends_ctrl: bool,
    /// Send Right Command as Right Alt (AltGr), overriding `cmd_sends_ctrl` on Right Command.
    pub right_cmd_altgr: bool,
    /// Map the bottom row to match a PC keyboard in the same physical positions:
    /// Control -> Ctrl, Left Option -> Win, Left Command -> Left Alt,
    /// Right Command -> AltGr (Right Alt), Right Option -> Right Ctrl.
    pub pc_keyboard: bool,
    /// Keep macOS natural scroll direction when `true`, or invert for traditional PC scrolling.
    pub natural_scroll: bool,
    /// Scroll speed multiplier as a percentage (`25..=400`, `100` = 1.0x).
    pub scroll_speed_pct: i32,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            cmd_sends_ctrl: false,
            right_cmd_altgr: false,
            pc_keyboard: false,
            natural_scroll: true,
            scroll_speed_pct: DEFAULT_SCROLL_SPEED_PCT,
        }
    }
}

impl InputSettings {
    /// Clamps a stored scroll speed percentage into `[25, 400]`, falling back to `100` for non-positive values.
    pub const fn clamp_scroll_speed_pct(pct: i32) -> i32 {
        if pct <= 0 {
            DEFAULT_SCROLL_SPEED_PCT
        } else if pct < MIN_SCROLL_SPEED_PCT {
            MIN_SCROLL_SPEED_PCT
        } else if pct > MAX_SCROLL_SPEED_PCT {
            MAX_SCROLL_SPEED_PCT
        } else {
            pct
        }
    }

    /// Nearest preset index in [`SCROLL_SPEED_PRESETS`] for UI selection chips.
    pub fn scroll_preset_index(pct: i32) -> usize {
        let clamped = Self::clamp_scroll_speed_pct(pct);
        SCROLL_SPEED_PRESETS
            .iter()
            .enumerate()
            .min_by_key(|&(_, &p)| (p - clamped).abs())
            .map_or(2, |(i, _)| i)
    }

    /// Scroll multiplier (`0.25..=4.0`).
    pub fn scroll_factor(&self) -> f64 {
        f64::from(Self::clamp_scroll_speed_pct(self.scroll_speed_pct)) / 100.0
    }

    /// True when Right Command should be sent as AltGr (Right Alt) for this guest.
    pub const fn right_cmd_is_altgr(&self, guest_is_macos: bool) -> bool {
        !guest_is_macos && (self.pc_keyboard || self.right_cmd_altgr)
    }

    /// True when a Command key (`0x37` or `0x36`) is actively remapped for this guest and should
    /// reach the guest even if `shortcutsOnFocus` is disabled.
    pub const fn remaps_command_key(&self, mac_code: u16, guest_is_macos: bool) -> bool {
        if guest_is_macos {
            return false;
        }
        match mac_code {
            KVK_LEFT_COMMAND => self.pc_keyboard || self.cmd_sends_ctrl,
            KVK_RIGHT_COMMAND => self.pc_keyboard || self.right_cmd_altgr || self.cmd_sends_ctrl,
            _ => false,
        }
    }

    /// True when Command-modified key equivalents should be forwarded to the guest because
    /// Command is remapped to Control or Alt.
    pub const fn forwards_command_equivalents(&self, guest_is_macos: bool) -> bool {
        !guest_is_macos && (self.pc_keyboard || self.cmd_sends_ctrl)
    }

    /// Maps a macOS virtual keycode (`kVK_*`) according to the active desktop viewer ergonomics.
    /// macOS guests always receive keys unchanged.
    pub const fn map_key(&self, mac_code: u16, guest_is_macos: bool) -> u16 {
        if guest_is_macos {
            return mac_code;
        }
        if self.pc_keyboard {
            return match mac_code {
                KVK_LEFT_COMMAND => KVK_LEFT_OPTION,
                KVK_RIGHT_COMMAND => KVK_RIGHT_OPTION,
                KVK_LEFT_OPTION => KVK_LEFT_COMMAND,
                KVK_RIGHT_OPTION => KVK_RIGHT_CONTROL,
                _ => mac_code,
            };
        }
        match mac_code {
            KVK_RIGHT_COMMAND if self.right_cmd_altgr => KVK_RIGHT_OPTION,
            KVK_LEFT_COMMAND if self.cmd_sends_ctrl => KVK_LEFT_CONTROL,
            KVK_RIGHT_COMMAND if self.cmd_sends_ctrl => KVK_RIGHT_CONTROL,
            _ => mac_code,
        }
    }

    /// Applies natural-scroll inversion and scroll speed scaling to a scroll delta.
    pub fn transform_scroll(&self, dx: f64, dy: f64) -> (f64, f64) {
        let sign = if self.natural_scroll { 1.0 } else { -1.0 };
        let scale = sign * self.scroll_factor();
        let tx = if dx.is_finite() { dx * scale } else { 0.0 };
        let ty = if dy.is_finite() { dy * scale } else { 0.0 };
        (tx, ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_preserve_keys_and_scroll_unchanged() {
        let s = InputSettings::default();
        for code in [
            KVK_LEFT_COMMAND,
            KVK_RIGHT_COMMAND,
            KVK_LEFT_OPTION,
            KVK_RIGHT_OPTION,
            KVK_LEFT_CONTROL,
            KVK_RIGHT_CONTROL,
            0x00,
        ] {
            assert_eq!(s.map_key(code, false), code);
        }
        assert_eq!(s.transform_scroll(4.0, -12.0), (4.0, -12.0));
        assert!(!s.forwards_command_equivalents(false));
    }

    #[test]
    fn cmd_to_ctrl_and_right_cmd_altgr_precedence() {
        let cmd_ctrl = InputSettings { cmd_sends_ctrl: true, ..Default::default() };
        assert_eq!(cmd_ctrl.map_key(KVK_LEFT_COMMAND, false), KVK_LEFT_CONTROL);
        assert_eq!(cmd_ctrl.map_key(KVK_RIGHT_COMMAND, false), KVK_RIGHT_CONTROL);
        assert_eq!(cmd_ctrl.map_key(KVK_LEFT_OPTION, false), KVK_LEFT_OPTION);
        assert!(cmd_ctrl.forwards_command_equivalents(false));
        assert!(cmd_ctrl.remaps_command_key(KVK_LEFT_COMMAND, false));
        assert!(cmd_ctrl.remaps_command_key(KVK_RIGHT_COMMAND, false));

        // Right Cmd -> AltGr takes precedence over Cmd -> Ctrl on Right Command.
        let both = InputSettings { cmd_sends_ctrl: true, right_cmd_altgr: true, ..Default::default() };
        assert_eq!(both.map_key(KVK_LEFT_COMMAND, false), KVK_LEFT_CONTROL);
        assert_eq!(both.map_key(KVK_RIGHT_COMMAND, false), KVK_RIGHT_OPTION);
        assert!(both.right_cmd_is_altgr(false));

        // AltGr alone only remaps Right Command.
        let altgr = InputSettings { right_cmd_altgr: true, ..Default::default() };
        assert_eq!(altgr.map_key(KVK_LEFT_COMMAND, false), KVK_LEFT_COMMAND);
        assert_eq!(altgr.map_key(KVK_RIGHT_COMMAND, false), KVK_RIGHT_OPTION);
        assert!(!altgr.remaps_command_key(KVK_LEFT_COMMAND, false));
        assert!(altgr.remaps_command_key(KVK_RIGHT_COMMAND, false));
        assert!(!altgr.forwards_command_equivalents(false));
    }

    #[test]
    fn pc_keyboard_preset_maps_bottom_row_and_ignores_macos_guests() {
        let pc = InputSettings { pc_keyboard: true, cmd_sends_ctrl: true, ..Default::default() };
        assert_eq!(pc.map_key(KVK_LEFT_CONTROL, false), KVK_LEFT_CONTROL);
        assert_eq!(pc.map_key(KVK_LEFT_OPTION, false), KVK_LEFT_COMMAND);
        assert_eq!(pc.map_key(KVK_LEFT_COMMAND, false), KVK_LEFT_OPTION);
        assert_eq!(pc.map_key(KVK_RIGHT_COMMAND, false), KVK_RIGHT_OPTION);
        assert_eq!(pc.map_key(KVK_RIGHT_OPTION, false), KVK_RIGHT_CONTROL);
        assert_eq!(pc.map_key(0x00, false), 0x00);
        assert!(pc.right_cmd_is_altgr(false));

        // macOS guests receive keys unmodified.
        for code in [KVK_LEFT_COMMAND, KVK_RIGHT_COMMAND, KVK_LEFT_OPTION, KVK_RIGHT_OPTION] {
            assert_eq!(pc.map_key(code, true), code);
        }
        assert!(!pc.right_cmd_is_altgr(true));
        assert!(!pc.forwards_command_equivalents(true));
    }

    #[test]
    fn scroll_inversion_and_speed_multiplier_clamp_cleanly() {
        let inverted_fast =
            InputSettings { natural_scroll: false, scroll_speed_pct: 200, ..Default::default() };
        assert_eq!(inverted_fast.transform_scroll(3.0, -5.0), (-6.0, 10.0));

        let slow = InputSettings { natural_scroll: true, scroll_speed_pct: 10, ..Default::default() };
        assert_eq!(slow.scroll_factor(), 0.25);
        assert_eq!(slow.transform_scroll(8.0, 4.0), (2.0, 1.0));

        let capped = InputSettings { natural_scroll: true, scroll_speed_pct: 999, ..Default::default() };
        assert_eq!(capped.scroll_factor(), 4.0);
        assert_eq!(capped.transform_scroll(f64::NAN, 2.0), (0.0, 8.0));

        assert_eq!(InputSettings::clamp_scroll_speed_pct(0), 100);
        assert_eq!(InputSettings::clamp_scroll_speed_pct(-50), 100);
        assert_eq!(InputSettings::scroll_preset_index(100), 2);
        assert_eq!(InputSettings::scroll_preset_index(140), 3);
    }
}
