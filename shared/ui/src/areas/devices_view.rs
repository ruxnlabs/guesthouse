//! The Devices, apps and advanced area, drawn: the cards it puts on a machine's tabs, where the GTK
//! app's settings have them. Overview: the machine's figures, Guest, Machine. Advanced: Processor and
//! Memory, Security. Devices: USB Devices. Apps: app windows.

use super::devices::{AppsVm, CardVm, DevicesAction, DevicesArea, DevicesRow, ProgramVm, StepperVm};
use super::display_view::rows::{
    Explain, RowText, buttons, card_line, first_row, note_row, question, row, switch_row, titled_card,
};
use super::{Cards, PageCx, place};
use crate::components::{BtnKind, card, clickable_btn, stepper, toggle_switch};
use crate::model::{TabId, UiAction};
use gpui::{
    AnyElement, Div, FontWeight, IntoElement, ObjectFit, ParentElement, SharedString, Styled, StyledImage,
    div, img, px,
};

fn act(action: DevicesAction) -> UiAction {
    match action {
        DevicesAction::Copy(text) => UiAction::CopyText(text),
        other => UiAction::Devices(other),
    }
}

fn explain_action(id: String) -> UiAction {
    act(DevicesAction::Explain(id))
}

/// Adds the area's cards for `tab` to `out`, below the tab's own.
pub(crate) fn sections(tab: TabId, area: &DevicesArea, cx: &PageCx, out: &mut Cards) {
    let explain = Explain { open: area.explained.as_deref(), action: &explain_action };
    let cards: &[(u32, &Option<CardVm<DevicesRow>>)] = match tab {
        TabId::Overview => &[
            (place::OVERVIEW_FIGURES, &area.figures),
            (place::OVERVIEW_GUEST, &area.guest),
            (place::OVERVIEW_MACHINE, &area.machine),
        ],
        TabId::Advanced => {
            &[(place::ADVANCED_PROCESSOR, &area.processor), (place::ADVANCED_SECURITY, &area.security)]
        }
        _ => &[],
    };
    for (at, vm) in cards {
        if let Some(vm) = vm {
            out.push(*at, card_of(vm, cx, &explain));
        }
    }
    // The Devices tab's USB card comes after the sharing cards, as in the GTK app: it names no place.
    if tab == TabId::Devices
        && let Some(vm) = &area.usb
    {
        out.push(Cards::UNPLACED, usb_card(vm, cx, &explain));
    }
    if tab == TabId::Apps
        && let Some(apps) = &area.apps
    {
        let mut page = Vec::new();
        apps_page(apps, cx, &explain, &mut page);
        for card in page {
            out.push(Cards::UNPLACED, card);
        }
    }
}

fn card_of(vm: &CardVm<DevicesRow>, cx: &PageCx, explain: &Explain) -> Div {
    let mut out = titled_card(cx, &vm.title, &vm.note);
    for each in &vm.rows {
        out = out.child(devices_row(each, cx, explain));
    }
    out
}

/// The USB Devices card: its title with Look Again beside it, as the GTK group's header had, then
/// what it says in plain words, then the devices.
fn usb_card(vm: &CardVm<DevicesRow>, cx: &PageCx, explain: &Explain) -> Div {
    let p = cx.p;
    let mut out = card(p)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(vm.title.clone()),
                )
                .child(clickable_btn(
                    "usb-look-again",
                    "Look Again",
                    BtnKind::Secondary,
                    true,
                    p,
                    cx.on(act(DevicesAction::LookAtUsb)),
                )),
        )
        .child(card_line(cx, &vm.note, false));
    for each in &vm.rows {
        out = out.child(devices_row(each, cx, explain));
    }
    out
}

fn devices_row(each: &DevicesRow, cx: &PageCx, explain: &Explain) -> Div {
    match each {
        DevicesRow::Switch(vm) => switch_row(cx, vm, explain, |key| act(DevicesAction::Toggle(key))),
        DevicesRow::Note(vm) => note_row(cx, vm, explain, act),
        DevicesRow::Stepper(vm) => stepper_row(vm, cx, explain),
        DevicesRow::Question(vm) => {
            question(cx, vm, act(DevicesAction::Answer(true)), act(DevicesAction::Answer(false)))
        }
    }
}

