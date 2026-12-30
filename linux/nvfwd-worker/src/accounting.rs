// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reserve resources under the object lock, release it during the ioctl,
//! then either commit the returned handles or refund the reservation.
use crate::{
    memory::UvmRange,
    objects::*,
    proto::*,
    rmargs::{Call, Fields, VID_HEAP_FREE},
    runs::Pinned,
    tables::*,
};
use std::cell::Cell;

const CTRL_EXPORT_OBJECT_TO_FD: u32 = 0x3d05;
const CTRL_IMPORT_OBJECT_FROM_FD: u32 = 0x3d06;
const EXPORT_BYTES: usize = 24;
const EXPORT_OBJECT: usize = 12;
const ATTR_LOCATION_PCI: u32 = 1;
const RM_MEMORY_FLAGS: usize = 16;
const OS02_ALLOC_SHIFT: u32 = 16;
const OS02_ALLOC_NONE: u32 = 1;

pub struct Account<'a> {
    pub call: Call,
    pub fields: &'a Fields,
    pub file: u32,
    /// Of the object a free names, as it was before the call.
    serial: Cell<u64>,
    /// The memory an export will have, held since before the call.
    exporting: Cell<u64>,
}
fn memory_kind(class: u32) -> Memory {
    match class {
        CLASS_MEMORY_SYSTEM => Memory::System,
        CLASS_MEMORY_LOCAL => Memory::Video,
        _ => Memory::None,
    }
}
impl<'a> Account<'a> {
    pub fn new(call: Call, fields: &'a Fields, file: u32) -> Self {
        Self { call, fields, file, serial: Cell::new(0), exporting: Cell::new(0) }
    }
    /// The guest's id of the file the call names, or of the one it's made on, and never the host's number.
    fn target(&self) -> u32 {
        let named = self.fields.list.iter().find(|f| f.kind == NVFWD_FIX_FD).and_then(|f| f.target);
        named.map_or(self.file, |id| id as u32)
    }
    /// The client and the object of a call that frees one.
    fn freed(&self, a: &[u8]) -> Option<(u32, u32)> {
        match self.call.nr {
            ESC_RM_FREE if a.len() >= RM_FREE_BYTES => {
                Some((u32_at(a, RM_FREE_ROOT), u32_at(a, RM_FREE_OBJECT)))
            }
            ESC_RM_VID_HEAP_CONTROL
                if a.len() == RM_VID_HEAP_BYTES && u32_at(a, RM_VID_HEAP_FUNCTION) == VID_HEAP_FREE =>
            {
                Some((u32_at(a, RM_VID_HEAP_ROOT), u32_at(a, RM_VID_HEAP_MEMORY)))
            }
            _ => None,
        }
    }
    fn exported(&self, a: &[u8], data: &[u8]) -> Option<(u32, u32)> {
        if self.call.nr != ESC_RM_CONTROL || u32_at(a, RM_CONTROL_CMD) != CTRL_EXPORT_OBJECT_TO_FD {
            return None;
        }
        let p = &data[self.fields.params.clone().filter(|p| p.len() >= EXPORT_BYTES)?];
        Some((u32_at(a, RM_CONTROL_CLIENT), u32_at(p, EXPORT_OBJECT)))
    }
    fn alloc_size(&self, data: &[u8]) -> Option<u64> {
        let p = &data[self.fields.params.clone()?];
        (p.len() >= RM_MEMORY_PARAMS_SIZE + 8).then(|| u64_at(p, RM_MEMORY_PARAMS_SIZE))
    }
    pub fn before(&self, o: &mut Objects, data: &[u8]) -> Result<Option<Charge>, u32> {
        let a = &data[self.call.args()];
        let mut c = Charge::default();
        if let Some((client, object)) = self.freed(a) {
            self.serial.set(o.serial(client, object));
        }
        if let Some((client, object)) = self.exported(a, data) {
            self.exporting.set(o.hold_memory(client, object));
        }
        match (self.call.nr, a.len()) {
            (ESC_RM_ALLOC, RM_ALLOC_SHORT_BYTES | RM_ALLOC_LONG_BYTES) => {
                c.kind = memory_kind(u32_at(a, RM_ALLOC_CLASS));
                if c.kind != Memory::None {
                    c.bytes = self.alloc_size(data).ok_or(STATUS_INVALID_ARGUMENT)?
                }
            }
            (ESC_RM_ALLOC_MEMORY, RM_MEMORY_BYTES) => {
                let kind = memory_kind(u32_at(a, RM_MEMORY_CLASS));
                let none = u32_at(a, RM_MEMORY_FLAGS) >> OS02_ALLOC_SHIFT & 3 == OS02_ALLOC_NONE;
                // Asked for video memory with none to allocate, the driver answers with the size of the
                // card's and a handle that has nothing behind it.
                if kind == Memory::System || (kind == Memory::Video && !none) {
                    c.kind = kind;
                    c.bytes = u64_at(a, RM_MEMORY_LIMIT).checked_add(1).ok_or(STATUS_INVALID_ARGUMENT)?;
                }
            }
            (ESC_RM_VID_HEAP_CONTROL, RM_VID_HEAP_BYTES)
                if u32_at(a, RM_VID_HEAP_FUNCTION) == VID_HEAP_ALLOC_SIZE =>
            {
                if u32_at(a, RM_VID_HEAP_FLAGS) & ALLOC_FLAGS_VIRTUAL == 0 {
                    let loc = (u32_at(a, RM_VID_HEAP_ATTR) >> ATTR_LOCATION_SHIFT) & ATTR_LOCATION_MASK;
                    // ANY can consume local memory. Only PCI guarantees system memory.
                    c.kind = if loc == ATTR_LOCATION_PCI { Memory::System } else { Memory::Video };
                    c.bytes = u64_at(a, RM_VID_HEAP_SIZE);
                }
            }
            (ESC_RM_CONTROL, RM_CONTROL_BYTES..)
                if u32_at(a, RM_CONTROL_CMD) == CTRL_IMPORT_OBJECT_FROM_FD =>
            {
                if self.fields.params.as_ref().is_none_or(|p| p.len() < 20) {
                    return Err(STATUS_INVALID_ARGUMENT);
                }
                // Reserve a handle even if the source file has no tracked pin.
            }
            (ESC_RM_DUP_OBJECT, RM_DUP_BYTES) | (ESC_RM_ALLOC_CONTEXT_DMA2, RM_DMA_BYTES) => {}
            _ => return Ok(None),
        }
        if c.kind != Memory::None && c.bytes == 0 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        if !o.claim(c) {
            return Err(if c.kind == Memory::None {
                STATUS_INSUFFICIENT_RESOURCES
            } else {
                STATUS_NO_MEMORY
            });
        }
        c.shared = match self.call.nr {
            ESC_RM_DUP_OBJECT => {
                o.hold_memory(u32_at(a, RM_DUP_SOURCE_CLIENT), u32_at(a, RM_DUP_SOURCE_OBJECT))
            }
            ESC_RM_CONTROL => o.hold_exported(self.target()),
            _ => 0,
        };
        Ok(Some(c))
    }
    pub fn after(
        &self,
        o: &mut Objects,
        data: &[u8],
        claim: Option<Charge>,
        rc: i32,
        pages: Option<Pinned>,
    ) -> Committed {
        let a = &data[self.call.args()];
        let success = rc >= 0 && self.call.status().is_some_and(|at| u32_at(data, at) == STATUS_OK);
        o.release_memory(self.exporting.take());
        if success && let Some((client, object)) = self.freed(a) {
            o.remove_serial(client, object, self.serial.get());
        }
        let Some(c) = claim else { return Committed::default() };
        if !success {
            o.unclaim(c);
            return Committed::default();
        }
        let mut info = Info {
            client: u32_at(a, 0),
            parent: u32_at(a, 4),
            object: u32_at(a, 8),
            file: self.file,
            ..Info::default()
        };
        let mut bytes = c.bytes;
        match self.call.nr {
            ESC_RM_ALLOC => {
                if matches!(u32_at(a, RM_ALLOC_CLASS), 0 | CLASS_ROOT_CLIENT) {
                    info.client = info.object;
                    info.parent = info.object;
                } else if c.kind != Memory::None {
                    bytes = self.alloc_size(data).unwrap_or(bytes)
                }
            }
            ESC_RM_ALLOC_MEMORY if c.kind != Memory::None => {
                bytes = u64_at(a, RM_MEMORY_LIMIT).saturating_add(1);
            }
            ESC_RM_ALLOC_MEMORY if pages.is_some() => {
                info.pages = pages;
                info.pin = o.new_pin();
            }
            ESC_RM_DUP_OBJECT => {
                info.pin = o.pin_of(u32_at(a, RM_DUP_SOURCE_CLIENT), u32_at(a, RM_DUP_SOURCE_OBJECT))
            }
            ESC_RM_ALLOC_CONTEXT_DMA2 => info.parent = info.client,
            ESC_RM_CONTROL => {
                // Only IMPORT_OBJECT_FROM_FD reserves a control object.
                let p = &data[self.fields.params.clone().unwrap()];
                info.parent = u32_at(p, 12);
                info.object = u32_at(p, 16);
                info.pin = o.exported(self.target());
            }
            ESC_RM_VID_HEAP_CONTROL => {
                info.object = u32_at(a, RM_VID_HEAP_MEMORY);
                if c.kind != Memory::None {
                    bytes = u64_at(a, RM_VID_HEAP_SIZE)
                }
            }
            _ => {}
        }
        o.add(c, bytes, info)
    }
    pub fn note_holds(&self, o: &mut Objects, data: &[u8], target: u32) {
        let a = &data[self.call.args()];
        if self.call.nr == ESC_RM_MAP_MEMORY && u32_at(a, RM_MAP_STATUS) == 0 {
            o.hold_file(o.pin_of(u32_at(a, RM_MAP_CLIENT), u32_at(a, RM_MAP_HMEMORY)), target);
        }
        if let Some((client, object)) = self.exported(a, data)
            && u32_at(a, RM_CONTROL_STATUS) == 0
        {
            o.export(o.pin_of(client, object), self.exporting.take(), target);
        }
    }
}

