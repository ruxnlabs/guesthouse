//! The window's view: the flow's page drawn in the setup pieces, and the work each button starts,
//! which runs on GPUI's background threads, as install.sh takes from seconds to minutes.

use super::flow::Flow;
use super::window::TITLE;
use super::{IN_A_TERMINAL, Start, pages, start_installed_app};
use gpui::{Context, IntoElement, ParentElement, Render, Styled, Window, div};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::payload_install::{install, plan};
use guesthouse_ui::Palette;
use guesthouse_ui::setup::{self, BlurRequest, OnClose, framed, linux_titlebar};
use guesthouse_ui::window_buttons::ButtonLayout;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

pub struct InstallView {
    pub start: Start,
    pub flow: Flow,
    /// The desktop's button layout, once it is known.
    pub buttons: Option<ButtonLayout>,
    blur: BlurRequest,
    /// What the program exits with when the window is gone.
    exit: Arc<AtomicU8>,
}

impl InstallView {
    pub fn new(start: Start, exit: Arc<AtomicU8>, cx: &mut Context<Self>) -> Self {
        let mut view =
            Self { start, flow: Flow::default(), buttons: None, blur: BlurRequest::default(), exit };
        view.check(cx);
        view
    }

    pub fn log_file(&self) -> PathBuf {
        self.start.context.paths.log_file()
    }

    /// install.sh's dry run: what it would do here. Try Again starts here too.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        self.flow = Flow::default();
        let payload = self.start.payload.clone();
        let keep_out = self.start.keep_out;
        let context = self.start.context.clone();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let found = plan(&payload, std::process::id(), keep_out).map_err(|failure| failure.0);
                    if let Err(words) = &found {
                        let _ =
                            write_log(&context, &format!("installer: install.sh's dry run failed: {words}"));
                    }
                    found
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.flow.checked(found);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// install.sh, then the installed app; the window closes when it has started.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        if !self.flow.install() {
            return;
        }
        let payload = self.start.payload.clone();
        let keep_out = self.start.keep_out;
        let context = self.start.context.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let said = install(&payload, std::process::id(), keep_out);
                    let words = match &said {
                        Ok(said) => said.as_str(),
                        Err(failure) => failure.0.as_str(),
                    };
                    let _ = write_log(&context, &format!("installer: install.sh said:\n{words}"));
                    said.map(|_| ()).map_err(|failure| failure.0)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let installed = result.is_ok();
                view.flow.installed(result);
                if installed {
                    let started = start_installed_app(view.start.keep_out);
                    let _ = write_log(
                        &view.start.context,
                        &format!("installer: the installed app started: {started}"),
                    );
                    view.flow.opened(started);
                    if started {
                        cx.quit();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Whether the window may close: not while install.sh runs, which can't be stopped half way.
    pub fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.flow.busy() {
            self.flow.close_refused = true;
            cx.notify();
            return false;
        }
        true
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(cx) {
            window.remove_window();
            cx.quit();
        }
    }

    /// The install is a terminal's: AppRun opens one when the window has gone with this.
    pub fn use_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(cx) {
            self.exit.store(IN_A_TERMINAL, Ordering::SeqCst);
            self.close(window, cx);
        }
    }
}

impl Render for InstallView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.start.look;
        let p = Palette::build(look.theme, look.accent, look.backdrop, &look.custom, window.appearance());
        let mut parts = Vec::new();
        let mut buttons = Vec::new();
        pages::build(self, &p, &mut parts, &mut buttons, cx);
        // Each part keeps its height and the column scrolls: a flex column would squeeze the cards.
        let parts =
            parts.into_iter().map(|part| div().flex_shrink_0().child(part).into_any_element()).collect();
        let entity = cx.entity().downgrade();
        let on_close: OnClose = Rc::new(move |window, cx| {
            let _ = entity.update(cx, |view, cx| view.close(window, cx));
        });
        // No buttons until the desktop's layout is known, so they don't jump from one side to the other.
        let layout = self.buttons.clone().unwrap_or(ButtonLayout { left: Vec::new(), right: Vec::new() });
        let titlebar = linux_titlebar(TITLE, &p, &layout, window.is_maximized(), on_close);
        let page = div().size_full().child(setup::page(titlebar, parts, buttons, &p));
        framed(page, &p, window, &mut self.blur)
    }
}
