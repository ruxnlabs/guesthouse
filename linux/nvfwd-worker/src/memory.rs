// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a guest's allocations take of its share of the card's and the PC's memory. The driver keeps memory
//! for as long as anything refers to it, whichever handle it was made with, and so does a charge: for each
//! handle, file, UVM range and picture that has it.
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Memory {
    #[default]
    None,
    Video,
    System,
}
/// A reservation made before a call.
#[derive(Clone, Copy, Default, Debug)]
pub struct Charge {
    pub kind: Memory,
    pub bytes: u64,
    /// The memory a duplicate or an import will have too, held since before the call, or 0.
    pub shared: u64,
}
impl Charge {
    pub fn new(kind: Memory, bytes: u64) -> Self {
        Self { kind, bytes, shared: 0 }
    }
}

struct Live {
    kind: Memory,
    bytes: u64,
    holders: u32,
}
pub struct Book {
    limits: [u64; 3],
    used: [u128; 3],
    live: HashMap<u64, Live>,
    last: u64,
}
impl Book {
    pub fn new(vram: u64, sysmem: u64) -> Self {
        Self { limits: [0, vram, sysmem], used: [0; 3], live: HashMap::new(), last: 0 }
    }
    pub fn used(&self, kind: Memory) -> u128 {
        self.used[kind as usize]
    }
    pub fn over(&self, kind: Memory) -> bool {
        self.used(kind) > u128::from(self.limits[kind as usize])
    }
    pub fn reserve(&mut self, c: Charge) -> bool {
        let k = c.kind as usize;
        let next = self.used[k].saturating_add(c.bytes.into());
        let fits = next <= self.limits[k].into();
        if fits {
            self.used[k] = next
        }
        fits
    }
    pub fn give_back(&mut self, c: Charge) {
        self.used[c.kind as usize] -= u128::from(c.bytes);
        self.release(c.shared);
    }
    /// The call worked: what the one handle there is now holds. `actual` can be more than was reserved.
    pub fn settle(&mut self, c: Charge, actual: u64) -> u64 {
        if c.kind == Memory::None {
            return c.shared;
        }
        self.give_back(c);
        self.used[c.kind as usize] = self.used(c.kind).saturating_add(actual.into());
        self.last += 1;
        self.live.insert(self.last, Live { kind: c.kind, bytes: actual, holders: 1 });
        self.last
    }
    /// Another holder of the same memory. 0 is memory nothing is charged for.
    pub fn hold(&mut self, id: u64) -> u64 {
        let Some(live) = self.live.get_mut(&id) else { return 0 };
        live.holders += 1;
        id
    }
    pub fn release(&mut self, id: u64) {
        let Some(live) = self.live.get_mut(&id) else { return };
        live.holders -= 1;
        if live.holders == 0 {
            self.used[live.kind as usize] -= u128::from(live.bytes);
            self.live.remove(&id);
        }
    }
}

/// An address range of UVM's with memory of the driver's in it, which it refers to until the range is freed.
pub struct UvmRange {
    base: u64,
    len: u64,
    held: Vec<u64>,
}
/// By UVM file.
#[derive(Default)]
pub struct UvmRanges {
    files: HashMap<u32, BTreeMap<u64, UvmRange>>,
    /// Ranges, and what they hold.
    pub count: usize,
}
impl UvmRanges {
    pub fn created(&mut self, file: u32, base: u64, len: u64, held: Vec<u64>, book: &mut Book) {
        self.put(file, UvmRange { base, len, held }, book)
    }
    /// Takes over one hold of `memory`.
    pub fn mapped(&mut self, file: u32, at: u64, memory: u64, book: &mut Book) {
        let ranges = self.files.entry(file).or_default();
        let range = ranges.range_mut(..=at).next_back().map(|(_, r)| r).filter(|r| at - r.base < r.len);
        match range {
            Some(range) if range.held.contains(&memory) => book.release(memory),
            Some(range) => {
                range.held.push(memory);
                self.count += 1
            }
            // Its range is being freed by another call right now, or isn't one of these. Then it's held
            // until the file closes, under an address that can't be freed.
            None => self.put(file, UvmRange { base: u64::MAX, len: 0, held: vec![memory] }, book),
        }
    }
    /// Before the driver is asked to free it, as another call can use the addresses as soon as it has.
    pub fn take(&mut self, file: u32, base: u64) -> Option<UvmRange> {
        let ranges = self.files.get_mut(&file)?;
        if base == u64::MAX {
            return None; // what has no range of its own, see mapped()
        }
        let range = ranges.remove(&base)?;
        self.count -= 1 + range.held.len();
        Some(range)
    }
    pub fn put(&mut self, file: u32, range: UvmRange, book: &mut Book) {
        self.count += 1 + range.held.len();
        if let Some(old) = self.files.entry(file).or_default().get_mut(&range.base) {
            self.count -= 1;
            old.len = old.len.max(range.len);
            for memory in range.held {
                if old.held.contains(&memory) {
                    self.count -= 1;
                    book.release(memory)
                } else {
                    old.held.push(memory)
                }
            }
            return;
        }
        self.files.get_mut(&file).unwrap().insert(range.base, range);
    }
    pub fn freed(range: UvmRange, book: &mut Book) {
        for memory in range.held {
            book.release(memory)
        }
    }
    pub fn closed(&mut self, file: u32, book: &mut Book) {
        for (_, range) in self.files.remove(&file).unwrap_or_default() {
            self.count -= 1 + range.held.len();
            Self::freed(range, book)
        }
    }
}
