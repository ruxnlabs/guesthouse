// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest descriptor ids remain reserved until the last outstanding call
//! releases its hold. No host descriptor number is exposed in the ABI.
use crate::{Config, about, objects::Objects, proto::*, sensors::Sensors, tables::*, wake::Wake};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

const MAX_FDS: usize = 4096;
const _: () = assert!(MAX_FDS <= NVFWD_WAKE_FILES as usize);

struct FileSlot {
    fd: OwnedFd,
    kind: u32,
    holds: usize,
    closing: bool,
    read_only: bool,
    cache: u64,
}
pub struct Fds {
    slots: Mutex<Vec<Option<FileSlot>>>,
    pub wake: Wake,
    pub objects: Mutex<Objects>,
    pub sensors: Mutex<Sensors>,
}
pub struct Held<'a> {
    table: &'a Fds,
    pub id: u32,
    pub fd: RawFd,
    pub kind: u32,
}
impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut slots = self.table.slots.lock().unwrap();
        let slot = slots[self.id as usize].as_mut().unwrap();
        slot.holds -= 1;
        if slot.holds == 0 && slot.closing {
            self.table.finish_close(self.id, &mut slots[self.id as usize])
        }
    }
}
impl Held<'_> {
    pub fn note_mapping(&self, flags: u32, cache: u64) {
        let mut slots = self.table.slots.lock().unwrap();
        let s = slots[self.id as usize].as_mut().unwrap();
        s.read_only = flags & 3 == 1;
        s.cache = cache;
    }
    pub fn mapping(&self, r: &NvfwdReq) -> Result<u64, i32> {
        let slots = self.table.slots.lock().unwrap();
        let s = slots[self.id as usize].as_ref().unwrap();
        if s.read_only && r.a1 & libc::PROT_WRITE as u64 != 0 {
            return Err(-libc::EINVAL);
        }
        Ok(if s.kind == NVFWD_DEV_CTL { NVFWD_MAP_CACHED } else { s.cache })
    }
    pub fn consume_mapping(&self) {
        let mut slots = self.table.slots.lock().unwrap();
        slots[self.id as usize].as_mut().unwrap().read_only = false;
    }
}
impl Fds {
    pub fn new(wake: Wake, objects: Objects, sensors: Sensors) -> Self {
        Self {
            slots: Mutex::new((0..MAX_FDS).map(|_| None).collect()),
            wake,
            objects: Mutex::new(objects),
            sensors: Mutex::new(sensors),
        }
    }
    pub fn open(&self, cfg: &Config, kind: u64, nonblocking: bool) -> Result<i32, i32> {
        let path = match kind {
            0 => "/dev/nvidiactl".into(),
            1 => cfg.card_path(),
            2 => "/dev/nvidia-uvm".into(),
            _ => return Err(-libc::EINVAL),
        };
        let fd = if cfg.nogpu {
            guesthouse_frame_socket::sized_buffer("nvfwd-nogpu", 1 << 30)
        } else {
            if unsafe { libc::geteuid() } == 0 {
                return Err(-libc::EPERM);
            }
            device(&path, nonblocking).map(Into::into)
        }
        .map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))?;
        let mut slots = self.slots.lock().unwrap();
        let (id, slot) =
            slots.iter_mut().enumerate().skip(1).find(|(_, s)| s.is_none()).ok_or(-libc::EMFILE)?;
        self.wake.open(id as u32, fd.as_raw_fd(), nonblocking);
        *slot = Some(FileSlot {
            fd,
            kind: kind as u32,
            holds: 0,
            closing: false,
            read_only: false,
            cache: NVFWD_MAP_UNCACHED,
        });
        Ok(id as i32)
    }
    pub fn hold(&self, id: u32) -> Result<Held<'_>, i32> {
        let mut slots = self.slots.lock().unwrap();
        let s =
            slots.get_mut(id as usize).and_then(Option::as_mut).filter(|s| !s.closing).ok_or(-libc::EBADF)?;
        s.holds += 1;
        Ok(Held { table: self, id, fd: s.fd.as_raw_fd(), kind: s.kind })
    }
    fn finish_close(&self, id: u32, slot: &mut Option<FileSlot>) {
        drop(slot.take());
        self.objects.lock().unwrap().file_closed(id);
        self.sensors.lock().unwrap().file_closed(id);
    }
    pub fn close(&self, id: u32) {
        let mut slots = self.slots.lock().unwrap();
        if let Some(Some(s)) = slots.get_mut(id as usize)
            && !s.closing
        {
            s.closing = true;
            self.wake.forget(id, s.fd.as_raw_fd());
            if s.holds == 0 {
                self.finish_close(id, &mut slots[id as usize])
            }
        }
    }
    pub fn reset(&self) {
        for id in 1..MAX_FDS as u32 {
            self.close(id)
        }
        self.wake.reset();
    }
}

