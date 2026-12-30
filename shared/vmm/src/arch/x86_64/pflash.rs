// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Q35 byte-wide Intel CFI flash. The code bank can be mapped directly as a
//! KVM read-only slot. The variables bank handles all accesses through MMIO.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::smm::current_vcpu_in_smm;
use crate::os::{FileExt, PrivatePages, open_nofollow, sync_file_barrier};
use crate::storage::open_own;
use crate::traits::MmioDevice;

const SECTOR_SIZE: usize = 4096;
const BUFFER_SIZE: usize = 256;
const MAX_IMAGE_SIZE: u64 = 16 << 20;
const READY: u8 = 0x80;
const ERASE_ERROR: u8 = 0x20;
const PROGRAM_ERROR: u8 = 0x10;

const NEVER_FROM_SMM: &str = "the guest's firmware tried to write its UEFI variables outside SMM only, and that \
    is refused. It seems to be built without SMM: it needs --smm off, or its variables are gone when this VM ends.";

fn open_image(path: &Path, writable: bool) -> io::Result<(File, usize)> {
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    // Two VMs with the same variables would write over each other's.
    let file = if writable { open_own(&mut options, path) } else { open_nofollow(&mut options, path) }?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || !(1..=MAX_IMAGE_SIZE).contains(&meta.len())
        || !meta.len().is_multiple_of(SECTOR_SIZE as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "OVMF flash must be a nonempty regular file of whole 4 KiB sectors, at most 16 MiB",
        ));
    }
    Ok((file, meta.len() as usize))
}

/// Immutable page-aligned backing buffer for read-only `pflash0` ROM KVM slot mapping.
pub struct X86PFlashBacking {
    /// Protected read-only before anybody else sees them.
    pages: PrivatePages,
    len: usize,
}

impl X86PFlashBacking {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self::from_slice(&bytes)
    }

    fn from_slice(bytes: &[u8]) -> Self {
        Self::load(bytes, bytes.len()).expect("allocate page-aligned flash backing")
    }

    fn load(mut source: impl Read, len: usize) -> io::Result<Self> {
        // A copy of its own, which doesn't change when the file does.
        let pages = PrivatePages::new(len)?;
        // SAFETY: only this constructor can access the new writable pages.
        source.read_exact(unsafe { std::slice::from_raw_parts_mut(pages.as_ptr(), len) })?;
        pages.protect_read_only()?;
        Ok(Self { pages, len })
    }
}

impl AsRef<[u8]> for X86PFlashBacking {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the mapping is initialized, immutable and retained by self.
        unsafe { std::slice::from_raw_parts(self.pages.as_ptr(), self.len) }
    }
}

fn cfi_table(len: usize) -> [u8; 0x40] {
    let mut table = [0; 0x40];
    table[0x10..0x13].copy_from_slice(b"QRY");
    table[0x13] = 1; // Intel extended command set
    table[0x15] = 0x31; // Primary extended query table
    table[0x1b..0x1d].copy_from_slice(&[0x45, 0x55]); // Vcc range
    table[0x1f..0x26].copy_from_slice(&[7, 7, 10, 0, 4, 4, 4]); // Program and erase timeouts
    table[0x27] = len.checked_ilog2().unwrap_or(0) as u8;
    // Interface 0 = x8 only. Buffer size is the base-2 exponent in bytes.
    table[0x2a] = BUFFER_SIZE.ilog2() as u8;
    table[0x2c] = 1;
    let last_sector = (len / SECTOR_SIZE).saturating_sub(1) as u16;
    table[0x2d..0x2f].copy_from_slice(&last_sector.to_le_bytes());
    table[0x2f..0x31].copy_from_slice(&((SECTOR_SIZE / 256) as u16).to_le_bytes());
    table[0x31..0x36].copy_from_slice(b"PRI10");
    table
}

/// The variables, in memory and in their file. The file gets each change at once, so that it outlives
/// this process, and [`Self::flush`] puts it on the disk.
struct Nvram {
    bytes: Vec<u8>,
    file: Option<Arc<File>>,
    /// Sectors that may not be on the disk yet, or not even in the file after an error. The one changed
    /// last is the last.
    dirty: Vec<usize>,
    #[cfg(test)]
    syncs: usize,
}

