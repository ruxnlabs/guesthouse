// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Framed Unix-stream transport. One reader owns recvmsg. It routes map
//! replies directly, while independent slot threads can block in ioctls.
use crate::{
    Config, about,
    allow::Policy,
    bounce::{Bounce, Lease, Slots},
    callrate::CallRate,
    fds::{Card, Fds, driver_ioctl},
    forward::Engine,
    jail,
    objects::Objects,
    proto::*,
    runs::{PAGE, Ram},
    sensors::Sensors,
    show::Show,
    wake::Wake,
    window::Window,
};
use guesthouse_gpu_worker_proto::WorkerFrameHeader;
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}
const MAX_RIGHTS: usize = NVFWD_SHOW_SLOTS;
const CONTROL_SIZE: usize = unsafe { libc::CMSG_SPACE((MAX_RIGHTS * size_of::<RawFd>()) as u32) } as usize;
#[repr(C, align(8))]
struct Control([u8; CONTROL_SIZE]);

pub fn send_rights(mut s: &UnixStream, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() {
        return s.write_all(data);
    }
    if fds.len() > MAX_RIGHTS || data.is_empty() {
        return Err(invalid("invalid descriptor count"));
    }
    let mut control = Control([0; CONTROL_SIZE]);
    let mut iov = libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() };
    let len = std::mem::size_of_val(fds);
    // SAFETY: msg references a live iovec and an aligned buffer sized for
    // at least len bytes of rights. sendmsg only reads the buffers.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.0.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(len as u32) as usize;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(len as u32) as usize;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), len);
        loop {
            let n = libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n > 0 {
                break n as usize;
            }
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    };
    // Rights have already been delivered with the first byte.
    s.write_all(&data[sent..])
}

pub fn receive(s: &UnixStream, mut dest: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<bool> {
    let mut started = false;
    while !dest.is_empty() {
        let mut control = Control([0; CONTROL_SIZE]);
        let mut iov = libc::iovec { iov_base: dest.as_mut_ptr().cast(), iov_len: dest.len() };
        // SAFETY: the kernel fills the supplied buffers and cmsghdr chain.
        // Adopt every descriptor, including those delivered on truncation,
        // before reporting an error so all received fds are closed.
        let n = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = CONTROL_SIZE;
            let n = libc::recvmsg(s.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                if started {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return Ok(false);
            }
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            let mut bad = false;
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let bytes = (*c).cmsg_len - libc::CMSG_LEN(0) as usize;
                    for i in 0..bytes / size_of::<RawFd>() {
                        let fd = libc::CMSG_DATA(c).cast::<RawFd>().add(i).read_unaligned();
                        fds.push(OwnedFd::from_raw_fd(fd));
                    }
                } else {
                    bad = true
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
            if bad || msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0 || fds.len() > MAX_RIGHTS {
                return Err(invalid("invalid or truncated control message"));
            }
            n as usize
        };
        started = true;
        dest = &mut dest[n..];
    }
    Ok(true)
}
pub struct Frame {
    pub op: u16,
    pub data: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}
pub fn recv_frame(s: &UnixStream) -> io::Result<Option<Frame>> {
    let mut header = [0; WorkerFrameHeader::SIZE];
    let mut fds = Vec::new();
    if !receive(s, &mut header, &mut fds)? {
        return Ok(None);
    }
    let h = WorkerFrameHeader::from_bytes(&header)?;
    if h.flags != 0 || h.payload_len > 20 + 24 * MAX_RAM_SPANS as u32 {
        return Err(invalid("invalid nvfwd frame header"));
    }
    let mut data = vec![0; h.payload_len as usize];
    if !receive(s, &mut data, &mut fds)? {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(Frame { op: h.opcode, data, fds }))
}
pub fn send_frame(s: &UnixStream, op: u16, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let header = WorkerFrameHeader::new(op, 0, data.len() as u32).to_bytes();
    send_rights(s, &[&header[..], data].concat(), fds)
}

pub struct Proxy {
    stream: UnixStream,
    output: Mutex<()>,
    reply: Mutex<Option<mpsc::Sender<i32>>>,
    stopped: AtomicBool,
}
impl Proxy {
    pub fn new(stream: UnixStream) -> Self {
        Self { stream, output: Mutex::new(()), reply: Mutex::new(None), stopped: AtomicBool::new(false) }
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        self.reply.lock().unwrap().take();
    }
    fn send(&self, op: u16, bytes: &[u8], fd: Option<RawFd>) -> io::Result<()> {
        let _lock = self.output.lock().unwrap();
        let result = send_frame(&self.stream, op, bytes, fd.as_slice());
        if result.is_err() {
            self.stop()
        }
        result
    }
    pub fn rpc(&self, op: u16, payload: &[u8], fd: Option<RawFd>) -> Result<(), i32> {
        let (tx, rx) = mpsc::channel();
        {
            let mut reply = self.reply.lock().unwrap();
            if self.stopped.load(Ordering::Acquire) {
                return Err(-libc::EPIPE);
            }
            if reply.is_some() {
                return Err(-libc::EBUSY);
            }
            *reply = Some(tx);
        }
        self.send(op, payload, fd).map_err(|_| -libc::EPIPE)?;
        match rx.recv() {
            Ok(0) => Ok(()),
            Ok(status) if status < 0 => Err(status),
            Ok(_) => Err(-libc::EIO),
            Err(_) => Err(-libc::EPIPE),
        }
    }
    fn done(&self, slot: u32, status: i32) -> io::Result<()> {
        let mut buf = [0; 8];
        put32(&mut buf, 0, slot);
        put32(&mut buf, 4, status as u32);
        self.send(PROXY_OP_KICK_DONE, &buf, None)
    }

    pub fn read_commands<'a>(
        &self,
        slots: &'a Slots,
        engine: &Engine,
        tx: mpsc::SyncSender<Command<'a>>,
    ) -> io::Result<()> {
        while let Some(f) = recv_frame(&self.stream)? {
            if !f.fds.is_empty() {
                return Err(invalid("unexpected rights after HELLO"));
            }
            let command = match (f.op, f.data.len()) {
                (PROXY_OP_KICK, 4) => {
                    let id = u32_at(&f.data, 0);
                    match slots.enter(id) {
                        Ok(lease) => Command::Kick(lease),
                        Err(e) => {
                            self.done(id, e)?;
                            continue;
                        }
                    }
                }
                (PROXY_OP_MAP_REPLY, 4) => {
                    let reply =
                        self.reply.lock().unwrap().take().ok_or_else(|| invalid("unsolicited map reply"))?;
                    let _ = reply.send(u32_at(&f.data, 0) as i32);
                    continue;
                }
                (PROXY_OP_MSI_STATE, 4) if u32_at(&f.data, 0) <= 1 => {
                    engine.fds.wake.set_msi(u32_at(&f.data, 0) != 0);
                    continue;
                }
                (PROXY_OP_RESET, 0) => Command::Reset,
                (PROXY_OP_SHUTDOWN, 0) => break,
                _ => return Err(invalid("invalid proxy command")),
            };
            tx.try_send(command).map_err(|_| invalid("too many pending commands"))?;
        }
        Ok(())
    }
}
pub enum Command<'a> {
    Kick(Lease<'a>),
    Reset,
}