fn device(path: &str, nonblocking: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | if nonblocking { libc::O_NONBLOCK } else { 0 })
        .open(path)
}

#[derive(Default)]
pub struct Card {
    pub gpu: u32,
    pub instance: u32,
    pub branch: Branch,
    bars: Vec<(u64, u64, bool)>,
    _device: Option<File>,
}

pub fn pci_address(text: &str) -> io::Result<String> {
    let numbers: Vec<_> = text
        .split([':', '.'])
        .map(|v| u32::from_str_radix(v, 16))
        .collect::<Result<_, _>>()
        .map_err(|_| io::Error::other("invalid PCI address"))?;
    if let [domain, bus, dev, func] = numbers[..]
        && bus <= 255
        && dev <= 31
        && func <= 7
        && text.split(':').count() == 3
        && text.rsplit_once(':').is_some_and(|(_, d)| d.contains('.'))
    {
        return Ok(format!("{domain:04x}:{bus:02x}:{dev:02x}.{func:x}"));
    }
    Err(io::Error::other("invalid PCI address"))
}

pub fn driver_ioctl(fd: RawFd, cmd: u32, ptr: *mut u8) -> i32 {
    loop {
        // SAFETY: callers supply either the fixed host lookup structures
        // or a checked, guarded bounce buffer. Referenced fds stay held.
        let rc = unsafe { libc::ioctl(fd, cmd as _, ptr) };
        if rc >= 0 {
            return rc;
        }
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
        if err != libc::EINTR {
            return -err;
        }
    }
}

