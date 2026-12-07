//! The window's actions, and the shortcuts dialog one of them leads to.

use super::Window;
use super::machine_card::MachineCard;
use adw::prelude::*;
use gtk::gio;
use guesthouse_app_core::screen::keys::SHORTCUTS as SCREEN_SHORTCUTS;

/// The library's keys. The screen is a window of its own, with keys of its own.
const HOST_ACCELS: [(&str, &str); 4] = [
    ("new-machine", "<Control>n"),
    ("settings", "<Control>comma"),
    ("quit", "<Control>q"),
    ("shortcuts", "<Control>question"),
];
const SHORTCUTS_WIDTH: i32 = 480;
const SHORTCUTS_HEIGHT: i32 = 520;

fn accel_of(name: &str) -> &'static str {
    HOST_ACCELS.iter().find(|(action, _)| *action == name).map_or("", |found| found.1)
}

fn add(window: &Window, name: &str, run: impl Fn(&Window) + 'static) {
    let action = gio::SimpleAction::new(name, None);
    let handle = window.clone();
    action.connect_activate(move |_, _| run(&handle));
    window.widget().add_action(&action);
}

pub fn add_actions(window: &Window) {
    add(window, "new-machine", on_new_machine_key);
    add(window, "settings", on_settings_key);
    add(window, "quit", Window::quit);
    add(window, "shortcuts", show_shortcuts);
    add(window, "setup", Window::show_setup);
    add(window, "import", crate::import::ask);
    add(window, "log", Window::show_log);
    add(window, "about", crate::about::show);
    add(window, "preferences", crate::preferences::show);
    add(window, "report", crate::report_dialog::show);
    add(window, "check-updates", Window::check_for_updates);
    add(window, "update", Window::update);
    if let Some(application) = window.widget().application() {
        for (name, keys) in HOST_ACCELS {
            application.set_accels_for_action(&format!("win.{name}"), &[keys]);
        }
    }
}

fn has_dialog(window: &Window) -> bool {
    window.widget().visible_dialog().is_some()
}

fn on_new_machine_key(window: &Window) {
    if !has_dialog(window) {
        window.show_new_machine();
    }
}

/// The machine the hero shows, which a click on a card makes it.
fn current_row(window: &Window) -> Option<MachineCard> {
    window.0.library.hero().chosen()
}

fn on_settings_key(window: &Window) {
    if has_dialog(window) || window.0.cards.borrow().is_empty() {
        return;
    }
    match current_row(window) {
        Some(row) => window.show_settings(row.machine()),
        None => window.toast("Click a machine first.", adw::ToastPriority::Normal),
    }
}

fn show_shortcuts(window: &Window) {
    if has_dialog(window) {
        return;
    }
    let library = adw::PreferencesGroup::builder().title("Library").build();
    let items = [
        ("New Machine", "new-machine"),
        ("Settings of the Selected Machine", "settings"),
        ("Keyboard Shortcuts", "shortcuts"),
        ("Quit", "quit"),
    ];
    for (title, action) in items {
        library.add(&shortcut_row(title, accel_of(action)));
    }
    let screen = adw::PreferencesGroup::builder().title("Guest Screen").build();
    for shortcut in SCREEN_SHORTCUTS {
        screen.add(&shortcut_row(shortcut.title, shortcut.accelerator));
    }
    let page = adw::PreferencesPage::new();
    page.add(&library);
    page.add(&screen);
    let content = adw::ToolbarView::new();
    content.add_top_bar(&adw::HeaderBar::new());
    content.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title("Keyboard Shortcuts")
        .content_width(SHORTCUTS_WIDTH)
        .content_height(SHORTCUTS_HEIGHT)
        .child(&content)
        .build();
    dialog.present(Some(window.widget()));
}

fn shortcut_row(title: &str, keys: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).build();
    row.add_suffix(&gtk::ShortcutLabel::new(keys));
    row
}
