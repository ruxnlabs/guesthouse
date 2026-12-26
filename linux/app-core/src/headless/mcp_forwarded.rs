//! The screen of a Linux guest on the forwarded card, read for a screenshot.
//!
//! Its desktop never reaches QEMU's display, so a `screendump` of such a guest is an empty console
//! (2026-12-09). The guest's frames are offered as the viewer takes them: buffers arrive on
//! `show.sock`, and the page `show.display` says which is the newest. A screenshot maps that buffer
//! and reads it; no GPU is asked for anything.
//!
//! Each screenshot connects for itself and goes again. Nothing is copied, sent or held for a client
//! that isn't asking, and one viewer at a time is served, so a window gets its place back at once.
//!
//! NVIDIA's buffers are not rows of pixels. The layout read here is the one cards from the 20 series
//! on give a 32-bit colour image, as Mesa's `nil` documents it: 64 by 8 byte blocks of sixteen
//! sectors, each two rows of 16 bytes, the blocks stacked in columns `2^h` high.

use super::mcp_frames::RawFrame;
use crate::own_socket::{self, Full};
use crate::vm_args::FRAMES_PREFIX;
use guesthouse_mcp_core::encode::PixelFormat;
use rustix::fs::{SeekFrom, seek};
use rustix::io::{pread, pwrite};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use std::fs::File;
use std::io::{self, ErrorKind, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

// The words of `show.display`, as `guesthouse-screen` reads and writes them.
const LATEST: u64 = 0x40;
const HELD: u64 = 0x48;
const CLAIMED: u64 = 0x50;
const PRESENT: u64 = 0x80;
/// The numbers a guest may give its surfaces. A number past them says that it shows none.
const MOST_SLOTS: usize = 32;
const SLOT_MASK: u64 = 0xFF;
const BUFFERS_MESSAGE: usize = 16;
const SURFACE_MESSAGE: usize = 32;
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const LINEAR: u64 = 0;
const BYTES_A_PIXEL: usize = 4;
/// How often a frame is tried for: the guest may claim the newest slot between the look and the hold.
const TRIES: usize = 8;

/// How often a frame is read that was drawn over meanwhile.
const MOST_READS: usize = 2;

/// How long the newest frame's buffer is waited for on a new connection, which is sent all there are.
const BUFFERS_WAIT: Duration = Duration::from_millis(300);
/// Without that right QEMU shares none of the guest's frames.
const NOT_SHARED: &str = "the guest's desktop is on the card, and its picture can't be had: QEMU did not \
    get it from the driver. The user who starts the machine needs the right to \
    open the card's render node, /dev/dri/renderD*, which is mostly the group \"render\". It counts from \
    the machine's next start";

const NVIDIA_VENDOR: u64 = 0x03;
const GOB_WIDTH: usize = 64;
const GOB_HEIGHT: usize = 8;
const GOB_BYTES: usize = GOB_WIDTH * GOB_HEIGHT;
/// The generation of block layout this reads: 8 rows a block, 20 series and later.
const TURING_BLOCKS: u64 = 2;

struct Buffer {
    file: OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    modifier: u64,
}

/// Why a screenshot got no frame of the guest's desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoFrame {
    /// The guest shows none: its desktop is not on the card now, and the console is its screen.
    NoDesktop,
    /// The guest took each newest slot back before it could be held. Asking again is the answer.
    Changing,
    /// The guest shows a frame that this can't have, or can't read, and why.
    Unreadable(String),
}

struct ForwardedScreen {
    socket: UnixStream,
    shared: File,
    buffers: Vec<Option<Buffer>>,
    alive: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default())
}

/// The newest frame of the guest's desktop, or why there is none.
pub(super) fn desktop(run_folder: &Path) -> Result<RawFrame, NoFrame> {
    let shared = own_socket::open_file(&run_folder.join(format!("{FRAMES_PREFIX}.display")))
        .map_err(|_| NoFrame::NoDesktop)?;
    if newest(&shared).is_none() {
        // Not worth a connection, which would take a window's place.
        return Err(NoFrame::NoDesktop);
    }
    let socket = run_folder.join(format!("{FRAMES_PREFIX}.sock"));
    let (socket, _) = own_socket::connect(&socket, Full::Wait).map_err(|_| NoFrame::NoDesktop)?;
    socket.set_nonblocking(true).map_err(|_| NoFrame::NoDesktop)?;
    let mut screen = ForwardedScreen { socket, shared, buffers: Vec::new(), alive: true };
    screen.grab()
}

