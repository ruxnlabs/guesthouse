//! The window, drawn with GPUI in `guesthouse-ui`'s colours, light or dark as Windows is. Four tabs:
//! Overview (a first-run welcome, the verdict with Save report and Copy diagnostics, four tiles for
//! the connection and Guesthouse Tools, Graphics and Sharing side by side, and quick actions along
//! the bottom), Programs on the GPU, Readiness and Timeline. A row that isn't right says what, why
//! and who fixes it (src/verdict.rs); a feature the host has off is grey, with the host's setting.
//! Below 760 px the two cards stack and the tiles go two to a row; the page scrolls.
//!
//! It shows the last facts read and draws again only when new ones come; it never reads them
//! itself. Programs looks every 2 s, only while its tab shows, with one counters' query opened when
//! the tab opens and closed when it closes; Readiness looks once each time it's asked. Closing the
//! window drops it, and its GPU resources with it; the app stays in the tray, whose Open makes a new
//! one. GPUI on Windows runs on with no window until the tray's Quit. Tab and Shift+Tab move between
//! buttons, Enter or Space presses one, and a right-click on a value copies it.
//!
//! Here are its process, its state and what its buttons do; overview and pages draw the tabs, from
//! the small parts in parts.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{
    App, AppContext, Context, InteractiveElement, IntoElement, KeyBinding, ParentElement, QuitMode, Render,
    StatefulInteractiveElement, Styled, Task, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions, actions, div, px,
};
use guesthouse_ui::setup::{self, NoticeKind};
use guesthouse_ui::{AccentColor, BackdropMode, CustomThemeColors, Palette, ThemeFlavor, window_placement};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;

use super::{Command, Shared, act, gather, log, programs, readiness, registry, save, timeline};
use crate::diagnostics;
use crate::facts::Facts;
use crate::programs::Program;
use crate::readiness::Check;
use crate::verdict::Row;

mod overview;
mod pages;
mod parts;

const TITLE: &str = "Guesthouse";
const WIDTH: f32 = 960.0;
const HEIGHT: f32 = 780.0;
/// Narrower than this, the two cards stack and the tiles go two to a row.
const NARROW: f32 = 760.0;
/// How often the Programs tab looks while it shows.
const PROGRAMS_EVERY: Duration = Duration::from_secs(2);
/// The Timeline tab's most entries.
const TIMELINE_SHOWN: usize = 50;
/// The welcome card's value in the app's key, 1 once it was dismissed.
const WELCOMED: &str = "Welcomed";

actions!(guest_app, [FocusNext, FocusPrevious]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Overview,
    Programs,
    Readiness,
    Timeline,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Overview, Tab::Programs, Tab::Readiness, Tab::Timeline];

    fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Programs => "Programs on the GPU",
            Tab::Readiness => "Readiness",
            Tab::Timeline => "Timeline",
        }
    }
}

/// Runs GPUI with the window open, at `at` when a notification asked, until the window closes or the
/// tray asks this process to end. This is the window's own process (`--window`): when it ends, all of
/// GPUI's threads, its GPU device and its fonts end with it, and the tray stays small.
pub fn run(shared: Arc<Shared>, mut commands: UnboundedReceiver<Command>, at: Option<Row>) {
    gpui_platform::application().run(move |cx| {
        // Closing the window quits, below, once GPUI is done with it.
        cx.set_quit_mode(QuitMode::Explicit);
        cx.bind_keys([
            KeyBinding::new("tab", FocusNext, None),
            KeyBinding::new("shift-tab", FocusPrevious, None),
        ]);
        let current: Rc<RefCell<Option<WindowHandle<GuestView>>>> = Rc::new(RefCell::new(None));
        let mut pending = Some(match at {
            Some(row) => Command::OpenAt(row),
            None => Command::Open,
        });
        cx.spawn(async move |cx| {
            loop {
                // Asleep until the tray or a look has something.
                let next = match pending.take() {
                    Some(command) => Some(command),
                    None => commands.next().await,
                };
                let Some(command) = next else { return };
                match command {
                    Command::Open | Command::OpenAt(_) => {
                        let at = match command {
                            Command::OpenAt(row) => Some(row),
                            _ => None,
                        };
                        let shown = current.borrow().is_some_and(|handle| {
                            cx.update(|cx| {
                                handle
                                    .update(cx, |view, window, cx| {
                                        if at.is_some() {
                                            view.at_row = at;
                                            view.show_tab(Tab::Overview, cx);
                                        }
                                        window.activate_window();
                                    })
                                    .is_ok()
                            })
                        });
                        if !shown {
                            let opening = cx.update(|cx| open(cx, Arc::clone(&shared), at));
                            let opened = match opening.await {
                                Ok(handle) => {
                                    log::say("window: opened");
                                    Some(handle)
                                }
                                Err(error) => {
                                    log::say(&format!("window: it couldn't open: {error:#}"));
                                    cx.update(|cx| cx.quit());
                                    return;
                                }
                            };
                            *current.borrow_mut() = opened;
                        }
                    }
                    Command::Looked => {
                        let handle = *current.borrow();
                        if let Some(handle) = handle {
                            let alive = cx
                                .update(|cx| {
                                    handle.update(cx, |view, _, cx| {
                                        view.facts = shared.facts();
                                        cx.notify();
                                    })
                                })
                                .is_ok();
                            if !alive {
                                *current.borrow_mut() = None;
                            }
                        }
                    }
                    Command::Quit => {
                        cx.update(|cx| cx.quit());
                        return;
                    }
                    // The tray's process does the rest itself.
                    _ => {}
                }
            }
        })
        .detach();
    });
}

