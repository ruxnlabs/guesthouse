//! What the Remote View group shows, in `guesthouse_remote_view_core::wording`'s words, from the last
//! answer the core gave (`actions/network/remote.rs`). Its countdowns run on the controller's ticks.

use crate::actions::network::NetworkState;
use crate::actions::network::facts::Facts;
use crate::actions::network::remote::OPEN_UP_TO;
use crate::app::Entry;
use guesthouse_app_core::tasks::State;
use guesthouse_remote_view_core::announce::host_name;
use guesthouse_remote_view_core::share::{PERMISSIONS, ShareState};
use guesthouse_remote_view_core::wording::{self, headline, pairing_seconds_left, permission_label};
use guesthouse_ui::areas::network::remote::ConnectVm;
use guesthouse_ui::areas::network::{DeviceVm, PairingVm, PermissionVm, RemoteViewVm};
use std::time::{SystemTime, UNIX_EPOCH};

/// How the group says it is a preview, as the other previews' pages do. The cards are the ones
/// `docs/remote-view.md` names: an AMD guest encodes on its card's video engine as NVIDIA's does.
const PREVIEW: &str = "A preview: so far it has only run on my PC, with a Windows machine on an NVIDIA card \
                       and on one AMD card.";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0))
}

/// "1:45" for a time left, which is what a countdown reads best as.
fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

pub fn fill(state: &NetworkState, entry: &Entry, facts: Option<&Facts>) -> Option<RemoteViewVm> {
    let view = state.views.get(&entry.machine.id);
    let info = view.and_then(|view| view.info.clone()).unwrap_or_default();
    let allowed = view.is_some_and(|view| view.allowed);
    let running = entry.status.state == State::Running;
    let mut vm = RemoteViewVm {
        description: format!("{PREVIEW} {}", wording::NETWORK_WARNING),
        allowed,
        headline: headline(allowed, running, &info),
        ..RemoteViewVm::default()
    };
    if !allowed {
        return Some(vm);
    }
    if running && info.state == ShareState::Listening {
        let address = facts.and_then(|facts| facts.lan.clone());
        let host = host_name(&info.machine);
        vm.connect = Some(ConnectVm {
            address: info.port.zip(address).map(|(port, address)| {
                let text = format!("{address}:{port}");
                (format!("{text}\nor {}:{port}", host.trim_end_matches('.')), text)
            }),
            port: info.port.map(|port| port.to_string()),
            fingerprint: info.fingerprint.as_deref().map(wording::short_fingerprint),
        });
    }
    // Nothing can be paired while the screen is not shared.
    if info.state != ShareState::Failed {
        vm.pairing = Some(if let Some(pending) = &info.pending {
            let seen =
                view.and_then(|view| view.pending_seen.as_ref()).map_or(0, |(_, at)| at.elapsed().as_secs());
            let left = pending.seconds.saturating_sub(seen);
            PairingVm::Waiting {
                title: wording::wants_to_pair(&pending.name),
                detail: format!(
                    "{}\n{}",
                    wording::code_time_left(&pending.code, left),
                    wording::COMPARE_CODE_LINE
                ),
            }
        } else if info.pairing {
            let left = pairing_seconds_left(&info, now_ms())
                .map_or_else(|| wording::CLOSING.to_owned(), |left| format!("Closes in {}", clock(left)));
            let steps = wording::pairing_steps()
                .iter()
                .enumerate()
                .map(|(at, step)| format!("{}. {step}", at + 1))
                .collect::<Vec<_>>()
                .join("\n");
            PairingVm::Open { left, steps }
        } else {
            PairingVm::Closed {
                text: wording::closed_text(info.closed_reason, info.paired.as_deref()),
                can_open: info.state == ShareState::Listening,
            }
        });
    }
    let count = info.devices.len();
    vm.devices = Some(
        info.devices
            .iter()
            .map(|device| {
                let fingerprint = device.fingerprint.clone();
                let name = if device.name.is_empty() {
                    wording::short_fingerprint(&fingerprint)
                } else {
                    device.name.clone()
                };
                let expanded = view
                    .and_then(|view| view.expanded.get(&fingerprint).copied())
                    .unwrap_or(count <= OPEN_UP_TO);
                let confirming = view
                    .and_then(|view| view.confirm.as_ref())
                    .filter(|key| **key == fingerprint)
                    .map(|_| format!("{} {}", wording::remove_question(&name), wording::REMOVE_MESSAGE));
                let permissions = PERMISSIONS
                    .iter()
                    .filter_map(|what| {
                        let (label, on) = (permission_label(what)?, device.permissions.get(what)?);
                        Some(PermissionVm { what: (*what).to_owned(), label: label.to_owned(), on })
                    })
                    .collect();
                DeviceVm {
                    line: wording::device_line(device),
                    name,
                    connected: device.connected,
                    expanded,
                    confirming,
                    permissions,
                    fingerprint,
                }
            })
            .collect(),
    );
    Some(vm)
}
