//! Frames from the daemon's frame socket, event-driven on `calloop` (zero polling, zero GTK).

use super::guest_cursor::CursorPicture;
use super::ring::Buffers;
use super::{CursorUpdate, FrameSource, RingSyncFds, SlotFrame, SyncPoints};
use guesthouse_frame_socket::{
    CursorMove, Format, Frame, FrameSocket, FrameSync, Hello, Light, Message, Packet, Release, SOCKET_NAME,
};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

pub const LINEAR: u64 = 0;
const COPYABLE: [u32; 2] = [u32::from_le_bytes(*b"XR24"), u32::from_le_bytes(*b"AR24")];
pub const HDR_FORMAT: Format = Format { fourcc: u32::from_le_bytes(*b"XB30"), modifier: LINEAR };
/// The modifier of a buffer whose layout isn't said. The daemon always says its frames' layout.
const LAYOUT_UNSAID: u64 = 0x00ff_ffff_ffff_ffff;

pub struct SocketFrames {
    socket: FrameSocket,
    buffers: Option<Buffers>,
    finished: Sender<Release>,
    releases: Receiver<Release>,
    release_wake: Option<calloop::ping::Ping>,
    unshown: Option<(Frame, Option<SyncPoints>, Instant)>,
    alive: bool,
    light: Option<Light>,
    pending_frame_sync: Option<FrameSync>,
    pending_ring_sync: Option<RingSyncFds>,
    cursor: Option<CursorPicture>,
    cursor_at: Option<CursorMove>,
    cursor_changed: bool,
    sync_requested: bool,
    saw_ring: bool,
}

/// Formats to offer in `Hello`, prioritizing SDR desktop and HDR formats and filtering tiles when off.
pub fn build_formats(offered: Vec<Format>, in_memory: bool, tiles: bool) -> Vec<Format> {
    if in_memory {
        return COPYABLE.map(|fourcc| Format { fourcc, modifier: LINEAR }).to_vec();
    }
    in_order(layouts(offered, tiles))
}

fn layouts(offered: Vec<Format>, tiles: bool) -> Vec<Format> {
    offered.into_iter().filter(|format| tiles || format.modifier == LINEAR).collect()
}

/// HDR's format in rows tells the daemon this screen shows HDR, so it is offered whenever the display
/// takes HDR frames in a layout that is on offer: in rows, or in a card's tiles while those are
/// wanted. KDE on NVIDIA lists 10-bit frames in the card's tiles and never in rows, and without this
/// the daemon held back every frame of a guest in HDR and the window stayed black. The daemon lays a
/// ring out in tiles only if this list has both the desktop's format and HDR's in them.
fn in_order(offered: Vec<Format>) -> Vec<Format> {
    let takes_hdr = |format: &Format| format.fourcc == HDR_FORMAT.fourcc && format.modifier != LAYOUT_UNSAID;
    let hdr = (cfg!(feature = "hdr") && offered.iter().any(takes_hdr)).then_some(HDR_FORMAT);
    let desktop = |format: &Format| {
        COPYABLE.contains(&format.fourcc) || (hdr.is_some() && format.fourcc == HDR_FORMAT.fourcc)
    };
    let (usual, others): (Vec<Format>, Vec<Format>) = offered.into_iter().partition(desktop);
    let linear = COPYABLE.map(|fourcc| Format { fourcc, modifier: LINEAR });
    let mut all = linear.to_vec();
    all.extend(hdr);
    let rest = usual.into_iter().chain(others);
    all.extend(rest.filter(|format| !linear.contains(format) && *format != HDR_FORMAT));
    all
}

