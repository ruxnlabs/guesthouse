// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The forwarded viewer reads a small shared display file and receives
//! its DMA buffers via SCM_RIGHTS on a Unix stream. See forwarded_frames.rs.
use crate::{
    Config, about,
    fds::{Held, driver_ioctl},
    jail,
    objects::Objects,
    proto::*,
    runs::Mapping,
    server::send_rights,
};
use guesthouse_frame_socket::Format;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, AtomicU64, Ordering::SeqCst},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const ACCEPT_AGAIN: Duration = Duration::from_millis(100);
const LATEST: usize = 0x40;
const HELD: usize = 0x48;
const CLAIMED: usize = 0x50;
const READING: usize = 0x58;
const RATE: usize = 0x60;
const PRESENT: usize = 0x80;

pub fn paths(path: &Path) -> (PathBuf, PathBuf) {
    let prefix = if path.extension().is_some_and(|ext| ext == "sock") {
        path.with_extension("")
    } else {
        path.to_owned()
    };
    let append = |s: &str| {
        let mut p = prefix.as_os_str().to_owned();
        p.push(s);
        PathBuf::from(p)
    };
    (append(".sock"), append(".display"))
}
pub fn geometry(w: u32, h: u32, pitch: u32, size: u64) -> bool {
    (1..=32768).contains(&w)
        && (1..=32768).contains(&h)
        && pitch >= w * 4
        && u64::from(pitch) * u64::from(h) <= size
        && size.is_multiple_of(4096)
}
fn import(render: &File, exported: i32, size: u64, layout: u64) -> Result<OwnedFd, i32> {
    let mut params = [
        exported as u32,
        (layout >> 8 & 1) as u32,
        0,
        (layout >> 12 & 15) as u32,
        0,
        (layout >> 32) as u32,
        (layout >> 9 & 1) as u32,
    ];
    let mut req = [size, params.as_mut_ptr() as u64, 28, 0, 0];
    let fd = render.as_raw_fd();
    if driver_ioctl(fd, 0xc0286441, req.as_mut_ptr().cast()) != 0 {
        return Err(-libc::EIO);
    }
    let handle = req[3] as u32;
    let mut prime = [handle, (libc::O_CLOEXEC | libc::O_RDWR) as u32, u32::MAX];
    let rc = driver_ioctl(fd, 0xc00c642d, prime.as_mut_ptr().cast());
    driver_ioctl(fd, 0x40086409, [handle, 0].as_mut_ptr().cast());
    if rc != 0 || (prime[2] as i32) < 0 {
        return Err(-libc::EIO);
    }
    // SAFETY: PRIME returned a new descriptor owned by this process.
    Ok(unsafe { OwnedFd::from_raw_fd(prime[2] as i32) })
}
/// Until the listener is shut down. The guest can have as many files open as this process may, and a viewer
/// that comes just then is taken once there is room again.
pub fn for_each_viewer(listener: &UnixListener, mut take: impl FnMut(UnixStream)) {
    loop {
        match listener.accept() {
            Ok((viewer, _)) => take(viewer),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => return,
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
            Err(_) => thread::sleep(ACCEPT_AGAIN),
        }
    }
}
struct Surface {
    fd: OwnedFd,
    geometry: [u32; 3],
    format: Format,
}
#[derive(Default)]
struct State {
    viewer: Option<UnixStream>,
    ring: [Option<OwnedFd>; NVFWD_SHOW_SLOTS],
    geometry: [u32; 3],
    surfaces: [Option<Surface>; NVFWD_SHOW_MAX_SURFACES],
    pending: u32,
    turn: u32,
    newest: Option<u32>,
    sequence: u64,
}
impl State {
    fn announce(&mut self, surface: Option<usize>) {
        let Some(viewer) = self.viewer.as_ref() else { return };
        let result = if let Some(id) = surface {
            let Some(s) = self.surfaces[id].as_ref() else { return };
            let [w, h, p] = s.geometry;
            let m = s.format.modifier;
            let words = [w, h, p, 0x100 | id as u32, s.format.fourcc, m as u32, (m >> 32) as u32, 0];
            send_rights(viewer, &words.map(u32::to_le_bytes).concat(), &[s.fd.as_raw_fd()])
        } else {
            let fds: Vec<_> = self.ring.iter().flatten().map(AsRawFd::as_raw_fd).collect();
            if fds.len() != NVFWD_SHOW_SLOTS {
                return;
            }
            let [w, h, p] = self.geometry;
            send_rights(viewer, &[w, h, p, NVFWD_SHOW_SLOTS as u32].map(u32::to_le_bytes).concat(), &fds)
        };
        if result.is_err() {
            self.viewer = None
        }
    }
}
struct Display {
    page: Mapping,
    state: Mutex<State>,
}
impl Display {
    fn word(&self, at: usize) -> &AtomicU64 {
        assert!(at.is_multiple_of(8) && at < 4096);
        // SAFETY: all display offsets are aligned, within the mapped page.
        unsafe { AtomicU64::from_ptr(self.page.ptr().add(at).cast()) }
    }
    fn mask(&self, at: usize) -> &AtomicU32 {
        assert!(matches!(at, CLAIMED | HELD));
        // SAFETY: held and claimed are distinct aligned words on the page.
        unsafe { AtomicU32::from_ptr(self.page.ptr().add(at).cast()) }
    }
    fn connect(&self, viewer: UnixStream) {
        let mut state = self.state.lock().unwrap();
        state.viewer = Some(viewer);
        self.mask(HELD).store(0, SeqCst);
        self.word(READING).store(0, SeqCst);
        state.announce(None);
        for i in 0..NVFWD_SHOW_MAX_SURFACES {
            state.announce(Some(i))
        }
    }
}

