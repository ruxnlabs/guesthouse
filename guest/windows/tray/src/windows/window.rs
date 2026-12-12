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

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, ElementId, FontWeight, InteractiveElement,
    IntoElement, KeyBinding, MouseButton, ParentElement, QuitMode, Render, Rgba, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Task, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions, actions, div, px,
};
use guesthouse_ui::components::{BtnKind, clickable_btn, pill_badge};
use guesthouse_ui::setup::{self, NoticeKind, notice_banner};
use guesthouse_ui::{AccentColor, BackdropMode, CustomThemeColors, Palette, ThemeFlavor, window_placement};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;

use super::{
    Command, DISPLAY_SETTINGS, GRAPHICS_SETTINGS, Shared, act, gather, log, programs, readiness, registry,
    save, timeline,
};
use crate::facts::{self, Facts, Label, Tone, Tools};
use crate::programs::Program;
use crate::readiness::{Check, Standing};
use crate::verdict::{self, Row};
use crate::{diagnostics, timeline as words};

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

/// A tone's colours: its words', and its background's.
fn tone_colours(tone: Tone, p: &Palette) -> (Rgba, Rgba) {
    match tone {
        Tone::Good => (p.green, p.green_bg),
        Tone::Warning => (p.amber, p.amber_bg),
        Tone::Bad => (p.red, p.red_bg),
        Tone::Unknown | Tone::Off => (p.subtext, p.surface1),
    }
}

/// A chip: a dot and words in a tone's colours.
fn chip(label: &Label, p: &Palette) -> AnyElement {
    let (fg, bg) = tone_colours(label.tone, p);
    pill_badge(&label.text, fg, bg, true).flex_shrink_0().into_any_element()
}

fn label(text: impl Into<String>, tone: Tone) -> Label {
    Label { text: text.into(), tone }
}

/// A white card on the page.
fn panel(p: &Palette) -> Div {
    div().bg(p.card_bg).border_1().border_color(p.border).rounded(px(12.0))
}

fn small(text: impl Into<String>, p: &Palette) -> Div {
    div().text_size(px(11.0)).text_color(p.subtext).child(text.into())
}

/// A button that Tab reaches and Enter or Space presses, ringed in the accent when reached so.
fn button(
    id: impl Into<SharedString>,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let ring = p.accent;
    let button = clickable_btn(id, label, kind, enabled, p, on_click);
    if enabled {
        button.tab_index(0).focus_visible(move |style| style.border_2().border_color(ring))
    } else {
        button
    }
}

/// A value that a right-click copies, as shown.
fn copyable(id: impl Into<ElementId>, text: String, inner: Div) -> Stateful<Div> {
    inner.id(id).on_mouse_down(MouseButton::Right, move |_, _, _| {
        act::copy_text(&text);
    })
}

/// A value's line in a tile: bold, copyable.
fn value_line(id: impl Into<ElementId>, text: String, size: f32) -> Stateful<Div> {
    copyable(id, text.clone(), div().text_size(px(size)).font_weight(FontWeight::SEMIBOLD).child(text))
}

/// A tile's colours and chip: a problem in its tone, a feature the host has off in calm grey.
fn row_look(
    state: &Label,
    advice: Option<&verdict::Advice>,
    p: &Palette,
) -> (Option<(Rgba, Rgba)>, Option<Label>) {
    match advice {
        Some(_) if state.tone == Tone::Off => (None, Some(label("Off on the host", Tone::Off))),
        Some(advice) => {
            (Some(problem_colours(state.tone, p)), Some(label(advice.fixer().text(), state.tone)))
        }
        None => (None, None),
    }
}

/// A tile's colours for a problem of `tone`: its background and border.
fn problem_colours(tone: Tone, p: &Palette) -> (Rgba, Rgba) {
    let (fg, bg) = tone_colours(tone, p);
    (bg, Rgba { a: 0.45, ..fg })
}

