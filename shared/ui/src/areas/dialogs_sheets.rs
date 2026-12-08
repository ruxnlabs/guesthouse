//! About Guesthouse, the log and the keyboard shortcuts, in the GTK app's words (`about.rs`,
//! `log_dialog.rs`, `window/actions.rs`).

use super::super::PageCx;
use super::super::dialogs::{AboutVm, DialogsAction, Link, LogVm, ShortcutsVm};
use super::{group_title, sheet};
use crate::components::{BtnKind, DivWhenExt, clickable_btn, copy_line};
use crate::model::UiAction;
use gpui::{
    AnyElement, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, ScrollHandle, Stateful,
    StatefulInteractiveElement, Styled, div, px,
};
use std::cell::{Cell, RefCell};

const WHAT_IT_IS: &str = "Runs VMs that use this PC's GPU while the PC keeps using it too: Windows, Linux, Android \
                          and macOS, on NVIDIA, AMD and Intel cards. Some of these are still previews.";
const LICENCE: &str = "Free software, under the GNU General Public License, version 2 or later.";
const MARKS: &str = "Windows, macOS, Android and the cards' names are trademarks of their owners. Guesthouse isn't \
                     made or endorsed by Microsoft, Apple, Google, NVIDIA, AMD or Intel.";
/// The most of the log's end that is drawn, as one line each.
const LOG_LINES: usize = 1000;

thread_local! {
    /// The log's scroll, kept between frames so it can be sent to the end once per read.
    static LOG_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static LOG_SCROLLED_FOR: Cell<u64> = const { Cell::new(0) };
}

fn centred(text: &str) -> Div {
    div().w_full().text_center().child(text.to_owned())
}

pub(super) fn about(about: &AboutVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let link = |id: &'static str, label: &str, link: Link| {
        clickable_btn(
            id,
            label,
            BtnKind::Secondary,
            true,
            p,
            cx.on(UiAction::Dialogs(DialogsAction::OpenLink(link))),
        )
    };
    let column = div()
        .w_full()
        .px(px(12.0))
        .pb(px(8.0))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(12.0))
        .children(about.icon_svg.map(|svg| {
            let icon = std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Svg, svg.to_vec()));
            gpui::img(icon).size(px(96.0))
        }))
        .child(centred("Guesthouse").text_size(px(26.0)).font_weight(FontWeight::BOLD).text_color(p.text))
        .child(centred(&about.version).text_size(px(13.0)).text_color(p.muted))
        .child(centred(WHAT_IT_IS).text_size(px(13.5)).text_color(p.text))
        .child(
            div()
                .flex()
                .justify_center()
                .gap(px(8.0))
                .child(link("about-web", "Website", Link::Website))
                .child(link("about-issues", "Report a Problem", Link::Issues))
                .child(link("about-discord", "Discord", Link::Discord)),
        )
        .child(centred(LICENCE).text_size(px(11.5)).text_color(p.muted))
        .child(centred(MARKS).text_size(px(11.5)).text_color(p.muted));
    sheet("dlg-about", "", 500.0, cx).child(column)
}

pub(super) fn log(log: &LogVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let scroll = LOG_SCROLL.with(|handle| handle.borrow().clone());
    if log.text.is_some() && LOG_SCROLLED_FOR.with(Cell::get) != log.read {
        LOG_SCROLLED_FOR.with(|read| read.set(log.read));
        scroll.scroll_to_bottom();
    }
    let shown: Vec<&str> = match log.text.as_deref() {
        Some(text) => {
            let all: Vec<&str> = text.lines().collect();
            all[all.len().saturating_sub(LOG_LINES)..].to_vec()
        }
        None => Vec::new(),
    };
    // A click on a line copies it; Copy copies what is shown.
    let lines: Vec<AnyElement> = match log.text.as_deref() {
        None => vec![div().child("Reading the log…").into_any_element()],
        Some("") => vec![div().child("The log is empty.").into_any_element()],
        Some(_) => shown
            .iter()
            .enumerate()
            .map(|(n, line)| {
                copy_line(("log-line", n), line, p, cx.on(UiAction::CopyText((*line).to_owned())))
                    .into_any_element()
            })
            .collect(),
    };
    let copy_all = shown.join("\n");
    let text = div()
        .id("log-text")
        .h(px(440.0))
        .w_full()
        .overflow_y_scroll()
        .overflow_x_hidden()
        .track_scroll(&scroll)
        .rounded(px(8.0))
        .bg(p.surface0)
        .p(px(12.0))
        .font_family(crate::theme::monospace_family())
        .text_size(px(11.5))
        .text_color(p.text)
        .children(lines);
    let under_title = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(div().min_w_0().text_size(px(11.5)).text_color(p.muted).child(log.path.clone()))
        .child(
            div()
                .flex()
                .gap(px(8.0))
                .when(!copy_all.is_empty(), |row| {
                    row.child(clickable_btn(
                        "log-copy",
                        "Copy",
                        BtnKind::Secondary,
                        true,
                        p,
                        cx.on(UiAction::CopyText(copy_all.clone())),
                    ))
                })
                .child(clickable_btn(
                    "log-report",
                    "Send Report…",
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.on(UiAction::OpenReport),
                )),
        );
    sheet("dlg-log", "Log", 760.0, cx).child(under_title).child(text)
}

pub(super) fn shortcuts(keys: &ShortcutsVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let mut body = div().id("keys-scroll").min_h_0().overflow_y_scroll().flex().flex_col().gap(px(2.0));
    for (group, rows) in &keys.groups {
        body = body.child(group_title(group, p));
        for (title, label) in rows {
            body = body.child(
                div()
                    .w_full()
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .child(div().text_size(px(13.0)).text_color(p.text).child(title.clone()))
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(p.surface0)
                            .border_1()
                            .border_color(p.border)
                            .text_size(px(11.5))
                            .text_color(p.subtext)
                            .child(label.clone()),
                    ),
            );
        }
    }
    sheet("dlg-keys", "Keyboard Shortcuts", 480.0, cx).child(body)
}
