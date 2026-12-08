//! Interactive state for the floating pill bar, More menu, Force Off modal, toasts, and HUD.

use guesthouse_app_core::screen::monitors::Monitor;
use guesthouse_basics::screen_bar::{Bar, Hit, Layout, Rect, Situation};
use std::time::{Duration, Instant};

const TOAST_DURATION: Duration = Duration::from_secs(6);
const PROBLEM_DURATION: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    FullscreenOn(usize),
    ToggleOverlay,
    ToggleBarHides,
    Settings,
    Report,
    ShutDown,
    ForceOff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub checked: Option<bool>,
    pub enabled: bool,
    pub action: MenuAction,
    pub separator_before: bool,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub expires: Instant,
}

pub struct BarState {
    pub bar: Bar,
    pub machine_name: String,
    pub hint: String,
    pub kept: bool,
    pub fullscreen: bool,
    pub has_picture: bool,
    pub captured: bool,
    pub overlay_on: bool,
    pub allow_shut_down: bool,
    pub menu_open: bool,
    pub confirm_force_off: bool,
    pub hovered: Option<Hit>,
    pub hovered_menu: Option<usize>,
    pub hovered_confirm: Option<bool>,
    pub buttons: Vec<Hit>,
    pub layout: Layout,
    pub menu_rect: Rect,
    pub menu_items: Vec<MenuItem>,
    pub toast: Option<Toast>,
    pub overlay_text: String,
    pub remote_notice: Option<String>,
}

impl BarState {
    pub fn new(machine_name: String, overlay_on: bool, bar_hides: bool, buttons: Vec<Hit>) -> Self {
        Self {
            bar: Bar::default(),
            machine_name,
            hint: String::new(),
            kept: !bar_hides,
            fullscreen: false,
            has_picture: false,
            captured: false,
            overlay_on,
            allow_shut_down: true,
            menu_open: false,
            confirm_force_off: false,
            hovered: None,
            hovered_menu: None,
            hovered_confirm: None,
            buttons,
            layout: Layout::default(),
            menu_rect: Rect::default(),
            menu_items: Vec::new(),
            toast: None,
            overlay_text: String::new(),
            remote_notice: None,
        }
    }

    pub fn situation(&self) -> Situation {
        Situation {
            kept: self.kept,
            fullscreen: self.fullscreen,
            has_picture: self.has_picture,
            menu_open: self.menu_open,
        }
    }

    pub fn bar_shown(&self) -> bool {
        self.bar.shown(self.situation())
    }

    pub fn any_overlay_visible(&self) -> bool {
        self.bar_shown()
            || self.menu_open
            || self.confirm_force_off
            || self.toast.is_some()
            || self.overlay_on
            || !self.has_picture
            || self.remote_notice.is_some()
    }

    pub fn show_toast(&mut self, text: String, is_problem: bool, now: Instant) {
        let dur = if is_problem { PROBLEM_DURATION } else { TOAST_DURATION };
        self.toast = Some(Toast { text, expires: now + dur });
    }

    pub fn expire_toast(&mut self, now: Instant) -> bool {
        if self.toast.as_ref().is_some_and(|t| now >= t.expires) {
            self.toast = None;
            true
        } else {
            false
        }
    }

    pub fn rebuild_menu(&mut self, monitors: &[Monitor]) {
        let mut items = Vec::new();
        for (i, m) in monitors.iter().enumerate() {
            let rate = m.hz().map(|hz| format!(" ({hz} Hz)")).unwrap_or_default();
            let label = if m.connector.is_empty() {
                format!("Fullscreen on Monitor {}{rate}", i + 1)
            } else {
                format!("Fullscreen on {}{rate}", m.connector)
            };
            items.push(MenuItem {
                label,
                checked: None,
                enabled: true,
                action: MenuAction::FullscreenOn(i),
                separator_before: false,
            });
        }
        items.push(MenuItem {
            label: "Performance Overlay".into(),
            checked: Some(self.overlay_on),
            enabled: true,
            action: MenuAction::ToggleOverlay,
            separator_before: !monitors.is_empty(),
        });
        items.push(MenuItem {
            label: "Hide the Bar".into(),
            checked: Some(!self.kept),
            enabled: true,
            action: MenuAction::ToggleBarHides,
            separator_before: false,
        });
        items.push(MenuItem {
            label: "Settings".into(),
            checked: None,
            enabled: true,
            action: MenuAction::Settings,
            separator_before: true,
        });
        items.push(MenuItem {
            label: "Send Report...".into(),
            checked: None,
            enabled: true,
            action: MenuAction::Report,
            separator_before: false,
        });
        items.push(MenuItem {
            label: "Shut Down".into(),
            checked: None,
            enabled: self.allow_shut_down,
            action: MenuAction::ShutDown,
            separator_before: true,
        });
        items.push(MenuItem {
            label: "Force Off".into(),
            checked: None,
            enabled: true,
            action: MenuAction::ForceOff,
            separator_before: false,
        });
        self.menu_items = items;
    }

    /// Hit-tests the open More menu at `(x, y)` in logical pixels.
    pub fn hit_menu(&self, x: f32, y: f32) -> Option<usize> {
        if !self.menu_open || !self.menu_rect.contains(x, y) {
            return None;
        }
        let mut cur_y = self.menu_rect.top + 6.0;
        for (i, item) in self.menu_items.iter().enumerate() {
            if item.separator_before {
                cur_y += 9.0;
            }
            let h = 30.0;
            if y >= cur_y && y < cur_y + h {
                return item.enabled.then_some(i);
            }
            cur_y += h;
        }
        None
    }

    /// Hit-tests the Force Off confirmation modal: `Some(true)` = Confirm, `Some(false)` = Cancel.
    pub fn hit_confirm(&self, x: f32, y: f32, win_w: f32, win_h: f32) -> Option<bool> {
        if !self.confirm_force_off {
            return None;
        }
        let (cancel, confirm) = confirm_buttons(win_w, win_h);
        if confirm.contains(x, y) {
            Some(true)
        } else if cancel.contains(x, y) {
            Some(false)
        } else {
            None
        }
    }
}

pub fn confirm_box(win_w: f32, win_h: f32) -> Rect {
    let w = 360.0_f32.min(win_w - 32.0).max(200.0);
    let h = 152.0;
    let left = ((win_w - w) * 0.5).round();
    let top = ((win_h - h) * 0.5).round();
    Rect { left, top, right: left + w, bottom: top + h }
}

pub fn confirm_buttons(win_w: f32, win_h: f32) -> (Rect, Rect) {
    let b = confirm_box(win_w, win_h);
    let btn_w = 104.0;
    let btn_h = 34.0;
    let bottom = b.bottom - 16.0;
    let top = bottom - btn_h;
    let confirm = Rect { left: b.right - 16.0 - btn_w, top, right: b.right - 16.0, bottom };
    let cancel = Rect { left: confirm.left - 10.0 - btn_w, top, right: confirm.left - 10.0, bottom };
    (cancel, confirm)
}
