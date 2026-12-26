// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live RM handles and pin lifetimes. Page mappings belong to the
//! allocation, while pin ids can outlive it through a duplicate or file.
pub use crate::memory::{Charge, Memory};
use crate::{
    memory::{Book, UvmRange, UvmRanges},
    runs::Pinned,
    tables::*,
};
use std::collections::{HashMap, HashSet};

pub const DEFAULT_MAX_VRAM: u64 = 8 << 30;
pub const DEFAULT_MAX_SYSMEM: u64 = 8 << 30;
pub const DEFAULT_MAX_OBJECTS: u32 = 65_536;

#[derive(Default)]
pub struct Committed {
    pub pin: u32,
    pub over_limit: bool,
}
#[derive(Default)]
pub struct Info {
    pub client: u32,
    pub parent: u32,
    pub object: u32,
    pub file: u32,
    pub local: bool,
    pub pin: u32,
    pub pages: Option<Pinned>,
}
type Key = (u32, u32);
struct Entry {
    info: Info,
    /// Which of all that ever had this handle.
    serial: u64,
    memory: u64,
    parent: Option<Key>,
    children: HashSet<Key>,
}
#[derive(Default)]
struct Pin {
    objects: u32,
    files: HashSet<u32>,
    sticky: bool,
}
impl Pin {
    fn held(&self) -> bool {
        self.sticky || self.objects != 0 || !self.files.is_empty()
    }
}
struct Export {
    pin: u32,
    memory: u64,
}
pub struct Objects {
    entries: HashMap<Key, Entry>,
    count: u32,
    max: u32,
    serial: u64,
    book: Book,
    pins: HashMap<u32, Pin>,
    exports: HashMap<u32, Export>,
    uvm: UvmRanges,
    /// What the viewer's pictures are in, by the kind of picture and its place.
    shown: HashMap<(bool, usize), u64>,
    next: u64,
    pub released: u64,
}
impl Objects {
    pub fn new(max: u32, vram: u64, sysmem: u64) -> Self {
        Self {
            entries: HashMap::new(),
            count: 0,
            max,
            serial: 0,
            book: Book::new(vram, sysmem),
            pins: HashMap::new(),
            exports: HashMap::new(),
            uvm: UvmRanges::default(),
            shown: HashMap::new(),
            next: 1,
            released: 0,
        }
    }
    pub fn count(&self) -> u32 {
        self.count
    }
    pub fn bytes(&self, kind: Memory) -> u128 {
        self.book.used(kind)
    }
    pub fn has(&self, client: u32, object: u32) -> bool {
        self.entries.contains_key(&(client, object))
    }
    pub fn has_client(&self, client: u32) -> bool {
        self.has(client, client)
    }
    pub fn local(&self, client: u32, object: u32) -> bool {
        self.entries.get(&(client, object)).is_some_and(|e| e.info.local)
    }
    pub fn claim(&mut self, c: Charge) -> bool {
        if self.count >= self.max || !self.book.reserve(c) {
            return false;
        }
        self.count += 1;
        true
    }
    pub fn unclaim(&mut self, c: Charge) {
        self.count -= 1;
        self.book.give_back(c);
    }
    // A successful driver call consumes a previously reserved object.
    // Keep even an over-limit allocation charged at its full size until
    // free. This preserves the live handle and blocks further claims.
    pub fn add(&mut self, claim: Charge, actual: u64, mut info: Info) -> Committed {
        let key = (info.client, info.object);
        self.remove(key.0, key.1);
        let memory = self.book.settle(claim, actual);
        let over_limit = claim.kind != Memory::None && self.book.over(claim.kind);
        self.serial += 1;
        let parent = [(info.client, info.parent), (info.client, info.client)]
            .into_iter()
            .find(|p| self.entries.contains_key(p));
        if let Some(p) = parent {
            self.entries.get_mut(&p).unwrap().children.insert(key);
        }
        if let Some(pin) = self.pins.get_mut(&info.pin) {
            pin.objects += 1
        } else {
            info.pin = 0
        }
        let pin = info.pin;
        self.entries
            .insert(key, Entry { info, serial: self.serial, memory, parent, children: HashSet::new() });
        Committed { pin, over_limit }
    }
    pub fn add_local(&mut self, mut info: Info) -> u32 {
        if !self.has_client(info.client) {
            return STATUS_INVALID_CLIENT;
        }
        if self.has(info.client, info.object) {
            return STATUS_DUPLICATE_HANDLE;
        }
        if !self.claim(Charge::default()) {
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        info.local = true;
        self.add(Charge::default(), 0, info);
        STATUS_OK
    }
    pub fn remove(&mut self, client: u32, object: u32) {
        // No recursion on a guest-controlled tree depth.
        let mut pending = vec![(client, object)];
        while let Some(key) = pending.pop() {
            let Some(entry) = self.entries.remove(&key) else { continue };
            if let Some(p) = entry.parent.and_then(|k| self.entries.get_mut(&k)) {
                p.children.remove(&key);
            }
            pending.extend(entry.children);
            self.count -= 1;
            self.book.release(entry.memory);
            if let Some(pin) = self.pins.get_mut(&entry.info.pin) {
                pin.objects -= 1;
                if !pin.held() {
                    self.pins.remove(&entry.info.pin);
                    self.released += 1;
                }
            }
            // Dropping entry.info.pages unmaps the VA and refunds its run budget.
        }
    }
    pub fn file_closed(&mut self, id: u32) {
        let clients: Vec<_> = self
            .entries
            .values()
            .filter(|e| e.info.file == id && e.info.client == e.info.object)
            .map(|e| e.info.client)
            .collect();
        for client in clients {
            self.remove(client, client)
        }
        if let Some(export) = self.exports.remove(&id) {
            self.book.release(export.memory)
        }
        self.uvm.closed(id, &mut self.book);
        let before = self.pins.len();
        self.pins.retain(|_, p| {
            p.files.remove(&id);
            p.held()
        });
        self.released += (before - self.pins.len()) as u64;
    }
    pub fn new_pin(&mut self) -> u32 {
        // Zero always answers held. Never reuse an exhausted id, nor keep more of them than there can be
        // objects: a file can hold any number whose objects are long gone.
        if self.pins.len() >= self.max as usize {
            return 0;
        }
        let Ok(id) = u32::try_from(self.next) else { return 0 };
        self.next += 1;
        self.pins.insert(id, Pin::default());
        id
    }
    pub fn pin_of(&self, client: u32, object: u32) -> u32 {
        self.entries.get(&(client, object)).map_or(0, |e| e.info.pin)
    }
    pub fn held(&self, id: u64) -> bool {
        id == 0 || id >= self.next || self.pins.contains_key(&(id as u32))
    }
    pub fn hold_file(&mut self, pin: u32, file: u32) {
        if let Some(p) = self.pins.get_mut(&pin) {
            p.files.insert(file);
        }
    }
    /// Takes over the hold of `memory`.
    pub fn export(&mut self, pin: u32, memory: u64, file: u32) {
        self.hold_file(pin, file);
        let pin = if self.pins.contains_key(&pin) { pin } else { 0 };
        if let Some(old) = self.exports.insert(file, Export { pin, memory }) {
            self.book.release(old.memory)
        }
    }
    pub fn exported(&self, file: u32) -> u32 {
        self.exports.get(&file).map_or(0, |e| e.pin)
    }
    /// Another hold of an object's memory, for as long as it takes to know who will have it.
    pub fn hold_memory(&mut self, client: u32, object: u32) -> u64 {
        let id = self.entries.get(&(client, object)).map_or(0, |e| e.memory);
        self.book.hold(id)
    }
    pub fn hold_exported(&mut self, file: u32) -> u64 {
        let id = self.exports.get(&file).map_or(0, |e| e.memory);
        self.book.hold(id)
    }
    pub fn release_memory(&mut self, id: u64) {
        self.book.release(id)
    }
    /// Which object has this handle now, for a call that frees it: another can have it by the time the
    /// driver answers.
    pub fn serial(&self, client: u32, object: u32) -> u64 {
        self.entries.get(&(client, object)).map_or(0, |e| e.serial)
    }
    pub fn remove_serial(&mut self, client: u32, object: u32, serial: u64) {
        if self.serial(client, object) == serial {
            self.remove(client, object)
        }
    }
    /// A picture of the viewer's is in this memory now, and no longer in what it was in.
    pub fn show(&mut self, place: (bool, usize), memory: u64) {
        if let Some(old) = self.shown.insert(place, memory) {
            self.book.release(old)
        }
    }
    /// The viewer lets go of every picture of the ring when the guest starts a new one.
    pub fn ring_gone(&mut self) {
        for id in 0..guesthouse_gpu_worker_proto::nvfwd::NVFWD_SHOW_SLOTS {
            self.show((false, id), 0)
        }
    }
    pub fn uvm_room(&self) -> bool {
        self.uvm.count < self.max as usize
    }
    pub fn uvm_reserve(&mut self, c: Charge) -> bool {
        self.book.reserve(c)
    }
    pub fn uvm_give_back(&mut self, c: Charge) {
        self.book.give_back(c)
    }
    pub fn uvm_created(&mut self, file: u32, base: u64, len: u64, own: Charge) {
        let held = Some(self.book.settle(own, own.bytes)).filter(|id| *id != 0).into_iter().collect();
        self.uvm.created(file, base, len, held, &mut self.book)
    }
    pub fn uvm_mapped(&mut self, file: u32, at: u64, memory: u64) {
        if memory != 0 {
            self.uvm.mapped(file, at, memory, &mut self.book)
        }
    }
    pub fn uvm_take(&mut self, file: u32, base: u64) -> Option<UvmRange> {
        self.uvm.take(file, base)
    }
    pub fn uvm_freed(&mut self, file: u32, range: UvmRange, worked: bool) {
        if worked {
            UvmRanges::freed(range, &mut self.book)
        } else {
            self.uvm.put(file, range, &mut self.book)
        }
    }
    pub fn stick(&mut self, pin: u32) {
        if let Some(p) = self.pins.get_mut(&pin) {
            p.sticky = true;
            p.files.clear()
        }
    }
}