// One temporary control client, closed before any guest request.
struct Lookup {
    ctl: File,
    root: u32,
}
impl Lookup {
    fn request(&self, nr: u32, words: [u32; 4], p: &mut [u8]) -> io::Result<u32> {
        let mut a = [0; 32];
        for (i, w) in words.iter().enumerate() {
            put32(&mut a, i * 4, *w)
        }
        put64(&mut a, 16, p.as_mut_ptr() as u64);
        put32(&mut a, 24, p.len() as u32);
        let rc = driver_ioctl(self.ctl.as_raw_fd(), 0xc020_4600 | nr, a.as_mut_ptr());
        if rc < 0 {
            return Err(io::Error::from_raw_os_error(-rc));
        }
        if rc != 0 || u32_at(&a, 28) != 0 {
            return Err(io::Error::other(format!(
                "NVIDIA lookup {words:x?} failed with status {:#x}",
                u32_at(&a, 28)
            )));
        }
        Ok(u32_at(&a, 8))
    }
    fn control(&self, cmd: u32, p: &mut [u8]) -> io::Result<()> {
        self.request(ESC_RM_CONTROL, [self.root, self.root, cmd, 0], p).map(|_| ())
    }
    fn find(&self, bdf: Option<&str>) -> io::Result<u32> {
        let mut ids = [255; 128];
        self.control(0x201, &mut ids)?;
        let mut cards = ids.as_chunks::<4>().0.iter().map(|b| u32_at(b, 0)).take_while(|id| *id != u32::MAX);
        if let Some(address) = bdf {
            for id in cards {
                let mut pci = [0; 12];
                put32(&mut pci, 0, id);
                if self.control(0x21b, &mut pci).is_err() {
                    continue;
                }
                let bus_slot = u32_at(&pci, 8);
                if format!("{:04x}:{:02x}:{:02x}.0", u32_at(&pci, 4), bus_slot & 65535, bus_slot >> 16)
                    == address
                {
                    return Ok(id);
                }
            }
        } else if let Some(id) = cards.next()
            && cards.next().is_none()
        {
            return Ok(id);
        }
        Err(io::Error::other("could not select exactly one NVIDIA card with --card"))
    }
}
impl Drop for Lookup {
    fn drop(&mut self) {
        if self.root != 0 {
            let mut a = [self.root, self.root, self.root, 0];
            driver_ioctl(self.ctl.as_raw_fd(), 0xc010_4629, a.as_mut_ptr().cast());
        }
    }
}
impl Card {
    pub fn open(cfg: &Config, log: &mut File) -> io::Result<Self> {
        if cfg.nogpu {
            return Ok(Self::default());
        }
        // SAFETY: geteuid has no arguments.
        if unsafe { libc::geteuid() } == 0 {
            return Err(io::Error::other("nvfwd cannot use the GPU as root"));
        }
        let version = Path::new("/sys/module/nvidia/version");
        let version = fs::read_to_string(version).map_err(about(version))?;
        let branch = match version.trim().split('.').next() {
            Some("615") => Branch::V615,
            Some("620") => Branch::V620,
            _ => return Err(io::Error::other(format!("unsupported NVIDIA driver {}", version.trim()))),
        };
        let opened = |path: &str| device(path, false).map_err(about(Path::new(path)));
        let card = opened(&cfg.card_path())?;
        let mut lookup = Lookup { ctl: opened("/dev/nvidiactl")?, root: 0 };
        lookup.root = lookup.request(ESC_RM_ALLOC, [0, 0, 0, CLASS_ROOT_CLIENT], &mut [0; 120])?;
        let gpu = lookup.find(cfg.card.as_deref())?;
        let mut info = [0; 32];
        put32(&mut info, 0, gpu);
        lookup.control(0x205, &mut info)?;
        let instance = u32_at(&info, 8);
        let mut p = [0; 56];
        put32(&mut p, 0, instance);
        lookup.request(ESC_RM_ALLOC, [lookup.root, lookup.root, 0xca000001, CLASS_DEVICE], &mut p)?;
        let bars = cfg
            .card
            .as_ref()
            .and_then(|bdf| fs::read_to_string(format!("/sys/bus/pci/devices/{bdf}/resource")).ok())
            .and_then(|text| Self::parse_bars(&text))
            .unwrap_or_default();
        writeln!(
            log,
            "host driver {}\ncard {}, device file {}, GPU {gpu:#x}, device instance {instance}",
            version.trim(),
            cfg.card.as_deref().unwrap_or("(the only one)"),
            cfg.card_path()
        )?;
        Ok(Self { gpu, instance, branch, bars, _device: Some(card) })
    }
    pub fn parse_bars(s: &str) -> Option<Vec<(u64, u64, bool)>> {
        let mut bars = Vec::new();
        let mut lines = s.lines();
        for _ in 0..6 {
            let mut values = lines
                .next()?
                .split_ascii_whitespace()
                .map(|n| u64::from_str_radix(n.trim_start_matches("0x"), 16).ok());
            let (start, end, flags) = (values.next()??, values.next()??, values.next()??);
            if flags & 0x200 != 0 && end > start {
                bars.push((start, end, flags & 0x2000 != 0))
            }
        }
        Some(bars)
    }
    pub fn caching(&self, addr: u64) -> u64 {
        if self.bars.iter().find(|&&(start, end, _)| (start..=end).contains(&addr)).is_some_and(|b| b.2) {
            NVFWD_MAP_WRITE_COMBINED
        } else {
            NVFWD_MAP_UNCACHED
        }
    }
}
