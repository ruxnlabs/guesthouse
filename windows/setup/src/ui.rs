//! Installer and uninstaller desktop window rendered with GPUI through `guesthouse-ui`.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use gpui::{
    AppContext, Application, Context, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, TitlebarOptions,
    Window, WindowBounds, WindowControlArea, WindowOptions, div, px,
};
use guesthouse_ui::{
    AccentColor, BackdropMode, CustomThemeColors, Palette, ThemeFlavor, window_placement,
};

use crate::archive::Archive;
use crate::engine::{self, Ctx, Event, Facts, Mode, Outcome, StepId, StepInfo};
use crate::ui_pages;
use crate::{log, system};

/// Exit codes the starter acts on (src/launch.rs).
pub const EXIT_DONE: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_CANCELLED: i32 = 2;
/// Done, and open Guesthouse (its window).
pub const EXIT_OPEN_APP: i32 = 10;

static EXIT: AtomicI32 = AtomicI32::new(EXIT_CANCELLED);
/// While the steps are running, the window refuses close attempts.
static BUSY: AtomicBool = AtomicBool::new(false);
static ENGINE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

#[derive(Clone)]
pub struct Start {
    pub ctx: Ctx,
    pub facts: Facts,
    pub plan: Vec<StepInfo>,
    pub flavor: ThemeFlavor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Waiting,
    Working,
    Done,
    Failed,
}

pub struct Row {
    pub state: State,
    pub detail: Option<String>,
    pub word: Option<String>,
}

/// Interactive state for the Guesthouse setup / uninstall wizard window.
pub struct SetupView {
    pub start: Start,
    pub page: Page,
    pub rows: Vec<Row>,
    pub outcome: Option<Outcome>,
    pub close_refused: bool,
    pub delete_machines: bool,
}

pub fn run(args: &crate::Args) -> i32 {
    EXIT.store(EXIT_CANCELLED, Ordering::SeqCst);
    BUSY.store(false, Ordering::SeqCst);

    let source = args
        .source
        .clone()
        .unwrap_or_else(|| std::env::current_exe().expect("this exe"));
    let ctx = Ctx::new(args, source);
    let archive = Archive::open(&ctx.source);
    if ctx.mode == Mode::Install && archive.is_err() {
        let e = archive.err().map(|e| e.to_string()).unwrap_or_default();
        log::say(&format!("pages: {e}"));
        system::message(&format!("Guesthouse can't be installed from this file: {e}"));
        return EXIT_FAILED;
    }

    let facts = engine::facts(&ctx, archive.as_ref().ok());
    let plan = engine::plan(&ctx, &facts);
    let flavor = match args.theme.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("dark") => ThemeFlavor::Dark,
        Some("light") => ThemeFlavor::Light,
        _ => ThemeFlavor::System,
    };

    log::say(&format!(
        "pages: {:?}{}, {} steps, installed now: {:?}",
        ctx.mode,
        if ctx.dry_run { " (dry run)" } else { "" },
        plan.len(),
        facts.installed
    ));

    let start = Start {
        ctx,
        facts,
        plan,
        flavor,
    };
    launch_window(start);

    if let Some(engine) = ENGINE.lock().unwrap().take() {
        log::say("pages: waiting for the steps to finish");
        let _ = engine.join();
    }
    let code = EXIT.load(Ordering::SeqCst);
    log::say(&format!("pages: closed ({code})"));
    code
}

fn launch_window(start: Start) {
    let title = if start.ctx.mode == Mode::Uninstall {
        "Remove Guesthouse"
    } else {
        "Guesthouse setup"
    };

    Application::new().run(move |cx| {
        let (display_id, bounds) =
            window_placement::centered_window_bounds(gpui::Size::new(px(720.0), px(680.0)), cx);
        let backdrop = BackdropMode::FrostedGlass.window_background();
        let initial = start.clone();

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                window_background: backdrop,
                display_id,
                window_min_size: Some(gpui::Size::new(px(560.0), px(520.0))),
                ..Default::default()
            },
            |window, cx| {
                window.set_window_title(title);
                window_placement::place_window_centered_on_cursor_monitor(window, 720.0, 680.0);

                let view = cx.new(|_| SetupView::new(initial));
                let entity = view.clone();
                window.on_window_should_close(cx, move |_window, cx| {
                    if BUSY.load(Ordering::SeqCst) {
                        log::say("pages: the window's close was refused while the steps run");
                        entity.update(cx, |v, view_cx| {
                            v.close_refused = true;
                            view_cx.notify();
                        });
                        false
                    } else {
                        true
                    }
                });
                view
            },
        )
        .expect("open Guesthouse setup window");
        cx.activate(true);
    });
}

