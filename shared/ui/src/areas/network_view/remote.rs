//! The Remote View group, drawn: the switch, how to connect, pairing, and the paired devices.

use super::{button, group, note, switch};
use crate::areas::PageCx;
use crate::areas::network::{DeviceVm, NetworkAction, PairingVm, RemoteViewAction, RemoteViewVm};
use crate::components::{BtnKind, setting_row};
use crate::model::UiAction;
use gpui::{Div, FontWeight, IntoElement, ParentElement, Styled, div, px};

fn act(action: RemoteViewAction) -> UiAction {
    UiAction::Network(NetworkAction::RemoteView(action))
}

pub(super) fn card(view: &RemoteViewVm, cx: &PageCx) -> Div {
    let toggle = switch("rv-allow", view.allowed, true, act(RemoteViewAction::Allow(!view.allowed)), cx);
    let mut card = group("Remote View", Some(&view.description), cx).child(setting_row(
        "Allow viewing from other devices",
        &view.headline,
        toggle,
        cx.p,
    ));
    if let Some(connect) = &view.connect {
        card = card.child(heading("Connect from remoteman", cx));
        if let Some((shown, copied)) = &connect.address {
            let copy = button(
                "rv-copy",
                "Copy Address",
                BtnKind::Secondary,
                true,
                UiAction::CopyText(copied.clone()),
                cx,
            );
            card = card.child(setting_row("Address", shown, copy, cx.p));
        } else if let Some(port) = &connect.port {
            card = card.child(setting_row("Port", port, div().into_any_element(), cx.p));
        }
        if let Some(fingerprint) = &connect.fingerprint {
            card = card.child(setting_row("Fingerprint", fingerprint, div().into_any_element(), cx.p));
        }
        card = card.child(note(
            "A device that is already paired connects to the address above. To add another device, press Pair a New Device.",
            cx,
        ));
    }
    if let Some(pairing) = &view.pairing {
        card = card.child(heading("Pairing", cx)).child(pairing_rows(pairing, cx)).child(note(
            "Only devices you accepted here can connect. Anyone on the same network can ask to pair while pairing is open.",
            cx,
        ));
    }
    if let Some(devices) = &view.devices {
        card = card.child(heading("Devices that can view this machine", cx));
        if devices.is_empty() {
            card = card.child(note("No device has been paired yet. Press Pair a New Device to add one.", cx));
        }
        for device in devices {
            card = card.child(device_rows(device, cx));
        }
    }
    card
}

fn heading(text: &str, cx: &PageCx) -> Div {
    div()
        .pt(px(6.0))
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.p.text)
        .child(text.to_owned())
}

fn pairing_rows(pairing: &PairingVm, cx: &PageCx) -> Div {
    match pairing {
        PairingVm::Waiting { title, detail } => {
            let buttons = div()
                .flex()
                .gap(px(6.0))
                .child(button(
                    "rv-decline",
                    "Decline",
                    BtnKind::Secondary,
                    true,
                    act(RemoteViewAction::Decline),
                    cx,
                ))
                .child(button(
                    "rv-accept",
                    "Accept",
                    BtnKind::Primary,
                    true,
                    act(RemoteViewAction::Accept),
                    cx,
                ));
            setting_row(title, detail, buttons.into_any_element(), cx.p)
        }
        PairingVm::Open { left, steps } => {
            let stop =
                button("rv-stop", "Stop", BtnKind::Secondary, true, act(RemoteViewAction::ClosePairing), cx);
            div()
                .flex()
                .flex_col()
                .child(setting_row("Pairing is open", left, stop, cx.p))
                .child(note(steps, cx))
        }
        PairingVm::Closed { text, can_open } => {
            let open = button(
                "rv-open",
                "Pair a New Device",
                BtnKind::Secondary,
                *can_open,
                act(RemoteViewAction::OpenPairing),
                cx,
            );
            setting_row(text, "", open, cx.p)
        }
    }
}

fn device_rows(device: &DeviceVm, cx: &PageCx) -> Div {
    let key = &device.fingerprint;
    let id = |what: &str| format!("rv-{what}-{key}");
    let mut buttons = div().flex().gap(px(6.0));
    if device.confirming.is_some() {
        buttons = buttons
            .child(button(
                &id("cancel"),
                "Cancel",
                BtnKind::Secondary,
                true,
                act(RemoteViewAction::CancelRemove),
                cx,
            ))
            .child(button(
                &id("remove-yes"),
                "Remove",
                BtnKind::Danger,
                true,
                act(RemoteViewAction::Remove(key.clone())),
                cx,
            ));
    } else {
        let label = if device.expanded { "Hide" } else { "Permissions" };
        buttons = buttons
            .child(button(
                &id("expand"),
                label,
                BtnKind::Ghost,
                true,
                act(RemoteViewAction::Expand(key.clone())),
                cx,
            ))
            .children(device.connected.then(|| {
                button(
                    &id("drop"),
                    "Disconnect",
                    BtnKind::Secondary,
                    true,
                    act(RemoteViewAction::Disconnect(key.clone())),
                    cx,
                )
            }))
            .child(button(
                &id("remove"),
                "Remove",
                BtnKind::Danger,
                true,
                act(RemoteViewAction::AskRemove(key.clone())),
                cx,
            ));
    }
    let mut rows = div().flex().flex_col().child(setting_row(
        &device.name,
        &device.line,
        buttons.into_any_element(),
        cx.p,
    ));
    if let Some(question) = &device.confirming {
        rows = rows.child(note(question, cx));
    }
    if device.expanded {
        for permission in &device.permissions {
            let action = act(RemoteViewAction::Permission {
                fingerprint: key.clone(),
                what: permission.what.clone(),
                on: !permission.on,
            });
            let toggle = switch(&id(&format!("allow-{}", permission.what)), permission.on, true, action, cx);
            rows = rows.child(div().pl(px(16.0)).child(setting_row(&permission.label, "", toggle, cx.p)));
        }
    }
    rows
}