fn stepper_row(vm: &StepperVm, cx: &PageCx, explain: &Explain) -> Div {
    let id = format!("{:?}", vm.key);
    let control = stepper(
        &id,
        &vm.value,
        vm.can_less,
        vm.can_more,
        cx.p,
        cx.on(act(DevicesAction::Step(vm.key, -1))),
        cx.on(act(DevicesAction::Step(vm.key, 1))),
    );
    let text = RowText { id: &id, title: &vm.title, subtitle: &vm.subtitle, info: &vm.info };
    row(cx, text, explain, Some(control.into_any_element()), None)
}

/// The Apps tab: the switch, then the programs, then the footnote, as the GTK page has them.
fn apps_page(vm: &AppsVm, cx: &PageCx, explain: &Explain, out: &mut Vec<AnyElement>) {
    let p = cx.p;
    let switch = switch_row(cx, &vm.switch, explain, |key| act(DevicesAction::Toggle(key)));
    let mut top = card(p).child(first_row(switch));
    if let Some(note) = &vm.note {
        top = top.child(card_line(cx, note, false));
    }
    out.push(top.into_any_element());
    let mut list = card(p).child(
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child(vm.heading.clone()),
            )
            .child(div().text_size(px(11.5)).text_color(p.muted).child(vm.count.clone().unwrap_or_default())),
    );
    if let Some(message) = &vm.message {
        let mut line = div()
            .w_full()
            .py(px(8.0))
            .border_t_1()
            .border_color(p.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(div().flex_1().min_w_0().text_size(px(12.5)).text_color(p.subtext).child(message.clone()));
        if vm.try_again {
            line = line.child(clickable_btn(
                "apps-try-again",
                "Try Again",
                BtnKind::Secondary,
                true,
                p,
                cx.on(act(DevicesAction::LookAtApps)),
            ));
        }
        list = list.child(line);
    }
    for program in &vm.programs {
        list = list.child(program_row(program, cx));
    }
    if let Some(more) = &vm.more {
        let show = vec![super::devices::ButtonVm {
            label: "Show All".to_owned(),
            action: DevicesAction::ShowAllApps,
            enabled: true,
            destructive: false,
        }];
        let text = RowText { id: "apps-more", title: more, subtitle: "", info: "" };
        list = list.child(row(
            cx,
            text,
            explain,
            Some(buttons(cx, "apps-more", &show, act).into_any_element()),
            None,
        ));
    }
    out.push(list.into_any_element());
    out.push(
        div()
            .px(px(4.0))
            .text_size(px(12.0))
            .text_color(p.subtext)
            .child(vm.footnote.clone())
            .into_any_element(),
    );
}

const ICON_SIZE: f32 = 32.0;

/// A program: its icon, name and windows, Open, and whether it is in the launcher.
fn program_row(vm: &ProgramVm, cx: &PageCx) -> Div {
    let p = cx.p;
    let icon: AnyElement = match &vm.icon {
        Some(image) => {
            img(image.clone()).size(px(ICON_SIZE)).object_fit(ObjectFit::Contain).into_any_element()
        }
        None => div()
            .size(px(ICON_SIZE))
            .rounded(px(7.0))
            .bg(p.surface1)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(14.0))
            .text_color(p.subtext)
            .child(vm.name.chars().next().map(String::from).unwrap_or_default())
            .into_any_element(),
    };
    let open = clickable_btn(
        SharedString::from(format!("app-open-{}", vm.id)),
        if vm.opening { "Opening..." } else { "Open" },
        BtnKind::Secondary,
        vm.can_open && !vm.opening,
        p,
        cx.on(act(DevicesAction::OpenApp(vm.id.clone()))),
    );
    let launcher = toggle_switch(
        SharedString::from(format!("app-launcher-{}", vm.id)),
        vm.in_launcher,
        true,
        p,
        cx.on(act(DevicesAction::Launcher(vm.id.clone(), !vm.in_launcher))),
    );
    div()
        .w_full()
        .py(px(8.0))
        .border_t_1()
        .border_color(p.border)
        .flex()
        .items_center()
        .gap(px(12.0))
        .child(div().flex_shrink_0().child(icon))
        .child(
            div()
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
                        .child(vm.name.clone()),
                )
                .child(div().text_size(px(11.5)).text_color(p.subtext).child(vm.subtitle.clone())),
        )
        .child(open)
        .child(div().text_size(px(11.5)).text_color(p.subtext).child("In Launcher"))
        .child(launcher)
}
