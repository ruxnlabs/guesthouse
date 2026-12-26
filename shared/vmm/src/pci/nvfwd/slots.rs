// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! nvfwd BAR registration. KVM forbids overlapping slots, and one taken away for a moment is one a
//! vCPU can miss: its write to a doorbell there would come to the VMM and go nowhere. So BAR 4's lower
//! part is one slot for as long as the BAR is mapped, and UVM's mappings are slots of their own above it.

use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use guesthouse_gpu_worker_proto::nvfwd::{NvfwdUvmMapReq, uvm_part_start};

use super::mapping::{HostmemBacking, Mapping, check_range, invalid};
use crate::traits::Stage2Mapper;

// Each is a Stage-2 slot, of which KVM has some 32,000 for everything.
pub(super) const MAX_UVM_MAPPINGS: usize = 1024;

#[derive(Clone)]
struct Slot {
    range: Range<u64>,
    uvm: Option<Arc<Mapping>>,
}

impl Slot {
    fn window(range: Range<u64>) -> Self {
        Self { range, uvm: None }
    }

    fn len(&self) -> usize {
        (self.range.end - self.range.start) as usize
    }
}

pub(super) struct Bar {
    pub backing: HostmemBacking,
    stage2: Arc<dyn Stage2Mapper>,
    // How much of it, from its start, the backing covers in one slot.
    backed: u64,
    // The logical layout survives PCI memory disable and relocation. In particular,
    // PciBus detaches the BAR before RESET prompts the worker to release its UVM maps.
    layout: Vec<Slot>,
    // Actual Stage-2 mappings, including any that could not be removed.
    base: Option<u64>,
    slots: Vec<Slot>,
}

impl Bar {
    pub fn new(backing: HostmemBacking, stage2: Arc<dyn Stage2Mapper>) -> Self {
        let backed = backing.size() as u64;
        Self { backing, stage2, backed, layout: vec![Slot::window(0..backed)], base: None, slots: Vec::new() }
    }

    /// BAR 4, with room for UVM's mappings.
    pub fn window(backing: HostmemBacking, stage2: Arc<dyn Stage2Mapper>) -> Self {
        let mut bar = Self::new(backing, stage2);
        bar.backed = uvm_part_start(bar.backed);
        bar.layout = vec![Slot::window(0..bar.backed)];
        bar
    }

    pub fn map(&mut self, ipa: u64) -> io::Result<()> {
        self.unmap_all();
        if self.backing.is_poisoned() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        if self.base.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let size = self.backing.size() as u64;
        check_range(ipa, size, u64::MAX)?;
        self.base = Some(ipa);
        for i in 0..self.layout.len() {
            if let Err(e) = self.register(self.layout[i].clone()) {
                self.unmap_all();
                return Err(e);
            }
        }
        Ok(())
    }

    fn register(&mut self, slot: Slot) -> io::Result<()> {
        let ipa = self.base.ok_or_else(invalid)? + slot.range.start;
        let (owner, offset) = match &slot.uvm {
            Some(mapping) => (mapping, 0),
            None => (&self.backing.mapping, slot.range.start as usize),
        };
        let ptr = owner.ptr.wrapping_add(offset);
        // Keep the driver's files in one slot. On Linux, KVM's
        // hva_to_pfn_slow and hva_to_pfn_remapped derive Stage-2 write
        // permission per page from writable GUP or the host PFN mapping.
        // MAP_FIXED invalidates old translations via MMU notifiers, so
        // PROT_READ RM pages stay read-only beside RW pages in this slot.
        // SAFETY: all slots are checked page-aligned subranges of the BAR or
        // exact UVM mappings. The live slot and KVM each retain the mapping.
        unsafe { self.stage2.map_shared_slice(ptr, ipa, slot.len(), true, owner.clone()) }
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        self.slots.push(slot);
        Ok(())
    }

