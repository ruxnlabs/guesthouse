//! The install window itself, opened as the app's own is (`guesthouse_ui::run_window`) and at the
//! Windows installer's size: the window draws its frame, its buttons follow the desktop's layout, and
//! the System theme follows the desktop's light or dark.

use super::view::InstallView;
use super::{APPIMAGE_FONTS, Start};
use gpui::{
    App, AppContext, Size, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
    font, px,
};
use guesthouse_app_core::log::write_log;
use guesthouse_ui::setup::watch_button_layout;
use guesthouse_ui::window_buttons::ButtonLayout;
use guesthouse_ui::window_placement;
use std::borrow::Cow;
use std::fs;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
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
    gpui_platform::application().run(move |cx| {
        if !fonts_here(&start.payload, cx) {
            eprintln!("guesthouse: no font to draw the install window with, so it's a terminal's");
            let _ = write_log(&start.context, "installer: no font here, a terminal instead");
            no_window.store(super::IN_A_TERMINAL, Ordering::SeqCst);
            cx.quit();
            return;
        }
        let (display_id, bounds) =
            window_placement::centered_window_bounds(Size::new(px(WIDTH), px(HEIGHT)), cx);
        let background = guesthouse_ui::theme::window_background(start.look.backdrop);
        let opening = cx.open_window(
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
            move |window, cx| {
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
        // GPUI opens the window in a task of its own: whether one opened is known when that ends.
        cx.spawn(async move |cx| {
            if opening.await.is_err() {
                no_window.store(super::IN_A_TERMINAL, Ordering::SeqCst);
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
    exit.load(Ordering::SeqCst)
}

/// The AppImage's own fonts are added to the PC's, and whether text can be drawn now. GPUI finds the
/// PC's fonts through fontconfig's configuration, and with none (a PC with no fontconfig-config) it has
/// no font at all and panics at the first text. With the AppImage's there is always one.
fn fonts_here(payload: &Path, cx: &mut App) -> bool {
    let carried: Vec<Cow<'static, [u8]>> = payload
        .parent()
        .and_then(|folder| fs::read_dir(folder.join(APPIMAGE_FONTS)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| fs::read(entry.ok()?.path()).ok())
        .map(Cow::Owned)
        .collect();
    if !carried.is_empty() {
        let _ = cx.text_system().add_fonts(carried);
    }
    let text = cx.text_system().clone();
    let system_font = font(".SystemUIFont");
    // GPUI only says by panicking, so the hook that prints and logs a panic is left out of the ask.
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let found = panic::catch_unwind(AssertUnwindSafe(|| text.resolve_font(&system_font))).is_ok();
    panic::set_hook(hook);
    found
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
