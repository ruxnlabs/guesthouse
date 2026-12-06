//! The shown machine's remote view: what the list says of it, the page following it, and what the
//! page asks of it (pairing, removing a paired device).

use super::*;

impl Main {
    /// What the page knows of the shown machine's remote view from the list.
    pub fn remote_view_facts(&self) -> Option<Facts> {
        let machine = self.machine()?;
        Some(Facts {
            running: machine.state == State::Running,
            bridged: matches!(machine.network_mode, NetworkMode::Bridged { .. }),
            switch: machine.remote_view,
            port: machine.remote_port,
        })
    }

    /// Asks about the shown Windows machine's remote view while its page shows, and lets go of
    /// another machine's.
    pub(super) fn follow_remote_view(&mut self) {
        let wanted = self
            .machine()
            .filter(|machine| {
                self.page == Page::Machine && machine.system == System::Windows && !machine.needs_owner
            })
            .map(|machine| machine.name.clone());
        if self.viewing.as_ref().map(|viewing| &viewing.machine) != wanted.as_ref() {
            self.viewing = wanted.as_deref().map(Viewing::new);
            self.looking = None;
        }
        let (Some(viewing), Some(facts)) = (&self.viewing, self.remote_view_facts()) else { return };
        // The list says on while the last answer said off when the switch was turned elsewhere, and
        // a look then finds it.
        let on = viewing.on(&facts) || facts.switch;
        if !self.live {
            return;
        }
        match &self.looking {
            Some(looking) => looking.set_on(on),
            None => {
                self.looking_id += 1;
                let looking = bridge::look(self.looking_id, viewing.machine.clone(), on, self.window.clone());
                self.looking = Some(looking);
            }
        }
    }

    pub(super) fn ask_remote_view(&mut self, ask: Ask) {
        let Some(facts) = self.remote_view_facts() else { return };
        let Some(viewing) = self.viewing.as_mut() else { return };
        // A switch set from an answer says so too, which isn't the person asking.
        let shown = viewing.shown(&facts);
        let same = match &ask {
            Ask::Switch(on) => *on == shown.on,
            Ask::Allow { fingerprint, what, on } => shown
                .devices
                .iter()
                .filter(|device| &device.fingerprint == fingerprint)
                .flat_map(|device| &device.permissions)
                .any(|permission| permission.what == *what && permission.on == *on),
            _ => false,
        };
        if same {
            return;
        }
        viewing.asked(&ask);
        if self.live {
            if let Some(looking) = &self.looking {
                looking.ask(ask);
            }
        } else {
            #[cfg(feature = "preview")]
            self.pretend(ask);
        }
    }

    /// A preview's answer to what was asked, as a service's would be, with the request written to
    /// a file in place of being sent.
    #[cfg(feature = "preview")]
    pub(super) fn pretend(&mut self, ask: Ask) {
        let Some(viewing) = &self.viewing else { return };
        let machine = viewing.machine.clone();
        preview::asked(&ask.request(&machine));
        let info = viewing.info.clone().unwrap_or_else(|| ShareInfo::off(&machine));
        let answer = match preview::refusal(&ask) {
            Some(reason) => Err(reason),
            None => crate::remote_view::pretend(&info, &ask, now_ms()),
        };
        self.remote_view_answered(ask, answer);
    }

    pub(super) fn remote_view_answered(&mut self, ask: Ask, answer: Result<ShareInfo, String>) {
        let Some(viewing) = self.viewing.as_mut() else { return };
        let problem = viewing.answered(&ask, answer, now_ms());
        self.note_pairing();
        if let Some(problem) = problem {
            self.tell(problem, true);
        }
    }

    pub(super) fn remote_view_seen(&mut self, seen: Result<ShareInfo, String>, address: Option<IpAddr>) {
        let Some(viewing) = self.viewing.as_mut() else { return };
        let info = seen.unwrap_or_else(|reason| {
            // Shown as the sharing's failure, with the rest as it was last seen, as Linux does.
            let mut info = viewing.info.clone().unwrap_or_else(|| ShareInfo::off(&viewing.machine));
            info.state = ShareState::Failed;
            info.reason = Some(reason);
            info
        });
        viewing.take(info, address, now_ms());
        self.note_pairing();
    }

    /// Notes whether the shown machine's pairing is open, for closing it as the app goes.
    pub(super) fn note_pairing(&self) {
        if let Some(viewing) = self.viewing.as_ref().filter(|_| self.live) {
            bridge::note_pairing(&viewing.machine, viewing.pairing_open());
        }
    }

    pub(super) fn ask_remove(&mut self, fingerprint: String) {
        let Some(viewing) = self.viewing.as_mut() else { return };
        let name = viewing
            .info
            .iter()
            .flat_map(|info| &info.devices)
            .find(|device| device.fingerprint == fingerprint)
            .map(crate::remote_view::device_name);
        if let Some(name) = name {
            viewing.removing = Some((fingerprint, name));
        }
    }
}
