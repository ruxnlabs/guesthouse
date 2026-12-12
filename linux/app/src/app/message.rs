//! What the controller hears: the window's actions, a second start, the tray, its own timer, and the
//! answers of the jobs it started. One thread takes them in order (`super::run`).

use super::refresh::Report;
use super::running_tools::ToolsKept;
use super::updates::UpdateMsg;
use crate::actions::{devices, dialogs, display, network, new_machine, storage};
use crate::instance::Asked;
use crate::shell::tray::TrayAsk;
use guesthouse_app_core::machine::Machine;
use guesthouse_ui::UiAction;

pub enum Message {
    /// What the person did in the window.
    Ui(UiAction),
    /// A second start of the app, or a screen asking for the app.
    Asked(Asked),
    Tray(TrayAsk),
    /// A notification was clicked.
    NotificationClicked,
    /// The main thread opened a window and waits for its first model; then it closed.
    WindowOpened,
    WindowClosed,
    /// Each second: time for the next look at the machines.
    Tick,
    /// The store's machines as first read, and what couldn't be read.
    Loaded(Vec<Machine>, Vec<String>),
    Looked(Box<Report>),
    /// A machine's file after a change the app made to it (`App::change_machine`).
    Saved(String, Result<Box<Machine>, String>),
    /// A job that has nothing to say but a failure.
    Done(Result<(), String>),
    Updates(UpdateMsg),
    /// What a job that brought a running machine this build's tools found.
    ToolsKept(ToolsKept),
    /// Each area's own answers, from the jobs it started (`actions/AREA.rs`).
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    Display(display::DisplayMsg),
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    Storage(storage::StorageMsg),
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    Network(network::NetworkMsg),
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    Devices(devices::DevicesMsg),
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    NewMachine(new_machine::NewMachineMsg),
    #[allow(dead_code, reason = "each area's registration, there before the area uses it (README.md)")]
    Dialogs(dialogs::DialogsMsg),
}