/// The word that names the newest frame, and its slot, if the guest is showing one. The page starts
/// empty, and a guest that restarts takes its frames with it.
fn newest(shared: &File) -> Option<(u64, usize)> {
    let latest = read_word(shared, LATEST);
    let slot = (latest & SLOT_MASK) as usize;
    (latest >> 8 != 0 && slot < MOST_SLOTS).then_some((latest, slot))
}

fn read_word(shared: &File, at: u64) -> u64 {
    let mut bytes = [0; 8];
    pread(shared, &mut bytes, at).map_or(0, |_| u64::from_le_bytes(bytes))
}

impl ForwardedScreen {
    fn hold(&self, mask: u32) {
        let _ = pwrite(&self.shared, &mask.to_le_bytes(), HELD);
    }

    /// The number of the last frame shown from a slot, which goes up as it is drawn and shown again.
    fn present(&self, slot: usize) -> u64 {
        read_word(&self.shared, PRESENT + slot as u64 * 8)
    }

    fn receive(&mut self) {
        loop {
            let mut bytes = [0; SURFACE_MESSAGE];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST_SLOTS))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut parts = [IoSliceMut::new(&mut bytes)];
            let received = recvmsg(&self.socket, &mut parts, &mut control, RecvFlags::CMSG_CLOEXEC);
            let mut fds = Vec::new();
            for item in control.drain() {
                if let RecvAncillaryMessage::ScmRights(rights) = item {
                    fds.extend(rights);
                }
            }
            match received.map_err(io::Error::from) {
                Ok(result) if result.bytes > 0 => self.take_message(&bytes[..result.bytes], fds),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                _ => {
                    self.alive = false;
                    return;
                }
            }
        }
    }

    fn take_message(&mut self, bytes: &[u8], fds: Vec<OwnedFd>) {
        let (width, height, stride) = (word(bytes, 0), word(bytes, 4), word(bytes, 8));
        if bytes.len() == SURFACE_MESSAGE {
            let Some(file) = fds.into_iter().next() else { return };
            let slot = (word(bytes, 12) & 0xFF) as usize;
            if slot >= MOST_SLOTS {
                return;
            }
            let modifier = u64::from(word(bytes, 24)) << 32 | u64::from(word(bytes, 20));
            if self.buffers.len() <= slot {
                self.buffers.resize_with(slot + 1, || None);
            }
            self.buffers[slot] =
                Some(Buffer { file, width, height, stride, fourcc: word(bytes, 16), modifier });
        } else if bytes.len() == BUFFERS_MESSAGE {
            let each =
                |file| Some(Buffer { file, width, height, stride, fourcc: XRGB8888, modifier: LINEAR });
            self.buffers = fds.into_iter().map(each).collect();
        }
    }

    fn grab(&mut self) -> Result<RawFrame, NoFrame> {
        let deadline = Instant::now() + BUFFERS_WAIT;
        let (mut tries, mut reads) = (0, 0);
        while tries < TRIES {
            self.receive();
            let (latest, slot) = newest(&self.shared).ok_or(NoFrame::NoDesktop)?;
            let Some(buffer) = self.buffers.get(slot).and_then(Option::as_ref) else {
                if !self.alive {
                    return Err(NoFrame::Changing); // someone else came, whom the buffers go to
                }
                if Instant::now() >= deadline {
                    return Err(NoFrame::Unreadable(NOT_SHARED.to_owned()));
                }
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            // Held, the guest writes elsewhere. As the viewer takes a frame: a slot that is held,
            // not claimed, and still the newest just after the hold stays as it is until it is let
            // go, however long the read takes and whatever the guest shows meanwhile. Asking after
            // the read whether it was still the newest refused every frame of a screen that was
            // changing (2026-12-10: QEMU's console came back for a desktop in the middle of a paste).
            self.hold(1 << slot);
            let present = self.present(slot);
            let ours = read_word(&self.shared, CLAIMED) >> slot & 1 == 0
                && read_word(&self.shared, LATEST) == latest;
            let read = ours.then(|| read_buffer(buffer));
            self.hold(0);
            // A desktop on the card's own screen knows of no hold: it draws in a surface again once two or
            // three newer ones were shown, and a read takes the better part of a second. What was read then
            // is of two moments. A screen that never rests is given as it is all the same.
            reads += usize::from(ours);
            if ours && reads < MOST_READS && self.present(slot) != present {
                continue;
            }
            match read {
                Some(Ok(pixels)) => {
                    let sequence = u32::try_from(latest >> 8).unwrap_or(u32::MAX);
                    let stride = buffer.width as usize * BYTES_A_PIXEL;
                    let format = match buffer.fourcc {
                        ARGB8888 => PixelFormat::Bgra8,
                        ABGR8888 | XBGR8888 => PixelFormat::Rgba8,
                        _ => PixelFormat::Bgrx8,
                    };
                    return Ok(RawFrame::new(pixels, buffer.width, buffer.height, stride, format, sequence));
                }
                Some(Err(error)) => return Err(NoFrame::Unreadable(error)),
                None => tries += 1,
            }
        }
        Err(NoFrame::Changing)
    }
}