pub struct Show {
    listener: UnixListener,
    display: Arc<Display>,
    thread: Option<JoinHandle<()>>,
    render: Option<File>,
    nogpu: bool,
}
impl Show {
    pub fn prepare(cfg: &Config) -> io::Result<Option<Self>> {
        let Some(path) = &cfg.show else { return Ok(None) };
        let (sock, pages) = paths(path);
        let page = jail::private_file(&pages, true).map_err(about(&pages))?;
        page.set_len(0)?;
        page.set_len(4096)?;
        let page = Mapping::shared(&page, 4096)?;
        let display = Arc::new(Display { page, state: Mutex::new(State::default()) });
        let listener = jail::bind(&sock).map_err(about(&sock))?;
        let render = if !cfg.nogpu
            && let Some(path) = &cfg.render_node
        {
            // Only showing the guest's frames needs it, and a user who isn't in the group that may open it
            // still has a use for a guest without them, as on a PC with no screen.
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .inspect_err(|e| {
                    eprintln!("nvfwd can't show the guest's frames: {} doesn't open ({e})", path.display())
                })
                .ok()
        } else {
            None
        };
        Ok(Some(Self { listener, display, thread: None, render, nogpu: cfg.nogpu }))
    }
    pub fn start(&mut self) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        let display = self.display.clone();
        self.thread = Some(thread::Builder::new().name("nvfwd-show".into()).spawn(move || {
            for_each_viewer(&listener, |viewer| {
                if jail::same_uid(&viewer).is_ok() && viewer.set_nonblocking(true).is_ok() {
                    display.connect(viewer);
                }
            })
        })?);
        Ok(())
    }
    pub fn reset(&self) {
        let d = &self.display;
        let mut s = d.state.lock().unwrap();
        *s = State { viewer: s.viewer.take(), sequence: s.sequence.wrapping_add(1), ..State::default() };
        d.mask(CLAIMED).store(0, SeqCst);
        d.word(LATEST).store(s.sequence << 8 | 255, SeqCst);
    }
    fn picture(&self, r: &NvfwdReq, file: &Held<'_>, layout: u64) -> Result<OwnedFd, i32> {
        if !self.nogpu {
            return import(self.render.as_ref().ok_or(-libc::EIO)?, file.fd, r.a3, layout);
        }
        // In transport tests the mapped device memfd is already the
        // backing store. Pass the same bytes to the viewer.
        if r.a3 > 1 << 30 {
            return Err(-libc::EINVAL);
        }
        // SAFETY: the Held guard prevents closing this descriptor.
        unsafe { BorrowedFd::borrow_raw(file.fd) }.try_clone_to_owned().map_err(|_| -libc::EIO)
    }
    fn register(&self, r: &NvfwdReq, file: &Held<'_>, objects: &Mutex<Objects>) -> Result<i32, i32> {
        let surface = r.op == NVFWD_OP_SHOW_SURFACE;
        let id = if surface { (r.a0 & 255) as usize } else { r.a0 as usize };
        let layout = if surface { r.a0 } else { 1 << 8 };
        let (w, h, p) = (r.a1 as u32, (r.a1 >> 32) as u32, r.a2 as u32);
        let max = if surface { NVFWD_SHOW_MAX_SURFACES } else { NVFWD_SHOW_SLOTS };
        if id >= max || !geometry(w, h, p, r.a3) {
            return Err(-libc::EINVAL);
        }
        let (pin, memory) = {
            let mut o = objects.lock().unwrap();
            (o.exported(r.fdid), o.hold_exported(r.fdid))
        };
        let fd = self.picture(r, file, layout);
        let d = &self.display;
        // From before the books to after the picture, so that two calls for one place leave the charge of the
        // picture that stays.
        let mut s = d.state.lock().unwrap();
        {
            // The viewer has the memory from here on, and the driver the guest's pages behind it for good.
            let mut o = objects.lock().unwrap();
            if fd.is_ok() {
                o.stick(pin);
                if !surface && id == 0 {
                    o.ring_gone();
                }
                o.show((surface, id), memory);
            } else {
                o.release_memory(memory);
            }
        }
        let fd = fd?;
        if surface {
            let modifier =
                if layout & (1 << 8) == 0 { 0x0300000000606010 | ((layout >> 12) & 15) } else { 0 };
            let format = Format { fourcc: (r.a2 >> 32) as u32, modifier };
            s.surfaces[id] = Some(Surface { fd, geometry: [w, h, p], format });
            s.announce(Some(id));
        } else {
            if id == 0 {
                s.ring = Default::default();
                s.newest = None;
                d.word(LATEST).store(s.sequence << 8 | 255, SeqCst);
            }
            s.geometry = [w, h, p];
            s.ring[id] = Some(fd);
            s.pending &= !(1 << id);
            d.mask(CLAIMED).store(s.pending, SeqCst);
            s.announce(None);
        }
        Ok(0)
    }
    pub fn handle(&self, r: &mut NvfwdReq, fd: Option<&Held<'_>>, o: &Mutex<Objects>) -> Result<i32, i32> {
        let d = &self.display;
        match r.op {
            NVFWD_OP_SHOW_BUFFER | NVFWD_OP_SHOW_SURFACE => self.register(r, fd.ok_or(-libc::EINVAL)?, o),
            NVFWD_OP_SHOW_NEXT => {
                let mut s = d.state.lock().unwrap();
                for _ in 0..NVFWD_SHOW_SLOTS {
                    s.turn = (s.turn + 1) % NVFWD_SHOW_SLOTS as u32;
                    let bit = 1 << s.turn;
                    if Some(s.turn) == s.newest || s.pending & bit != 0 {
                        continue;
                    }
                    d.mask(CLAIMED).store(s.pending | bit, SeqCst);
                    if d.mask(HELD).load(SeqCst) & bit == 0 {
                        s.pending |= bit;
                        return Ok(s.turn as i32);
                    }
                    d.mask(CLAIMED).store(s.pending, SeqCst);
                }
                Err(-libc::EAGAIN)
            }
            NVFWD_OP_SHOW_FRAME => {
                let slot = (r.a0 & 255) as u32;
                if slot as usize >= NVFWD_SHOW_MAX_SURFACES {
                    return Err(-libc::EINVAL);
                }
                let mut s = d.state.lock().unwrap();
                d.word(PRESENT + slot as usize * 8).store(r.a0 >> 8, SeqCst);
                s.pending &= !(1 << slot);
                d.mask(CLAIMED).store(s.pending, SeqCst);
                s.newest = Some(slot);
                s.sequence = s.sequence.wrapping_add(1);
                d.word(LATEST).store(s.sequence << 8 | u64::from(slot), SeqCst);
                Ok(0)
            }
            NVFWD_OP_SHOW_READING | NVFWD_OP_SHOW_RATE => {
                r.a3 = d.word(if r.op == NVFWD_OP_SHOW_RATE { RATE } else { READING }).load(SeqCst);
                Ok(0)
            }
            _ => Err(-libc::ENOSYS),
        }
    }
}
impl Drop for Show {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            // SAFETY: shutdown interrupts accept on the duplicate listener.
            unsafe {
                libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR);
            }
            let _ = t.join();
        }
    }
}