/// One of the four tiles: a small label, a value and a chip; a problem's tile is in its tone, with
/// why and where it is fixed under it.
fn status_tile(
    facts: &Facts,
    row: Row,
    value: String,
    good: Label,
    detail: Option<String>,
    marked: bool,
    p: &Palette,
) -> AnyElement {
    let state = verdict::row_label(facts, row);
    let advice = verdict::advice(facts, row);
    let mut tile = div().p(px(14.0)).rounded(px(12.0)).border_1().flex().flex_col().gap(px(8.0)).min_w_0();
    let (colours, problem_chip) = row_look(&state, advice.as_ref(), p);
    let (chip_label, under) = match (&advice, problem_chip) {
        (Some(advice), Some(chip)) => (chip, Some(advice.line())),
        _ if state.tone == Tone::Unknown => (label("Not known yet", Tone::Unknown), detail),
        _ => (good, detail),
    };
    tile = match colours {
        Some((bg, border)) => tile.bg(bg).border_color(border),
        None => tile.bg(p.card_bg).border_color(p.border),
    };
    if marked {
        tile = tile.border_2().border_color(p.accent);
    }
    tile.child(
        div()
            .text_size(px(11.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.muted)
            .child(row_title(row).to_uppercase()),
    )
    .child(value_line(SharedString::from(format!("value-{row:?}")), value, 15.0))
    .child(div().flex().child(chip(&chip_label, p)))
    .children(under.map(|text| small(text, p)))
    .into_any_element()
}

fn row_title(row: Row) -> &'static str {
    match row {
        Row::Controller => "Serial link",
        Row::Service => "Agent service",
        other => other.name(),
    }
}

/// A fact on a well: a small label, a value and a line under it.
fn fact_tile(title: &str, value: String, detail: String, p: &Palette) -> AnyElement {
    div()
        .bg(p.well_bg)
        .rounded(px(8.0))
        .p(px(10.0))
        .min_w_0()
        .child(div().text_size(px(11.0)).text_color(p.muted).child(title.to_owned()))
        .child(value_line(SharedString::from(format!("fact-{title}")), value, 13.0).mt(px(2.0)))
        .child(small(detail, p))
        .into_any_element()
}

/// A card with a title and a chip on its right, over its body.
fn titled_card(title: &str, status: &Label, body: Vec<AnyElement>, p: &Palette) -> AnyElement {
    panel(p)
        .p(px(16.0))
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(div().text_size(px(14.0)).font_weight(FontWeight::BOLD).child(title.to_owned()))
                .child(chip(status, p)),
        )
        .children(body)
        .into_any_element()
}

/// A card's chip: how many of its rows to look at, or the card's own state.
fn card_status(facts: &Facts, rows: &[Row], fine: Label) -> Label {
    let wrong: Vec<Label> = rows
        .iter()
        .filter(|row| verdict::advice(facts, **row).is_some())
        .map(|row| verdict::row_label(facts, *row))
        .collect();
    match wrong.len() {
        0 => fine,
        n => {
            let tone = if wrong.iter().any(|l| l.tone == Tone::Bad) { Tone::Bad } else { Tone::Warning };
            label(format!("{n} to look at"), tone)
        }
    }
}

