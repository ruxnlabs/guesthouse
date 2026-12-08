//! Wayland clipboard (`wl_data_device` / `wl_data_source` / `wl_data_offer`) and file
//! drag-and-drop (`text/uri-list`) without GTK.

use crate::session::files_worker::parse_uri_list;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::thread;
use wayland_client::protocol::{
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_seat::WlSeat,
    wl_surface::WlSurface,
};
use wayland_client::{Dispatch, Proxy, QueueHandle};

const MIME_UTF8: &str = "text/plain;charset=utf-8";
const MIME_PLAIN: &str = "text/plain";
const MIME_URIS: &str = "text/uri-list";
const MAX_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct OfferInfo {
    mimes: Vec<String>,
}

/// Manages Wayland clipboard selection and DnD offers/sources.
pub struct WaylandData {
    pub device: Option<WlDataDevice>,
    offers: HashMap<u32, (WlDataOffer, OfferInfo)>,
    selection_offer: Option<u32>,
    dnd_offer: Option<u32>,
    own_selection: Option<(WlDataSource, String)>,
    own_drag: Option<(WlDataSource, Vec<PathBuf>)>,
}

/// Outcome of a `wl_data_device` event.
pub enum WaylandDataEvent {
    HostText(String),
    DndHover(Vec<PathBuf>),
    DndDrop,
    DndLeave,
}

impl WaylandData {
    pub fn new() -> Self {
        Self {
            device: None,
            offers: HashMap::new(),
            selection_offer: None,
            dnd_offer: None,
            own_selection: None,
            own_drag: None,
        }
    }

    pub fn bind<D>(&mut self, mgr: &WlDataDeviceManager, seat: &WlSeat, qh: &QueueHandle<D>)
    where
        D: Dispatch<WlDataDevice, ()> + 'static,
    {
        if self.device.is_none() {
            self.device = Some(mgr.get_data_device(seat, qh, ()));
        }
    }

