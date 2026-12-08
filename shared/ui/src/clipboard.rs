//! Copy on Wayland, with the serial of the press that asked for it. GPUI 0.2.2 sets the clipboard
//! with the serial of the last key press only (`write_to_clipboard` in its Wayland client), so a
//! Copy button's click carried a stale serial or none, and Mutter kept what the clipboard had.
//!
//! This sets the selection on the window's own second connection (`activation.rs`), which hears
//! every press. Its source offers the text as GPUI's does, and GPUI's own type for this process too,
//! so that a paste in this window reads GPUI's copy of the text instead of a pipe this thread would
//! have to fill. Each reader's pipe is written on a thread of its own, so a slow reader never holds
//! the window up. The primary selection is not touched.

use crate::activation::State;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};

/// The text types GPUI offers (`TEXT_MIME_TYPES` in its Wayland clipboard).
pub(crate) const TEXT_MIME_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// GPUI's own type for what this process copied: a paste here reads GPUI's copy when it is offered.
pub(crate) fn gpui_own_mime() -> String {
    format!("pid/{}", std::process::id())
}

/// What a source offers: the text types, then GPUI's own.
pub(crate) fn offered() -> Vec<String> {
    TEXT_MIME_TYPES.iter().map(|mime| (*mime).to_owned()).chain([gpui_own_mime()]).collect()
}

/// The seat's data device, from which the selection is set.
pub(crate) struct Selection {
    manager: WlDataDeviceManager,
    device: WlDataDevice,
}

impl Selection {
    pub(crate) fn new(globals: &GlobalList, seat: &WlSeat, qh: &QueueHandle<State>) -> Option<Self> {
        let manager: WlDataDeviceManager = globals.bind(qh, 1..=3, ()).ok()?;
        let device = manager.get_data_device(seat, qh, ());
        Some(Self { manager, device })
    }

    /// Sets the clipboard to `text`, with `serial`, the latest press's.
    pub(crate) fn set(&self, qh: &QueueHandle<State>, text: &str, serial: u32) {
        let source = self.manager.create_data_source(qh, Arc::<str>::from(text));
        for mime in offered() {
            source.offer(mime);
        }
        self.device.set_selection(Some(&source), serial);
    }
}

/// Writes the text into a reader's pipe and closes it, on a thread of its own.
pub(crate) fn send(text: Arc<str>, fd: OwnedFd) {
    let _ = std::thread::Builder::new().name("clipboard-send".into()).spawn(move || {
        let mut pipe = std::fs::File::from(fd);
        let _ = pipe.write_all(text.as_bytes());
    });
}

impl Dispatch<WlDataSource, Arc<str>> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => send(text.clone(), fd),
            // Another copy took the clipboard: this one is let go.
            wl_data_source::Event::Cancelled => {
                source.destroy();
                state.sources = state.sources.saturating_sub(1);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // What others copy and drag is GPUI's to read: the offers made to this device are let go.
        match event {
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            wl_data_device::Event::Enter { id: Some(offer), .. } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        _: <WlDataOffer as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: <WlDataDeviceManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_source_offers_gpuis_text_types_and_its_own() {
        let offered = offered();
        assert_eq!(&offered[..3], TEXT_MIME_TYPES);
        assert_eq!(offered[3], format!("pid/{}", std::process::id()));
    }

    #[test]
    fn a_reader_gets_the_whole_text_and_its_end() {
        let text: Arc<str> = Arc::from("Ünïcode ✓ ".repeat(20_000).as_str());
        let (mut read, write) = std::io::pipe().unwrap();
        // A pipe holds far less than this: the writer must not need the reader to keep up at once.
        send(text.clone(), OwnedFd::from(write));
        let mut got = String::new();
        read.read_to_string(&mut got).unwrap();
        assert_eq!(got, *text);
    }
}
