//! The machine bar at the bottom of a machine's page: shown or not, as Settings, the main menu and the
//! palette turn it over, and kept for the next start.

use super::App;
use crate::shell::prefs;

const HIDDEN: &str = "Bar hidden. Switch machines from the title bar.";
const SHOWS_ELSEWHERE: &str = "The bar is on. It shows on each machine's page.";

impl App {
    /// Turns the bar over and remembers it. Said in words where the change can't be seen: when it goes,
    /// how to switch machines now; when it comes while no machine's page shows, where it is. Whether
    /// All Machines shows is the window's own to know, so nothing is said of the bar there.
    pub fn toggle_machine_bar(&mut self) {
        self.machine_bar = !self.machine_bar;
        self.remember(prefs::machine_bar_fields(self.machine_bar));
        if !self.machine_bar {
            self.toast(HIDDEN);
        } else if self.settings_open || self.machines.is_empty() {
            self.toast(SHOWS_ELSEWHERE);
        } else if self.toast.as_ref().is_some_and(|toast| toast.text == HIDDEN) {
            // It is back before the words that it went are gone.
            self.toast = None;
        }
    }
}