fn process(proxy: &Proxy, engine: &Engine, slots: &Slots) -> io::Result<()> {
    let mut buffers = (0..NVFWD_SLOTS).map(|_| Bounce::new()).collect::<io::Result<Vec<_>>>()?;
    let ready = NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: engine.cfg.win_size };
    proxy.send(PROXY_OP_READY, &ready.encode(), None)?;
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(NVFWD_SLOTS as usize + 1);
        let reader = thread::Builder::new().name("nvfwd-proxy".into()).spawn_scoped(scope, move || {
            let result = proxy.read_commands(slots, engine, tx);
            proxy.stop();
            result
        })?;
        let result = (|| -> io::Result<()> {
            loop {
                // Closing all the slot queues joins in-flight calls before
                // RESET frees descriptors, object trees or window entries.
                let reset = thread::scope(|epoch| -> io::Result<bool> {
                    let mut queues = Vec::new();
                    for (id, b) in buffers.iter_mut().enumerate() {
                        let (send, recv) = mpsc::sync_channel::<Lease<'_>>(1);
                        queues.push(send);
                        thread::Builder::new().name(format!("nvfwd-{id}")).spawn_scoped(
                            epoch,
                            move || {
                                while let Ok(lease) = recv.recv() {
                                    let r = match lease.take(b) {
                                        Ok(mut r) => {
                                            r.ret = engine.handle(proxy, &mut r, b).unwrap_or_else(|e| e);
                                            r
                                        }
                                        Err(e) => NvfwdReq {
                                            a2: e.a2,
                                            a3: e.a3,
                                            ret: -libc::EINVAL,
                                            ..NvfwdReq::default()
                                        },
                                    };
                                    lease.finish(&r, b);
                                    let id = lease.id;
                                    drop(lease);
                                    if proxy.done(id, 0).is_err() {
                                        break;
                                    }
                                }
                            },
                        )?;
                    }
                    while let Ok(command) = rx.recv() {
                        match command {
                            Command::Kick(l) => {
                                queues[l.id as usize].send(l).map_err(|_| io::Error::other("slot stopped"))?
                            }
                            Command::Reset => return Ok(true),
                        }
                    }
                    Ok(false)
                })?;
                if !reset {
                    break;
                }
                engine.reset(proxy).map_err(|e| io::Error::from_raw_os_error(e.saturating_neg()))?;
                proxy.send(PROXY_OP_RESET_DONE, &[], None)?;
            }
            Ok(())
        })();
        proxy.stop();
        let read_result = reader.join().map_err(|_| io::Error::other("proxy reader panicked"))?;
        result.and(read_result)
    })
}