fn open(cx: &mut App, shared: Arc<Shared>, at: Option<Row>) -> Task<gpui::Result<WindowHandle<GuestView>>> {
    let (display_id, bounds) =
        window_placement::centered_window_bounds(gpui::Size::new(px(WIDTH), px(HEIGHT)), cx);
    shared.set_window_open(true);
    let closing = Arc::clone(&shared);
    let opening = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(TITLE.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_background: guesthouse_ui::theme::window_background(BackdropMode::FrostedGlass),
            display_id,
            window_min_size: Some(gpui::Size::new(px(480.0), px(420.0))),
            ..Default::default()
        },
        move |window, cx| {
            window.set_window_title(TITLE);
            window_placement::place_window_centered_on_cursor_monitor(window, WIDTH, HEIGHT);
            window.on_window_should_close(cx, move |_, cx| {
                // The window goes, and this process with it; the tray's process stays.
                log::say("window: closed");
                closing.set_window_open(false);
                cx.defer(|cx| cx.quit());
                true
            });
            let facts = shared.facts();
            let view = cx.new(|_| GuestView {
                shared,
                facts,
                notice: None,
                saved: None,
                saving: false,
                narrow: false,
                tab: Tab::Overview,
                at_row: at,
                welcomed: registry::app_dword(WELCOMED) == Some(1),
                programs: None,
                programs_at: None,
                programs_failed: false,
                programs_task: None,
                refresh: None,
                checks: None,
                checking: false,
            });
            view.update(cx, |_, cx| {
                cx.observe_window_appearance(window, |_, window, _| window.refresh()).detach();
            });
            window.activate_window();
            view
        },
    );
    cx.activate(true);
    opening
}

/// The window's own state: the facts it draws, what the last button did, and the last report saved.
pub struct GuestView {
    shared: Arc<Shared>,
    facts: Option<Facts>,
    notice: Option<(NoticeKind, String)>,
    saved: Option<PathBuf>,
    saving: bool,
    /// Whether this frame is laid out narrow; set at the start of each render.
    narrow: bool,
    tab: Tab,
    /// The row a notification was about, marked until the window is closed.
    at_row: Option<Row>,
    welcomed: bool,
    /// The Programs tab's last look, when it was, and whether Windows' counters couldn't be read.
    programs: Option<Vec<Program>>,
    programs_at: Option<Instant>,
    programs_failed: bool,
    /// The Programs tab's looking, which holds the counters' query; dropped when the tab hides.
    programs_task: Option<Task<()>>,
    /// Asks that task for a look now.
    refresh: Option<UnboundedSender<()>>,
    checks: Option<Vec<Check>>,
    checking: bool,
}

impl GuestView {
    fn palette(window: &Window) -> Palette {
        Palette::build(
            ThemeFlavor::System,
            AccentColor::Blue,
            BackdropMode::FrostedGlass,
            &CustomThemeColors::default(),
            window.appearance(),
        )
    }

