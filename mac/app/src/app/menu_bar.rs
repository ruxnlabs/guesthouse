// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Menu bar extra items and action dispatch.

use std::sync::Arc;

use guesthouse_core::rules;
use guesthouse_state_core::common::State;

use super::message::AppMsg;
use super::{App, MachineEntry};
use crate::shell::MenuBarItem;

fn state_label(entry: &MachineEntry) -> String {
    if entry.is_installing()
        && matches!(entry.state.as_str(), "installing" | "off" | "stopped" | "starting" | "running")
    {
        return "Installing".into();
    }
    match entry.state.as_str() {
        "starting" => "Starting".into(),
        "running" => "Running".into(),
        "paused" => "Paused".into(),
        "unresponsive" => "Not responding".into(),
        "stopping" | "stopping_stalled" => "Stopping".into(),
        "installing" => "Installing".into(),
        other => other.to_owned(),
    }
}

pub(crate) fn build_items(machines: &[MachineEntry]) -> Vec<MenuBarItem> {
    machines
        .iter()
        .filter(|m| m.is_busy())
        .map(|m| {
            let state = rules::PageState::from_agent(&m.state);
            let paused = rules::next_step(state) == Some(rules::Step::Continue);
            let running = rules::next_step(state) == Some(rules::Step::OpenScreen);
            let stalled = state == rules::PageState::Shared(State::StoppingStalled);
            MenuBarItem {
                id: m.machine.id.clone(),
                name: m.machine.name.clone(),
                state: state_label(m),
                can_open: rules::can_open_screen(m.machine.frames.is_some(), m.machine.startable, state),
                can_pause: !paused && state.can_pause(m.is_installing()),
                can_continue: paused,
                can_stop: running || paused || stalled,
            }
        })
        .collect()
}

impl App {
    pub fn sync_menu_bar(&self) {
        let items = build_items(&self.machines);
        let tx = self.tx.clone();
        self.shell.set_menu_bar_items(
            self.prefs.show_in_menu_bar,
            &items,
            Arc::new(move |kind, id| {
                let _ = tx.send(AppMsg::MenuBar { kind: kind.to_string(), id: id.to_string() });
            }),
        );
    }

    pub(crate) fn handle_menu_bar_action(&mut self, kind: &str, id: String) {
        match kind {
            "screen" => self.open_screen(&id),
            "pause" => self.pause_machine(id),
            "continue" => self.continue_machine(id),
            "stop" => self.shutdown_machine(&id),
            _ => self.shell.activate_app(),
        }
    }
}