impl SocketFrames {
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        run_folder: &Path,
        offered_formats: Vec<Format>,
        refresh_millihertz: u32,
        peak_nits: u32,
        in_memory: bool,
        tiles: bool,
        wants_sync: bool,
        release_wake: Option<calloop::ping::Ping>,
    ) -> io::Result<Self> {
        let socket = FrameSocket::connect(&run_folder.join(SOCKET_NAME))?;
        let hello = Hello {
            formats: build_formats(offered_formats, in_memory, tiles),
            refresh_millihertz,
            peak_nits,
            wants_memory: in_memory,
        };
        socket.send(&Message::Hello(hello), &[])?;
        socket.send(&Message::CursorWanted, &[])?;
        let send_sync = wants_sync
            && !in_memory
            && std::env::var_os("GUESTHOUSE_EXPLICIT_SYNC").as_deref() != Some(std::ffi::OsStr::new("0"));
        if send_sync {
            socket.send(&Message::SyncWanted, &[])?;
        }
        socket.set_nonblocking(true)?;
        let (finished, releases) = channel();
        Ok(Self {
            socket,
            buffers: None,
            finished,
            releases,
            release_wake,
            unshown: None,
            alive: true,
            light: None,
            pending_frame_sync: None,
            pending_ring_sync: None,
            cursor: None,
            cursor_at: None,
            cursor_changed: false,
            sync_requested: send_sync,
            saw_ring: false,
        })
    }

    /// True if the daemon dropped the connection right after `SyncWanted` (older daemon).
    pub fn sync_rejected(&self) -> bool {
        !self.alive && self.sync_requested && !self.saw_ring
    }

    fn release(&mut self, generation: u32, slot: u32) {
        let message = Message::Release(Release { generation, slot });
        if self.socket.send(&message, &[]).is_err() {
            self.alive = false;
        }
    }

    pub fn send_releases(&mut self) {
        while let Ok(release) = self.releases.try_recv() {
            self.release(release.generation, release.slot);
        }
    }

    pub fn catch_up(&mut self) {
        self.send_releases();
        let Some(newest) = self.take_messages() else { return };
        if let Some((older, _, _)) = self.unshown.replace(newest) {
            self.release(older.generation, older.slot);
        }
    }

    fn take_messages(&mut self) -> Option<(Frame, Option<SyncPoints>, Instant)> {
        let mut newest: Option<(Frame, Option<SyncPoints>, Instant)> = None;
        loop {
            match self.socket.receive() {
                Ok(None) => return newest,
                Ok(Some(Packet { message: Message::Ring(ring), fds })) => {
                    self.saw_ring = true;
                    self.buffers = Buffers::new(&ring, fds);
                    self.pending_frame_sync = None;
                    newest = None;
                }
                Ok(Some(Packet { message: Message::RingSync(rs), fds })) => {
                    let mut iter = fds.into_iter();
                    if let (Some(acquire), Some(release)) = (iter.next(), iter.next()) {
                        self.pending_ring_sync =
                            Some(RingSyncFds { generation: rs.generation, acquire, release });
                    }
                }
                Ok(Some(Packet { message: Message::FrameSync(fs), .. })) => {
                    self.pending_frame_sync = Some(fs);
                }
                Ok(Some(Packet { message: Message::CursorShape(shape), fds })) => {
                    self.cursor = fds.into_iter().next().and_then(|file| CursorPicture::read(&shape, file));
                    self.cursor_changed = true;
                }
                Ok(Some(Packet { message: Message::CursorMove(position), .. })) => {
                    let shown = self.cursor_at.is_some_and(|before| before.visible);
                    self.cursor_changed |= shown != position.visible;
                    self.cursor_at = Some(position);
                }
                Ok(Some(Packet { message: Message::Light(light), .. })) => {
                    self.light = Some(light);
                }
                Ok(Some(Packet { message: Message::Frame(frame), .. })) => {
                    if self.light.is_some_and(|light| light.slot != frame.slot) {
                        self.light = None;
                    }
                    let sync = self
                        .pending_frame_sync
                        .take()
                        .filter(|s| s.generation == frame.generation && s.slot == frame.slot)
                        .map(|s| SyncPoints { acquire: s.acquire_point, release: s.release_point });
                    if let Some((older, _, _)) = newest.replace((frame, sync, Instant::now())) {
                        self.release(older.generation, older.slot);
                    }
                }
                Ok(Some(_)) => {}
                Err(_) => {
                    self.alive = false;
                    return newest;
                }
            }
        }
    }

    /// Takes the newest slot along with the timestamp when the packet was read from the socket.
    pub fn newest_slot_timed(&mut self) -> Option<(SlotFrame, Instant)> {
        self.catch_up();
        let (frame, sync, received_at) = self.unshown.take()?;
        let Some(file) = self.buffers.as_ref().and_then(|buffers| buffers.slot(&frame)) else {
            self.release(frame.generation, frame.slot);
            return None;
        };
        let finished = self.finished.clone();
        let wake = self.release_wake.clone();
        let released = Release { generation: frame.generation, slot: frame.slot };
        let release = Box::new(move || {
            let _ = finished.send(released);
            if let Some(ping) = wake {
                ping.ping();
            }
        });
        let (generation, slot) = (frame.generation, frame.slot);
        Some((SlotFrame::new(file, frame.descriptor, generation, slot, sync, release), received_at))
    }
}