impl Nvram {
    fn new(bytes: Vec<u8>, file: Option<File>) -> Self {
        Self {
            bytes,
            file: file.map(Arc::new),
            dirty: Vec::new(),
            #[cfg(test)]
            syncs: 0,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        if self.dirty.is_empty() {
            return Ok(());
        }
        // Each on the disk before the next is written, and still in the list if it doesn't get there.
        while let Some(&base) = self.dirty.first() {
            file.write_all_at(&self.bytes[base..base + SECTOR_SIZE], base as u64)?;
            sync_file_barrier(file)?;
            #[cfg(test)]
            {
                self.syncs += 1;
            }
            self.dirty.remove(0);
        }
        Ok(())
    }

    /// Change bytes of one sector. Firmware recovers from a power cut by the order of its writes, so
    /// what it changed in another sector before goes to the disk first. If that fails, the change is
    /// still made here, as OVMF looks at no status and would program over bytes it takes for erased. The
    /// file gets it once what came before is there.
    fn update(&mut self, offset: usize, len: usize, change: impl FnOnce(&mut [u8])) -> io::Result<()> {
        let sector = offset & !(SECTOR_SIZE - 1);
        let earlier = if self.dirty.iter().any(|&base| base != sector) { self.flush() } else { Ok(()) };
        change(&mut self.bytes[offset..offset + len]);
        let Some(file) = &self.file else { return Ok(()) };
        let changed = (sector..offset + len).step_by(SECTOR_SIZE);
        self.dirty.retain(|base| !changed.clone().any(|new| new == *base));
        self.dirty.extend(changed);
        earlier?;
        file.write_all_at(&self.bytes[offset..offset + len], offset as u64)
    }
}

enum Storage {
    Rom(Arc<X86PFlashBacking>),
    Nvram(Nvram),
}

impl Storage {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Rom(rom) => rom.as_ref().as_ref(),
            Self::Nvram(nvram) => &nvram.bytes,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Rom(_) => Ok(()),
            Self::Nvram(nvram) => nvram.flush(),
        }
    }

    fn update(&mut self, offset: usize, len: usize, error: u8, change: impl FnOnce(&mut [u8])) -> u8 {
        let Self::Nvram(nvram) = self else {
            return READY | ERASE_ERROR | PROGRAM_ERROR;
        };
        if offset.checked_add(len).is_none_or(|end| end > nvram.bytes.len()) {
            return READY | error;
        }
        if nvram.update(offset, len, change).is_err() { READY | error } else { READY }
    }

    fn program(&mut self, offset: usize, data: &[u8]) -> u8 {
        self.update(offset, data.len(), PROGRAM_ERROR, |dst| {
            for (byte, new) in dst.iter_mut().zip(data) {
                *byte &= new;
            }
        })
    }

    /// Finish an operation by putting it on the disk.
    fn commit(&mut self, status: u8, error: u8) -> u8 {
        if self.flush().is_err() { status | READY | error } else { status }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Array,
    Query,
    Identify,
    Status,
    Program,
    Erase { sector: usize },
    Count { sector: usize },
    Buffer { sector: usize, base: Option<usize>, remaining: usize, written: usize },
    Confirm { base: usize },
}

struct FlashState {
    storage: Storage,
    phase: Phase,
    status: u8,
    buffer: [u8; BUFFER_SIZE],
    /// The last sector waiting for a host barrier, and whether the guest has written it again.
    syncing: Option<(usize, bool)>,
}

impl FlashState {
    /// OVMF may continue a run of byte programs once the old sector is in the file. A
    /// command that needs a barrier of its own must wait outside the flash lock.
    fn can_program(&self, offset: usize, size: usize, value: u64) -> bool {
        let Some((base, _)) = self.syncing else { return false };
        match self.phase {
            Phase::Program => offset >= base && offset.saturating_add(size) <= base + SECTOR_SIZE,
            Phase::Array | Phase::Status | Phase::Identify | Phase::Query => {
                matches!(value as u8, 0x10 | 0x40)
            }
            _ => false,
        }
    }

