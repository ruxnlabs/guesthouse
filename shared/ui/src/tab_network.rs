//! The Windows app's Network page: whether and how the machine is connected, with what bridging needs
//! of Hyper-V, and the port forwards. What is changed here waits in the window's note of unsaved
//! changes, which saves it.

use crate::areas::Emit;
use crate::components::{
    BtnKind, Section, clickable_btn, notice_banner, row_words, section, section_block, segmented,
    setting_block, setting_row, text_field_box, toggle_switch,
};
use crate::model::{AppModel, MachineVm, NetworkDraftVm, PortForwardVm, UiAction};
use crate::tab_hardware::{on, page_column, start};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{App, Div, IntoElement, ParentElement, SharedString, Styled, Window, div, px};

/// Room for a port's five digits, or the field's name while it is empty.
const PORT_WIDTH: f32 = 104.0;
/// The protocols a forward can have, in the order their choice shows them.
const PROTOCOLS: [&str; 2] = ["TCP", "UDP"];

const HYPER_V_OFF: &str = "Bridged networking needs Windows' Hyper-V virtual switch, which is off.";
const HYPER_V_RESTART: &str =
    "Hyper-V was turned on. Restart Windows to finish setting up bridged networking.";

/// Draws the Network page.
pub fn render_network(
    _model: &AppModel,
    m: &MachineVm,
    focus: &FieldFocus,
    p: &Palette,
    on_focus: impl Fn(TextFieldId, &mut Window, &mut App) + Clone + 'static,
    emit: &dyn Fn() -> Emit,
) -> Div {
    let net = &m.network;
    let mut forwards = section("Port Forwards", p).note("From a port of this PC to a port of the machine.");
    if net.forwards.is_empty() {
        forwards = forwards.child(section_block(p).child(row_words("No port forwards yet", "", p)));
    }
    page_column(net.dirty || net.saving).child(connection(m, p, emit)).child(
        forwards
            .children(net.forwards.iter().map(|forward| forward_row(forward, net.can_edit, p, emit)))
            .child(new_forward(net, focus, p, on_focus, emit))
            .children(
                net.forwards_problem.as_ref().map(|why| section_block(p).child(notice_banner(why, true, p))),
            ),
    )
}

fn connection(m: &MachineVm, p: &Palette, emit: &dyn Fn() -> Emit) -> Section {
    let net = &m.network;
    let adapter = toggle_switch(
        "net-master-toggle",
        net.enabled,
        net.can_edit,
        p,
        on(emit, UiAction::ToggleNetworkEnabled),
    );
    let labels: Vec<&str> = net.modes.iter().map(|(_, label)| label.as_str()).collect();
    let chosen = net.modes.iter().position(|(id, _)| *id == net.selected_mode);
    let modes = segmented("net-mode", &labels, chosen, net.can_edit && net.enabled, p, |n| {
        on(emit, UiAction::SelectNetworkMode(net.modes[n].0.clone()))
    });
    let about = if net.selected_mode == "shared" {
        "Uses this PC's internet connection."
    } else {
        "Appears as its own device on the network of this adapter."
    };
    section("Connection", p)
        .note(if net.can_edit { "" } else { "The machine must be off to change its network." })
        .right(div().pr(px(6.0)).text_size(px(12.5)).text_color(p.muted).child(m.network_detail.clone()))
        .child(setting_row(
            "Network Adapter",
            "Connects this machine to a network.",
            adapter.into_any_element(),
            p,
        ))
        // As many choices as this PC has adapters to bridge to, so they go under the words.
        .child(setting_block("Mode", about, start(modes), p))
        .children(hyper_v(net, p, emit))
}

/// What bridging waits for: Hyper-V, or the restart that finishes turning it on.
fn hyper_v(net: &NetworkDraftVm, p: &Palette, emit: &dyn Fn() -> Emit) -> Option<Div> {
    let (otherwise, button) = if net.restart_pending {
        let restart = on(emit, UiAction::RestartWindows);
        (
            HYPER_V_RESTART,
            clickable_btn("net-restart-win", "Restart Windows…", BtnKind::Primary, true, p, restart),
        )
    } else if net.hyper_v_needed {
        let label = if net.hyper_v_busy { "Turning On Hyper-V…" } else { "Turn On Hyper-V…" };
        let turn_on = on(emit, UiAction::EnableHyperV);
        (HYPER_V_OFF, clickable_btn("net-enable-hv", label, BtnKind::Primary, !net.hyper_v_busy, p, turn_on))
    } else {
        return None;
    };
    let note = net.hyper_v_note.as_deref().unwrap_or(otherwise);
    Some(setting_row("Bridged Networking", note, button.into_any_element(), p))
}

fn forward_row(forward: &PortForwardVm, can_edit: bool, p: &Palette, emit: &dyn Fn() -> Emit) -> Div {
    let remove = clickable_btn(
        SharedString::from(format!("net-rm-{}", forward.id)),
        "Remove",
        BtnKind::Secondary,
        can_edit,
        p,
        on(emit, UiAction::RemovePortForward(forward.id.clone())),
    );
    let ports = format!("{} {} → {}", forward.protocol.to_uppercase(), forward.host_port, forward.guest_port);
    setting_row(&ports, "", remove.into_any_element(), p)
}

/// The forward being typed: its protocol, its two ports and the button that adds it.
fn new_forward(
    net: &NetworkDraftVm,
    focus: &FieldFocus,
    p: &Palette,
    on_focus: impl Fn(TextFieldId, &mut Window, &mut App) + Clone + 'static,
    emit: &dyn Fn() -> Emit,
) -> Div {
    let port = |id: &'static str, field, value: &str, name: &str| {
        let on_focus = on_focus.clone();
        div().w(px(PORT_WIDTH)).child(text_field_box(id, field, value, name, focus, p, on_focus))
    };
    let chosen = PROTOCOLS.iter().position(|name| net.new_protocol.eq_ignore_ascii_case(name));
    // Of two, the one that isn't chosen is the next.
    let protocol = segmented("net-proto", &PROTOCOLS, chosen, net.can_edit, p, |_| {
        on(emit, UiAction::CycleForwardProtocol)
    });
    let ready = net.can_edit && !net.new_host_port.is_empty() && !net.new_guest_port.is_empty();
    let controls = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .child(protocol)
        .child(port("net-host-port", TextFieldId::PortForwardHost, &net.new_host_port, "Host port"))
        .child(port("net-guest-port", TextFieldId::PortForwardGuest, &net.new_guest_port, "Guest port"))
        .child(clickable_btn(
            "net-add-fwd",
            "Add Rule",
            BtnKind::Secondary,
            ready,
            p,
            on(emit, UiAction::AddPortForward),
        ));
    setting_row("New Port Forward", "", controls.into_any_element(), p)
}
