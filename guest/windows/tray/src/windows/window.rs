//! The window, drawn with GPUI from `guesthouse-ui`'s pieces, the installer's titlebar, cards and
//! footer, in the host apps' colours, light or dark as Windows is. It shows the last facts read and
//! draws again when new ones come; it never reads them itself.
//!
//! Closing it leaves the app in the tray; the tray's Open makes a new one. GPUI on Windows runs on
//! with no window until it is told to quit, which only the tray's Quit does.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, Context, Div, FontWeight, IntoElement, ParentElement, Render, Styled, Task,
    TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions, div, px,
};
use guesthouse_ui::components::{BtnKind, clickable_btn, pill_badge};
use guesthouse_ui::setup::{self, NoticeKind, button, caption, card, heading, notice_banner, plain_row};
use guesthouse_ui::{AccentColor, BackdropMode, CustomThemeColors, Palette, ThemeFlavor, window_placement};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;

use super::{Command, Shared, act, gather};
use crate::diagnostics;
use crate::facts::{self, Facts, Label, Tone, Tools};

const TITLE: &str = "Guesthouse";
const WIDTH: f32 = 640.0;
const HEIGHT: f32 = 780.0;
/// How often the window's side looks for the tray's commands and new facts.
const POLL: Duration = Duration::from_millis(150);

/// Runs GPUI until the tray's Quit, with the window open from the start when `open_now`.
pub fn run(shared: Arc<Shared>, commands: Receiver<Command>, open_now: bool) {
    gpui_platform::application().run(move |cx| {
        let current: Rc<RefCell<Option<WindowHandle<GuestView>>>> = Rc::new(RefCell::new(None));
        let mut pending = open_now.then_some(Command::Open);
        cx.spawn(async move |cx| {
            let mut seen = 0u64;
            loop {
                let next = pending.take().or_else(|| commands.try_recv().ok());
                if let Some(command) = next {
                    match command {
                        Command::Open => {
                            let shown = current.borrow().is_some_and(|handle| {
                                cx.update(|cx| {
                                    handle.update(cx, |_, window, _| window.activate_window()).is_ok()
                                })
                            });
                            if !shown {
                                let opening = cx.update(|cx| open(cx, Arc::clone(&shared)));
                                let opened = opening.await.ok();
                                if opened.is_none() {
                                    shared.set_window_open(false);
                                }
                                *current.borrow_mut() = opened;
                            }
                        }
                        Command::OpenShare => {
                            if let Some(drive) = shared.facts().as_ref().and_then(Facts::share_drive) {
                                act::open_folder(drive);
                            }
                        }
                        Command::CopyDiagnostics => copy_fresh_diagnostics(),
                        Command::Quit => {
                            cx.update(|cx| cx.quit());
                            return;
                        }
                    }
                    continue;
                }
                let looks = shared.looks();
                let handle = *current.borrow();
                if let Some(handle) = handle {
                    let alive = cx
                        .update(|cx| {
                            handle.update(cx, |view, _, cx| {
                                if looks != seen {
                                    view.facts = shared.facts();
                                    cx.notify();
                                }
                            })
                        })
                        .is_ok();
                    if !alive {
                        *current.borrow_mut() = None;
                        shared.set_window_open(false);
                    }
                }
                seen = looks;
                cx.background_executor().timer(POLL).await;
            }
        })
        .detach();
    });
}

/// From the tray: diagnostics from a fresh look, on a thread, as the window may not be open.
fn copy_fresh_diagnostics() {
    let _ = std::thread::Builder::new().name("diagnostics".into()).spawn(|| {
        act::copy_text(&diagnostics::text(&gather::gather()));
    });
}

