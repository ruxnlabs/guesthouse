// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! First-fit BAR 4 allocation and the exact records needed to undo a map.
use crate::{proto::uvm_part_start, runs::PAGE};
use std::collections::BTreeMap;

pub const MAX_RANGES: usize = 8192;
pub const DEFAULT_MAX_MAPS: u32 = 7168;
pub const DEFAULT_MAX_UVM: u64 = 32 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Map {
    pub offset: u64,
    pub len: u64,
    pub address: Option<u64>,
}

pub struct Maps {
    // start -> exclusive end, for the driver's files and for UVM: see uvm_part_start
    free: [BTreeMap<u64, u64>; 2],
    live: BTreeMap<u64, Map>,
    max: usize,
    uvm_left: u64,
}

impl Maps {
    pub fn new(size: u64, max: u32, max_uvm: u64) -> Self {
        Self {
            free: [(0, uvm_part_start(size)), (uvm_part_start(size), size)].map(|(start, end)| {
                if start < end { BTreeMap::from([(start, end)]) } else { BTreeMap::new() }
            }),
            live: BTreeMap::new(),
            max: (max as usize).min(MAX_RANGES - 1),
            uvm_left: max_uvm,
        }
    }
    pub fn count(&self) -> usize {
        self.live.len()
    }
    pub fn first(&self) -> Option<Map> {
        self.live.first_key_value().map(|(_, m)| *m)
    }
    pub fn matches(&self, want: Map) -> bool {
        self.live.get(&want.offset) == Some(&want)
    }
    pub fn claim(&mut self, len: u64, address: Option<u64>) -> Option<Map> {
        if self.live.len() >= self.max
            || len == 0
            || !len.is_multiple_of(PAGE)
            || (address.is_some() && self.uvm_left < len)
        {
            return None;
        }
        let align = if len >= 2 << 20 { 2 << 20 } else { PAGE };
        let free = &mut self.free[usize::from(address.is_some())];
        let (start, end, offset) = free.iter().find_map(|(&start, &end)| {
            let offset = start.checked_next_multiple_of(align)?;
            (offset.checked_add(len)? <= end).then_some((start, end, offset))
        })?;
        free.remove(&start);
        if start < offset {
            free.insert(start, offset);
        }
        if offset + len < end {
            free.insert(offset + len, end);
        }
        if address.is_some() {
            self.uvm_left -= len
        }
        let entry = Map { offset, len, address };
        self.live.insert(offset, entry);
        Some(entry)
    }
    pub fn release(&mut self, m: Map) {
        assert!(self.matches(m));
        self.live.remove(&m.offset);
        if m.address.is_some() {
            self.uvm_left += m.len
        }
        let free = &mut self.free[usize::from(m.address.is_some())];
        let mut start = m.offset;
        let mut end = start + m.len;
        if let Some((&left, &to)) = free.range(..start).next_back()
            && to == start
        {
            free.remove(&left);
            start = left;
        }
        if let Some(right) = free.remove(&end) {
            end = right;
        }
        free.insert(start, end);
    }
}
