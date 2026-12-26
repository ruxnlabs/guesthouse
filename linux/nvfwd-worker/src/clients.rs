// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! All RM handles share the worker's process identity. Validate the main
//! and secondary clients against this VM's live root objects.
use crate::{
    objects::Objects,
    proto::*,
    rmargs::{Call, Fields},
    tables::*,
};

fn extra(o: &Objects, p: &[u8], at: usize) -> bool {
    at + 4 > p.len() || u32_at(p, at) == 0 || o.has_client(u32_at(p, at))
}
pub fn uvm_known(o: &Objects, cmd: u32, data: &[u8]) -> bool {
    match cmd {
        25 | 27 => extra(o, data, 20),
        28 => extra(o, data, 0),
        33 => extra(o, data, 9252),
        37 => extra(o, data, 28),
        _ => true,
    }
}
pub fn known(o: &Objects, call: Call, fields: &Fields, data: &[u8]) -> bool {
    let a = &data[call.args()];
    if call.nr == ESC_RM_IDLE_CHANNELS {
        if !extra(o, a, 0) {
            return false;
        }
        let list = fields.list.iter().find(|f| f.at == call.at + RM_IDLE_CLIENTS).and_then(|f| f.target);
        return list.is_none_or(|start| {
            (0..u32_at(a, RM_IDLE_COUNT) as usize).all(|i| o.has_client(u32_at(data, start + 4 * i)))
        });
    }
    if !matches!(
        call.nr,
        ESC_RM_FREE
            | ESC_RM_CONTROL
            | ESC_RM_ALLOC
            | ESC_RM_ALLOC_MEMORY
            | ESC_RM_DUP_OBJECT
            | ESC_RM_SHARE
            | ESC_RM_VID_HEAP_CONTROL
            | ESC_RM_MAP_MEMORY
            | ESC_RM_UNMAP_MEMORY
            | ESC_RM_ALLOC_CONTEXT_DMA2
            | ESC_RM_MAP_MEMORY_DMA
            | 0x58
            | 0x59
            | 0x5e
            | ESC_ALLOC_OS_EVENT
            | ESC_FREE_OS_EVENT
    ) {
        return true;
    }
    if a.len() < 4 {
        return false;
    }
    if call.nr == ESC_RM_ALLOC && matches!(u32_at(a, RM_ALLOC_CLASS), 0 | CLASS_ROOT_CLIENT) {
        return true;
    }
    if !o.has_client(u32_at(a, 0)) {
        return false;
    }
    if call.nr == ESC_RM_DUP_OBJECT {
        return a.len() >= RM_DUP_BYTES && o.has_client(u32_at(a, RM_DUP_SOURCE_CLIENT));
    }
    let Some(p) = fields.params.clone().map(|r| &data[r]) else { return true };
    match call.nr {
        ESC_RM_ALLOC => match u32_at(a, RM_ALLOC_CLASS) {
            CLASS_DEVICE => extra(o, p, 4) && extra(o, p, 8),
            0x83de => extra(o, p, 4),
            CLASS_EVENT | CLASS_OS_EVENT | 0xcb33 => extra(o, p, 0),
            _ => true,
        },
        ESC_RM_CONTROL if u32_at(a, RM_CONTROL_CMD) == 0x20801208 => extra(o, p, 0),
        _ => true,
    }
}