    fn unregister(&mut self, slot: &Slot) -> io::Result<()> {
        let i = self.slots.iter().position(|s| s.range == slot.range).ok_or_else(invalid)?;
        let ipa = self.base.ok_or_else(invalid)? + slot.range.start;
        self.stage2.unmap(ipa, slot.len()).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        self.slots.swap_remove(i);
        Ok(())
    }

    pub fn check_window(&self, offset: u64, len: u64) -> io::Result<()> {
        check_range(offset, len, self.backed)
    }

    pub fn map_uvm(&mut self, req: NvfwdUvmMapReq, fd: OwnedFd) -> io::Result<()> {
        if self.base.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        check_range(req.offset, req.len, self.backing.size() as u64)?;
        if req.offset < self.backed {
            return Err(invalid());
        }
        let range = req.offset..req.offset + req.len;
        if self.layout.iter().any(|s| range.start < s.range.end && s.range.start < range.end) {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        if self.layout.len() > MAX_UVM_MAPPINGS {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let slot = Slot { range, uvm: Some(Mapping::uvm(fd, req.address, req.len)?) };
        self.register(slot.clone())?;
        self.layout.push(slot);
        Ok(())
    }

    pub fn unmap_uvm(&mut self, req: NvfwdUvmMapReq) -> io::Result<()> {
        check_range(req.offset, req.len, self.backing.size() as u64)?;
        let range = req.offset..req.offset + req.len;
        let i = self
            .layout
            .iter()
            .position(|s| s.range == range && s.uvm.as_ref().is_some_and(|m| m.ptr as u64 == req.address))
            .ok_or_else(invalid)?;
        if self.base.is_some() {
            self.unregister(&self.layout[i].clone())?;
        }
        self.layout.swap_remove(i);
        Ok(())
    }

    pub fn unmap_at(&mut self, old_ipa: u64) {
        if self.base == Some(old_ipa) {
            self.unmap_all();
        }
    }

    /// Switch the guest to the pre-reserved copy-on-write view of its slots.
    /// The original shared mapping is retained separately for IPC publication.
    pub fn isolate_slots(&mut self, private: Arc<Mapping>) -> io::Result<()> {
        let base = self.base;
        self.detach_permanently();
        self.backing.mapping = private;
        if let Some(ipa) = base {
            self.map(ipa)?;
        }
        Ok(())
    }

    fn detach_permanently(&mut self) {
        self.unmap_all();
        if self.base.is_some() {
            self.unmap_all();
            if self.base.is_some() {
                // A failed device must never leave KVM attached to an unsafe BAR.
                std::process::abort();
            }
        }
    }

    pub fn reset(&mut self) {
        if self.backing.is_poisoned() {
            self.detach_permanently();
        } else {
            self.unmap_all();
        }
        self.keep_uvm();
        self.layout.push(Slot::window(0..self.backed));
    }

    /// The worker has each of UVM's mappings undone before it says that the card is done with the guest. One
    /// that is left is one it never said that of, and the card may still be writing there. The addresses
    /// stay mapped until this process ends, which is soon: a machine doesn't start again in it after that.
    fn keep_uvm(&mut self) {
        for slot in self.layout.drain(..) {
            std::mem::forget(slot.uvm);
        }
    }

    fn unmap_all(&mut self) {
        if let Some(base) = self.base {
            self.slots.retain(|s| {
                if let Err(err) = self.stage2.unmap(base + s.range.start, s.len()) {
                    // A closed stderr must not unwind past remaining live slots.
                    let _ = writeln!(
                        io::stderr(),
                        "guesthouse-vmm: nvfwd unmap at {base:#x}+{:#x} failed: {err}",
                        s.range.start
                    );
                    return true;
                }
                false
            });
            if self.slots.is_empty() {
                self.base = None;
            }
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        self.unmap_all();
        self.keep_uvm();
        // Borrowing mappers can outlive the device. Never free a mapping
        // underneath a slot when even its final unmap failed.
        for slot in self.slots.drain(..) {
            let owner = slot.uvm.unwrap_or_else(|| Arc::clone(&self.backing.mapping));
            std::mem::forget(owner);
        }
    }
}
