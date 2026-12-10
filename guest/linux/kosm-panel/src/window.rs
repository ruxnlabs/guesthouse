//! The window itself, opened as the app's install window is: it draws its own frame, its buttons
//! follow the desktop's layout, and its colours follow the desktop's light or dark. A guest has no
//! Guesthouse preferences, so the look is the app's before anyone chose: the System theme, and
//! Frosted Glass where the desktop blurs behind windows.

use crate::guest::Seen;
use crate::view::Panel;
use gpui::{
    App, AppContext, Size, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
    font, px,
};
use guesthouse_ui::BackdropMode;
use guesthouse_ui::setup::watch_button_layout;
use guesthouse_ui::theme::BackdropWindow;
use guesthouse_ui::window_buttons::ButtonLayout;
use guesthouse_ui::window_placement;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TITLE: &str = "Kosmodrom";
/// The desktop file's name, so the desktop shows its icon for the window.
const APP_ID: &str = "com.ruxn.guesthouse.KosmPanel";
const WIDTH: f32 = 720.0;
const HEIGHT: f32 = 640.0;
const MIN_WIDTH: f32 = 600.0;
const MIN_HEIGHT: f32 = 420.0;

/// Runs the window until it closes. `Err` says why none opened.
pub fn run(seen: Seen) -> Result<(), String> {
    let failed = Arc::new(Mutex::new(None));
    let no_window = failed.clone();
    gpui_platform::application().run(move |cx| {
        let fail = move |why: &str, cx: &mut App| {
            *no_window.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.to_owned());
            cx.quit();
        };
        if !font_here(cx) {
            fail("no font to draw it with", cx);
            return;
        }
        let backdrop =
            if guesthouse_ui::blur_offered() { BackdropMode::FrostedGlass } else { BackdropMode::Solid };
        let (display_id, bounds) =
            window_placement::centered_window_bounds(Size::new(px(WIDTH), px(HEIGHT)), cx);
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(TITLE.into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                window_background: backdrop.window_background(),
                display_id,
                window_min_size: Some(Size::new(px(MIN_WIDTH), px(MIN_HEIGHT))),
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some(APP_ID.into()),
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title(TITLE);
                let view = cx.new(|cx| Panel::new(seen, backdrop, cx));
                view.update(cx, |_, cx| {
                    cx.observe_window_appearance(window, |_, window, _| window.refresh()).detach();
                });
                follow_button_layout(&view, cx);
                view
            },
        );
        // GPUI opens the window in a task of its own: why none opened is known when that ends.
        cx.spawn(async move |cx| {
            if let Err(why) = opening.await {
                cx.update(|cx| fail(&format!("{why:#}"), cx));
            }
        })
        .detach();
        // The program ends with its window, however it was closed.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    match failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Whether text can be drawn. GPUI finds the fonts through fontconfig, and with none it panics at
/// the first text; it only says by panicking, so the hook that prints a panic is left out of the ask.
fn font_here(cx: &mut App) -> bool {
    let text = cx.text_system().clone();
    let system_font = font(".SystemUIFont");
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let found = panic::catch_unwind(AssertUnwindSafe(|| text.resolve_font(&system_font))).is_ok();
    panic::set_hook(hook);
    found
}

/// The desktop's button layout from the Settings portal, and its changes; with no answer within a
/// second, minimize, maximize and close on the right, as the app's window does.
fn follow_button_layout(view: &gpui::Entity<Panel>, cx: &mut App) {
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
