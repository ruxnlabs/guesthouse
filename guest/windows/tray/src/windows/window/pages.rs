//! The Programs, Readiness and Timeline tabs, each under a page head.

use gpui::prelude::FluentBuilder;
use gpui::{AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px};
use guesthouse_ui::Palette;
use guesthouse_ui::components::BtnKind;

use super::parts::*;
use super::{GuestView, TIMELINE_SHOWN};
use crate::facts::{Label, Tone};
use crate::readiness::Standing;
use crate::timeline as words;
use crate::windows::{GRAPHICS_SETTINGS, timeline};

impl GuestView {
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

    pub(super) fn programs_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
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

    pub(super) fn readiness_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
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

    pub(super) fn timeline_page(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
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