    pub fn on_offer_event(&mut self, offer_id: u32, event: wl_data_offer::Event) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Some((_, info)) = self.offers.get_mut(&offer_id)
        {
            info.mimes.push(mime_type);
        }
    }

    /// Handles `wl_data_device` events and returns any decoded clipboard text or DnD action.
    pub fn on_device_event(&mut self, event: wl_data_device::Event) -> Option<WaylandDataEvent> {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                let oid = id.id().protocol_id();
                self.offers.insert(oid, (id, OfferInfo::default()));
                None
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = self.selection_offer.take()
                    && let Some((offer, _)) = self.offers.remove(&old)
                {
                    offer.destroy();
                }
                let offer = id?;
                let oid = offer.id().protocol_id();
                self.selection_offer = Some(oid);
                if self.own_selection.is_some() {
                    return None;
                }
                if let Some((offer, info)) = self.offers.get(&oid) {
                    let mime = info
                        .mimes
                        .iter()
                        .find(|m| m.as_str() == MIME_UTF8)
                        .or_else(|| info.mimes.iter().find(|m| m.as_str() == MIME_PLAIN));
                    if let Some(mime) = mime {
                        return receive_offer_text(offer, mime).map(WaylandDataEvent::HostText);
                    }
                }
                None
            }
            wl_data_device::Event::Enter { serial, id, .. } => {
                if let Some(old) = self.dnd_offer.take()
                    && let Some((offer, _)) = self.offers.remove(&old)
                {
                    offer.destroy();
                }
                let offer = id?;
                let oid = offer.id().protocol_id();
                self.dnd_offer = Some(oid);
                if let Some((offer, info)) = self.offers.get(&oid) {
                    if info.mimes.iter().any(|m| m == MIME_URIS) {
                        offer.accept(serial, Some(MIME_URIS.to_owned()));
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                        let paths = receive_offer_uris(offer);
                        if !paths.is_empty() {
                            return Some(WaylandDataEvent::DndHover(paths));
                        }
                    } else {
                        offer.accept(serial, None);
                    }
                }
                None
            }
            wl_data_device::Event::Motion { .. } => None,
            wl_data_device::Event::Leave => {
                if let Some(old) = self.dnd_offer.take()
                    && let Some((offer, _)) = self.offers.remove(&old)
                {
                    offer.destroy();
                }
                Some(WaylandDataEvent::DndLeave)
            }
            wl_data_device::Event::Drop => {
                if let Some(oid) = self.dnd_offer.take()
                    && let Some((offer, _)) = self.offers.remove(&oid)
                {
                    offer.finish();
                    offer.destroy();
                }
                Some(WaylandDataEvent::DndDrop)
            }
            _ => None,
        }
    }

    /// Sets the host Wayland clipboard to UTF-8 text coming from the guest.
    pub fn set_clipboard_text<D>(
        &mut self,
        mgr: &WlDataDeviceManager,
        serial: u32,
        text: String,
        qh: &QueueHandle<D>,
    ) where
        D: Dispatch<WlDataSource, DataSourceKind> + 'static,
    {
        let Some(dev) = &self.device else { return };
        if let Some((old, _)) = self.own_selection.take() {
            old.destroy();
        }
        let src = mgr.create_data_source(qh, DataSourceKind::Clipboard);
        src.offer(MIME_UTF8.to_owned());
        src.offer(MIME_PLAIN.to_owned());
        dev.set_selection(Some(&src), serial);
        self.own_selection = Some((src, text));
    }

    /// Starts an outgoing Wayland file drag with `text/uri-list` from the guest.
    pub fn start_drag_out<D>(
        &mut self,
        mgr: &WlDataDeviceManager,
        origin: &WlSurface,
        serial: u32,
        paths: Vec<PathBuf>,
        qh: &QueueHandle<D>,
    ) where
        D: Dispatch<WlDataSource, DataSourceKind> + 'static,
    {
        let Some(dev) = &self.device else { return };
        if let Some((old, _)) = self.own_drag.take() {
            old.destroy();
        }
        let src = mgr.create_data_source(qh, DataSourceKind::Drag);
        src.offer(MIME_URIS.to_owned());
        src.set_actions(DndAction::Copy);
        dev.start_drag(Some(&src), origin, None, serial);
        self.own_drag = Some((src, paths));
    }

    pub fn on_source_event(&mut self, kind: DataSourceKind, event: wl_data_source::Event) {
        match (kind, event) {
            (DataSourceKind::Clipboard, wl_data_source::Event::Send { fd, .. }) => {
                if let Some((_, text)) = &self.own_selection {
                    write_fd_bg(fd, text.as_bytes().to_vec());
                }
            }
            (DataSourceKind::Clipboard, wl_data_source::Event::Cancelled) => {
                if let Some((old, _)) = self.own_selection.take() {
                    old.destroy();
                }
            }
            (DataSourceKind::Drag, wl_data_source::Event::Send { fd, .. }) => {
                if let Some((_, paths)) = &self.own_drag {
                    let uris: String = paths
                        .iter()
                        .map(|p| format!("file://{}\r\n", percent_encode_path(&p.to_string_lossy())))
                        .collect();
                    write_fd_bg(fd, uris.into_bytes());
                }
            }
            (DataSourceKind::Drag, wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished) => {
                if let Some((old, _)) = self.own_drag.take() {
                    old.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Default for WaylandData {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSourceKind {
    Clipboard,
    Drag,
}

fn receive_offer_text(offer: &WlDataOffer, mime: &str) -> Option<String> {
    let (read_fd, write_fd) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
    offer.receive(mime.to_owned(), write_fd.as_fd());
    drop(write_fd);
    let mut file = std::fs::File::from(read_fd);
    let mut buf = Vec::new();
    let _ = Read::by_ref(&mut file).take(MAX_CLIPBOARD_BYTES as u64).read_to_end(&mut buf);
    String::from_utf8(buf).ok().filter(|s| !s.is_empty())
}

fn receive_offer_uris(offer: &WlDataOffer) -> Vec<PathBuf> {
    let Ok((read_fd, write_fd)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return Vec::new();
    };
    offer.receive(MIME_URIS.to_owned(), write_fd.as_fd());
    drop(write_fd);
    let mut file = std::fs::File::from(read_fd);
    let mut text = String::new();
    let _ = Read::by_ref(&mut file).take(1024 * 1024).read_to_string(&mut text);
    parse_uri_list(&text)
}

fn write_fd_bg(fd: OwnedFd, bytes: Vec<u8>) {
    thread::spawn(move || {
        let mut f = std::fs::File::from(fd);
        let _ = f.write_all(&bytes);
    });
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
