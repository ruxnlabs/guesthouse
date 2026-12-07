//! Page builders and visual primitives for the GPUI setup wizard (`ui.rs`).

use gpui::{
    AnyElement, Context, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use guesthouse_ui::Palette;

use crate::engine::{Mode, StepId};
use crate::ui::{EXIT_CANCELLED, EXIT_OPEN_APP, Row, SetupView, Start, State};
use crate::{log, system};

#[derive(Clone, Copy)]
pub enum NoticeKind {
    Info,
    Warning,
    Error,
}

pub fn welcome(
    view: &SetupView,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
    cx: &mut Context<SetupView>,
) {
    let start = &view.start;
    let version = &start.facts.version;
    parts.push(heading(
        "Install Guesthouse",
        &format!(
            "Windows and Linux machines that use your graphics card. Version {version}, into {}.",
            start.ctx.real_dir.display()
        ),
        p,
    ));

    if let Some(installed) = &start.facts.installed {
        let what = match installed.version.as_str() {
            "" => "Guesthouse is installed here already".to_string(),
            v => format!("Guesthouse {v} is installed here already"),
        };
        parts.push(notice_banner(
            NoticeKind::Info,
            None,
            &format!("{what}. It is replaced; your machines are kept."),
            p,
        ));
    }

    let mut items = vec![
        (
            "The Guesthouse service",
            "Starts with Windows and keeps your machines. It runs as the system, as the machines need it to.",
        ),
        (
            "Virtual Machine Platform",
            "The Windows feature the machines run on. It is turned on if it is off, and then Windows has to restart before a machine can run. Hyper-V is not turned on.",
        ),
    ];
    if start.facts.has_app {
        items.push((
            "The Guesthouse app",
            "Where you make and run machines, with a shortcut in Start.",
        ));
    }
    if start.facts.has_screen {
        items.push((
            "A Windows machine's screen",
            "remoteman: its host, which each Windows machine is given, and its viewer, which shows the machine's screen here.",
        ));
    }

    let rows = items
        .iter()
        .enumerate()
        .map(|(i, (title, words))| row(badge(i + 1, State::Waiting, p), title, Some(words), None, p))
        .collect();
    parts.push(card(rows, p));
    parts.push(caption(
        &format!(
            "Your machines are kept in {}, and an update leaves them alone. Settings > Apps > Guesthouse removes the rest again.",
            system::data_dir().display()
        ),
        p,
    ));

    buttons.push(button(
        "setup-cancel",
        "Cancel",
        false,
        true,
        p,
        cx.listener(|v, _, window, cx| v.close_with_exit(Some(EXIT_CANCELLED), window, cx)),
    ));
    buttons.push(button(
        "setup-install",
        "Install",
        true,
        true,
        p,
        cx.listener(|v, _, window, cx| v.start_steps(window, cx)),
    ));
}

pub fn confirm(
    view: &SetupView,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
    cx: &mut Context<SetupView>,
) {
    let start = &view.start;
    let Some(installed) = &start.facts.installed else {
        parts.push(heading(
            "Guesthouse isn't installed",
            &format!(
                "Nothing of it was found on this PC ({} isn't there).",
                start.ctx.real_dir.display()
            ),
            p,
        ));
        buttons.push(button(
            "setup-close-missing",
            "Close",
            true,
            true,
            p,
            cx.listener(|v, _, window, cx| v.close_with_exit(Some(crate::ui::EXIT_DONE), window, cx)),
        ));
        return;
    };

    let version = if installed.version.is_empty() {
        String::new()
    } else {
        format!(" {}", installed.version)
    };
    parts.push(heading(
        "Remove Guesthouse?",
        &format!(
            "Guesthouse{version}, in {}. This is taken away:",
            start.ctx.real_dir.display()
        ),
        p,
    ));

    let mut items = vec![(
        "The Guesthouse service",
        "Stopped first. Each running machine is asked to shut down, which can take a minute.",
    )];
    if start.facts.app_installed {
        items.push(("The Guesthouse app", "With its shortcut in Start."));
    }
    items.push(("Settings > Apps", "Its entry."));

    let rows = items
        .iter()
        .enumerate()
        .map(|(i, (title, words))| row(badge(i + 1, State::Waiting, p), title, Some(words), None, p))
        .collect();
    parts.push(card(rows, p));

    let machines = system::data_dir();
    parts.push(
        div()
            .id("setup-delete-machines")
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor(CursorStyle::PointingHand)
            .on_click(cx.listener(|v, _, _, cx| {
                v.delete_machines = !v.delete_machines;
                cx.notify();
            }))
            .child(
                div()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if view.delete_machines {
                        p.accent
                    } else {
                        p.border_strong
                    })
                    .bg(if view.delete_machines {
                        p.accent
                    } else {
                        p.surface0
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.on_accent)
                    .child(if view.delete_machines { "✓" } else { "" }),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(p.text)
                    .child("Also delete my machines"),
            )
            .into_any_element(),
    );

    parts.push(caption(
        &format!(
            "They are in {}. Left alone, they stay, and installing Guesthouse again finds them. Deleted, they can't be brought back. Virtual Machine Platform is left on, as other programs use it too.",
            machines.display()
        ),
        p,
    ));

    buttons.push(button(
        "setup-cancel",
        "Cancel",
        false,
        true,
        p,
        cx.listener(|v, _, window, cx| v.close_with_exit(Some(EXIT_CANCELLED), window, cx)),
    ));
    buttons.push(button(
        "setup-remove",
        "Remove",
        true,
        true,
        p,
        cx.listener(|v, _, window, cx| v.start_steps(window, cx)),
    ));
}

pub fn running(
    view: &SetupView,
    uninstall: bool,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
) {
    parts.push(heading(
        if uninstall {
            "Removing Guesthouse"
        } else {
            "Installing Guesthouse"
        },
        "This takes a minute or so, longer if machines are running or Windows has to turn a feature on. The window can be closed when it is done.",
        p,
    ));

    if view.close_refused {
        parts.push(notice_banner(
            NoticeKind::Info,
            None,
            "It can't be stopped half way: the window closes when it is done.",
            p,
        ));
    }

    parts.push(steps_card(&view.start, &view.rows, p));
    buttons.push(button("setup-close-busy", "Close", false, false, p, |_, _, _| {}));
}

pub fn done(
    view: &SetupView,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
    cx: &mut Context<SetupView>,
) {
    let start = &view.start;
    let outcome = view.outcome.as_ref();
    if start.ctx.mode == Mode::Uninstall {
        let later = outcome.map(|o| o.at_restart).unwrap_or(0);
        let left = if later == 0 {
            String::new()
        } else {
            format!(" {later} of its files go when Windows restarts.")
        };
        let words = if view.delete_machines {
            format!("The machines are deleted too.{left}")
        } else {
            format!("Your machines are still in {}.{left}", system::data_dir().display())
        };
        parts.push(heading("Guesthouse is removed", &words, p));
        parts.push(steps_card(start, &view.rows, p));
        buttons.push(button(
            "setup-close-done",
            "Close",
            true,
            true,
            p,
            cx.listener(|v, _, window, cx| v.close_with_exit(None, window, cx)),
        ));
    } else {
        let words = if start.facts.has_app {
            "The service is running and starts with Windows. Open the app to make a machine."
        } else {
            "The service is running and starts with Windows."
        };
        parts.push(heading("Guesthouse is installed", words, p));
        if outcome.is_some_and(|o| o.restart_needed) {
            parts.push(notice_banner(
                NoticeKind::Warning,
                Some("Restart Windows"),
                "Virtual Machine Platform was turned on, and Windows has to restart before a machine can run.",
                p,
            ));
        }
        parts.push(steps_card(start, &view.rows, p));
        if start.facts.has_app {
            buttons.push(button(
                "setup-close-done",
                "Close",
                false,
                true,
                p,
                cx.listener(|v, _, window, cx| v.close_with_exit(None, window, cx)),
            ));
            buttons.push(button(
                "setup-open-app",
                "Open Guesthouse",
                true,
                true,
                p,
                cx.listener(|v, _, window, cx| {
                    v.close_with_exit(Some(EXIT_OPEN_APP), window, cx)
                }),
            ));
        } else {
            buttons.push(button(
                "setup-close-done",
                "Close",
                true,
                true,
                p,
                cx.listener(|v, _, window, cx| v.close_with_exit(None, window, cx)),
            ));
        }
    }

    if start.ctx.dry_run {
        parts.push(caption(
            &format!(
                "Dry run: nothing was changed. What would have been done is in {}.",
                log::path().display()
            ),
            p,
        ));
    }
}

pub fn failed(
    view: &SetupView,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
    cx: &mut Context<SetupView>,
) {
    let start = &view.start;
    let uninstall = start.ctx.mode == Mode::Uninstall;
    let outcome = view.outcome.as_ref();

    parts.push(heading(
        if uninstall {
            "Guesthouse couldn't be removed"
        } else {
            "Guesthouse couldn't be installed"
        },
        "It stopped at the step that failed; nothing after it was done.",
        p,
    ));

    let (title, reason) = match outcome.and_then(|o| o.failed.as_ref()) {
        Some((id, reason)) => (
            start
                .plan
                .iter()
                .find(|s| s.id == *id)
                .map(|s| s.title.clone())
                .unwrap_or_default(),
            reason.clone(),
        ),
        None => (
            "The steps".to_string(),
            "they ended without saying how".to_string(),
        ),
    };

    parts.push(notice_banner(
        NoticeKind::Error,
        Some(&format!("{title}: failed")),
        &reason,
        p,
    ));

    let log_file = outcome.map(|o| o.log.clone()).unwrap_or_else(log::path);
    let done = |id: StepId| {
        view.rows
            .iter()
            .zip(&start.plan)
            .any(|(r, s)| s.id == id && r.state == State::Done)
    };
    let next = if uninstall {
        "Settings > Apps > Guesthouse tries again.".to_string()
    } else if done(StepId::Register) || start.facts.installed.is_some() {
        "What was installed so far can be removed in Settings > Apps > Guesthouse.".to_string()
    } else if outcome
        .and_then(|o| o.failed.as_ref())
        .is_some_and(|(id, _)| *id == StepId::Register)
    {
        format!(
            "{} may be left on this PC; installing again replaces it.",
            start.ctx.real_dir.display()
        )
    } else {
        "Nothing was installed.".to_string()
    };

    parts.push(caption(
        &format!("What happened is in {}. {next}", log_file.display()),
        p,
    ));
    parts.push(steps_card(start, &view.rows, p));

    buttons.push(button(
        "setup-open-log",
        "Open the log",
        false,
        true,
        p,
        cx.listener(|v, _, _, _| v.open_log()),
    ));
    buttons.push(button(
        "setup-close-failed",
        "Close",
        true,
        true,
        p,
        cx.listener(|v, _, window, cx| v.close_with_exit(None, window, cx)),
    ));
}

fn steps_card(start: &Start, rows: &[Row], p: &Palette) -> AnyElement {
    let items = start
        .plan
        .iter()
        .zip(rows)
        .enumerate()
        .map(|(i, (step, r))| {
            let words = r.detail.clone().unwrap_or_else(|| step.caption.clone());
            let word = r.word.as_deref().map(|w| {
                let color = match r.state {
                    State::Failed => p.red,
                    _ => p.green,
                };
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(w.to_string())
                    .into_any_element()
            });
            row(badge(i + 1, r.state, p), &step.title, Some(&words), word, p)
        })
        .collect();
    card(items, p)
}

fn heading(title: &str, line: &str, p: &Palette) -> AnyElement {
    div()
        .pt(px(4.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(22.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(p.subtext)
                .child(line.to_string()),
        )
        .into_any_element()
}

fn caption(text: &str, p: &Palette) -> AnyElement {
    div()
        .text_size(px(12.0))
        .text_color(p.muted)
        .child(text.to_string())
        .into_any_element()
}

pub fn notice_banner(kind: NoticeKind, title: Option<&str>, message: &str, p: &Palette) -> AnyElement {
    let (bg, border, fg) = match kind {
        NoticeKind::Info => (p.accent_bg, p.accent, p.text),
        NoticeKind::Warning => (p.amber_bg, p.amber, p.amber),
        NoticeKind::Error => (p.red_bg, p.red, p.red),
    };
    let mut box_div = div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .flex_col()
        .gap(px(2.0));
    if let Some(title) = title {
        box_div = box_div.child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .child(title.to_string()),
        );
    }
    box_div
        .child(
            div()
                .text_size(px(12.0))
                .text_color(p.text)
                .child(message.to_string()),
        )
        .into_any_element()
}

fn card(rows: Vec<Div>, p: &Palette) -> AnyElement {
    let mut list = div()
        .w_full()
        .rounded(px(10.0))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .flex()
        .flex_col()
        .overflow_hidden();

    for (i, r) in rows.into_iter().enumerate() {
        let wrapped = if i > 0 {
            r.border_t_1().border_color(p.border)
        } else {
            r
        };
        list = list.child(wrapped);
    }
    list.into_any_element()
}

fn row(
    badge_el: AnyElement,
    title: &str,
    words: Option<&str>,
    right: Option<AnyElement>,
    p: &Palette,
) -> Div {
    let mut text_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_string()),
        );
    if let Some(words) = words.filter(|w| !w.is_empty()) {
        text_col = text_col.child(
            div()
                .text_size(px(12.0))
                .text_color(p.subtext)
                .child(words.to_string()),
        );
    }

    let mut r = div()
        .w_full()
        .px(px(14.0))
        .py(px(11.0))
        .flex()
        .items_center()
        .gap(px(12.0))
        .child(div().flex_shrink_0().child(badge_el))
        .child(text_col);
    if let Some(right) = right {
        r = r.child(div().flex_shrink_0().child(right));
    }
    r
}

fn badge(n: usize, state: State, p: &Palette) -> AnyElement {
    let (border, bg, fg, label): (_, _, _, String) = match state {
        State::Waiting => (p.border_strong, p.surface0, p.subtext, n.to_string()),
        State::Working => (p.amber, p.amber_bg, p.amber, "…".into()),
        State::Done => (p.green, p.green_bg, p.green, "✓".into()),
        State::Failed => (p.red, p.red_bg, p.red, "×".into()),
    };
    div()
        .w(px(24.0))
        .h(px(24.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(label)
        .into_any_element()
}

fn button(
    id: &'static str,
    text: &str,
    accent: bool,
    enabled: bool,
    p: &Palette,
    on_press: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (bg, fg, border) = match (accent, enabled) {
        (_, false) => (p.surface0, p.muted, p.border),
        (true, true) => (p.accent, p.on_accent, p.accent),
        (false, true) => (p.surface0, p.text, p.border_strong),
    };
    let mut btn = div()
        .id(SharedString::from(id))
        .min_w(px(96.0))
        .h(px(32.0))
        .px(px(14.0))
        .rounded(px(7.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(text.to_string());
    if enabled {
        btn = btn
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.opacity(0.88))
            .on_click(on_press);
    }
    btn.into_any_element()
}