    fn write(&mut self, offset: usize, size: usize, value: u64) {
        let cmd = value as u8;
        let sector = offset & !(SECTOR_SIZE - 1);
        let phase = self.phase;
        // A completed or failed operation leaves the device in status mode.
        self.phase = Phase::Status;
        if offset.checked_add(size).is_none_or(|end| end > self.storage.bytes().len()) {
            self.status |= READY | PROGRAM_ERROR | ERASE_ERROR;
            return;
        }

        match phase {
            Phase::Program => {
                if let Some((_, changed)) = &mut self.syncing {
                    *changed = true;
                }
                self.status |= self.storage.program(offset, &value.to_le_bytes()[..size]);
            }
            Phase::Erase { sector: target } => match cmd {
                0xd0 if sector == target => {
                    let status = self.storage.update(sector, SECTOR_SIZE, ERASE_ERROR, |dst| dst.fill(0xff));
                    self.status |= self.storage.commit(status, ERASE_ERROR);
                }
                0xff | 0xf0 => self.phase = Phase::Array,
                _ => self.status |= READY | ERASE_ERROR,
            },
            Phase::Count { sector: target } => {
                // Intel encodes the number of transfers minus one, including 0xff for 256 bytes.
                let count = value & (u64::MAX >> (64 - 8 * size));
                if sector != target || count >= BUFFER_SIZE as u64 {
                    self.status |= READY | PROGRAM_ERROR;
                    return;
                }
                self.buffer.fill(0xff);
                self.phase = Phase::Buffer { sector, base: None, remaining: count as usize + 1, written: 0 };
            }
            Phase::Buffer { sector: target, base, remaining, written } => {
                let base = base.unwrap_or(offset & !(BUFFER_SIZE - 1));
                if sector != target
                    || offset < base
                    || offset + size > base + BUFFER_SIZE
                    || written + size > BUFFER_SIZE
                {
                    self.status |= READY | PROGRAM_ERROR;
                    return;
                }
                let pos = offset - base;
                for (byte, new) in self.buffer[pos..pos + size].iter_mut().zip(value.to_le_bytes()) {
                    *byte &= new;
                }
                self.phase = if remaining == 1 {
                    Phase::Confirm { base }
                } else {
                    Phase::Buffer {
                        sector,
                        base: Some(base),
                        remaining: remaining - 1,
                        written: written + size,
                    }
                };
            }
            Phase::Confirm { base } => match cmd {
                0xd0 if sector == base & !(SECTOR_SIZE - 1) => {
                    let status = self.storage.program(base, &self.buffer);
                    self.status |= self.storage.commit(status, PROGRAM_ERROR);
                }
                0xff | 0xf0 => self.phase = Phase::Array,
                _ => self.status |= READY | PROGRAM_ERROR,
            },
            Phase::Array | Phase::Status | Phase::Identify | Phase::Query => {
                // OVMF writes byte by byte and says "read array" after the last. Only that run is
                // put on the disk: when the store of variables is full, it moves half a million
                // bytes, and a wait for the disk after each took minutes before the OS started.
                if !matches!(cmd, 0x10 | 0x40) {
                    self.status = self.storage.commit(self.status, PROGRAM_ERROR);
                }
                match cmd {
                    0xff | 0xf0 => self.phase = Phase::Array,
                    0x98 => self.phase = Phase::Query,
                    0x90 => self.phase = Phase::Identify,
                    0x70 => self.phase = Phase::Status,
                    0x50 => {
                        // OVMF's flash presence probe expects zero on the following
                        // Read Status, then checks the error bits after a byte program.
                        self.status = 0;
                        self.phase = Phase::Array;
                    }
                    0x20 => self.phase = Phase::Erase { sector },
                    0x10 | 0x40 => self.phase = Phase::Program,
                    0xe8 => {
                        self.status |= READY;
                        self.phase = Phase::Count { sector };
                    }
                    _ => self.phase = Phase::Array,
                }
            }
        }
    }
}

/// x86_64 Q35 Intel CFI flash bank (`pflash0` or SMM-gated `pflash1`).
pub struct X86PFlash {
    /// Take before `state`. Only one barrier may consume the file's writeback error.
    sync_lock: Mutex<()>,
    state: Mutex<FlashState>,
    cfi: [u8; 0x40],
    smm_only_writes: bool,
    rejected_non_smm_writes: AtomicU64,
    written_from_smm: AtomicBool,
    said_never_from_smm: AtomicBool,
}

impl X86PFlash {
    pub fn open_rom(path: &Path) -> io::Result<Self> {
        let (file, len) = open_image(path, false)?;
        Ok(Self::new(Storage::Rom(Arc::new(X86PFlashBacking::load(file, len)?)), false))
    }

