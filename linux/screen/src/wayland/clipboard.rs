//! Wayland clipboard (`wl_data_device` / `wl_data_source` / `wl_data_offer`) and file
//! drag-and-drop (`text/uri-list`) without GTK.

use crate::session::clipboard_files::{
    ClipboardFileOffer, parse_gnome_copied_files, paths_to_gnome_copied_files,
};
use crate::session::files_worker::{DragLanding, parse_uri_list, paths_to_uri_list};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use wayland_client::protocol::{
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_seat::WlSeat,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

const MIME_UTF8: &str = "text/plain;charset=utf-8";
const MIME_PLAIN: &str = "text/plain";
const MIME_URIS: &str = "text/uri-list";
const MIME_GNOME_FILES: &str = "x-special/gnome-copied-files";
const MAX_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;

enum OwnSelection {
    Text(String),
    Files(Arc<ClipboardFileOffer>),
}

#[derive(Default)]
struct OfferInfo {
    mimes: Vec<String>,
}

struct DragOutPayload {
    landing: Arc<DragLanding>,
    stop: Arc<AtomicBool>,
    folder: PathBuf,
}

/// Manages Wayland clipboard selection and DnD offers/sources.
#[derive(Default)]
pub struct WaylandData {
    pub device: Option<WlDataDevice>,
    offers: HashMap<u32, (WlDataOffer, OfferInfo)>,
    selection_offer: Option<u32>,
    dnd_offer: Option<u32>,
    own_selection: Option<(WlDataSource, OwnSelection)>,
    own_drag: Option<(WlDataSource, DragOutPayload)>,
    async_tx: Option<calloop::channel::Sender<WaylandDataEvent>>,
}

/// Outcome of a `wl_data_device` event.
pub enum WaylandDataEvent {
    HostText(String),
    HostFiles(Vec<PathBuf>),
    DndMotion(f64, f64),
    DndHover(Vec<PathBuf>),
    DndDrop,
    DndLeave,
}

impl WaylandData {
    pub fn new(async_tx: calloop::channel::Sender<WaylandDataEvent>) -> Self {
        Self {
            device: None,
            offers: HashMap::new(),
            selection_offer: None,
            dnd_offer: None,
            own_selection: None,
            own_drag: None,
            async_tx: Some(async_tx),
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

    /// Handles `wl_data_device` events. Pipe reads for selection text and DnD URI lists are flushed
    /// to the compositor and completed on a background thread so the main frame loop never blocks.
    pub fn on_device_event(
        &mut self,
        conn: &Connection,
        event: wl_data_device::Event,
        want_clipboard: bool,
    ) -> Option<WaylandDataEvent> {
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
                if self.own_selection.is_some() || !want_clipboard {
                    return None;
                }
                if let Some((offer, info)) = self.offers.get(&oid)
                    && let Some(tx) = &self.async_tx
                {
                    if let Some(file_mime) = info
                        .mimes
                        .iter()
                        .find(|m| m.as_str() == MIME_GNOME_FILES)
                        .or_else(|| info.mimes.iter().find(|m| m.as_str() == MIME_URIS))
                    {
                        receive_offer_clipboard_files_async(conn, offer, file_mime, tx.clone());
                    } else if let Some(mime) = info
                        .mimes
                        .iter()
                        .find(|m| m.as_str() == MIME_UTF8)
                        .or_else(|| info.mimes.iter().find(|m| m.as_str() == MIME_PLAIN))
                    {
                        receive_offer_text_async(conn, offer, mime, tx.clone());
                    }
                }
                None
            }
            wl_data_device::Event::Enter { serial, x, y, id, .. } => {
                if let Some(old) = self.dnd_offer.take()
                    && let Some((offer, _)) = self.offers.remove(&old)
                {
                    offer.destroy();
                }
                let offer = id?;
                let oid = offer.id().protocol_id();
                self.dnd_offer = Some(oid);
                let mut accepted = false;
                if let Some((offer, info)) = self.offers.get(&oid) {
                    if info.mimes.iter().any(|m| m == MIME_URIS) {
                        offer.accept(serial, Some(MIME_URIS.to_owned()));
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                        if let Some(tx) = &self.async_tx {
                            receive_offer_uris_async(conn, offer, tx.clone());
                        }
                        accepted = true;
                    } else {
                        offer.accept(serial, None);
                    }
                }
                accepted.then_some(WaylandDataEvent::DndMotion(x, y))
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                self.dnd_offer.is_some().then_some(WaylandDataEvent::DndMotion(x, y))
            }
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
        self.own_selection = Some((src, OwnSelection::Text(text)));
    }

    /// Sets the host Wayland clipboard to lazy copied files from the guest.
    pub fn set_clipboard_files<D>(
        &mut self,
        mgr: &WlDataDeviceManager,
        serial: u32,
        offer: Arc<ClipboardFileOffer>,
        qh: &QueueHandle<D>,
    ) where
        D: Dispatch<WlDataSource, DataSourceKind> + 'static,
    {
        let Some(dev) = &self.device else { return };
        if let Some((old, _)) = self.own_selection.take() {
            old.destroy();
        }
        let src = mgr.create_data_source(qh, DataSourceKind::Clipboard);
        src.offer(MIME_GNOME_FILES.to_owned());
        src.offer(MIME_URIS.to_owned());
        dev.set_selection(Some(&src), serial);
        self.own_selection = Some((src, OwnSelection::Files(offer)));
    }

    /// Starts an outgoing Wayland file drag with lazy `text/uri-list` backed by `landing`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_drag_out<D>(
        &mut self,
        mgr: &WlDataDeviceManager,
        origin: &WlSurface,
        serial: u32,
        landing: Arc<DragLanding>,
        stop: Arc<AtomicBool>,
        folder: PathBuf,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: Dispatch<WlDataSource, DataSourceKind> + 'static,
    {
        let Some(dev) = &self.device else { return false };
        if let Some((old, payload)) = self.own_drag.take() {
            payload.stop.store(true, Ordering::Relaxed);
            old.destroy();
        }
        let src = mgr.create_data_source(qh, DataSourceKind::Drag);
        src.offer(MIME_URIS.to_owned());
        if src.version() >= 3 {
            src.set_actions(DndAction::Copy);
        }
        dev.start_drag(Some(&src), origin, None, serial);
        self.own_drag = Some((src, DragOutPayload { landing, stop, folder }));
        true
    }

    pub fn on_source_event(&mut self, kind: DataSourceKind, event: wl_data_source::Event) {
        match (kind, event) {
            (DataSourceKind::Clipboard, wl_data_source::Event::Send { mime_type, fd }) => {
                if let Some((_, sel)) = &self.own_selection {
                    match sel {
                        OwnSelection::Text(text) => write_fd_bg(fd, text.as_bytes().to_vec()),
                        OwnSelection::Files(offer) => {
                            let offer = offer.clone();
                            let gnome = mime_type == MIME_GNOME_FILES;
                            thread::spawn(move || {
                                if let Ok(paths) = offer.fetch_once() {
                                    let body = if gnome {
                                        paths_to_gnome_copied_files(&paths)
                                    } else {
                                        paths_to_uri_list(&paths)
                                    };
                                    let mut f = std::fs::File::from(fd);
                                    let _ = f.write_all(body.as_bytes());
                                }
                            });
                        }
                    }
                }
            }
            (DataSourceKind::Clipboard, wl_data_source::Event::Cancelled) => {
                if let Some((old, _)) = self.own_selection.take() {
                    old.destroy();
                }
            }
            (DataSourceKind::Drag, wl_data_source::Event::Send { mime_type, fd }) => {
                if mime_type == MIME_URIS
                    && let Some((_, payload)) = &self.own_drag
                {
                    let landing = payload.landing.clone();
                    thread::spawn(move || {
                        if let Ok(paths) = landing.wait() {
                            let uris = paths_to_uri_list(&paths);
                            let mut f = std::fs::File::from(fd);
                            let _ = f.write_all(uris.as_bytes());
                        }
                    });
                }
            }
            (DataSourceKind::Drag, wl_data_source::Event::Cancelled) => {
                if let Some((old, payload)) = self.own_drag.take() {
                    payload.stop.store(true, Ordering::Relaxed);
                    let _ = std::fs::remove_dir_all(&payload.folder);
                    old.destroy();
                }
            }
            (DataSourceKind::Drag, wl_data_source::Event::DndFinished) => {
                if let Some((old, _)) = self.own_drag.take() {
                    old.destroy();
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSourceKind {
    Clipboard,
    Drag,
}

fn receive_offer_text_async(
    conn: &Connection,
    offer: &WlDataOffer,
    mime: &str,
    tx: calloop::channel::Sender<WaylandDataEvent>,
) {
    let Ok((read_fd, write_fd)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return;
    };
    offer.receive(mime.to_owned(), write_fd.as_fd());
    drop(write_fd);
    let _ = conn.flush();
    thread::spawn(move || {
        let mut file = std::fs::File::from(read_fd);
        let mut buf = Vec::new();
        let _ = Read::by_ref(&mut file).take(MAX_CLIPBOARD_BYTES as u64).read_to_end(&mut buf);
        if let Ok(text) = String::from_utf8(buf)
            && !text.is_empty()
        {
            let _ = tx.send(WaylandDataEvent::HostText(text));
        }
    });
}

fn receive_offer_clipboard_files_async(
    conn: &Connection,
    offer: &WlDataOffer,
    mime: &str,
    tx: calloop::channel::Sender<WaylandDataEvent>,
) {
    let Ok((read_fd, write_fd)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return;
    };
    let is_gnome = mime == MIME_GNOME_FILES;
    offer.receive(mime.to_owned(), write_fd.as_fd());
    drop(write_fd);
    let _ = conn.flush();
    thread::spawn(move || {
        let mut file = std::fs::File::from(read_fd);
        let mut text = String::new();
        let _ = Read::by_ref(&mut file).take(1024 * 1024).read_to_string(&mut text);
        let paths = if is_gnome { parse_gnome_copied_files(&text) } else { parse_uri_list(&text) };
        if !paths.is_empty() {
            let _ = tx.send(WaylandDataEvent::HostFiles(paths));
        }
    });
}

fn receive_offer_uris_async(
    conn: &Connection,
    offer: &WlDataOffer,
    tx: calloop::channel::Sender<WaylandDataEvent>,
) {
    let Ok((read_fd, write_fd)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return;
    };
    offer.receive(MIME_URIS.to_owned(), write_fd.as_fd());
    drop(write_fd);
    let _ = conn.flush();
    thread::spawn(move || {
        let mut file = std::fs::File::from(read_fd);
        let mut text = String::new();
        let _ = Read::by_ref(&mut file).take(1024 * 1024).read_to_string(&mut text);
        let paths = parse_uri_list(&text);
        if !paths.is_empty() {
            let _ = tx.send(WaylandDataEvent::DndHover(paths));
        }
    });
}

fn write_fd_bg(fd: OwnedFd, bytes: Vec<u8>) {
    thread::spawn(move || {
        let mut f = std::fs::File::from(fd);
        let _ = f.write_all(&bytes);
    });
}