impl SetupView {
    fn new(start: Start) -> Self {
        let rows = start
            .plan
            .iter()
            .map(|_| Row {
                state: State::Waiting,
                detail: None,
                word: None,
            })
            .collect();
        let delete_machines = start.ctx.delete_machines;
        Self {
            start,
            page: Page::Welcome,
            rows,
            outcome: None,
            close_refused: false,
            delete_machines,
        }
    }

    pub fn palette(&self, window: &Window) -> Palette {
        Palette::build(
            self.start.flavor,
            AccentColor::Blue,
            BackdropMode::FrostedGlass,
            &CustomThemeColors::default(),
            window.appearance(),
        )
    }

    pub fn start_steps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Welcome {
            return;
        }
        log::say("pages: go");
        self.page = Page::Running;
        BUSY.store(true, Ordering::SeqCst);

        let (send, receive) = mpsc::channel();
        let mut ctx = self.start.ctx.clone();
        let facts = self.start.facts.clone();
        ctx.delete_machines = self.delete_machines;

        let spawned = std::thread::Builder::new().name("steps".into()).spawn(move || {
            let mut emit = |e: Event| {
                let _ = send.send(e);
            };
            engine::run(&ctx, &facts, &mut emit);
        });

        match spawned {
            Ok(handle) => *ENGINE.lock().unwrap() = Some(handle),
            Err(e) => {
                BUSY.store(false, Ordering::SeqCst);
                self.page = Page::Failed;
                EXIT.store(EXIT_FAILED, Ordering::SeqCst);
                self.outcome = Some(Outcome {
                    ok: false,
                    failed: None,
                    log: log::path(),
                    at_restart: 0,
                    restart_needed: false,
                });
                log::say(&format!("pages: the steps couldn't start: {e}"));
                cx.notify();
                return;
            }
        }

        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                loop {
                    let mut batch = Vec::new();
                    let mut disconnected = false;
                    loop {
                        match receive.try_recv() {
                            Ok(event) => batch.push(event),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }

                    if !batch.is_empty() || disconnected {
                        let mut finished = false;
                        let _ = cx.update(|window, app| {
                            entity.update(app, |view, view_cx| {
                                for event in batch {
                                    if view.apply_event(event, window) {
                                        finished = true;
                                    }
                                }
                                if disconnected && !finished && BUSY.swap(false, Ordering::SeqCst) {
                                    view.page = Page::Failed;
                                    EXIT.store(EXIT_FAILED, Ordering::SeqCst);
                                    finished = true;
                                }
                                view_cx.notify();
                            });
                        });
                        if finished || disconnected {
                            break;
                        }
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                }
            })
            .detach();

