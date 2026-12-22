// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! How the window looks: the machine bar. Each choice goes into the preferences file as it is made.

use guesthouse_ui::ServiceView;

use crate::app::App;
use crate::shell::prefs::Prefs;

const BAR_HIDDEN: &str = "Bar hidden. Switch machines from the title bar.";
const BAR_ON: &str = "The bar is on. It shows on each machine's page.";

impl App {
    /// Changes the preferences, and keeps them for the next start.
    pub(crate) fn prefer(&mut self, change: impl FnOnce(&mut Prefs)) {
        change(&mut self.prefs);
        self.prefs.save(&self.support_dir, self.shell.as_ref(), self.custom_support_dir);
    }
}

/// Turns the machine bar over, and says what came of it where the window can't show it.
pub fn toggle_machine_bar(app: &mut App) {
    app.prefer(|prefs| prefs.machine_bar = !prefs.machine_bar);
    if !app.prefs.machine_bar {
        app.set_toast(BAR_HIDDEN, false);
    } else if !shows_a_machine(app) {
        app.set_toast(BAR_ON, false);
    } else if app.toast.as_ref().is_some_and(|(said, ..)| said == BAR_HIDDEN) {
        // Turned off and on again: the bar is there to see, so the message is no longer true.
        app.toast = None;
    }
}

/// Whether the window is on a machine's page. All Machines is the window's own, and the app isn't
/// told of it.
fn shows_a_machine(app: &App) -> bool {
    !app.settings_open && app.current().is_some() && crate::view_model::service(app) == ServiceView::Ready
}