    fn say(&mut self, kind: NoticeKind, text: &str, cx: &mut Context<Self>) {
        self.notice = Some((kind, text.to_owned()));
        self.saved = None;
        cx.notify();
    }

    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let facts = self.facts.clone().unwrap_or_default();
        if act::copy_text(&save::redacted(&diagnostics::text(&facts))) {
            self.say(
                NoticeKind::Info,
                "Diagnostics copied to the clipboard, without this machine's or its people's names.",
                cx,
            );
        } else {
            self.say(NoticeKind::Warning, "The clipboard is busy with another program. Try again.", cx);
        }
    }

    fn save_report(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.saving = true;
        cx.notify();
        let facts = self.facts.clone();
        cx.spawn(async move |view, cx| {
            let saved = cx.background_executor().spawn(async move { save::save(facts.as_ref()) }).await;
            let _ = view.update(cx, |view, cx| {
                view.saving = false;
                match saved {
                    Ok(path) => {
                        log::say("window: report saved");
                        view.notice =
                            Some((NoticeKind::Info, format!("Report saved as {}.", path.display())));
                        view.saved = Some(path);
                    }
                    Err(error) => {
                        log::say(&format!("window: the report wasn't saved: {error}"));
                        view.notice =
                            Some((NoticeKind::Warning, format!("The report wasn't saved: {error}")));
                        view.saved = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_saved(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = &self.saved
            && !act::show_in_folder(path)
        {
            self.say(NoticeKind::Warning, "Explorer couldn't show the report.", cx);
        }
    }

    fn restart_service(&mut self, window: &Window, cx: &mut Context<Self>) {
        if act::restart_service(hwnd(window)) {
            self.say(NoticeKind::Info, "Restarting the Guesthouse service.", cx);
            self.shared.look_now();
        } else {
            self.say(NoticeKind::Warning, "The service wasn't restarted.", cx);
        }
    }

    fn open_share(&mut self, cx: &mut Context<Self>) {
        let Some(drive) = self.facts.as_ref().and_then(Facts::share_drive) else { return };
        if !act::open_folder(drive) {
            self.say(NoticeKind::Warning, &format!("Explorer couldn't open {drive}."), cx);
        }
    }

    fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            // Leaving Programs closes its query; nothing looks for a tab that isn't showing.
            self.programs_task = None;
            self.refresh = None;
            match tab {
                Tab::Programs => self.watch_programs(cx),
                Tab::Readiness if self.checks.is_none() => self.check_readiness(cx),
                _ => {}
            }
        }
        cx.notify();
    }

    /// Looks at programs now and every 2 s after, until the task is dropped.
    fn watch_programs(&mut self, cx: &mut Context<Self>) {
        let (asks, mut asked) = unbounded::<()>();
        self.refresh = Some(asks);
        self.programs_task = Some(cx.spawn(async move |view, cx| {
            let Some(mut gpu) = cx.background_executor().spawn(async { programs::Gpu::open() }).await else {
                let _ = view.update(cx, |view, cx| {
                    view.programs_failed = true;
                    cx.notify();
                });
                return;
            };
            loop {
                let (back, found) = cx
                    .background_executor()
                    .spawn(async move {
                        let found = gpu.look();
                        (gpu, found)
                    })
                    .await;
                gpu = back;
                let shown = view.update(cx, |view, cx| {
                    view.programs = Some(found);
                    view.programs_at = Some(Instant::now());
                    view.programs_failed = false;
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
                let timer = cx.background_executor().timer(PROGRAMS_EVERY);
                futures::future::select(std::pin::pin!(timer), asked.next()).await;
            }
        }));
    }

    fn refresh_programs(&mut self) {
        if let Some(asks) = &self.refresh {
            let _ = asks.unbounded_send(());
        }
    }

    fn check_readiness(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        cx.notify();
        let facts = self.facts.clone();
        cx.spawn(async move |view, cx| {
            let checks = cx
                .background_executor()
                .spawn(async move { crate::readiness::checks(&readiness::read(facts.as_ref())) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.checks = Some(checks);
                view.checking = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn dismiss_welcome(&mut self, cx: &mut Context<Self>) {
        self.welcomed = true;
        if !registry::set_app_dword(WELCOMED, 1) {
            log::say("window: the welcome's dismissal wasn't remembered");
        }
        cx.notify();
    }

    fn open_uri(&mut self, uri: &'static str, cx: &mut Context<Self>) {
        if !act::open_uri(uri) {
            self.say(NoticeKind::Warning, "Windows couldn't open that setting.", cx);
        }
    }

    fn open_logs_folder(&mut self, cx: &mut Context<Self>) {
        if !act::open_path(&gather::data_folder()) {
            self.say(NoticeKind::Warning, "Explorer couldn't open the logs folder.", cx);
        }
    }

    fn open_timeline(&mut self, cx: &mut Context<Self>) {
        let Some(path) = timeline::path() else { return };
        if !act::open_log(&path.to_string_lossy()) {
            self.say(NoticeKind::Warning, "Notepad couldn't open the timeline.", cx);
        }
    }

    fn copy_summary(&mut self, cx: &mut Context<Self>) {
        let Some(facts) = &self.facts else { return };
        if act::copy_text(&save::redacted(&diagnostics::summary(facts))) {
            self.say(NoticeKind::Info, "A one-line summary is on the clipboard, without names.", cx);
        } else {
            self.say(NoticeKind::Warning, "The clipboard is busy with another program. Try again.", cx);
        }
    }
}

/// The window's own handle, for the consent prompt to sit over.
fn hwnd(window: &Window) -> HWND {
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(win32)) => win32.hwnd.get() as HWND,
        _ => std::ptr::null_mut(),
    }
}

impl Render for GuestView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Self::palette(window);
        self.narrow = window.viewport_size().width < px(NARROW);
        let mut parts = vec![self.tab_bar(&p, cx)];
        parts.extend(match self.tab {
            Tab::Overview => self.overview(&p, cx),
            Tab::Programs => self.programs_page(&p, cx),
            Tab::Readiness => self.readiness_page(&p, cx),
            Tab::Timeline => self.timeline_page(&p, cx),
        });
        div()
            .id("guest-root")
            .size_full()
            .bg(p.main_bg)
            .text_color(p.text)
            .flex()
            .flex_col()
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .child(setup::titlebar(TITLE, &p))
            .child(
                div()
                    .id("guest-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(24.0))
                    .pt(px(8.0))
                    .pb(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .children(parts),
            )
    }
}
