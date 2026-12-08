//! Pure-Rust guest clipboard sync worker shared by Wayland and X11.

use guesthouse_app_core::agent::{
    MOST_CLIPBOARD_TEXT, read_guest_clipboard, start_guest_clipboard, stop_guest_clipboard,
    write_guest_clipboard,
};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::machine::Machine;
use guesthouse_daemon::slot::Slot;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

const BETWEEN_LOOKS: Duration = Duration::from_secs(1);
const BETWEEN_STARTS: Duration = Duration::from_secs(5);

pub struct ClipboardWorker {
    for_guest: Sender<String>,
    pub last_synced: Option<String>,
    pub pending_for_host: Option<String>,
}

impl ClipboardWorker {
    pub fn start(
        context: Arc<Context>,
        machine: Machine,
        slot: Option<Slot>,
        from_guest: calloop::channel::Sender<String>,
    ) -> Self {
        let (for_guest, wake) = channel();
        thread::spawn(move || run(&context, &machine, slot, &wake, &from_guest));
        Self { for_guest, last_synced: None, pending_for_host: None }
    }

    /// Sends host clipboard text to the guest if it is non-empty and differs from last synced.
    pub fn host_text(&mut self, text: String) {
        if !text.is_empty() && text.len() <= MOST_CLIPBOARD_TEXT && self.last_synced.as_ref() != Some(&text) {
            self.last_synced = Some(text.clone());
            let _ = self.for_guest.send(text);
        }
    }

    /// Records text arriving from the guest; returns `Some(text)` if it should be set on the host.
    pub fn on_guest_text(&mut self, text: String) -> Option<String> {
        if self.last_synced.as_ref() == Some(&text) {
            return None;
        }
        self.last_synced = Some(text.clone());
        self.pending_for_host = Some(text.clone());
        Some(text)
    }

    pub fn take_pending_for_host(&mut self) -> Option<String> {
        self.pending_for_host.take()
    }
}

fn look_at_guest(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    waiting: &mut Option<String>,
    from_guest: &calloop::channel::Sender<String>,
) -> bool {
    if let Some(text) = waiting.as_ref()
        && !write_guest_clipboard(context, machine, text, slot).unwrap_or(false)
    {
        return false;
    }
    *waiting = None;
    match read_guest_clipboard(context, machine, slot) {
        Ok(Some(text)) => {
            if !text.is_empty() && text.len() <= MOST_CLIPBOARD_TEXT {
                let _ = from_guest.send(text);
            }
            true
        }
        _ => false,
    }
}

fn run(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    wake: &Receiver<String>,
    from_guest: &calloop::channel::Sender<String>,
) {
    let mut started = false;
    let mut waiting = None;
    loop {
        if !started {
            started = start_guest_clipboard(context, machine, slot).unwrap_or(false);
        }
        started = started && look_at_guest(context, machine, slot, &mut waiting, from_guest);
        match wake.recv_timeout(if started { BETWEEN_LOOKS } else { BETWEEN_STARTS }) {
            Ok(text) => waiting = Some(text),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    stop_guest_clipboard(context, machine, slot);
}
