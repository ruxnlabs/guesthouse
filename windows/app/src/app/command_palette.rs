//! Command palette state, matching, and action dispatch, plus dialog-asking guard on [`Main`].

use super::*;
use crate::palette::{Entry, Here, Now, Step};

impl Main {
    /// Whether a question is being asked in a dialog now, when nothing else may open.
    pub fn asking(&self) -> bool {
        self.deleting.is_some()
            || self.drive_ask.is_some()
            || self.snapshot_ask.is_some()
            || self.bridge_ask
            || self.install_ask
            || self.hyper_v_ask
            || self.restart_ask
            || self.viewing.as_ref().is_some_and(|viewing| viewing.removing.is_some())
    }

    /// What the palette offers now, in its own order.
    pub fn palette_entries(&self) -> Vec<Entry> {
        let here = match (self.page, self.machine()) {
            (Page::Home, _) if self.seen.is_ok() => Here::Home,
            (Page::Machine, Some(machine)) => Here::Machine(machine.name.clone(), self.section),
            _ => Here::Elsewhere,
        };
        palette::entries(&Now {
            here,
            machines: self.status().map(|status| status.machines.as_slice()),
            addressed: &|machine| address(machine).is_some(),
            can_look: self.updates.can_look(),
        })
    }

    /// What the palette lists now for what's typed, at most [`palette::MOST_SHOWN`] of them, and
    /// how many it found in all.
    pub fn palette_found(&self) -> (Vec<Entry>, usize) {
        let query = self.palette.as_ref().map(|palette| palette.query.as_str()).unwrap_or_default();
        let mut found = palette::matching(&self.palette_entries(), query);
        let all = found.len();
        found.truncate(palette::MOST_SHOWN);
        (found, all)
    }

    /// Runs the palette's entry `key`, if it's still one it offers now, as what can be done may
    /// have changed since it was listed: it closes, and each of the entry's steps is the message
    /// its button sends.
    pub(super) fn run_palette(&mut self, key: &str, context: &ComponentContext<Self>) {
        let entry = self.palette_found().0.into_iter().find(|entry| entry.key == key);
        self.palette = None;
        let Some(entry) = entry else {
            self.tell("That can't be done now.", true);
            return;
        };
        for step in entry.steps {
            let message = match step {
                Step::Open(name) => Message::Open(name),
                Step::Section(section) => Message::Section(Some(section.label().to_owned())),
                Step::Start => Message::Start,
                Step::Stop => Message::Stop,
                Step::Screen => Message::Screen,
                Step::Home => {
                    self.go(Page::Home);
                    continue;
                }
                Step::NewMachine => Message::NewMachine,
                Step::Settings => Message::OpenSettings,
                Step::Report => Message::OpenReport,
                Step::Look => Message::Look,
            };
            self.update(message, context);
        }
    }

    /// Moves the palette's highlight, and says where it is to a screen reader, as the keyboard's
    /// focus stays in the box.
    pub(super) fn palette_key(&mut self, key: palette::Key, context: &ComponentContext<Self>) {
        let (found, _) = self.palette_found();
        let Some(at) = self.palette.as_ref().map(|palette| palette.at.min(found.len().saturating_sub(1)))
        else {
            return;
        };
        if key == palette::Key::Run {
            if let Some(entry) = found.get(at) {
                self.run_palette(&entry.key.clone(), context);
            }
            return;
        }
        let at = palette::moved(at, key, found.len());
        if let Some(palette) = &mut self.palette {
            palette.at = at;
        }
        if let Some(entry) = found.get(at) {
            let said = format!("{}, {} of {}", entry.spoken(), at + 1, found.len());
            let _ = self.palette_box.request_notification(AutomationNotification::new(said));
        }
    }
}
