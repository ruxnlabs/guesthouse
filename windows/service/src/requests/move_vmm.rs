//! Moves a stopped machine between Hyper-V and Guesthouse's own VMM, and drops the rollback state
//! once the user confirms the moved machine works.

use super::own_vmm::{as_started, not_ready};
use super::{Service, Work, no_machine};
use guesthouse_control::{Answer, VmmBackend};
use guesthouse_host_windows::moving_over;
use guesthouse_host_windows::settings::BootSettings;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

impl<W: Work> Service<W> {
    pub(super) fn move_to_native(self: &Arc<Self>, asked: &str, ready: bool) -> Answer {
        let Some(name) = self.machines.find(asked) else { return no_machine(asked) };
        if let Some(refused) = self.unusable(&name) {
            return refused;
        }
        let native = self.native_vmm();
        if !native.available {
            return Answer::Refused { reason: not_ready(native) };
        }
        let disk = self.machines.store.disk(&name);
        if let Err(reason) = moving_over::may_move(&disk) {
            return Answer::Refused { reason };
        }
        let settings = {
            let entries = self.machines.lock();
            let Some(entry) = entries.get(&name) else { return no_machine(asked) };
            let base = as_started(&entry.settings, disk);
            BootSettings { network: entry.settings.network, vmm_backend: VmmBackend::Native, ..base }
        };
        let machine = name.clone();
        self.in_background(&name, "Moving to Guesthouse's own VMM".into(), move |service, _disk| {
            service.work.move_to_native(&settings, ready, unix_now())?;
            let saved = {
                let mut entries = service.machines.lock();
                let Some(entry) = entries.get_mut(&machine) else {
                    return Err(format!("{machine} was removed before the move finished."));
                };
                entry.settings.vmm_backend = VmmBackend::Native;
                entry.settings.clone()
            };
            service.machines.store.save(&machine, &saved)?;
            Ok("Moved to Guesthouse's own VMM. A snapshot was kept so you can go back to Hyper-V if needed."
                .into())
        })
    }

    pub(super) fn move_back_to_hyper_v(self: &Arc<Self>, asked: &str) -> Answer {
        let Some(name) = self.machines.find(asked) else { return no_machine(asked) };
        if let Some(refused) = self.unusable(&name) {
            return refused;
        }
        let machine = name.clone();
        self.in_background(&name, "Moving back to Hyper-V".into(), move |service, disk| {
            service.work.move_back_to_hyper_v(disk)?;
            let saved = {
                let mut entries = service.machines.lock();
                let Some(entry) = entries.get_mut(&machine) else {
                    return Err(format!("{machine} was removed before the move finished."));
                };
                entry.settings.vmm_backend = VmmBackend::HyperV;
                entry.settings.clone()
            };
            service.machines.store.save(&machine, &saved)?;
            Ok("Moved back to Hyper-V. What the machine wrote since the move is gone.".into())
        })
    }

    pub(super) fn keep_on_native(self: &Arc<Self>, asked: &str) -> Answer {
        let Some(name) = self.machines.find(asked) else { return no_machine(asked) };
        if let Some(refused) = self.unusable(&name) {
            return refused;
        }
        self.in_background(&name, "Removing Hyper-V rollback files".into(), move |service, disk| {
            service.work.keep_on_native(disk)?;
            Ok("Removed the pre-move snapshot and Hyper-V state. The machine stays on Guesthouse's own VMM."
                .into())
        })
    }
}