fn open(cx: &mut App, shared: Arc<Shared>) -> Task<gpui::Result<WindowHandle<GuestView>>> {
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
            window.on_window_should_close(cx, move |_, _| {
                closing.set_window_open(false);
                true
            });
            let facts = shared.facts();
            let view = cx.new(|_| GuestView { shared, facts, notice: None });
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

/// The window's own state: the facts it draws, and what the last button did.
pub struct GuestView {
    shared: Arc<Shared>,
    facts: Option<Facts>,
    notice: Option<(NoticeKind, String)>,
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
        cx.notify();
    }

    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let facts = self.facts.clone().unwrap_or_default();
        if act::copy_text(&diagnostics::text(&facts)) {
            self.say(NoticeKind::Info, "Diagnostics copied to the clipboard.", cx);
        } else {
            self.say(NoticeKind::Warning, "The clipboard is busy with another program. Try again.", cx);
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

    fn open_log(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(log) = self.facts.as_ref().and_then(|facts| facts.logs.get(index)) else { return };
        let path = log.path.clone();
        if !act::open_log(&path) {
            self.say(NoticeKind::Warning, &format!("Notepad couldn't open {path}."), cx);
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

/// A fact's words in a pill of its tone's colour.
fn pill(label: &Label, p: &Palette) -> AnyElement {
    let (fg, bg) = match label.tone {
        Tone::Good => (p.green, p.green_bg),
        Tone::Warning => (p.amber, p.amber_bg),
        Tone::Bad => (p.red, p.red_bg),
        Tone::Unknown => (p.muted, p.surface1),
    };
    pill_badge(&label.text, fg, bg, true).into_any_element()
}

/// A card under a small title.
fn section(title: &str, rows: Vec<Div>, p: &Palette) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.subtext)
                .child(title.to_owned()),
        )
        .child(card(rows, p))
        .into_any_element()
}

fn plain_text(text: &str, p: &Palette) -> AnyElement {
    div().text_size(px(12.5)).text_color(p.text).child(text.to_owned()).into_any_element()
}

/// Items side by side, for a pill and a button.
fn side_by_side(items: Vec<AnyElement>) -> AnyElement {
    div().flex().items_center().gap(px(8.0)).children(items).into_any_element()
}

impl Render for GuestView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Self::palette(window);
        let mut parts: Vec<AnyElement> = Vec::new();

        let Some(facts) = self.facts.clone() else {
            parts.push(heading("Guesthouse", "Reading how this guest stands…", &p));
            return setup::page(setup::titlebar(TITLE, &p), parts, Vec::new(), &p);
        };

        let summary = facts::connection_label(&facts);
        let mut line = facts.system.clone().unwrap_or_else(|| "Windows".to_owned());
        if let Some(Tools::Installed { version: Some(version), .. }) = &facts.tools {
            line.push_str(&format!(" · Guesthouse Tools {version}"));
        }
        parts.push(heading(&summary.text, &line, &p));
        if let Some((kind, text)) = &self.notice {
            parts.push(notice_banner(*kind, None, text, &p));
        }

        parts.push(section(
            "Connection to the host",
            vec![
                plain_row(
                    "Agent service",
                    Some("GuesthouseAgent, which runs what the host asks"),
                    Some(pill(&facts::service_label(facts.service), &p)),
                    &p,
                ),
                plain_row(
                    "Serial controller",
                    Some("The VM's virtio-serial device the agent talks over"),
                    Some(pill(&facts::controller_label(facts.controller), &p)),
                    &p,
                ),
                plain_row(
                    "Session helper",
                    Some("Runs the host's helpers on this desktop"),
                    Some(pill(&facts::running_label(facts.session_helper), &p)),
                    &p,
                ),
            ],
            &p,
        ));

        let folder = match &facts.tools {
            Some(Tools::Installed { folder: Some(folder), .. }) => folder.clone(),
            _ => String::new(),
        };
        parts.push(section(
            "Guesthouse Tools",
            vec![plain_row(
                "Installed version",
                Some(&folder),
                Some(pill(&facts::tools_label(facts.tools.as_ref()), &p)),
                &p,
            )],
            &p,
        ));

        let mut graphics = vec![plain_row(
            "Guesthouse display driver",
            Some("Gives the guest screens the size of the host's window"),
            Some(pill(&facts::display_driver_label(facts.adapters.as_deref()), &p)),
            &p,
        )];
        match &facts.adapters {
            Some(adapters) => {
                for adapter in adapters {
                    let words = adapter.driver_version.as_ref().map(|v| format!("Driver {v}"));
                    graphics.push(plain_row(
                        &adapter.name,
                        words.as_deref(),
                        Some(pill(&facts::device_label(adapter.state), &p)),
                        &p,
                    ));
                }
            }
            None => graphics.push(plain_row(
                "Display adapters",
                None,
                Some(pill(&facts::running_label(None), &p)),
                &p,
            )),
        }
        match &facts.monitors {
            Some(monitors) => {
                for monitor in monitors {
                    let title = monitor.name.clone().unwrap_or_else(|| monitor.device.clone());
                    let words = if monitor.primary {
                        format!("{}, main display", monitor.device)
                    } else {
                        monitor.device.clone()
                    };
                    graphics.push(plain_row(
                        &title,
                        Some(&words),
                        Some(plain_text(&facts::mode_text(monitor), &p)),
                        &p,
                    ));
                }
            }
            None => {
                graphics.push(plain_row("Displays", None, Some(pill(&facts::running_label(None), &p)), &p))
            }
        }
        parts.push(section("Graphics", graphics, &p));

        let share_words = facts
            .shares
            .as_ref()
            .and_then(|shares| shares.first())
            .map(|share| share.remote.clone())
            .unwrap_or_else(|| "The host's shared folder, as a network drive".to_owned());
        let can_open = facts.share_drive().is_some();
        let open_share = clickable_btn(
            "open-share",
            "Open",
            BtnKind::Secondary,
            can_open,
            &p,
            cx.listener(|view, _, _, cx| view.open_share(cx)),
        );
        let helper = |running: fn(&facts::Helpers) -> bool| facts.helpers.as_ref().map(running);
        parts.push(section(
            "Sharing",
            vec![
                plain_row(
                    "Shared folder",
                    Some(&share_words),
                    Some(side_by_side(vec![
                        pill(&facts::share_label(facts.shares.as_deref()), &p),
                        open_share.into_any_element(),
                    ])),
                    &p,
                ),
                plain_row(
                    "Clipboard",
                    Some("Copy and paste between the host and this guest"),
                    Some(pill(&facts::running_label(helper(|h| h.clipboard)), &p)),
                    &p,
                ),
                plain_row(
                    "Files",
                    Some("Files dropped on the host's window"),
                    Some(pill(&facts::running_label(helper(|h| h.files)), &p)),
                    &p,
                ),
                plain_row(
                    "Window size",
                    Some("The desktop follows the host's window"),
                    Some(pill(&facts::running_label(helper(|h| h.window_size)), &p)),
                    &p,
                ),
            ],
            &p,
        ));

        let logs = facts
            .logs
            .iter()
            .enumerate()
            .map(|(index, log)| {
                let right = if log.readable {
                    clickable_btn(
                        format!("open-log-{index}"),
                        "Open",
                        BtnKind::Secondary,
                        true,
                        &p,
                        cx.listener(move |view, _, _, cx| view.open_log(index, cx)),
                    )
                    .into_any_element()
                } else {
                    pill(&Label { text: "Not readable".into(), tone: Tone::Unknown }, &p)
                };
                plain_row(log.name, Some(&log.path), Some(right), &p)
            })
            .collect();
        parts.push(section("Logs", logs, &p));
        parts.push(caption(
            "Copy diagnostics puts all of this on the clipboard as text, for a bug report. Restarting the service asks for an administrator's consent.",
            &p,
        ));

        let buttons = vec![
            button(
                "restart-service",
                "Restart Guesthouse service",
                false,
                true,
                &p,
                cx.listener(|view, _, window, cx| view.restart_service(window, cx)),
            ),
            button(
                "copy-diagnostics",
                "Copy diagnostics",
                true,
                true,
                &p,
                cx.listener(|view, _, _, cx| view.copy_diagnostics(cx)),
            ),
        ];
        setup::page(setup::titlebar(TITLE, &p), parts, buttons, &p)
    }
}
