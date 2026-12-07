//! The window, on the main thread, as GPUI wants. It opens one when the controller asks; when the
//! window closes, GPUI's loop ends with it (the last window gone stops it on Wayland and X11), and the
//! controller hears so and decides whether the app goes on without one (the tray) or ends.
//!
//! Each window gets its own model channel. The controller sends to whichever is open, through
//! `models`; between windows there is none, and it sends nothing.

use crate::app::{MainAsk, Message};
use guesthouse_ui::{AppModel, UiAction, WindowLaunch, run_window};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

pub type Models = Arc<Mutex<Option<Sender<AppModel>>>>;

/// Runs windows as the controller asks, until it asks the app to end.
pub fn run(asks: Receiver<MainAsk>, inbox: Sender<Message>, models: Models) {
    while let Ok(MainAsk::Open) = asks.recv() {
        let (send, updates) = mpsc::channel();
        if let Ok(mut slot) = models.lock() {
            *slot = Some(send);
        }
        // The controller answers with the window's first model.
        let _ = inbox.send(Message::WindowOpened);
        let Ok(initial) = updates.recv() else { break };
        let actions = Mutex::new(inbox.clone());
        let on_action = Arc::new(move |action: UiAction| {
            if let Ok(inbox) = actions.lock() {
                let _ = inbox.send(Message::Ui(action));
            }
        });
        run_window(WindowLaunch { initial, updates, on_action });
        if let Ok(mut slot) = models.lock() {
            *slot = None;
        }
        let _ = inbox.send(Message::WindowClosed);
    }
}
