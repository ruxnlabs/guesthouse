//! X11 `CLIPBOARD` (UTF-8 + `INCR`) and XDND (`text/uri-list`) support via `x11rb`.

use crate::session::clipboard_files::{
    ClipboardFileOffer, parse_gnome_copied_files, paths_to_gnome_copied_files,
};
use crate::session::files_worker::{parse_uri_list, paths_to_uri_list};
use std::path::PathBuf;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, PropMode,
    PropertyNotifyEvent, SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::xcb_ffi::XCBConnection;

pub struct X11Atoms {
    pub clipboard: Atom,
    pub utf8_string: Atom,
    pub string: Atom,
    pub targets: Atom,
    pub incr: Atom,
    pub gh_clip_prop: Atom,
    pub xdnd_aware: Atom,
    pub xdnd_enter: Atom,
    pub xdnd_position: Atom,
    pub xdnd_status: Atom,
    pub xdnd_drop: Atom,
    pub xdnd_finished: Atom,
    pub xdnd_selection: Atom,
    pub xdnd_action_copy: Atom,
    pub uri_list: Atom,
    pub gnome_copied_files: Atom,
    pub gh_dnd_prop: Atom,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_fullscreen: Atom,
    pub net_wm_state_maximized_vert: Atom,
    pub net_wm_state_maximized_horz: Atom,
    pub net_wm_moveresize: Atom,
    pub net_active_window: Atom,
    pub motif_wm_hints: Atom,
}

impl X11Atoms {
    pub fn intern(conn: &XCBConnection) -> Result<Self, String> {
        let get = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| e.to_string())
        };
        Ok(Self {
            clipboard: get("CLIPBOARD")?,
            utf8_string: get("UTF8_STRING")?,
            string: AtomEnum::STRING.into(),
            targets: get("TARGETS")?,
            incr: get("INCR")?,
            gh_clip_prop: get("GH_CLIP_DATA")?,
            xdnd_aware: get("XdndAware")?,
            xdnd_enter: get("XdndEnter")?,
            xdnd_position: get("XdndPosition")?,
            xdnd_status: get("XdndStatus")?,
            xdnd_drop: get("XdndDrop")?,
            xdnd_finished: get("XdndFinished")?,
            xdnd_selection: get("XdndSelection")?,
            xdnd_action_copy: get("XdndActionCopy")?,
            uri_list: get("text/uri-list")?,
            gnome_copied_files: get("x-special/gnome-copied-files")?,
            gh_dnd_prop: get("GH_DND_DATA")?,
            wm_protocols: get("WM_PROTOCOLS")?,
            wm_delete_window: get("WM_DELETE_WINDOW")?,
            net_wm_name: get("_NET_WM_NAME")?,
            net_wm_state: get("_NET_WM_STATE")?,
            net_wm_state_fullscreen: get("_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_maximized_vert: get("_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_maximized_horz: get("_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_moveresize: get("_NET_WM_MOVERESIZE")?,
            net_active_window: get("_NET_ACTIVE_WINDOW")?,
            motif_wm_hints: get("_MOTIF_WM_HINTS")?,
        })
    }
}

pub enum X11DataEvent {
    HostText(String),
    HostFiles(Vec<PathBuf>),
    DndDrop(Vec<PathBuf>),
}

enum X11OwnSelection {
    Text(String),
    Files(Arc<ClipboardFileOffer>),
}

pub struct X11ClipboardDnd {
    own_selection: Option<X11OwnSelection>,
    pub owns_clipboard: bool,
    incr_buf: Vec<u8>,
    incr_active: bool,
    dnd_source: Option<Window>,
    dnd_has_uris: bool,
}

impl X11ClipboardDnd {
    pub fn new() -> Self {
        Self {
            own_selection: None,
            owns_clipboard: false,
            incr_buf: Vec::new(),
            incr_active: false,
            dnd_source: None,
            dnd_has_uris: false,
        }
    }

    pub fn advertise_xdnd(&self, conn: &XCBConnection, win: Window, atoms: &X11Atoms) {
        let ver: u32 = 5;
        let _ = conn.change_property32(PropMode::REPLACE, win, atoms.xdnd_aware, AtomEnum::ATOM, &[ver]);
    }