impl GuestView {
    fn verdict_card(&self, facts: Option<&Facts>, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (headline, detail) = match facts {
            Some(facts) => {
                let mut parts = vec![facts.system.clone().unwrap_or_else(|| "Windows".to_owned())];
                if let Some(Tools::Installed { version: Some(version), .. }) = &facts.tools {
                    parts.push(format!("Guesthouse Tools {version}"));
                }
                let headline = verdict::headline(facts);
                let others = verdict::problems(facts).len();
                if others > 0 && headline.tone == Tone::Good {
                    parts.push(format!(
                        "{others} {} could be better, below",
                        if others == 1 { "thing" } else { "things" }
                    ));
                } else if others > 0 {
                    parts.push("details below".to_owned());
                }
                if let Some(at) = self.shared.looked_at() {
                    parts.push(format!("checked {} s ago", at.elapsed().as_secs()));
                }
                (headline, parts.join(" · "))
            }
            None => (label("Looking at this guest…", Tone::Unknown), String::new()),
        };
        let (fg, bg) = tone_colours(headline.tone, p);
        let glyph = match headline.tone {
            Tone::Good => "✓",
            Tone::Warning => "!",
            Tone::Bad => "×",
            Tone::Unknown | Tone::Off => "…",
        };
        let saving = self.saving;
        panel(p)
            .px(px(20.0))
            .py(px(18.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(16.0))
            .child(
                div()
                    .size(px(44.0))
                    .flex_shrink_0()
                    .rounded(px(12.0))
                    .bg(bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(22.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(fg)
                    .child(glyph),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(220.0))
                    .child(div().text_size(px(20.0)).font_weight(FontWeight::BOLD).child(headline.text))
                    .child(div().mt(px(4.0)).text_size(px(12.0)).text_color(p.subtext).child(detail)),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(button(
                        "save-report",
                        if saving { "Saving…" } else { "Save report" },
                        BtnKind::Secondary,
                        !saving && facts.is_some(),
                        p,
                        cx.listener(|view, _, _, cx| view.save_report(cx)),
                    ))
                    .child(button(
                        "copy-diagnostics",
                        "Copy diagnostics",
                        BtnKind::Primary,
                        true,
                        p,
                        cx.listener(|view, _, _, cx| view.copy_diagnostics(cx)),
                    )),
            )
            .into_any_element()
    }

    fn notice(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (kind, text) = self.notice.as_ref()?;
        let banner = notice_banner(*kind, None, text, p);
        if self.saved.is_none() {
            return Some(banner);
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0().child(banner))
                .child(button(
                    "show-report",
                    "Show in folder",
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.listener(|view, _, _, cx| view.show_saved(cx)),
                ))
                .into_any_element(),
        )
    }

    fn graphics_card(&self, facts: &Facts, p: &Palette) -> AnyElement {
        let adapters = facts.adapters.as_deref();
        let gpu = match adapters {
            Some(adapters) => match facts::gpu_adapter(adapters) {
                Some(gpu) => fact_tile(
                    "GPU",
                    gpu.name.clone(),
                    facts::gpu_driver_text(gpu, facts.nvidia_driver.as_deref()).unwrap_or_default(),
                    p,
                ),
                None => fact_tile("GPU", "None found".into(), "Only Guesthouse's own display".into(), p),
            },
            None => fact_tile("GPU", "Unknown".into(), String::new(), p),
        };
        let screen = match facts.monitors.as_deref().and_then(facts::main_monitor) {
            Some(monitor) => {
                let mut detail: Vec<String> = facts::refresh_text(monitor).into_iter().collect();
                detail.extend(facts::hdr_text(monitor).map(str::to_owned));
                let count = facts.monitors.as_ref().map_or(0, Vec::len);
                if count > 1 {
                    detail.push(format!("{count} screens"));
                }
                fact_tile("Screen", format!("{} × {}", monitor.width, monitor.height), detail.join(" · "), p)
            }
            None => fact_tile("Screen", "Unknown".into(), String::new(), p),
        };
        let (encoders, codecs) = facts::encoders_tile(facts.encoders.as_ref());
        let display = verdict::row_label(facts, Row::DisplayDriver);
        let ours = adapters.and_then(|list| list.iter().find(|a| a.guesthouse));
        let display_detail = match (ours, verdict::advice(facts, Row::DisplayDriver)) {
            (_, Some(advice)) => advice.reason,
            (Some(_), None) => "Follows the host's window".to_owned(),
            (None, None) => display.text.clone(),
        };
        let display_value = if ours.is_some() { "Guesthouse display" } else { "Not installed" };
        let columns = if self.narrow { 1 } else { 2 };
        let tiles = div()
            .grid()
            .grid_cols(columns)
            .gap(px(8.0))
            .child(gpu)
            .child(screen)
            .child(fact_tile("Video encoders", encoders, codecs, p))
            .child(fact_tile("Display driver", display_value.into(), display_detail, p))
            .into_any_element();
        let mut list = div().flex().flex_col().gap(px(6.0)).text_size(px(12.0));
        if let Some(adapters) = adapters {
            for (index, (adapter, title)) in adapters.iter().zip(facts::adapter_titles(adapters)).enumerate()
            {
                let details = facts::adapter_details(adapter);
                // The details, NVIDIA's long PCI ID among them, are cut with an ellipsis in their own
                // box so the chip keeps its room; a right-click copies them whole.
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .child(div().min_w_0().truncate().child(title))
                                .child(copyable(
                                    SharedString::from(format!("adapter-{index}")),
                                    details.clone(),
                                    div().min_w_0().truncate().text_color(p.muted).child(details),
                                )),
                        )
                        .child(chip(&facts::device_label(adapter.state), p)),
                );
            }
        }
        let status = card_status(facts, &[Row::DisplayDriver], label("Working", display.tone));
        titled_card("Graphics", &status, vec![tiles, list.into_any_element()], p)
    }

    fn sharing_card(&self, facts: &Facts, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let at_row = self.at_row;
        let tile = |title: &str, state: Label, words: String, colours: Option<(Rgba, Rgba)>, marked: bool| {
            let mut tile =
                div().rounded(px(8.0)).p(px(10.0)).border_1().min_w_0().flex().flex_col().gap(px(6.0));
            tile = match colours {
                Some((bg, border)) => tile.bg(bg).border_color(border),
                None => tile.border_color(p.border),
            };
            if marked {
                tile = tile.border_2().border_color(p.accent);
            }
            tile.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div().text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD).child(title.to_owned()),
                    )
                    .child(chip(&state, p)),
            )
            .child(small(words, p))
        };
        let share_tile = |row: Row, about: String, button: Option<AnyElement>| -> AnyElement {
            let state = verdict::row_label(facts, row);
            let advice = verdict::advice(facts, row);
            let (colours, problem_chip) = row_look(&state, advice.as_ref(), p);
            let shown = match (&advice, problem_chip) {
                (Some(_), Some(chip)) if state.tone == Tone::Off => chip,
                _ => state,
            };
            let words = advice.map_or(about, |advice| advice.line());
            tile(row.name(), shown, words, colours, at_row == Some(row)).children(button).into_any_element()
        };
        let remote = facts
            .shares
            .as_ref()
            .and_then(|shares| shares.first())
            .map(|share| share.remote.clone())
            .unwrap_or_else(|| "The host's shared folder, as a network drive.".to_owned());
        // Open only for a mapped drive: the folder is served under a key only the host's mapping
        // knows, and the address alone lists nothing.
        let open = facts.share_drive().is_some().then(|| {
            div()
                .flex()
                .child(button(
                    "open-share",
                    "Open",
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.listener(|view, _, _, cx| view.open_share(cx)),
                ))
                .into_any_element()
        });
        let idle = match (facts.helpers.map(|h| h.idle_input), last_input_seconds()) {
            (Some(true), Some(seconds)) => tile(
                "Idle",
                if seconds < 300 { label("Active", Tone::Good) } else { label("Idle", Tone::Good) },
                format!("Last input {}", facts::ago_text(seconds)),
                None,
                false,
            ),
            (Some(false), _) => tile(
                "Idle",
                label("Off", Tone::Off),
                "Tells the host when Windows was last used; runs while this machine's window is open.".into(),
                None,
                false,
            ),
            _ => tile("Idle", label("Not known yet", Tone::Unknown), String::new(), None, false),
        };
        let rows = [Row::Share, Row::Clipboard, Row::Files, Row::WindowSize, Row::AppWindows];
        let tiles = div()
            .grid()
            .grid_cols(if self.narrow { 1 } else { 2 })
            .gap(px(8.0))
            .child(share_tile(Row::Share, remote, open))
            .child(share_tile(Row::Clipboard, "Copy and paste between the host and Windows.".into(), None))
            .child(share_tile(Row::Files, "Drag files between the host and Windows.".into(), None))
            .child(share_tile(Row::WindowSize, "The desktop follows the host's window.".into(), None))
            .child(share_tile(
                Row::AppWindows,
                "Programs shown as their own windows on the host.".into(),
                None,
            ))
            .child(idle)
            .into_any_element();
        let known = facts.helpers.is_some() || facts.shares.is_some();
        let fine = if known { label("Working", Tone::Good) } else { label("Not known yet", Tone::Unknown) };
        titled_card("Sharing with the host", &card_status(facts, &rows, fine), vec![tiles], p)
    }

    fn welcome(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.welcomed {
            return None;
        }
        Some(
            panel(p)
                .px(px(20.0))
                .py(px(16.0))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(16.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(260.0))
                        .child(div().text_size(px(15.0)).font_weight(FontWeight::BOLD).child("Welcome to Guesthouse"))
                        .child(div().mt(px(4.0)).text_size(px(12.5)).text_color(p.subtext).child(
                            "Your Linux files are in the shared folder (drive G:). Copy and paste work both ways, \
                             and you can drag files between Linux and Windows. When something looks wrong, this \
                             window says what and who fixes it.",
                        )),
                )
                .child(button(
                    "welcome-done",
                    "Got it",
                    BtnKind::Primary,
                    true,
                    p,
                    cx.listener(|view, _, _, cx| view.dismiss_welcome(cx)),
                ))
                .into_any_element(),
        )
    }

    fn quick_actions(&self, facts: &Facts, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = panel(p)
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .text_size(px(12.0))
            .child(div().mr(px(6.0)).font_weight(FontWeight::BOLD).child("Quick actions"));
        if facts.share_drive().is_some() {
            bar = bar.child(button(
                "quick-share",
                "Open shared folder",
                BtnKind::Secondary,
                true,
                p,
                cx.listener(|view, _, _, cx| view.open_share(cx)),
            ));
        }
        bar.child(button(
            "quick-display",
            "Display settings",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(|view, _, _, cx| view.open_uri(DISPLAY_SETTINGS, cx)),
        ))
        .child(button(
            "quick-graphics",
            "Graphics settings",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(|view, _, _, cx| view.open_uri(GRAPHICS_SETTINGS, cx)),
        ))
        .child(button(
            "quick-logs",
            "Logs folder",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(|view, _, _, cx| view.open_logs_folder(cx)),
        ))
        .child(button(
            "quick-summary",
            "Copy summary",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(|view, _, _, cx| view.copy_summary(cx)),
        ))
        .child(div().flex_1())
        .child(button(
            "restart-service",
            "Restart Guesthouse service",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(|view, _, window, cx| view.restart_service(window, cx)),
        ))
        .into_any_element()
    }

    fn tab_bar(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let checked = match self.tab {
            Tab::Programs => self.programs_at,
            Tab::Readiness | Tab::Timeline => None,
            Tab::Overview => self.shared.looked_at(),
        }
        .map(|at| format!("Checked {}", facts::ago_text(at.elapsed().as_secs())));
        let mut bar =
            div().flex().flex_wrap().items_center().gap(px(4.0)).border_b_1().border_color(p.border);
        for tab in Tab::ALL {
            let chosen = self.tab == tab;
            let ring = p.accent;
            bar = bar.child(
                div()
                    .id(SharedString::from(format!("tab-{tab:?}")))
                    .tab_index(0)
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_2()
                    .border_color(if chosen { p.accent } else { Rgba { a: 0.0, ..p.accent } })
                    .text_size(px(13.0))
                    .font_weight(if chosen { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if chosen { p.text } else { p.subtext })
                    .hover(|style| style.text_color(ring))
                    .focus_visible(move |style| style.border_2().border_color(ring))
                    .on_click(cx.listener(move |view, _, _, cx| view.show_tab(tab, cx)))
                    .child(tab.title()),
            );
        }
        bar.child(div().flex_1())
            .children(
                checked.map(|text| div().px(px(4.0)).text_size(px(11.5)).text_color(p.muted).child(text)),
            )
            .into_any_element()
    }

    fn overview(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let narrow = self.narrow;
        let facts = self.facts.clone();
        let mut parts: Vec<AnyElement> = Vec::new();
        parts.extend(self.welcome(p, cx));
        parts.push(self.verdict_card(facts.as_ref(), p, cx));
        parts.extend(self.notice(p, cx));
        let Some(facts) = &facts else { return parts };
        let version = match &facts.tools {
            Some(Tools::Installed { version: Some(version), .. }) => version.clone(),
            _ => facts::tools_label(facts.tools.as_ref()).text,
        };
        let marked = |row: Row| self.at_row == Some(row);
        let tiles = div()
            .grid()
            .grid_cols(if narrow { 2 } else { 4 })
            .gap(px(12.0))
            .child(status_tile(
                facts,
                Row::Service,
                facts::service_label(facts.service).text,
                label("Answers the host", Tone::Good),
                None,
                marked(Row::Service),
                p,
            ))
            .child(status_tile(
                facts,
                Row::Controller,
                facts::controller_label(facts.controller).text,
                label("Line to the host", Tone::Good),
                None,
                marked(Row::Controller),
                p,
            ))
            .child(status_tile(
                facts,
                Row::SessionHelper,
                facts::running_label(facts.session_helper).text,
                label("This desktop", Tone::Good),
                None,
                marked(Row::SessionHelper),
                p,
            ))
            .child(status_tile(
                facts,
                Row::Tools,
                version,
                label(facts::TOOLS_KEPT, Tone::Good),
                facts::tools_updated_text(facts.tools.as_ref()),
                marked(Row::Tools),
                p,
            ));
        parts.push(tiles.into_any_element());
        parts.push(
            div()
                .grid()
                .grid_cols(if narrow { 1 } else { 2 })
                .gap(px(12.0))
                .child(self.graphics_card(facts, p))
                .child(self.sharing_card(facts, p, cx))
                .into_any_element(),
        );
        parts.push(self.quick_actions(facts, p, cx));
        parts
    }

    /// A page's head: its title, a chip, a line under it, and its buttons on the right.
    fn page_head(
        title: &str,
        status: Option<Label>,
        note: &str,
        buttons: Vec<AnyElement>,
        p: &Palette,
    ) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(260.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .font_weight(FontWeight::BOLD)
                                    .child(title.to_owned()),
                            )
                            .children(status.map(|status| chip(&status, p))),
                    )
                    .child(
                        div().mt(px(4.0)).text_size(px(12.0)).text_color(p.subtext).child(note.to_owned()),
                    ),
            )
            .children(buttons)
            .into_any_element()
    }

    fn programs_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let flagged = self.programs.as_deref().map(|list| {
            list.iter()
                .filter(|program| crate::programs::verdict(program).label.tone == Tone::Warning)
                .count()
        });
        let status = flagged.map(|n| match n {
            0 => label("All on the card", Tone::Good),
            n => label(format!("{n} to look at"), Tone::Warning),
        });
        let refresh = button(
            "programs-refresh",
            "Refresh",
            BtnKind::Secondary,
            self.refresh.is_some() && !self.programs_failed,
            p,
            cx.listener(|view, _, _, _| view.refresh_programs()),
        )
        .into_any_element();
        let mut parts = vec![Self::page_head(
            "Programs on the GPU",
            status,
            "Programs with a window, and the adapter each one draws on. Checked only while this window is open.",
            vec![refresh],
            p,
        )];
        parts.extend(self.notice(p, cx));
        let Some(programs) = &self.programs else {
            let words = if self.programs_failed {
                "Windows' GPU counters can't be read here, so which program draws where isn't known."
            } else {
                "Looking…"
            };
            parts.push(panel(p).p(px(16.0)).child(small(words, p)).into_any_element());
            return parts;
        };
        let mut list = panel(p).flex().flex_col();
        if programs.is_empty() {
            list = list.p(px(16.0)).child(small("No programs with a window.", p));
        }
        for (index, program) in programs.iter().enumerate() {
            let verdict = crate::programs::verdict(program);
            let adapter =
                if program.adapters.is_empty() { "—".to_owned() } else { program.adapters.join(", ") };
            let name = if program.title.is_empty() { program.exe.clone() } else { program.title.clone() };
            let setting = verdict.setting.then(|| {
                button(
                    SharedString::from(format!("program-setting-{index}")),
                    "Open setting",
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.listener(|view, _, _, cx| view.open_uri(GRAPHICS_SETTINGS, cx)),
                )
            });
            list = list.child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .when(index > 0, |row| row.border_t_1().border_color(p.border))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.0))
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                                    .child(div().text_color(p.muted).child(format!(" · {}", program.exe))),
                            )
                            .children(verdict.why.map(|why| small(why, p))),
                    )
                    .child(copyable(
                        SharedString::from(format!("program-adapter-{index}")),
                        adapter.clone(),
                        div().w(px(200.0)).text_size(px(12.0)).text_color(p.subtext).child(adapter),
                    ))
                    .child(chip(&verdict.label, p))
                    .children(setting),
            );
        }
        parts.push(list.into_any_element());
        parts
    }

    fn readiness_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let status = self.checks.as_deref().map(|checks| {
            let (count, text) = crate::readiness::summary(checks);
            label(text, if count == 0 { Tone::Good } else { Tone::Warning })
        });
        let again = button(
            "readiness-again",
            if self.checking { "Checking…" } else { "Check again" },
            BtnKind::Primary,
            !self.checking,
            p,
            cx.listener(|view, _, _, cx| view.check_readiness(cx)),
        )
        .into_any_element();
        let mut parts = vec![Self::page_head(
            "Readiness",
            status,
            "Windows settings that cost frames in a VM. This only looks; each button opens the setting so you decide.",
            vec![again],
            p,
        )];
        parts.extend(self.notice(p, cx));
        let Some(checks) = &self.checks else {
            parts.push(panel(p).p(px(16.0)).child(small("Looking…", p)).into_any_element());
            return parts;
        };
        let mut list = panel(p).flex().flex_col();
        for (index, check) in checks.iter().enumerate() {
            let tone = match check.standing {
                Standing::Good => Tone::Good,
                Standing::LookAt => Tone::Warning,
                Standing::ByDesign => Tone::Off,
            };
            let setting = check.button.map(|(words, uri)| {
                button(
                    SharedString::from(format!("readiness-setting-{index}")),
                    words,
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.listener(move |view, _, _, cx| view.open_uri(uri, cx)),
                )
            });
            list = list.child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .when(index > 0, |row| row.border_t_1().border_color(p.border))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().w(px(96.0)).flex().child(chip(&label(check.standing.text(), tone), p)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.0))
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(check.what.clone()))
                                    .child(copyable(
                                        SharedString::from(format!("readiness-value-{index}")),
                                        check.value.clone(),
                                        div().text_color(p.muted).child(format!(" · {}", check.value)),
                                    )),
                            )
                            .children(check.why.clone().map(|why| small(why, p))),
                    )
                    .children(setting),
            );
        }
        parts.push(list.into_any_element());
        parts
    }

    fn timeline_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let path = timeline::path();
        let note = if path.is_some() {
            "Today and before · kept in the logs the host's report collects"
        } else {
            "Kept only while the app runs: no folder here takes the file"
        };
        let open = button(
            "timeline-open",
            "Open log",
            BtnKind::Secondary,
            path.is_some(),
            p,
            cx.listener(|view, _, _, cx| view.open_timeline(cx)),
        )
        .into_any_element();
        let mut parts = vec![Self::page_head("Timeline", None, note, vec![open], p)];
        parts.extend(self.notice(p, cx));
        let entries = timeline::newest(TIMELINE_SHOWN);
        let mut list = panel(p).p(px(16.0)).flex().flex_col().gap(px(6.0));
        if entries.is_empty() {
            list = list.child(small("Nothing yet.", p));
        }
        let mut day = String::new();
        for (index, entry) in entries.iter().enumerate() {
            if entry.day() != day {
                day = entry.day().to_owned();
                list = list.child(
                    div()
                        .when(index > 0, |heading| heading.mt(px(10.0)))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child(words::day_heading(&day).to_uppercase()),
                );
            }
            let line = format!("{} {} · {}", entry.time(), entry.what, entry.detail);
            list = list.child(copyable(
                SharedString::from(format!("timeline-{index}")),
                line,
                div()
                    .flex()
                    .gap(px(12.0))
                    .text_size(px(12.5))
                    .child(
                        div().w(px(44.0)).flex_shrink_0().text_color(p.muted).child(entry.time().to_owned()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(entry.what.clone()))
                            .children(
                                (!entry.detail.is_empty()).then(|| {
                                    div().text_color(p.subtext).child(format!(" · {}", entry.detail))
                                }),
                            ),
                    ),
            ));
        }
        parts.push(list.into_any_element());
        parts
    }
}

/// Seconds since the last key or mouse input in this session.
fn last_input_seconds() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: a plain struct with its size set.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // Both are 32-bit tick counts, so the difference is right across their wrap.
    Some(u64::from(unsafe { GetTickCount() }.wrapping_sub(info.dwTime)) / 1000)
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
