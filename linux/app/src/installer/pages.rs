//! The window's pages, in the Windows installer's pieces and with its words where the step is the
//! same: checking this PC, the plan (the Windows installer's welcome), installing, and a failure.

use super::flow::{Page, STEPS, Step};
use super::view::InstallView;
use gpui::{
    AnyElement, Context, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use guesthouse_app_core::payload_install::{Fact, Plan};
use guesthouse_ui::Palette;
use guesthouse_ui::setup::{
    self, NoticeKind, State, badge, button, caption, card, heading, notice_banner, plain_row, row,
};

/// The command root runs is shown as a terminal would show it.
const MONO: &str = "Liberation Mono";

type Parts = Vec<AnyElement>;

/// The page the flow is on.
pub fn build(
    view: &InstallView,
    p: &Palette,
    parts: &mut Parts,
    buttons: &mut Parts,
    cx: &mut Context<InstallView>,
) {
    match (view.flow.page, &view.flow.plan) {
        (Page::Checking, _) => checking(view, p, parts, buttons, cx),
        (Page::Plan, Some(plan)) => plan_page(view, plan, p, parts, buttons, cx),
        (Page::Plan, None) => checking(view, p, parts, buttons, cx),
        (Page::Installing, _) => setup::progress(
            "Installing Guesthouse",
            "This takes a minute. If a part needs root, a window asks for your password.",
            view.flow
                .close_refused
                .then_some("It can't be stopped half way: the window closes when it is done."),
            steps(view, p),
            p,
            parts,
            buttons,
        ),
        (Page::Failed, _) => failed(view, p, parts, buttons, cx),
    }
}

fn steps(view: &InstallView, p: &Palette) -> AnyElement {
    setup::steps_card(STEPS.iter().copied(), &view.flow.rows, p)
}

fn checking(
    view: &InstallView,
    p: &Palette,
    parts: &mut Parts,
    buttons: &mut Parts,
    cx: &mut Context<InstallView>,
) {
    parts.push(heading("Checking this PC", "This takes a few seconds.", p));
    parts.push(steps(view, p));
    plan_buttons(false, p, buttons, cx);
}

/// Use a Terminal, Cancel and Install, which only the plan can press.
fn plan_buttons(ready: bool, p: &Palette, buttons: &mut Parts, cx: &mut Context<InstallView>) {
    buttons.push(button(
        "setup-terminal",
        "Use a Terminal",
        false,
        true,
        p,
        cx.listener(|view, _, window, cx| view.use_terminal(window, cx)),
    ));
    buttons.push(button(
        "setup-cancel",
        "Cancel",
        false,
        true,
        p,
        cx.listener(|view, _, window, cx| view.close(window, cx)),
    ));
    buttons.push(button(
        "setup-install",
        "Install",
        true,
        ready,
        p,
        cx.listener(|view, _, _, cx| view.install(cx)),
    ));
}

fn section(title: &str, p: &Palette) -> AnyElement {
    div()
        .pt(px(4.0))
        .mb(px(-6.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.subtext)
        .child(title.to_string())
        .into_any_element()
}

/// A fact's value, and what to do about it under it when there is something.
fn fact_words(fact: &Fact) -> String {
    [fact.value.as_str(), fact.hint.as_str()]
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn plan_page(
    view: &InstallView,
    plan: &Plan,
    p: &Palette,
    parts: &mut Parts,
    buttons: &mut Parts,
    cx: &mut Context<InstallView>,
) {
    parts.push(heading(
        &plan.title(),
        "Windows and Linux machines that use your graphics card. All of it goes in your own folders, and your machines and settings stay as they are.",
        p,
    ));
    // First, as the plan's own notes speak of the checks above them.
    if !plan.pc.is_empty() {
        parts.push(section("This PC", p));
        parts.push(checked_card(view, plan, p, cx));
    }
    parts.push(section("What goes where", p));
    let places = plan
        .places
        .iter()
        .enumerate()
        .map(|(i, place)| {
            row(badge(i + 1, State::Waiting, p), &place.label, Some(&fact_words(place)), None, p)
        })
        .collect();
    parts.push(card(places, p));
    parts.push(section("Root", p));
    root_part(plan, p, parts);
    parts.push(caption(
        "Afterwards this installer isn't needed any more: Guesthouse will be in your apps, and it updates itself from there. You can delete this file.",
        p,
    ));
    plan_buttons(true, p, buttons, cx);
}

/// What was checked, folded until it is asked for.
fn checked_card(view: &InstallView, plan: &Plan, p: &Palette, cx: &mut Context<InstallView>) -> AnyElement {
    let open = view.flow.show_checked;
    let toggle = div()
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.accent)
        .child(if open { "Hide" } else { "Show" })
        .into_any_element();
    let words = format!("{} things, read only: nothing here changes anything.", plan.pc.len());
    let header = div().child(
        div()
            .id("setup-checked")
            .cursor(CursorStyle::PointingHand)
            .on_click(cx.listener(|view, _, _, cx| {
                view.flow.show_checked = !view.flow.show_checked;
                cx.notify();
            }))
            .child(plain_row("What was checked", Some(&words), Some(toggle), p)),
    );
    let mut rows: Vec<Div> = vec![header];
    if open {
        rows.extend(plan.pc.iter().map(|fact| plain_row(&fact.label, Some(&fact_words(fact)), None, p)));
    }
    card(rows, p)
}

/// Root's part: why it's needed, and the exact command, which the password window only names as `sh`.
fn root_part(plan: &Plan, p: &Palette, parts: &mut Parts) {
    let notes = plan.root_notes.iter().map(|note| plain_row(note, None, None, p));
    let Some(command) = &plan.root_command else {
        let mut rows = vec![plain_row("Nothing here needs your password", None, None, p)];
        rows.extend(notes);
        parts.push(card(rows, p));
        return;
    };
    parts.push(notice_banner(
        NoticeKind::Info,
        Some("Your password, once"),
        "A window asks for your password once, then this one command runs as root. It's the same command a terminal install would show.",
        p,
    ));
    let shown = div()
        .w_full()
        .px(px(14.0))
        .py(px(11.0))
        .bg(p.well_bg)
        .font_family(MONO)
        .text_size(px(11.5))
        .text_color(p.text)
        .child(command.clone());
    let mut rows: Vec<Div> = notes.collect();
    rows.push(shown);
    parts.push(card(rows, p));
}

fn failed(
    view: &InstallView,
    p: &Palette,
    parts: &mut Parts,
    buttons: &mut Parts,
    cx: &mut Context<InstallView>,
) {
    let Some((step, words)) = &view.flow.failed else { return };
    let log = view.log_file();
    let (title, line, next) = match step {
        Step::Check => (
            "Guesthouse couldn't be installed",
            "It stopped at the step that failed; nothing after it was done.",
            "Nothing was installed.",
        ),
        Step::Install => (
            "Guesthouse couldn't be installed",
            "It stopped at the step that failed; nothing after it was done.",
            "A terminal install shows each step as it goes, and sudo asks for your password there.",
        ),
        Step::Open => ("Guesthouse is installed", "It didn't start from here.", "It is in your apps."),
    };
    setup::failure(
        title,
        line,
        &format!("{}: failed", STEPS[*step as usize].0),
        words,
        &format!("What happened is in {}. {next}", log.display()),
        steps(view, p),
        p,
        parts,
    );
    if !view.flow.can_try_again() {
        buttons.push(button(
            "setup-close-failed",
            "Close",
            true,
            true,
            p,
            cx.listener(|view, _, window, cx| view.close(window, cx)),
        ));
        return;
    }
    buttons.push(button(
        "setup-terminal",
        "Use a Terminal",
        false,
        true,
        p,
        cx.listener(|view, _, window, cx| view.use_terminal(window, cx)),
    ));
    buttons.push(button(
        "setup-close-failed",
        "Close",
        false,
        true,
        p,
        cx.listener(|view, _, window, cx| view.close(window, cx)),
    ));
    buttons.push(button(
        "setup-again",
        "Try Again",
        true,
        true,
        p,
        cx.listener(|view, _, _, cx| view.check(cx)),
    ));
}