    pub fn set_clipboard(&mut self, conn: &XCBConnection, win: Window, atoms: &X11Atoms, text: String) {
        self.own_selection = Some(X11OwnSelection::Text(text));
        self.owns_clipboard = true;
        let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn set_clipboard_files(
        &mut self,
        conn: &XCBConnection,
        win: Window,
        atoms: &X11Atoms,
        offer: Arc<ClipboardFileOffer>,
    ) {
        self.own_selection = Some(X11OwnSelection::Files(offer));
        self.owns_clipboard = true;
        let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn request_host_clipboard(&self, conn: &XCBConnection, win: Window, atoms: &X11Atoms) {
        if self.owns_clipboard {
            return;
        }
        let _ = conn.convert_selection(
            win,
            atoms.clipboard,
            atoms.targets,
            atoms.gh_clip_prop,
            x11rb::CURRENT_TIME,
        );
        let _ = conn.flush();
    }

    pub fn on_selection_clear(&mut self, selection: Atom, atoms: &X11Atoms) {
        if selection == atoms.clipboard {
            self.owns_clipboard = false;
        }
    }

    pub fn on_selection_request(&self, conn: &XCBConnection, req: &SelectionRequestEvent, atoms: &X11Atoms) {
        let prop = if req.property == 0 { req.target } else { req.property };
        let mut answered = false;
        if req.selection == atoms.clipboard
            && let Some(sel) = &self.own_selection
        {
            match sel {
                X11OwnSelection::Text(text) => {
                    if req.target == atoms.targets {
                        let supported = [atoms.targets, atoms.utf8_string, atoms.string];
                        let _ = conn.change_property32(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            AtomEnum::ATOM,
                            &supported,
                        );
                        answered = true;
                    } else if req.target == atoms.utf8_string || req.target == atoms.string {
                        let _ = conn.change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            req.target,
                            text.as_bytes(),
                        );
                        answered = true;
                    }
                }
                X11OwnSelection::Files(offer) => {
                    if req.target == atoms.targets {
                        let supported = [atoms.targets, atoms.gnome_copied_files, atoms.uri_list];
                        let _ = conn.change_property32(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            AtomEnum::ATOM,
                            &supported,
                        );
                        answered = true;
                    } else if (req.target == atoms.gnome_copied_files || req.target == atoms.uri_list)
                        && let Ok(paths) = offer.fetch_once()
                    {
                        let body = if req.target == atoms.gnome_copied_files {
                            paths_to_gnome_copied_files(&paths)
                        } else {
                            paths_to_uri_list(&paths)
                        };
                        let _ = conn.change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            req.target,
                            body.as_bytes(),
                        );
                        answered = true;
                    }
                }
            }
        }
        let reply = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if answered { prop } else { 0 },
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, reply);
        let _ = conn.flush();
    }

    pub fn on_selection_notify(
        &mut self,
        conn: &XCBConnection,
        win: Window,
        ev: &SelectionNotifyEvent,
        atoms: &X11Atoms,
    ) -> Option<X11DataEvent> {
        if ev.property == 0 {
            return None;
        }
        let reply = conn
            .get_property(true, win, ev.property, AtomEnum::ANY, 0, 2 * 1024 * 1024)
            .ok()
            .and_then(|c| c.reply().ok())?;
        if ev.selection == atoms.clipboard {
            if ev.target == atoms.targets {
                let offered: Vec<Atom> = reply.value32().map(Iterator::collect).unwrap_or_default();
                let next_target = if offered.contains(&atoms.gnome_copied_files) {
                    Some(atoms.gnome_copied_files)
                } else if offered.contains(&atoms.uri_list) {
                    Some(atoms.uri_list)
                } else if offered.contains(&atoms.utf8_string) {
                    Some(atoms.utf8_string)
                } else {
                    None
                };
                if let Some(target) = next_target {
                    let _ = conn.convert_selection(
                        win,
                        atoms.clipboard,
                        target,
                        atoms.gh_clip_prop,
                        x11rb::CURRENT_TIME,
                    );
                    let _ = conn.flush();
                }
                return None;
            }
            if reply.type_ == atoms.incr {
                self.incr_active = true;
                self.incr_buf.clear();
                return None;
            }
            if ev.target == atoms.gnome_copied_files {
                let text = String::from_utf8_lossy(&reply.value);
                let paths = parse_gnome_copied_files(&text);
                if !paths.is_empty() {
                    return Some(X11DataEvent::HostFiles(paths));
                }
                return None;
            }
            if ev.target == atoms.uri_list {
                let text = String::from_utf8_lossy(&reply.value);
                let paths = parse_uri_list(&text);
                if !paths.is_empty() {
                    return Some(X11DataEvent::HostFiles(paths));
                }
                return None;
            }
            if let Ok(text) = String::from_utf8(reply.value)
                && !text.is_empty()
            {
                return Some(X11DataEvent::HostText(text));
            }
        } else if ev.selection == atoms.xdnd_selection {
            let text = String::from_utf8_lossy(&reply.value);
            let paths = parse_uri_list(&text);
            if let Some(src) = self.dnd_source.take() {
                let finished = ClientMessageEvent {
                    response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: src,
                    type_: atoms.xdnd_finished,
                    data: ClientMessageData::from([win, 1, atoms.xdnd_action_copy, 0, 0]),
                };
                let _ = conn.send_event(false, src, EventMask::NO_EVENT, finished);
                let _ = conn.flush();
            }
            if !paths.is_empty() {
                return Some(X11DataEvent::DndDrop(paths));
            }
        }
        None
    }

    pub fn on_property_notify(
        &mut self,
        conn: &XCBConnection,
        win: Window,
        ev: &PropertyNotifyEvent,
        atoms: &X11Atoms,
    ) -> Option<X11DataEvent> {
        if !self.incr_active || ev.atom != atoms.gh_clip_prop {
            return None;
        }
        let reply = conn
            .get_property(true, win, atoms.gh_clip_prop, AtomEnum::ANY, 0, 2 * 1024 * 1024)
            .ok()
            .and_then(|c| c.reply().ok())?;
        if reply.value.is_empty() {
            self.incr_active = false;
            let data = std::mem::take(&mut self.incr_buf);
            if let Ok(text) = String::from_utf8(data)
                && !text.is_empty()
            {
                return Some(X11DataEvent::HostText(text));
            }
        } else if self.incr_buf.len() < 8 * 1024 * 1024 {
            self.incr_buf.extend_from_slice(&reply.value);
        }
        None
    }

    pub fn on_xdnd_message(
        &mut self,
        conn: &XCBConnection,
        win: Window,
        ev: &ClientMessageEvent,
        atoms: &X11Atoms,
    ) {
        let d = ev.data.as_data32();
        if ev.type_ == atoms.xdnd_enter {
            self.dnd_source = Some(d[0]);
            self.dnd_has_uris = d[2] == atoms.uri_list || d[3] == atoms.uri_list || d[4] == atoms.uri_list;
            if !self.dnd_has_uris
                && (d[1] & 1) != 0
                && let Some(atom) = conn.intern_atom(false, b"XdndTypeList").ok().and_then(|c| c.reply().ok())
                && let Some(prop) = conn
                    .get_property(false, d[0], atom.atom, AtomEnum::ATOM, 0, 64)
                    .ok()
                    .and_then(|c| c.reply().ok())
            {
                self.dnd_has_uris = prop.value32().is_some_and(|mut it| it.any(|a| a == atoms.uri_list));
            }
        } else if ev.type_ == atoms.xdnd_position {
            let src = d[0];
            let flags = if self.dnd_has_uris { 1 } else { 0 };
            let status = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: src,
                type_: atoms.xdnd_status,
                data: ClientMessageData::from([win, flags, 0, 0, atoms.xdnd_action_copy]),
            };
            let _ = conn.send_event(false, src, EventMask::NO_EVENT, status);
            let _ = conn.flush();
        } else if ev.type_ == atoms.xdnd_drop && self.dnd_has_uris {
            let time = d[2];
            let _ =
                conn.convert_selection(win, atoms.xdnd_selection, atoms.uri_list, atoms.gh_dnd_prop, time);
            let _ = conn.flush();
        }
    }
}

impl Default for X11ClipboardDnd {
    fn default() -> Self {
        Self::new()
    }
}
