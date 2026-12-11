//! Page builders and visual primitives for the GPUI setup wizard (`ui.rs`).

use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use guesthouse_ui::Palette;
use guesthouse_ui::setup::{self, badge, button, caption, card, heading, row};
pub use guesthouse_ui::setup::{NoticeKind, notice_banner};

use crate::engine::{Mode, StepId};
use crate::ui::{EXIT_CANCELLED, EXIT_OPEN_APP, Row, SetupView, Start, State};
use crate::{log, product, system};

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
        &format!("Install {}", product::NAME),
        &format!("{} Version {version}, into {}.", product::SUMMARY, start.ctx.real_dir.display()),
        p,
    ));

    if let Some(installed) = &start.facts.installed {
        let what = match installed.version.as_str() {
            "" => format!("{} is installed here already", product::NAME),
            v => format!("{} {v} is installed here already", product::NAME),
        };
        parts.push(notice_banner(NoticeKind::Info, None, &format!("{what}. {}", product::REPLACED), p));
    }

    let items = product::installs(start.facts.has_app, start.facts.has_screen);

    let rows = items
        .iter()
        .enumerate()
        .map(|(i, (title, words))| row(badge(i + 1, State::Waiting, p), title, Some(words), None, p))
        .collect();
    parts.push(card(rows, p));
    parts.push(caption(&product::welcome_note(), p));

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
            &format!("{} isn't installed", product::NAME),
            &format!("Nothing of it was found on this PC ({} isn't there).", start.ctx.real_dir.display()),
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

    let version =
        if installed.version.is_empty() { String::new() } else { format!(" {}", installed.version) };
    parts.push(heading(
        &format!("Remove {}?", product::NAME),
        &format!("{}{version}, in {}. This is taken away:", product::NAME, start.ctx.real_dir.display()),
        p,
    ));

    let items = product::removes(start.facts.app_installed);

    let rows = items
        .iter()
        .enumerate()
        .map(|(i, (title, words))| row(badge(i + 1, State::Waiting, p), title, Some(words), None, p))
        .collect();
    parts.push(card(rows, p));

    // Only a PC keeps machines that removing it could delete.
    if product::KEEPS_MACHINES {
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
                        .border_color(if view.delete_machines { p.accent } else { p.border_strong })
                        .bg(if view.delete_machines { p.accent } else { p.surface0 })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.on_accent)
                        .child(if view.delete_machines { "✓" } else { "" }),
                )
                .child(div().text_size(px(13.0)).text_color(p.text).child("Also delete my machines"))
                .into_any_element(),
        );

        parts.push(caption(
            &format!(
                "They are in {}. Left alone, they stay, and installing Guesthouse again finds them. Deleted, they can't be brought back. Virtual Machine Platform is left on, as other programs use it too.",
                machines.display()
            ),
            p,
        ));
    }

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
    setup::progress(
        &format!("{} {}", if uninstall { "Removing" } else { "Installing" }, product::NAME),
        product::PROGRESS,
        view.close_refused.then_some("It can't be stopped half way: the window closes when it is done."),
        steps_card(&view.start, &view.rows, p),
        p,
        parts,
        buttons,
    );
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
        let words = if !product::KEEPS_MACHINES {
            left.trim_start().to_string()
        } else if view.delete_machines {
            format!("The machines are deleted too.{left}")
        } else {
            format!("Your machines are still in {}.{left}", system::data_dir().display())
        };
        parts.push(heading(&format!("{} is removed", product::NAME), &words, p));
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
        let words = product::installed(start.facts.has_app);
        parts.push(heading(&format!("{} is installed", product::NAME), words, p));
        if outcome.is_some_and(|o| o.restart_needed) {
            parts.push(notice_banner(
                NoticeKind::Warning,
                Some("Restart Windows"),
                product::RESTART_NOTICE,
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
                product::OPEN_APP,
                true,
                true,
                p,
                cx.listener(|v, _, window, cx| v.close_with_exit(Some(EXIT_OPEN_APP), window, cx)),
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

    let (title, reason) = match outcome.and_then(|o| o.failed.as_ref()) {
        Some((id, reason)) => (
            start.plan.iter().find(|s| s.id == *id).map(|s| s.title.clone()).unwrap_or_default(),
            reason.clone(),
        ),
        None => ("The steps".to_string(), "they ended without saying how".to_string()),
    };

    let log_file = outcome.map(|o| o.log.clone()).unwrap_or_else(log::path);
    let done =
        |id: StepId| view.rows.iter().zip(&start.plan).any(|(r, s)| s.id == id && r.state == State::Done);
    let next = if uninstall {
        format!("Settings > Apps > {} tries again.", product::NAME)
    } else if done(StepId::Register) || start.facts.installed.is_some() {
        format!("What was installed so far can be removed in Settings > Apps > {}.", product::NAME)
    } else if outcome.and_then(|o| o.failed.as_ref()).is_some_and(|(id, _)| *id == StepId::Register) {
        format!("{} may be left on this PC; installing again replaces it.", start.ctx.real_dir.display())
    } else {
        "Nothing was installed.".to_string()
    };

    setup::failure(
        &format!("{} couldn't be {}", product::NAME, if uninstall { "removed" } else { "installed" }),
        "It stopped at the step that failed; nothing after it was done.",
        &format!("{title}: failed"),
        &reason,
        &format!("What happened is in {}. {next}", log_file.display()),
        steps_card(start, &view.rows, p),
        p,
        parts,
    );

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
    setup::steps_card(start.plan.iter().map(|s| (s.title.as_str(), s.caption.as_str())), rows, p)
}
