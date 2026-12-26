//! Which windows are taken, and as what, by their styles alone.

use super::super::native::{WS_CAPTION, WS_EX_TOOLWINDOW, WS_POPUP};
use super::super::scan::{tool_window_role, window_role};

#[test]
fn a_settings_window_kept_off_the_task_bar_is_a_window() {
    for style in [WS_CAPTION, WS_CAPTION | WS_POPUP] {
        assert_eq!(tool_window_role(style, WS_EX_TOOLWINDOW, false, false), (false, false));
        assert_eq!(window_role(style, WS_EX_TOOLWINDOW, false, false, false), (false, false));
    }
}

#[test]
fn an_unowned_tool_window_without_a_title_bar_is_a_drop_down_or_nothing() {
    assert_eq!(tool_window_role(WS_POPUP, WS_EX_TOOLWINDOW, false, false), (false, true));
    assert_eq!(tool_window_role(0, WS_EX_TOOLWINDOW, false, false), (true, false));
    // one with an owner, one of a known popup class, and a plain window
    assert_eq!(tool_window_role(WS_POPUP, WS_EX_TOOLWINDOW, false, true), (false, false));
    assert_eq!(tool_window_role(WS_POPUP, WS_EX_TOOLWINDOW, true, false), (false, false));
    assert_eq!(tool_window_role(WS_POPUP, 0, false, false), (false, false));
}
