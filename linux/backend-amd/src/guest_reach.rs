//! What a guest's commands reach, read where they lie in its pages, so work that would fault is
//! held back before it reaches the card.

use crate::Bo;
use crate::guest_dma::{self, Reach};
use crate::space_vm::{Origin, SpaceVm};
use crate::submit::Ib;
use guesthouse_backend::MemoryId;
use std::collections::HashMap;

/// Where in this process a command buffer lies, if it lies in guest pages, which the CPU reads
/// where they are. A guest writes its commands with its CPU, so that is where they are.
fn guest_command_bytes(memory: &HashMap<MemoryId, Bo>, space: &SpaceVm, ib: &Ib) -> Option<*const u8> {
    let (buffer, offset) = space.locate(ib.address)?;
    let bo = memory.values().find(|bo| bo.handle == buffer)?;
    let Origin::HostPages { address, size, .. } = bo.origin else {
        return None;
    };
    if offset.checked_add(u64::from(ib.bytes))? > size {
        return None;
    }
    Some((address + offset) as *const u8)
}

/// A command buffer's dwords, if it lies in guest pages.
fn guest_commands(memory: &HashMap<MemoryId, Bo>, space: &SpaceVm, ib: &Ib) -> Option<Vec<u32>> {
    let at = guest_command_bytes(memory, space, ib)?;
    let mut commands = vec![0u32; ib.bytes as usize / size_of::<u32>()];
    // SAFETY: the pages are mapped in this process for the buffer's bytes while it lives, and the
    // read ends inside them. The guest can write them meanwhile, which a copy of bytes takes as it
    // finds them.
    unsafe {
        std::ptr::copy_nonoverlapping(
            at,
            commands.as_mut_ptr().cast::<u8>(),
            size_of_val(commands.as_slice()),
        )
    };
    Some(commands)
}

/// The first run of bytes a guest's DMA commands name that isn't mapped in its space. The card
/// would fault there.
pub(crate) fn unmapped_dma_reach(
    memory: &HashMap<MemoryId, Bo>,
    space: &SpaceVm,
    ibs: &[Ib],
) -> Option<Reach> {
    let commands = ibs.iter().filter_map(|ib| guest_commands(memory, space, ib));
    let mut named = commands.flat_map(|commands| guest_dma::reaches(&commands));
    named.find(|reach| !space.covers(reach.address, reach.bytes))
}