        cx.notify();
    }

    fn apply_event(&mut self, event: Event, window: &mut Window) -> bool {
        let index = |id: StepId| self.start.plan.iter().position(|s| s.id == id);
        match event {
            Event::Started(id) => {
                if let Some(i) = index(id) {
                    self.rows[i].state = State::Working;
                }
                false
            }
            Event::Detail(id, line) => {
                if let Some(i) = index(id) {
                    self.rows[i].detail = Some(line);
                }
                false
            }
            Event::Done(id, word, detail) => {
                if let Some(i) = index(id) {
                    self.rows[i].state = State::Done;
                    self.rows[i].word = Some(word);
                    self.rows[i].detail = detail;
                }
                false
            }
            Event::Failed(id, reason) => {
                if let Some(i) = index(id) {
                    self.rows[i].state = State::Failed;
                    self.rows[i].word = Some("Failed".into());
                    self.rows[i].detail = Some(reason);
                }
                false
            }
            Event::Finished(outcome) => {
                BUSY.store(false, Ordering::SeqCst);
                self.close_refused = false;
                self.page = if outcome.ok { Page::Done } else { Page::Failed };
                EXIT.store(if outcome.ok { EXIT_DONE } else { EXIT_FAILED }, Ordering::SeqCst);
                self.outcome = Some(outcome);
                window.activate_window();
                true
            }
        }
    }

    pub fn close_with_exit(&self, code: Option<i32>, window: &mut Window, cx: &mut Context<Self>) {
        if BUSY.load(Ordering::SeqCst) {
            return;
        }
        if let Some(code) = code {
            EXIT.store(code, Ordering::SeqCst);
        }
        window.remove_window();
        cx.quit();
    }

    pub fn open_log(&self) {
        if let Some(outcome) = &self.outcome {
            let notepad = system::windows_dir().join(r"System32\notepad.exe");
            let opened = system::start(&notepad, &[&outcome.log.to_string_lossy()]);
            log::say(&format!(
                "pages: the log opened in Notepad ({}): {opened:?}",
                outcome.log.display()
            ));
        }
    }
}

impl Render for SetupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(window);
        let uninstall = self.start.ctx.mode == Mode::Uninstall;
        let title = if uninstall {
            "Remove Guesthouse"
        } else {
            "Guesthouse setup"
        };

        let mut parts: Vec<gpui::AnyElement> = Vec::new();
        if self.start.ctx.dry_run {
            let msg = if uninstall {
                format!(
                    "Nothing on this PC is changed. What would be done is written to {}; the folder deleted is the dry run's own, {}.",
                    log::path().display(),
                    self.start.ctx.dir.display()
                )
            } else {
                format!(
                    "Nothing on this PC is changed. What would be done is written to {}; the files are unpacked into {}.",
                    log::path().display(),
                    self.start.ctx.dir.display()
                )
            };
            parts.push(ui_pages::notice_banner(
                ui_pages::NoticeKind::Warning,
                Some("Dry run"),
                &msg,
                &p,
            ));
        }

        let mut buttons: Vec<gpui::AnyElement> = Vec::new();
        match (self.page, uninstall) {
            (Page::Welcome, false) => ui_pages::welcome(self, &p, &mut parts, &mut buttons, cx),
            (Page::Welcome, true) => ui_pages::confirm(self, &p, &mut parts, &mut buttons, cx),
            (Page::Running, _) => ui_pages::running(self, uninstall, &p, &mut parts, &mut buttons),
            (Page::Done, _) => ui_pages::done(self, &p, &mut parts, &mut buttons, cx),
            (Page::Failed, _) => ui_pages::failed(self, &p, &mut parts, &mut buttons, cx),
        }

        div()
            .id("setup-root")
            .w_full()
            .h_full()
            .bg(p.main_bg)
            .text_color(p.text)
            .flex()
            .flex_col()
            .child(render_titlebar(title, &p))
            .child(
                div()
                    .id("setup-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(28.0))
                    .pt(px(8.0))
                    .pb(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .children(parts),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(28.0))
                    .py(px(14.0))
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.sidebar_bg)
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .children(buttons),
            )
    }
}

fn render_titlebar(title: &str, p: &Palette) -> Div {
    let caption_btn = |id: &'static str, glyph: &'static str, area: WindowControlArea, close: bool| {
        let hover_bg = if close { p.red } else { p.hover_bg };
        let hover_fg = if close { p.on_accent } else { p.text };
        div()
            .id(SharedString::from(id))
            .window_control_area(area)
            .w(px(38.0))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .text_size(px(12.0))
            .text_color(p.subtext)
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(glyph)
    };

    div()
        .h(px(42.0))
        .w_full()
        .flex_shrink_0()
        .bg(p.sidebar_bg)
        .border_b_1()
        .border_color(p.border)
        .pl(px(16.0))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(p.accent))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(title.to_string()),
                ),
        )
        .child(
            div()
                .h_full()
                .flex()
                .items_center()
                .child(caption_btn("setup-min", "─", WindowControlArea::Min, false))
                .child(caption_btn("setup-close", "×", WindowControlArea::Close, true)),
        )
}
