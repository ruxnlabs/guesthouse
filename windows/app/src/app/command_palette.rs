//! Command palette state, matching, and action dispatch, plus dialog-asking guard on [`Main`].

use guesthouse_ui::PaletteShows;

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
            (Page::Machine, Some(machine)) if !self.all_machines => {
                Here::Machine(machine.name.clone(), self.section)
            }
            _ => Here::Elsewhere,
        };
        palette::entries(&Now {
            here,
            machines: self.status().map(|status| status.machines.as_slice()),
            addressed: &|machine| address(machine).is_some(),
            can_look: self.updates.can_look(),
            machine_bar: self.preferences.machine_bar,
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
    ///
    /// The window closes Settings on its way to All Machines, and the first thing that closes here is
    /// the palette, so All Machines is run with the palette closed too. Nothing else is: the second
    /// press of a double click on Stop would turn the machine off at once.
    pub(super) fn run_palette(&mut self, key: &str) {
        let entry = self.palette_entries().into_iter().find(|entry| entry.key == key);
        let open = self.palette.take().is_some();
        let Some(entry) = entry.filter(|entry| open || entry.shows() == PaletteShows::AllMachines) else {
            if open {
                self.tell("That can't be done now.", true);
            }
            return;
        };
        for step in entry.steps {
            let message = match step {
                Step::Open(name) => Message::Open(name),
                Step::Section(section) => Message::Section(Some(section.label().to_owned())),
                Step::Start => Message::Start,
                Step::Stop => Message::Stop,
                Step::Screen => Message::Screen,
                Step::AllMachines => {
                    self.show_all_machines();
                    continue;
                }
                Step::MachineBar => {
                    self.toggle_machine_bar();
                    continue;
                }
                Step::NewMachine => Message::NewMachine,
                Step::Settings => Message::OpenSettings,
                Step::Report => Message::OpenReport,
                Step::Look => Message::Look,
            };
            self.update(message);
        }
    }

    /// Enter in the palette over Settings, on All Machines: the window has closed the palette on the
    /// way there (`run_palette`), so what was highlighted in it is what's run.
    pub(super) fn run_closed_palette(&mut self, closed: Palette) {
        let at = closed.at;
        self.palette = Some(closed);
        let entry = self.palette_found().0.into_iter().nth(at);
        self.palette = None;
        if let Some(entry) = entry {
            self.run_palette(&entry.key);
        }
    }

    /// Moves the palette's highlight, or runs what's highlighted.
    pub(super) fn palette_key(&mut self, key: palette::Key) {
        let (found, _) = self.palette_found();
        let Some(at) = self.palette.as_ref().map(|palette| palette.at.min(found.len().saturating_sub(1)))
        else {
            return;
        };
        if key == palette::Key::Run {
            if let Some(entry) = found.get(at) {
                self.run_palette(&entry.key.clone());
            }
            return;
        }
        let at = palette::moved(at, key, found.len());
        if let Some(palette) = &mut self.palette {
            palette.at = at;
        }
    }
}
