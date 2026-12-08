//! The install window itself, opened as the app's own is (`guesthouse_ui::run_window`) and at the
//! Windows installer's size: the window draws its frame, its buttons follow the desktop's layout, and
//! the System theme follows the desktop's light or dark.

use super::Start;
use super::view::InstallView;
use gpui::{
    AppContext, Application, Size, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions, px,
};
use guesthouse_ui::setup::watch_button_layout;
use guesthouse_ui::window_buttons::ButtonLayout;
use guesthouse_ui::window_placement;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// The Windows installer's.
pub(super) const TITLE: &str = "Guesthouse setup";
const WIDTH: f32 = 720.0;
const HEIGHT: f32 = 680.0;
const MIN_WIDTH: f32 = 560.0;
const MIN_HEIGHT: f32 = 520.0;
/// The app's id, which the desktop file and the icon are named by.
const APP_ID: &str = "io.github.xnixy.Guesthouse";

/// Runs the window until it closes, and says what to exit with.
pub fn run(start: Start) -> u8 {
    let exit = Arc::new(AtomicU8::new(0));
    let leaving = exit.clone();
    let no_window = exit.clone();
    Application::new().run(move |cx| {
        let (display_id, bounds) =
            window_placement::centered_window_bounds(Size::new(px(WIDTH), px(HEIGHT)), cx);
        let background = start.look.backdrop.window_background();
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(TITLE.into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                window_background: background,
                display_id,
                window_min_size: Some(Size::new(px(MIN_WIDTH), px(MIN_HEIGHT))),
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some(APP_ID.into()),
                ..Default::default()
            },
            |window, cx| {
                window.set_window_title(TITLE);
                window_placement::place_window_centered_on_cursor_monitor(window, WIDTH, HEIGHT);
                let view = cx.new(|cx| InstallView::new(start, leaving, cx));
                let asked = view.clone();
                window
                    .on_window_should_close(cx, move |_, cx| asked.update(cx, |view, cx| view.may_close(cx)));
                view.update(cx, |_, cx| {
                    cx.observe_window_appearance(window, |_, window, _| window.refresh()).detach();
                });
                follow_button_layout(&view, cx);
                view
            },
        );
        if opened.is_err() {
            no_window.store(super::IN_A_TERMINAL, Ordering::SeqCst);
            cx.quit();
            return;
        }
        cx.activate(true);
    });
    exit.load(Ordering::SeqCst)
}

/// The desktop's button layout from the Settings portal, and its changes; with no answer within a
/// second, minimize, maximize and close on the right, as the app's window does.
fn follow_button_layout(view: &gpui::Entity<InstallView>, cx: &mut gpui::App) {
    view.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| {
            watch_button_layout(|layout| {
                let _ = this.update(cx, |view, cx| {
                    view.buttons = Some(ButtonLayout::parse(&layout));
                    cx.notify();
                });
            })
            .await;
        })
        .detach();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = this.update(cx, |view, cx| {
                if view.buttons.is_none() {
                    view.buttons = Some(ButtonLayout::default());
                    cx.notify();
                }
            });
        })
        .detach();
    });
}
