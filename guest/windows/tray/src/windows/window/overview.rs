//! The Overview tab: the welcome, the verdict, the four tiles, the Graphics and Sharing cards, the
//! quick actions, and the tab bar over every page.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use guesthouse_ui::Palette;
use guesthouse_ui::components::BtnKind;
use guesthouse_ui::setup::notice_banner;

use super::parts::*;
use super::{GuestView, Tab};
use crate::facts::{self, Facts, Label, Tone, Tools};
use crate::verdict::{self, Row};
use crate::windows::{DISPLAY_SETTINGS, GRAPHICS_SETTINGS};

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

    pub(super) fn notice(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    pub(super) fn tab_bar(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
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

    pub(super) fn overview(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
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