const UVM_MAP_EXTERNAL_ALLOCATION: u32 = 33;
const UVM_FREE: u32 = 34;
const UVM_ALLOC_SEMAPHORE_POOL: u32 = 68;
const UVM_CREATE_EXTERNAL_RANGE: u32 = 73;
const UVM_EXTERNAL_CLIENT: usize = 9252;
const UVM_EXTERNAL_OBJECT: usize = 9256;

/// A call on a UVM file that makes a range, has one refer to memory of the driver's, or frees one.
pub struct UvmCall {
    cmd: u32,
    file: u32,
    base: u64,
    len: u64,
    /// The memory it will refer to, held since before the call.
    memory: u64,
    /// What the driver takes for the range itself.
    own: Charge,
    freed: Option<UvmRange>,
}
impl UvmCall {
    pub fn before(o: &mut Objects, cmd: u32, file: u32, data: &[u8]) -> Result<Option<Self>, i32> {
        if !matches!(
            cmd,
            UVM_MAP_EXTERNAL_ALLOCATION | UVM_FREE | UVM_ALLOC_SEMAPHORE_POOL | UVM_CREATE_EXTERNAL_RANGE
        ) {
            return Ok(None);
        }
        let base = u64_at(data, 0);
        let len = if cmd == UVM_FREE { 0 } else { u64_at(data, 8) };
        let mut call = Self { cmd, file, base, len, memory: 0, own: Charge::default(), freed: None };
        if cmd == UVM_FREE {
            call.freed = o.uvm_take(file, base);
            return Ok(Some(call));
        }
        if !o.uvm_room() {
            return Err(-libc::ENOMEM);
        }
        if cmd == UVM_ALLOC_SEMAPHORE_POOL {
            call.own = Charge::new(Memory::System, len);
            if !o.uvm_reserve(call.own) {
                return Err(-libc::ENOMEM);
            }
        }
        if cmd == UVM_MAP_EXTERNAL_ALLOCATION {
            call.memory = o.hold_memory(u32_at(data, UVM_EXTERNAL_CLIENT), u32_at(data, UVM_EXTERNAL_OBJECT));
        }
        Ok(Some(call))
    }
    pub fn after(self, o: &mut Objects, data: &[u8], rc: i32) {
        let status_at = match self.cmd {
            UVM_MAP_EXTERNAL_ALLOCATION => 9260,
            UVM_FREE => 8,
            UVM_ALLOC_SEMAPHORE_POOL => 9240,
            _ => 16,
        };
        let worked = rc == 0 && u32_at(data, status_at) == STATUS_OK;
        match self.cmd {
            UVM_FREE => {
                if let Some(range) = self.freed {
                    o.uvm_freed(self.file, range, worked)
                }
            }
            UVM_MAP_EXTERNAL_ALLOCATION if worked => o.uvm_mapped(self.file, self.base, self.memory),
            UVM_MAP_EXTERNAL_ALLOCATION => o.release_memory(self.memory),
            _ if worked => o.uvm_created(self.file, self.base, self.len, self.own),
            _ => o.uvm_give_back(self.own),
        }
    }
}
