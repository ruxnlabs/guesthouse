//! New Machine as the Windows app asks it, all on one sheet: the system to make, what it is installed
//! from, its hardware, its network and what happens then. The Mac and Linux apps ask it in two steps
//! (`areas/new_machine_view.rs`), made of the same pieces.

use crate::areas::new_machine_view::parts::{SHEET, field_row, foot_with, lead, path_row, small};
use crate::areas::{Emit, PageCx};
use crate::components::{BtnKind, Section, large_btn, section, segmented, setting_block};
use crate::local::{Filter, Room};
use crate::model::{AppModel, HostText, NewMachineVm, UiAction};
use crate::new_machine_sections::{drive_sections, hardware, making, network, what_happens};
use crate::sheet::{scroll, sheet};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{AnyElement, App, Div, IntoElement, ParentElement, Stateful, Styled, Window, div, px};
use std::rc::Rc;
use std::sync::Arc;

/// The space the sheet leaves over and under itself.
const BESIDE: f32 = 24.0;

/// The sheet, for a caller with no [`PageCx`]. SHIM, gone once the window gives it one: this makes one
/// with the little that a sheet asks of it, and lets the space the sheet is in bound it.
pub fn render_new_machine_modal(
    host: &HostText,
    nm: &NewMachineVm,
    focus: &FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut Window, &mut App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut Window, &mut App)> + Copy,
) -> Div {
    let model = AppModel { host: host.clone(), new_machine: nm.clone(), ..AppModel::default() };
    let emit = || -> Emit { emit_clone() };
    let cx = PageCx {
        model: &model,
        p,
        focus,
        on_focus: Arc::new(on_focus_field),
        emit: &emit,
        perform: Rc::new(|_, _, _| {}),
        room: Room { width: f32::MAX, height: f32::MAX, bar: false },
        menu: None,
        menu_at: None,
        picker: None,
        all_machines: false,
        filter: Filter::All,
    };
    div()
        .h_full()
        .py(px(BESIDE))
        .flex()
        .flex_col()
        .justify_center()
        .child(render_new_machine(&cx).max_h_full())
}

/// The sheet of `cx.model.new_machine`.
pub(crate) fn render_new_machine(cx: &PageCx) -> Stateful<Div> {
    let nm = &cx.model.new_machine;
    let form = scroll("nm-scroll").child(systems(nm, cx)).child(made_from(nm, cx));
    let form = if nm.drive_mode { form.children(drive_sections(nm, cx)) } else { form };
    let form = form.child(hardware(nm, cx)).child(network(nm, cx)).children(what_happens(nm, cx));
    sheet("modal-new-machine", "New Machine", SHEET, cx)
        .child(form)
        .children(making(nm, cx))
        .child(buttons(nm, cx))
}

/// Cancel and Create Machine, and what the form still needs.
fn buttons(nm: &NewMachineVm, cx: &PageCx) -> Div {
    let needed = (!nm.missing_lines.is_empty() && nm.making_lines.is_empty())
        .then(|| format!("Needed: {}", nm.missing_lines.join(" ")));
    // Closing the sheet doesn't stop a machine that is being made.
    let close = if nm.creating { "Close" } else { "Cancel" };
    let close = large_btn("nm-cancel", close, BtnKind::Secondary, true, cx.p, cx.on(UiAction::CloseModal));
    let create = large_btn(
        "nm-create",
        if nm.creating { "Creating…" } else { "Create Machine" },
        BtnKind::Primary,
        !nm.creating && nm.missing_lines.is_empty(),
        cx.p,
        cx.on(UiAction::SubmitNewMachine),
    );
    let needed = needed.as_deref().map(|needed| (needed, cx.p.amber));
    foot_with(needed, None, [close.into_any_element(), create.into_any_element()])
}

/// One choice of `labels` that waits while a machine is being made.
pub(crate) fn choice(
    id: &str,
    labels: &[String],
    chosen: usize,
    action: fn(usize) -> UiAction,
    cx: &PageCx,
) -> AnyElement {
    let can = !cx.model.new_machine.creating;
    let choices = segmented(id, labels, Some(chosen), can, cx.p, |n| cx.on(action(n)));
    div().w_full().flex().child(choices).into_any_element()
}

/// A field, or with `browse` a field for a path and the button that looks for one.
pub(crate) fn field(
    id: &'static str,
    which: TextFieldId,
    value: &str,
    hint: &str,
    cx: &PageCx,
) -> AnyElement {
    cx.text_field(id, which, value, hint).into_any_element()
}

pub(crate) fn browse(id: &'static str, action: UiAction, cx: &PageCx) -> AnyElement {
    small(id, "Browse…", !cx.model.new_machine.creating, action, cx).into_any_element()
}

/// The systems to choose from, and a line about the chosen one.
fn systems(nm: &NewMachineVm, cx: &PageCx) -> Div {
    let labels: Vec<String> = nm.systems.iter().map(|system| system.label.clone()).collect();
    let hint = nm.systems.get(nm.system_index).map(|system| system.hint.as_str());
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(choice("nm-sys", &labels, nm.system_index, UiAction::SelectNewSystem, cx))
        .children(hint.filter(|hint| !hint.is_empty()).map(|hint| lead(hint, cx)))
}

/// The name, the edition or desktop, the installer, the account and the disk's folder.
fn made_from(nm: &NewMachineVm, cx: &PageCx) -> Section {
    let p = cx.p;
    let name =
        field("nm-name-input", TextFieldId::NewMachineName, &nm.name, "e.g. win-dev or ubuntu-lab", cx);
    let mut rows = section("", p).child(field_row("Name", "", None, name, cx));
    if nm.is_linux && !nm.desktops.is_empty() {
        let desktops = choice("nm-desk", &nm.desktops, nm.desktop_index, UiAction::SelectNewDesktop, cx);
        rows = rows.child(setting_block("Desktop", "", desktops, p));
    }
    if nm.is_windows && !nm.editions.is_empty() {
        let editions = choice("nm-ed", &nm.editions, nm.edition_index, UiAction::SelectNewEdition, cx);
        rows = rows.child(setting_block("Windows Edition", "", editions, p));
    }
    if nm.drive_mode {
        return rows;
    }
    if nm.systems.get(nm.system_index).is_some_and(|system| system.needs_installer) {
        let hint = "Select an .iso, .wim or .esd file…";
        let path = field("nm-iso-input", TextFieldId::NewMachineInstaller, &nm.installer_path, hint, cx);
        let look = browse("nm-browse-iso", UiAction::BrowseInstallerIso, cx);
        rows = rows.child(path_row("Installer", "An ISO or an install image.", path, look, cx));
    }
    let user = field("nm-user-input", TextFieldId::NewMachineUser, &nm.user, "Default user account", cx);
    let hint = &cx.model.host.location_placeholder;
    let place = field("nm-loc-input", TextFieldId::NewMachineLocation, &nm.location, hint, cx);
    let look = browse("nm-browse-loc", UiAction::BrowseNewLocation, cx);
    rows.child(field_row("Administrator", "Leave empty for the default.", None, user, cx)).child(path_row(
        "Disk Location",
        "Leave empty for the default folder.",
        place,
        look,
        cx,
    ))
}
