//! First-run setup, drawn: step one checks this PC, step two takes NVIDIA's driver out of its installer,
//! and the last page is the way to the first machine.

use super::{bar, button, dim, group, heading};
use crate::areas::PageCx;
use crate::areas::new_machine::{CheckMark, CheckRowVm, DriverStepVm, NewMachineAction, SetupVm};
use crate::components::{BtnKind, setting_row};
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px,
};

const STEPS: u32 = 2;
const BAR_WIDTH: f32 = 160.0;

pub(super) fn page(step: &SetupVm, cx: &PageCx) -> Div {
    let close = || button(cx, "su-close", "Close", BtnKind::Ghost, true, NewMachineAction::CloseSetup);
    match step {
        SetupVm::Check { rows, line, more, more_open, can_next } => {
            let rows: Vec<Div> = rows.iter().map(|row| check_row(row, cx)).collect();
            let mut body = div().w_full().flex().flex_col().gap(px(8.0)).children(line_with_more(
                line,
                more.as_deref(),
                *more_open,
                cx,
            ));
            if !rows.is_empty() {
                body = body.child(group(None, "", rows, cx));
            }
            let again =
                button(cx, "su-again", "Check Again", BtnKind::Secondary, true, NewMachineAction::CheckAgain);
            let next =
                button(cx, "su-next", "Next", BtnKind::Primary, *can_next, NewMachineAction::SetupNext);
            let bar = div()
                .w_full()
                .flex()
                .justify_between()
                .child(close())
                .child(super::bar([again, next]).w_auto());
            super::sheet("su-check", heading(Some(&step_line(1)), "Check This PC", "", cx), body, bar, cx)
        }
        SetupVm::Driver(driver) => driver_step(driver, close(), cx),
        SetupVm::Done => {
            let body = div()
                .w_full()
                .pt(px(120.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(22.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(cx.p.text)
                        .child("Guesthouse Is Ready"),
                )
                .child(dim("Make your first machine, with Windows, Ubuntu, Android or another system.", cx))
                .child(button(
                    cx,
                    "su-new-machine",
                    "New Machine",
                    BtnKind::Primary,
                    true,
                    NewMachineAction::SetupNewMachine,
                ));
            super::sheet("su-done", div(), body, bar([close()]), cx)
        }
    }
}

/// A page's line, with an info button after it when there is more to say, and the more under it
/// while it is open.
fn line_with_more(line: &str, more: Option<&str>, open: bool, cx: &PageCx) -> Vec<Div> {
    let p = cx.p;
    let mut top = div().flex().items_center().gap(px(6.0)).child(dim(line, cx));
    if more.is_some() {
        top = top.child(
            div()
                .id("su-more")
                .w(px(17.0))
                .h(px(17.0))
                .flex_shrink_0()
                .rounded_full()
                .border_1()
                .border_color(if open { p.accent } else { p.border_strong })
                .bg(if open { p.accent_bg } else { p.surface0 })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .text_color(if open { p.text } else { p.subtext })
                .cursor(CursorStyle::PointingHand)
                .on_click(cx.on(super::act(NewMachineAction::ExplainSetup)))
                .child("i"),
        );
    }
    let mut out = vec![top];
    if let Some(more) = more.filter(|_| open) {
        let text = div().w_full().rounded(px(8.0)).bg(p.surface0).px(px(10.0)).py(px(8.0));
        out.push(text.text_size(px(12.0)).text_color(p.subtext).child(more.to_owned()));
    }
    out
}

fn step_line(number: u32) -> String {
    format!("Step {number} of {STEPS}")
}

fn driver_step(driver: &DriverStepVm, close: Div, cx: &PageCx) -> Div {
    let choose = button(
        cx,
        "su-choose",
        "Choose",
        BtnKind::Secondary,
        driver.can_choose,
        NewMachineAction::ChooseInstaller,
    );
    let mut rows = vec![setting_row("Driver Installer", &driver.file, choose.into_any_element(), cx.p)];
    if let Some((title, share)) = &driver.progress {
        let progress =
            div().w(px(BAR_WIDTH)).h(px(6.0)).rounded_full().bg(cx.p.surface1).child(
                div().h_full().rounded_full().bg(cx.p.accent).w(px(BAR_WIDTH * share.clamp(0.0, 1.0))),
            );
        let stop = button(cx, "su-stop", "Stop", BtnKind::Secondary, true, NewMachineAction::StopCopying);
        let right = div().flex().items_center().gap(px(8.0)).child(progress).child(stop);
        rows.push(setting_row(title, "", right.into_any_element(), cx.p));
    }
    if let Some(verdict) = &driver.verdict {
        rows.push(check_row(verdict, cx));
    }
    let body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .children(line_with_more(&driver.line, Some(&driver.more), driver.more_open, cx))
        .child(group(None, "", rows, cx));
    let next = button(cx, "su-next", "Next", BtnKind::Primary, driver.can_next, NewMachineAction::SetupNext);
    let bar = div().w_full().flex().justify_between().child(close).child(next);
    super::sheet("su-driver", heading(Some(&step_line(2)), "NVIDIA Driver", "", cx), body, bar, cx)
}

/// A row saying how a check went, its mark at the left, and what to do about it under it.
fn check_row(row: &CheckRowVm, cx: &PageCx) -> Div {
    let p = cx.p;
    let (mark, colour, back) = match row.mark {
        CheckMark::Ok => ("✓", p.green, p.green_bg),
        CheckMark::Warning => ("!", p.amber, p.amber_bg),
        CheckMark::Failed => ("✕", p.red, p.red_bg),
    };
    let badge = div()
        .flex_shrink_0()
        .w(px(22.0))
        .h(px(22.0))
        .rounded_full()
        .bg(back)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.0))
        .font_weight(FontWeight::BOLD)
        .text_color(colour)
        .child(mark);
    let mut words = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text)
                .child(row.title.clone()),
        )
        .child(div().text_size(px(11.5)).text_color(p.subtext).child(row.said.clone()));
    if let Some(fix) = &row.fix {
        words = words.child(div().text_size(px(11.5)).text_color(p.muted).child(fix.clone()));
    }
    div()
        .w_full()
        .py(px(8.0))
        .border_t_1()
        .border_color(p.border)
        .flex()
        .items_start()
        .gap(px(12.0))
        .child(badge)
        .child(words)
}
