// SPDX-License-Identifier: GPL-2.0-or-later
//! Shutdown, restart and reset, including a machine held at pause.

use super::{Agent, Event, Slot, StartAgain, StartAsk, Status, control, lock, state, thread};

impl Agent {
    pub(super) fn shut_down(&self, id: &str, again: Option<StartAgain>) -> Result<(), String> {
        let (ticket, needs_cont) = self.ask(id, Event::ShutDown, again)?;
        let agent = self.clone();
        let id = id.to_string();
        thread::spawn(move || {
            if agent.prepare_shutdown(&id, ticket, needs_cont) {
                agent.power_off(&id, ticket);
            }
        });
        Ok(())
    }

    /// Starts a machine whose restart was asked for, now that it has stopped.
    pub(super) fn start_again(&self, id: &str, again: StartAgain) {
        let agent = self.clone();
        let id = id.to_string();
        thread::spawn(move || {
            let ask = StartAsk {
                scale: again.scale,
                refresh_hz: again.refresh_hz,
                share_program: again.share_program.as_deref(),
            };
            let (qemu, rmhost, pvg_host) =
                (again.qemu.as_deref(), again.rmhost.as_deref(), again.pvg_host.as_deref());
            if let Err(why) = agent.start(&id, qemu, rmhost, pvg_host, ask) {
                eprintln!("guesthouse-agent: {id}: starting again after the restart's shutdown: {why}");
            }
        });
    }

    /// Resets a running machine at once over QMP (`system_reset`), as a reset button: nothing in
    /// the guest is asked. QEMU resets its devices, our graphics device too, which tells the
    /// graphics process as it does at a guest's own reboot; the machine stays running.
    pub(super) fn reset(&self, id: &str) -> Result<(), String> {
        let status = lock(&self.shared.slots).get(id).map(Slot::status).unwrap_or(Status::Stopped);
        state::can_reset(&status).map_err(|refused| refused.0)?;
        control::talk(&self.control_socket(id), Some("system_reset"))
            .map_err(|error| format!("Could not reset the machine: {error}"))?;
        eprintln!("guesthouse-agent: {id}: reset");
        Ok(())
    }
}