/// A buffer's pixels as plain rows, `width * 4` bytes each.
fn read_buffer(buffer: &Buffer) -> Result<Vec<u8>, String> {
    if !matches!(buffer.fourcc, XRGB8888 | ARGB8888 | XBGR8888 | ABGR8888) {
        return Err(format!("a frame in a format this can't read: {:#x}", buffer.fourcc));
    }
    let size = seek(&buffer.file, SeekFrom::End(0)).map_err(|e| format!("the frame's size: {e}"))? as usize;
    let (width, height, stride) = (buffer.width as usize, buffer.height as usize, buffer.stride as usize);
    if width == 0 || height == 0 || stride < width * BYTES_A_PIXEL {
        return Err("a frame whose numbers make no sense".into());
    }
    let size = size.min(needed_bytes(width, height, stride, buffer.modifier));
    // SAFETY: a fresh shared, read-only mapping of the file's start, unmapped before returning. The
    // file is a GPU buffer or sealed memory, neither of which shrinks, and it has `size` bytes.
    let mapped = unsafe { mmap(ptr::null_mut(), size, ProtFlags::READ, MapFlags::SHARED, &buffer.file, 0) }
        .map_err(|e| format!("mapping the frame: {e}"))?;
    // A card's memory is slow to read as ordinary memory is read: 3 s a frame in pieces, 1.5 s in
    // one run (2026-12-09), and more threads make it no faster. So what the picture takes of it is
    // copied out once, by `copy_out`, and the rows picked from that.
    // SAFETY: `mapped` is `size` readable bytes until the `munmap` below, and `copy` owns its own.
    let copy = unsafe { copy_out(mapped.cast::<u8>(), size) };
    // SAFETY: the mapping made above, with nothing borrowed from it left.
    let _ = unsafe { munmap(mapped, size) };
    if buffer.modifier == LINEAR {
        linear_rows(&copy, width, height, stride)
    } else {
        block_rows(&copy, width, height, stride, buffer.modifier)
    }
}

/// Copies `size` bytes out of a mapping of a card's memory.
///
/// Such memory is write-combined: an ordinary load from it fetches every line from the card and
/// keeps none (about 10 MB a second here). A streaming load is the read made for it.
///
/// # Safety
/// `from` is `size` readable bytes, aligned to a page.
unsafe fn copy_out(from: *const u8, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size];
    #[cfg(target_arch = "x86_64")]
    let done = if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: the caller's promise covers every read, and `out` is `size` bytes.
        unsafe { stream_out(from, &mut out) }
    } else {
        0
    };
    #[cfg(not(target_arch = "x86_64"))]
    let done = 0;
    // SAFETY: what is left is inside both, and they don't overlap.
    unsafe { ptr::copy_nonoverlapping(from.add(done), out.as_mut_ptr().add(done), size - done) };
    out
}

/// Fills as much of `out` as whole 16-byte loads allow, and says how much that was.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_out(from: *const u8, out: &mut [u8]) -> usize {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    const STEP: usize = 16;
    let whole = out.len() / STEP * STEP;
    for at in (0..whole).step_by(STEP) {
        // SAFETY: `from` is page-aligned and `at` a multiple of 16, so the load is aligned; both
        // ends are in bounds for 16 bytes.
        unsafe {
            let part = _mm_stream_load_si128(from.add(at).cast::<__m128i>());
            _mm_storeu_si128(out.as_mut_ptr().add(at).cast::<__m128i>(), part);
        }
    }
    whole
}

/// How much of a buffer the picture takes. A guest's numbers may be nonsense, and are held to the
/// buffer's size after this.
fn needed_bytes(width: usize, height: usize, stride: usize, modifier: u64) -> usize {
    if modifier == LINEAR {
        return stride.saturating_mul(height - 1).saturating_add(width * BYTES_A_PIXEL);
    }
    let column_blocks = 1usize << (modifier & 0xF);
    let rows = height.div_ceil(GOB_HEIGHT * column_blocks) * column_blocks;
    rows.saturating_mul(stride.div_ceil(GOB_WIDTH)).saturating_mul(GOB_BYTES)
}