    pub fn open_nvram(path: &Path, smm_only_writes: bool) -> io::Result<Self> {
        let (mut file, len) = open_image(path, true)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        Ok(Self::new(Storage::Nvram(Nvram::new(bytes, Some(file))), smm_only_writes))
    }

    pub fn from_bytes_nvram(bytes: Vec<u8>, smm_only_writes: bool) -> Self {
        Self::new(Storage::Nvram(Nvram::new(bytes, None)), smm_only_writes)
    }

    fn new(storage: Storage, smm_only_writes: bool) -> Self {
        Self {
            cfi: cfi_table(storage.bytes().len()),
            sync_lock: Mutex::new(()),
            state: Mutex::new(FlashState {
                storage,
                phase: Phase::Array,
                status: READY,
                buffer: [0xff; BUFFER_SIZE],
                syncing: None,
            }),
            smm_only_writes,
            rejected_non_smm_writes: AtomicU64::new(0),
            written_from_smm: AtomicBool::new(false),
            said_never_from_smm: AtomicBool::new(false),
        }
    }

    pub fn size(&self) -> u64 {
        self.state.lock().unwrap().storage.bytes().len() as u64
    }

    /// Retain the immutable mapping for ROM. For mutable NVRAM, take an
    /// immutable snapshot so later MMIO writes cannot alias a shared slice.
    pub fn backing_arc(&self) -> Arc<X86PFlashBacking> {
        match &self.state.lock().unwrap().storage {
            Storage::Rom(rom) => Arc::clone(rom),
            Storage::Nvram(nvram) => Arc::new(X86PFlashBacking::from_slice(&nvram.bytes)),
        }
    }

    pub fn read_only(&self) -> bool {
        matches!(self.state.lock().unwrap().storage, Storage::Rom(_))
    }

    pub fn smm_only_writes(&self) -> bool {
        self.smm_only_writes
    }

    pub fn rejected_non_smm_writes(&self) -> u64 {
        self.rejected_non_smm_writes.load(Ordering::Acquire)
    }

    pub fn flush(&self) -> io::Result<()> {
        self.warn_once_of_firmware_without_smm();
        let _turn = self.sync_lock.lock().unwrap();
        self.flush_sectors()
    }

    /// OVMF with and without SMM both look for the flash outside SMM first, and go on alike when that is refused.
    /// Only the one with SMM then writes from there, so this can't be told before it has run for a while.
    fn never_written_from_smm(&self) -> bool {
        self.rejected_non_smm_writes() != 0 && !self.written_from_smm.load(Ordering::Relaxed)
    }

    fn warn_once_of_firmware_without_smm(&self) {
        if self.never_written_from_smm() && !self.said_never_from_smm.swap(true, Ordering::Relaxed) {
            eprintln!("guesthouse-vmm: {NEVER_FROM_SMM}");
        }
    }

    /// The caller holds `sync_lock`. Write one sector at a time in firmware order, keeping
    /// the failed sector and all those after it for the next attempt.
    fn flush_sectors(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let Storage::Nvram(vars) = &state.storage else { return Ok(()) };
        let Some(file) = vars.file.as_ref().filter(|_| !vars.dirty.is_empty()) else { return Ok(()) };
        // Pausing and shutting down must still work when the host has no spare descriptors.
        let file = Arc::clone(file);
        while let Storage::Nvram(vars) = &state.storage {
            let Some(&base) = vars.dirty.first() else { break };
            let last = vars.dirty.len() == 1;
            let sector: [u8; SECTOR_SIZE] = vars.bytes[base..base + SECTOR_SIZE].try_into().unwrap();
            drop(state);
            file.write_all_at(&sector, base as u64)?;
            if last {
                self.state.lock().unwrap().syncing = Some((base, false));
            }
            #[cfg(test)]
            tests::during_sync(&file);
            let saved = sync_file_barrier(&file);
            state = self.state.lock().unwrap();
            let changed = state.syncing.take().is_some_and(|(_, changed)| changed);
            saved?;
            let Storage::Nvram(vars) = &mut state.storage else { unreachable!() };
            #[cfg(test)]
            {
                vars.syncs += 1;
            }
            if changed {
                break;
            }
            vars.dirty.remove(0);
        }
        Ok(())
    }
}

