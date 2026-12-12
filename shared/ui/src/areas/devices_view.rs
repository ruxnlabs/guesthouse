//! The Devices, apps and advanced area, drawn: its cards, on the tabs `placement.rs` gives them.

use super::devices::{AppsVm, CardVm, DevicesAction, DevicesArea, DevicesRow, ProgramVm, StepperVm};
use super::display_view::rows::{
    Explain, RowText, buttons, card_line, choice_row, first_row, note_row, question, row, switch_row,
    titled_card,
};
use super::placement::CardId;
use super::{Cards, PageCx, SharedEmit};
use crate::components::{BtnKind, card, clickable_btn, stepper, toggle_switch};
use crate::model::{TabId, UiAction};
use crate::theme::Palette;
use gpui::{
    AnyElement, Div, FontWeight, InteractiveElement, IntoElement, ListAlignment, ListState, ObjectFit,
    ParentElement, SharedString, Styled, StyledImage, div, img, px,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// App lists longer than this render inside a virtualized viewport so "Show All" stays smooth.
const VIRTUAL_APPS_THRESHOLD: usize = 12;

struct AppsListCache {
    programs: Arc<Vec<ProgramVm>>,
    list: ListState,
}

impl Default for AppsListCache {
    fn default() -> Self {
        Self { programs: Arc::new(Vec::new()), list: ListState::new(0, ListAlignment::Top, px(120.0)) }
    }
}

thread_local! {
    static APPS_LIST: RefCell<AppsListCache> = RefCell::new(AppsListCache::default());
}

fn cached_programs(programs: &[ProgramVm]) -> (Arc<Vec<ProgramVm>>, ListState) {
    APPS_LIST.with(|slot| {
        let mut cache = slot.borrow_mut();
        if cache.programs.as_slice() != programs {
            cache.programs = Arc::new(programs.to_vec());
            cache.list.reset(cache.programs.len());
        } else if cache.list.item_count() != cache.programs.len() {
            cache.list.reset(cache.programs.len());
        }
        (Arc::clone(&cache.programs), cache.list.clone())
    })
}

fn act(action: DevicesAction) -> UiAction {
    match action {
        DevicesAction::Copy(text) => UiAction::CopyText(text),
        other => UiAction::Devices(other),
    }
}

fn explain_action(id: String) -> UiAction {
    act(DevicesAction::Explain(id))
}

/// Adds the area's cards that `placement.rs` puts on `tab`.
pub(crate) fn sections(tab: TabId, area: &DevicesArea, cx: &PageCx, out: &mut Cards) {
    let explain = Explain { open: area.explained.as_deref(), action: &explain_action };
    let plain = [
        (CardId::Processor, &area.processor),
        (CardId::VideoMemory, &area.video_memory),
        (CardId::Sound, &area.sound),
        (CardId::Guest, &area.guest),
        (CardId::Security, &area.security),
        (CardId::Startup, &area.startup),
        (CardId::Machine, &area.machine),
    ];
    for (id, vm) in plain {
        out.put(tab, id, || vm.as_ref().map(|vm| card_of(vm, cx, &explain)));
    }
    out.put(tab, CardId::Usb, || area.usb.as_ref().map(|vm| usb_card(vm, cx, &explain)));
    out.put_all(tab, CardId::Apps, || {
        let mut page = Vec::new();
        if let Some(apps) = &area.apps {
            apps_page(apps, cx, &explain, &mut page);
        }
        page
    });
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
        DevicesRow::Choice(vm) => choice_row(cx, vm, explain, |key, n| act(DevicesAction::Choose(key, n))),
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
    if vm.programs.len() > VIRTUAL_APPS_THRESHOLD {
        let (programs, list_state) = cached_programs(&vm.programs);
        let emit = cx.emitter();
        let palette = *p;
        list = list.child(
            div().id("apps-list").w_full().h(px(480.0)).overflow_hidden().child(
                gpui::list(list_state, move |ix, _, _| {
                    program_row(&programs[ix], &palette, &emit).into_any_element()
                })
                .size_full(),
            ),
        );
    } else if !vm.programs.is_empty() {
        let emit = cx.emitter();
        for program in &vm.programs {
            list = list.child(program_row(program, p, &emit));
        }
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
fn program_row(vm: &ProgramVm, p: &Palette, emit: &SharedEmit) -> Div {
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
    let open_emit = Rc::clone(emit);
    let open_id = vm.id.clone();
    let open = clickable_btn(
        SharedString::from(format!("app-open-{}", vm.id)),
        if vm.opening { "Opening..." } else { "Open" },
        BtnKind::Secondary,
        vm.can_open && !vm.opening,
        p,
        move |_, w, cx| open_emit(act(DevicesAction::OpenApp(open_id.clone())), w, cx),
    );
    let launcher_emit = Rc::clone(emit);
    let launcher_id = vm.id.clone();
    let next_in_launcher = !vm.in_launcher;
    let launcher = toggle_switch(
        SharedString::from(format!("app-launcher-{}", vm.id)),
        vm.in_launcher,
        true,
        p,
        move |_, w, cx| {
            launcher_emit(act(DevicesAction::Launcher(launcher_id.clone(), next_in_launcher)), w, cx)
        },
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