fn linear_rows(bytes: &[u8], width: usize, height: usize, stride: usize) -> Result<Vec<u8>, String> {
    let row = width * BYTES_A_PIXEL;
    if bytes.len() < needed_bytes(width, height, stride, LINEAR) {
        return Err("a frame larger than its buffer".into());
    }
    let mut out = Vec::with_capacity(row * height);
    for y in 0..height {
        out.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    Ok(out)
}

/// Where the 16 bytes starting at byte `x` of row `y` of a block are, `x` a multiple of 16.
fn run_in_block(x: usize, y: usize) -> usize {
    (x / 32) * 256 + (y / 4) * 128 + ((x % 32) / 16) * 64 + ((y / 2) % 2) * 32 + (y % 2) * 16
}

fn block_rows(
    bytes: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    modifier: u64,
) -> Result<Vec<u8>, String> {
    let blocks_generation = modifier >> 20 & 0x3;
    if modifier >> 56 != NVIDIA_VENDOR || modifier & 0x10 == 0 || blocks_generation != TURING_BLOCKS {
        return Err(format!("a frame laid out in a way this can't read: modifier {modifier:#x}"));
    }
    let column_blocks = 1usize << (modifier & 0xF);
    let column_rows = GOB_HEIGHT * column_blocks;
    let blocks_wide = stride.div_ceil(GOB_WIDTH);
    let row = width * BYTES_A_PIXEL;
    if bytes.len() < needed_bytes(width, height, stride, modifier) {
        return Err("a frame larger than its buffer".into());
    }
    let mut out = vec![0u8; row * height];
    for y in 0..height {
        let band = (y / column_rows) * GOB_BYTES * column_blocks * blocks_wide;
        let in_band = ((y % column_rows) / GOB_HEIGHT) * GOB_BYTES;
        let line = &mut out[y * row..(y + 1) * row];
        for (index, run) in line.chunks_mut(16).enumerate() {
            let x = index * 16;
            let block = band + (x / GOB_WIDTH) * GOB_BYTES * column_blocks + in_band;
            let at = block + run_in_block(x % GOB_WIDTH, y % GOB_HEIGHT);
            run.copy_from_slice(&bytes[at..at + run.len()]);
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::testing::Scratch;
    use guesthouse_frame_socket::sized_buffer;
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::fs;
    use std::io::IoSlice;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;

    /// Surfaces past the first sixteen are as good as the others.
    pub const SURFACE: u32 = 17;
    /// Two pixels by one, blue and red.
    pub const PIXELS: [u8; 8] = [255, 0, 0, 0, 0, 0, 255, 0];

    /// The page and the socket of a guest on the forwarded card that has shown nothing yet.
    pub struct Forwarded {
        run: std::path::PathBuf,
        pub listener: UnixListener,
    }

    impl Forwarded {
        pub fn new(run: &Path) -> Self {
            fs::write(run.join("show.display"), [0; 4096]).unwrap();
            Self { run: run.to_owned(), listener: UnixListener::bind(run.join("show.sock")).unwrap() }
        }

        fn page(&self) -> File {
            own_socket::open_file(&self.run.join("show.display")).unwrap()
        }

        pub fn shows(&self, sequence: u64, slot: u64) {
            pwrite(self.page(), &(sequence << 8 | slot).to_le_bytes(), LATEST).unwrap();
        }

        /// Sends the next to connect one surface, and gives the connection back once they have gone.
        pub fn serve_one(&self) -> JoinHandle<()> {
            let listener = self.listener.try_clone().unwrap();
            thread::spawn(move || {
                let (viewer, _) = listener.accept().unwrap();
                let buffer = sized_buffer("surface", 4096).unwrap();
                pwrite(&buffer, &PIXELS, 0).unwrap();
                let words = [2, 1, 8, 0x100 | SURFACE, XRGB8888, 0, 0, 0].map(u32::to_le_bytes).concat();
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut control = SendAncillaryBuffer::new(&mut space);
                let fds = [buffer.as_fd()];
                control.push(SendAncillaryMessage::ScmRights(&fds));
                sendmsg(&viewer, &[IoSlice::new(&words)], &mut control, SendFlags::empty()).unwrap();
                let _ = std::io::Read::read(&mut &viewer, &mut [0]);
            })
        }
    }

    #[test]
    fn a_guest_that_shows_nothing_has_no_desktop_and_no_window_s_place_is_taken() {
        let scratch = Scratch::new();
        assert_eq!(desktop(scratch.root()).err(), Some(NoFrame::NoDesktop), "not on the card at all");
        let guest = Forwarded::new(scratch.root());
        guest.listener.set_nonblocking(true).unwrap();
        assert_eq!(desktop(scratch.root()).err(), Some(NoFrame::NoDesktop), "an empty page");
        guest.shows(41, 0xFF);
        assert_eq!(desktop(scratch.root()).err(), Some(NoFrame::NoDesktop), "a guest that starts again");
        assert_eq!(guest.listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn the_newest_surface_is_read_and_let_go_of() {
        let scratch = Scratch::new();
        let guest = Forwarded::new(scratch.root());
        guest.shows(42, SURFACE.into());
        let served = guest.serve_one();
        let frame = desktop(scratch.root()).unwrap();
        assert_eq!((frame.width, frame.height, frame.sequence), (2, 1, 42));
        assert_eq!(frame.pixels, PIXELS);
        served.join().unwrap(); // nobody stays connected
        assert_eq!(read_word(&guest.page(), HELD), 0);
    }

    #[test]
    fn a_screen_that_never_rests_gives_a_picture_all_the_same() {
        let scratch = Scratch::new();
        let guest = Forwarded::new(scratch.root());
        guest.shows(42, SURFACE.into());
        let page = guest.page();
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                for number in 1u64.. {
                    pwrite(&page, &number.to_le_bytes(), PRESENT + u64::from(SURFACE) * 8).unwrap();
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                }
            });
            let served = guest.serve_one();
            let frame = desktop(scratch.root());
            done.store(true, Ordering::Relaxed);
            served.join().unwrap();
            assert_eq!(frame.unwrap().pixels, PIXELS);
        });
    }

    #[test]
    fn a_desktop_whose_buffers_never_came_is_said_to_be_there_and_why_it_cannot_be_seen() {
        let scratch = Scratch::new();
        let guest = Forwarded::new(scratch.root());
        guest.shows(7, 0);
        let served = guest.serve_one();
        assert_eq!(desktop(scratch.root()).err(), Some(NoFrame::Unreadable(NOT_SHARED.to_owned())));
        served.join().unwrap();
    }

    /// One column of blocks two high, two blocks wide: every byte says where it belongs.
    #[test]
    fn a_blocked_buffer_comes_out_as_rows() {
        let (width, height, stride) = (32usize, 16usize, 128usize);
        let modifier = NVIDIA_VENDOR << 56 | TURING_BLOCKS << 20 | 0x10 | 1;
        let mut bytes = vec![0u8; 2 * 2 * GOB_BYTES];
        for y in 0..height {
            for x in (0..stride).step_by(16) {
                let block = (x / GOB_WIDTH) * GOB_BYTES * 2 + (y / GOB_HEIGHT) * GOB_BYTES;
                let at = block + run_in_block(x % GOB_WIDTH, y % GOB_HEIGHT);
                bytes[at..at + 16].fill((y * 8 + x / 16) as u8);
            }
        }
        let rows = block_rows(&bytes, width, height, stride, modifier).unwrap();
        for y in 0..height {
            for x in (0..width * BYTES_A_PIXEL).step_by(16) {
                assert_eq!(rows[y * width * BYTES_A_PIXEL + x], (y * 8 + x / 16) as u8, "row {y}, byte {x}");
            }
        }
    }

    #[test]
    fn the_sectors_of_a_block_are_where_mesa_says() {
        // The top row of the grid of sectors is 0, 2, 8, 10; the row under it 1, 3, 9, 11.
        let sector = |x, y| run_in_block(x, y) / 32;
        assert_eq!([sector(0, 0), sector(16, 0), sector(32, 0), sector(48, 0)], [0, 2, 8, 10]);
        assert_eq!([sector(0, 2), sector(16, 2), sector(32, 2), sector(48, 2)], [1, 3, 9, 11]);
        assert_eq!([sector(0, 6), sector(48, 6)], [5, 15]);
        assert_eq!(run_in_block(0, 1), 16, "a sector's second row follows its first");
    }

    #[test]
    fn a_layout_this_cannot_read_is_named() {
        let error = block_rows(&[0; GOB_BYTES], 16, 8, 64, 0x0100_0000_0000_0001).unwrap_err();
        assert!(error.contains("0x100000000000001"), "{error}");
    }

    #[test]
    fn rows_with_padding_lose_it() {
        let bytes: Vec<u8> = (0..32).collect();
        assert_eq!(
            linear_rows(&bytes, 2, 2, 16).unwrap(),
            [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23]
        );
    }
}