impl FrameSource for SocketFrames {
    fn newest_slot(&mut self) -> Option<SlotFrame> {
        self.newest_slot_timed().map(|(s, _)| s)
    }

    fn keep_up(&mut self) {
        self.catch_up();
    }

    fn alive(&self) -> bool {
        self.alive
    }

    fn wake_fd(&self) -> Option<BorrowedFd<'_>> {
        Some(self.socket.as_fd())
    }

    fn sdr_white_nits(&self) -> Option<u32> {
        self.light.map(|light| light.sdr_white_nits)
    }

    fn drawn_cursor(&self) -> Option<(CursorPicture, CursorMove)> {
        let position = self.cursor_at.filter(|position| position.visible)?;
        Some((self.cursor.clone()?, position))
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        if !std::mem::take(&mut self.cursor_changed) {
            return None;
        }
        match (&self.cursor, self.cursor_at) {
            (_, Some(position)) if !position.visible => Some(CursorUpdate::Hidden),
            (Some(cursor), _) => Some(CursorUpdate::Picture(cursor.clone())),
            (None, _) => None,
        }
    }

    fn take_ring_sync(&mut self) -> Option<RingSyncFds> {
        self.pending_ring_sync.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(name: &[u8; 4], modifier: u64) -> Format {
        Format { fourcc: u32::from_le_bytes(*name), modifier }
    }

    #[test]
    fn what_every_guest_can_send_comes_first() {
        let found = in_order(vec![format(b"NV12", 0), format(b"XR24", 7)]);
        assert_eq!(found[0], format(b"XR24", LINEAR));
        assert_eq!(found[1], format(b"AR24", LINEAR));
    }

    #[test]
    #[cfg(feature = "hdr")]
    fn hdr_is_offered_only_by_a_display_that_has_it() {
        assert!(!in_order(vec![format(b"XR24", 0)]).contains(&HDR_FORMAT));
        let found = in_order(vec![format(b"NV12", 0), HDR_FORMAT]);
        assert_eq!(found[2], HDR_FORMAT);
        assert_eq!(found.iter().filter(|format| **format == HDR_FORMAT).count(), 1);
    }

    #[test]
    fn tiled_layouts_are_left_out_when_they_arent_wanted() {
        let offered = vec![format(b"XR24", 7), HDR_FORMAT, format(b"XB30", 7)];
        assert_eq!(layouts(offered.clone(), true), offered);
        assert_eq!(layouts(offered, false), vec![HDR_FORMAT]);
    }

    #[test]
    #[cfg(feature = "hdr")]
    fn hdr_in_tiles_alone_is_offered_while_tiles_are_wanted() {
        let kde_on_nvidia = vec![format(b"XR24", 7), format(b"XB30", 7), format(b"XB30", LAYOUT_UNSAID)];
        let found = build_formats(kde_on_nvidia.clone(), false, true);
        assert_eq!(found[2], HDR_FORMAT);
        assert!(found.contains(&format(b"XB30", 7)) && found.contains(&format(b"XR24", 7)));
        assert!(!build_formats(kde_on_nvidia.clone(), false, false).contains(&HDR_FORMAT));
        assert!(!build_formats(kde_on_nvidia, true, true).contains(&HDR_FORMAT));
    }

    #[test]
    fn hdr_in_a_layout_that_isnt_said_is_not_enough() {
        assert!(!in_order(vec![format(b"XB30", LAYOUT_UNSAID)]).contains(&HDR_FORMAT));
    }

    #[test]
    #[cfg(feature = "hdr")]
    fn hdr_in_tiles_comes_before_formats_no_desktop_uses() {
        let found = in_order(vec![format(b"NV12", 0), format(b"XB30", 7), HDR_FORMAT]);
        let tiled = found.iter().position(|found| *found == format(b"XB30", 7));
        let video = found.iter().position(|found| *found == format(b"NV12", 0));
        assert!(tiled < video);
    }
}