impl MmioDevice for X86PFlash {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let state = self.state.lock().unwrap();
        let data = state.storage.bytes();
        // Non-SMM readers of a secure bank always see the array, even while
        // firmware is querying or programming the device on another vCPU.
        let phase = if self.smm_only_writes && !current_vcpu_in_smm() { Phase::Array } else { state.phase };
        let mut out = [0; 8];
        for (i, byte) in out.iter_mut().take(size).enumerate() {
            let off = offset.saturating_add(i as u64);
            if off >= data.len() as u64 {
                *byte = 0xff;
                continue;
            }
            let off = off as usize;
            *byte = match phase {
                Phase::Array => data[off],
                Phase::Query => self.cfi.get(off & 0xff).copied().unwrap_or(0),
                Phase::Identify => match off % SECTOR_SIZE {
                    0 => 0x89,
                    1 => 0x18,
                    _ => 0,
                },
                _ => state.status,
            };
        }
        u64::from_le_bytes(out)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        if self.smm_only_writes {
            if !current_vcpu_in_smm() {
                self.rejected_non_smm_writes.fetch_add(1, Ordering::Relaxed);
                return;
            }
            self.written_from_smm.store(true, Ordering::Relaxed);
        }
        if matches!(size, 1 | 2 | 4)
            && let Ok(offset) = usize::try_from(offset)
        {
            let _turn = match self.sync_lock.try_lock() {
                Ok(turn) => turn,
                Err(_) => {
                    let mut state = self.state.lock().unwrap();
                    if state.can_program(offset, size, value) {
                        state.write(offset, size, value);
                        return;
                    }
                    drop(state);
                    self.sync_lock.lock().unwrap()
                }
            };
            self.state.lock().unwrap().write(offset, size, value);
        }
    }

    // The array is nonvolatile. An unfinished command sequence is not, and a sector that
    // failed to reach the file earlier gets another attempt before firmware reads it back.
    fn reset(&self) {
        self.warn_once_of_firmware_without_smm();
        let _turn = self.sync_lock.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        state.phase = Phase::Array;
        state.status = READY;
        state.buffer.fill(0xff);
        drop(state);
        if let Err(err) = self.flush_sectors() {
            eprintln!("guesthouse-vmm: flush OVMF NVRAM on reset failed: {err}");
        }
    }

    fn name(&self) -> &'static str {
        if self.smm_only_writes { "x86-pflash1-smm" } else { "x86-pflash" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type DuringSync = Box<dyn FnOnce(&File)>;

    thread_local! {
        static DURING_SYNC: std::cell::RefCell<Option<DuringSync>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn during_sync(file: &File) {
        if let Some(hook) = DURING_SYNC.take() {
            hook(file);
        }
    }

    #[test]
    fn a_host_flush_uses_the_file_descriptor_opened_at_startup() {
        use crate::os::AsRawObject;
        let file = tempfile::tempfile().unwrap();
        let original = file.as_raw_object();
        let vars = Nvram::new(vec![0xff; SECTOR_SIZE], Some(file));
        let flash = X86PFlash::new(Storage::Nvram(vars), false);
        flash.write(0, 1, 0x40);
        flash.write(0, 1, 0x10);
        DURING_SYNC.set(Some(Box::new(move |syncing| assert_eq!(syncing.as_raw_object(), original))));
        flash.flush().unwrap();
        assert!(DURING_SYNC.take().is_none());
        assert_eq!(nvram(&flash), (1, 0));
    }

    #[test]
    fn a_program_during_a_host_flush_stays_dirty_until_the_next_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; SECTOR_SIZE]).unwrap();
        let flash = Arc::new(X86PFlash::open_nvram(&path, false).unwrap());
        flash.write(0, 1, 0x40);
        flash.write(0, 1, 0xf0);
        let guest = flash.clone();
        DURING_SYNC.set(Some(Box::new(move |_| {
            assert!(guest.state.try_lock().is_ok(), "the guest must be able to read during a flush");
            guest.write(0, 1, 0x40);
            guest.write(0, 1, 0x55);
        })));
        flash.flush().unwrap();
        assert_eq!(nvram(&flash), (1, 1));
        flash.flush().unwrap();
        assert_eq!(nvram(&flash), (2, 0));
        assert_eq!(std::fs::read(path).unwrap()[0], 0x50);
    }

    #[test]
    fn a_second_flush_waits_for_the_first_barrier_and_writes_the_newer_bytes() {
        use std::sync::mpsc;
        use std::time::Duration;

        let file = tempfile::NamedTempFile::new().unwrap();
        let vars = Nvram::new(vec![0xff; SECTOR_SIZE], Some(file.reopen().unwrap()));
        let flash = X86PFlash::new(Storage::Nvram(vars), false);
        flash.write(0, 1, 0x40);
        flash.write(0, 1, 0x10);
        let (started, waiting) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let (done, ended) = mpsc::channel();
        std::thread::scope(|scope| {
            let flash = &flash;
            scope.spawn(move || {
                DURING_SYNC.set(Some(Box::new(move |_| {
                    started.send(()).unwrap();
                    held.recv_timeout(Duration::from_secs(5)).unwrap();
                })));
                flash.flush().unwrap();
            });
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            flash.write(1, 1, 0x40);
            flash.write(1, 1, 0x20);
            scope.spawn(move || done.send(flash.flush()).unwrap());
            let early = ended.recv_timeout(Duration::from_millis(20));
            release.send(()).unwrap();
            assert!(early.is_err());
            ended.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        });
        assert_eq!(nvram(&flash), (2, 0));
        assert_eq!(&std::fs::read(file.path()).unwrap()[..2], &[0x10, 0x20]);
    }

    #[test]
    fn firmware_that_never_writes_from_smm_is_told_apart_from_one_that_only_looks_outside_it() {
        use crate::arch::x86_64::with_vcpu_smm_context;
        // What both do first, outside SMM: clear the status and read it.
        let probe = |flash: &X86PFlash| [0x50, 0x70].map(|command| flash.write(0x10, 1, command));
        let flash = X86PFlash::from_bytes_nvram(vec![0xff; SECTOR_SIZE], true);
        assert!(!flash.never_written_from_smm(), "no firmware has run yet");
        probe(&flash);
        assert!(flash.never_written_from_smm());
        with_vcpu_smm_context(0, true, || probe(&flash));
        assert!(!flash.never_written_from_smm());
        probe(&flash);
        assert!(!flash.never_written_from_smm(), "as after a restart");

        let without_smm = X86PFlash::from_bytes_nvram(vec![0xff; SECTOR_SIZE], false);
        probe(&without_smm);
        assert!(!without_smm.never_written_from_smm());
    }

    fn nvram(flash: &X86PFlash) -> (usize, usize) {
        match &flash.state.lock().unwrap().storage {
            Storage::Nvram(nvram) => (nvram.syncs, nvram.dirty.len()),
            Storage::Rom(_) => unreachable!(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn two_vms_cannot_have_the_same_variables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; SECTOR_SIZE]).unwrap();
        let first = X86PFlash::open_nvram(&path, false).unwrap();
        let second = X86PFlash::open_nvram(&path, false).err().unwrap();
        assert_eq!(second.kind(), io::ErrorKind::ResourceBusy);
        drop(first);
        X86PFlash::open_nvram(&path, false).unwrap();
    }

    /// As OVMF's `QemuFlashWrite` does it.
    fn write_as_ovmf(flash: &X86PFlash, at: u64, data: &[u8]) {
        for (at, byte) in (at..).zip(data) {
            flash.write(at, 1, 0x10);
            flash.write(at, 1, u64::from(*byte));
        }
        flash.write(at + data.len() as u64 - 1, 1, 0xff);
    }

    #[test]
    fn a_run_of_byte_programs_waits_for_the_disk_once_and_is_in_the_file_from_the_first_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; 4 * SECTOR_SIZE]).unwrap();
        let flash = X86PFlash::open_nvram(&path, false).unwrap();
        write_as_ovmf(&flash, 0x1000, &[0x5a; SECTOR_SIZE]);
        assert_eq!(nvram(&flash), (1, 0));
        assert_eq!(std::fs::read(&path).unwrap()[0x1000..0x2000], [0x5a; SECTOR_SIZE]);

        // Another process of ours reads it from the file even if this one ends here.
        flash.write(0x2000, 1, 0x40);
        flash.write(0x2000, 1, 0x12);
        assert_eq!(std::fs::read(&path).unwrap()[0x2000], 0x12);
        assert_eq!(nvram(&flash), (1, 1));
        // The next sector's bytes must not reach the disk before this one's.
        flash.write(0x3000, 1, 0x40);
        flash.write(0x3000, 1, 0x34);
        assert_eq!(nvram(&flash), (2, 1));
        // Firmware that looks at the status finds the byte on the disk.
        flash.write(0x3000, 1, 0x70);
        assert_eq!((flash.read(0x3000, 1), nvram(&flash)), (0x80, (3, 0)));
        flash.write(0x3000, 1, 0x20);
        flash.write(0x3000, 1, 0xd0);
        assert_eq!(nvram(&flash), (4, 0));
        assert_eq!(std::fs::read(&path).unwrap()[0x3000], 0xff);

        // Commands that change nothing wait for nothing, and a reset finishes what was left.
        for command in [0xff, 0x70, 0x50, 0x98, 0xff] {
            flash.write(0, 1, command);
        }
        flash.write(0, 1, 0x40);
        flash.write(0, 1, 0);
        assert_eq!(nvram(&flash), (4, 1));
        MmioDevice::reset(&flash);
        assert_eq!(nvram(&flash), (5, 0));
    }

    #[test]
    fn a_sector_changed_while_an_earlier_one_cannot_be_saved_waits_for_it_and_loses_nothing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let old = vec![0x5a; 2 * SECTOR_SIZE];
        file.as_file().write_all_at(&old, 0).unwrap();
        let mut vars = Nvram::new(old, Some(file.reopen().unwrap()));
        let read = || std::fs::read(file.path()).unwrap();
        vars.update(0, 1, |b| b[0] = 1).unwrap();
        let writable = vars.file.replace(Arc::new(File::open(file.path()).unwrap()));

        // OVMF erases the next sector, doesn't hear that it failed, and programs it, which only clears bits.
        vars.update(SECTOR_SIZE, SECTOR_SIZE, |b| b.fill(0xff)).unwrap_err();
        vars.update(SECTOR_SIZE, 1, |b| b[0] &= 0xa5).unwrap_err();
        assert_eq!(read()[SECTOR_SIZE], 0x5a, "not before what was changed first");
        assert_eq!(vars.dirty, [0, SECTOR_SIZE]);

        vars.file = writable;
        vars.flush().unwrap();
        let saved = read();
        assert_eq!((saved[0], saved[SECTOR_SIZE], saved[SECTOR_SIZE + 1]), (1, 0xa5, 0xff));
        assert!(vars.dirty.is_empty());
    }

    #[test]
    fn a_sector_changed_again_goes_to_the_disk_after_the_others() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let read_only = File::open(file.path()).unwrap();
        let mut vars = Nvram::new(vec![0xff; 3 * SECTOR_SIZE], Some(read_only));
        for sector in [1, 0, 2, 0] {
            vars.update(sector * SECTOR_SIZE, 1, |b| b[0] = 0).unwrap_err();
        }
        assert_eq!(vars.dirty, [SECTOR_SIZE, 2 * SECTOR_SIZE, 0]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_later_sector_stays_out_of_a_file_that_would_take_it_but_not_the_earlier_one() {
        // A file that can't grow has room for the first sector only.
        let file = File::from(crate::os::create_guest_ram_fd(SECTOR_SIZE).unwrap());
        let mut vars = Nvram::new(vec![0x5a; 2 * SECTOR_SIZE], Some(file.try_clone().unwrap()));
        vars.update(SECTOR_SIZE, 1, |b| b[0] = 1).unwrap_err();
        vars.update(0, 1, |b| b[0] = 2).unwrap_err();
        let mut first = [0xee];
        file.read_exact_at(&mut first, 0).unwrap();
        assert_eq!(first, [0]);
    }

    #[test]
    fn what_did_not_reach_the_file_is_an_error_and_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; 2 * SECTOR_SIZE]).unwrap();
        let flash = X86PFlash::open_nvram(&path, false).unwrap();
        let swap = |file: Arc<File>| match &mut flash.state.lock().unwrap().storage {
            Storage::Nvram(nvram) => nvram.file.replace(file).unwrap(),
            Storage::Rom(_) => unreachable!(),
        };
        let good = swap(Arc::new(File::open(&path).unwrap())); // Not for writing.
        write_as_ovmf(&flash, 0x10, &[1, 2, 3]);
        flash.write(0, 1, 0x70);
        assert_ne!(flash.read(0, 1) & u64::from(PROGRAM_ERROR), 0);
        assert_eq!(std::fs::read(&path).unwrap()[0x10], 0xff);
        swap(good);
        flash.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap()[0x10..0x13], [1, 2, 3]);
        assert_eq!(nvram(&flash).1, 0);
    }
}