pub struct Prepared {
    cfg: Config,
    policy: Policy,
    card: Card,
    show: Option<Show>,
    sensors: Sensors,
    max_runs: usize,
}
impl Prepared {
    pub fn new(cfg: Config) -> io::Result<Self> {
        let log = jail::private_file(&cfg.log, false).map_err(about(&cfg.log))?;
        let mut policy = Policy::open(&cfg.allow, log).map_err(about(&cfg.allow))?;
        let max_runs = std::fs::read_to_string("/proc/sys/vm/max_map_count")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n != 0)
            .unwrap_or(65530)
            / 2;
        let card = Card::open(&cfg, &mut policy.log)?;
        let show = Show::prepare(&cfg)?;
        let sensors = Sensors::new(&cfg, &card, policy.log.try_clone()?)?;
        Ok(Self { cfg, policy, card, show, sensors, max_runs })
    }
    pub fn serve(self, stream: UnixStream) -> io::Result<()> {
        jail::same_uid(&stream)?;
        let Some(f) = recv_frame(&stream)? else { return Ok(()) };
        if f.op != PROXY_OP_HELLO || f.fds.len() != 4 {
            return Err(invalid("expected HELLO with four descriptors"));
        }
        let hello = NvfwdHello::decode(&f.data)?;
        if hello.win_size == 0 || !hello.win_size.is_multiple_of(PAGE) || hello.win_size > i64::MAX as u64 {
            return Err(invalid("invalid BAR 4 size"));
        }
        let [ram, slots, bits, event]: [OwnedFd; 4] = f.fds.try_into().unwrap();
        let memory = sealed(&ram)?;
        let slot_file = sealed(&slots)?;
        let bit_file = sealed(&bits)?;
        if slot_file.len() != NVFWD_SLOTS_BAR_SIZE || bit_file.len() != NVFWD_WAKE_BAR_SIZE {
            return Err(invalid("wrong BAR file size"));
        }
        if [&slot_file, &bit_file].iter().any(|meta| (memory.dev(), memory.ino()) == (meta.dev(), meta.ino()))
        {
            return Err(invalid("guest RAM must not alias a BAR"));
        }
        check_notification(&event)?;
        let Self { mut cfg, policy, card, mut show, sensors, max_runs } = self;
        cfg.win_size = hello.win_size;
        let ram = Ram::new(ram, memory.len(), hello.ram_spans, max_runs)?;
        let slots = Slots::new(&slots)?;
        let wake = Wake::new(&bits, event)?;
        if let Some(show) = show.as_mut() {
            show.start()?
        }
        let objects = Objects::new(cfg.max_objects, cfg.max_vram, cfg.max_sysmem);
        let engine = Engine {
            window: Mutex::new(Window::new(cfg.win_size, cfg.max_maps, cfg.max_uvm)),
            rate: CallRate::new(cfg.max_call_rate, cfg.max_call_burst),
            fds: Fds::new(wake, objects, sensors),
            driver: if cfg.nogpu { |_, _, _| -libc::ENOTTY } else { driver_ioctl },
            cfg,
            ram,
            policy: Mutex::new(policy),
            card,
            show,
        };
        process(&Proxy::new(stream), &engine, &slots)
    }
}
fn sealed(fd: &OwnedFd) -> io::Result<Metadata> {
    let need = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: F_GET_SEALS only queries the supplied descriptor.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 || seals & need != need {
        return Err(invalid("unsealed guest memory descriptor"));
    }
    let meta = File::from(fd.try_clone()?).metadata()?;
    if !meta.is_file() {
        return Err(invalid("invalid memory descriptor"));
    }
    Ok(meta)
}

fn check_notification(event: &OwnedFd) -> io::Result<()> {
    // eventfds are read/write anonymous inodes without a file type.
    // Never direct the wake thread's writes to a file, socket or device.
    let meta = File::from(event.try_clone()?).metadata()?;
    let fd = event.as_raw_fd();
    // SAFETY: F_GETFL and F_SETFL operate on descriptor flags only.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if meta.mode() & libc::S_IFMT != 0 || flags < 0 || flags & libc::O_ACCMODE != libc::O_RDWR {
            return Err(invalid("expected a wake eventfd"));
        }
        if flags & libc::O_NONBLOCK == 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
