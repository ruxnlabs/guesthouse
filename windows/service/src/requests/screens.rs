//! A machine's screen: Guesthouse's own viewer (`View`), and remoteman's for a Windows guest
//! (`Screen`).

use super::*;

impl<W: Work> Service<W> {
    pub(super) fn view(&self, asked: &str) -> Answer {
        let Some(name) = self.machines.find(asked) else { return no_machine(asked) };
        if self.machines.lock()[&name].stop.is_none() {
            return Answer::Refused { reason: format!("{name} isn't running.") };
        }
        // A Linux guest's presenter is its only screen, and starts late in its boot: its viewer
        // opens and waits for it. A Windows guest's display driver that doesn't answer is refused,
        // so the app shows it in remoteman's viewer.
        let linux = Record::load(&self.machines.store.disk(&name)).unwrap_or_default().guest == Guest::Linux;
        match self.work.open_viewer(&vm_id(&name), &name, linux) {
            Ok(()) => Answer::Ok,
            Err(reason) => Answer::Refused { reason },
        }
    }

    pub(super) fn screen(&self, asked: &str) -> Answer {
        let Some(name) = self.machines.find(asked) else { return no_machine(asked) };
        if let Some(refused) = self.unusable(&name) {
            return refused;
        }
        let disk = self.machines.store.disk(&name);
        let record = Record::load(&disk).unwrap_or_default();
        let Some(host_fingerprint) = record.screen else {
            return Answer::Refused {
                reason: format!(
                    "{name} has no screen yet. A Windows guest gets one at a boot after remoteman's host's files are beside the service."
                ),
            };
        };
        let Some(address) = self.machines.lock()[&name].settings.address.clone() else {
            return Answer::Refused { reason: format!("{name} hasn't said its address yet.") };
        };
        let client = guesthouse_host_windows::screen::state_beside(&disk).join("client");
        let read =
            |file: &str| fs::read(client.join(file)).map(|bytes| guesthouse_control::screen::hex(&bytes));
        match (read("cert.der"), read("key.der")) {
            (Ok(viewer_certificate), Ok(viewer_key)) => Answer::Screen {
                address,
                port: guesthouse_host_windows::screen::PORT,
                host_fingerprint,
                viewer_certificate,
                viewer_key,
            },
            _ => Answer::Refused {
                reason: format!("{name}'s viewer identity is missing from {}.", client.display()),
            },
        }
    }
}
