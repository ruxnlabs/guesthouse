//! Memory one space alone uses, made always valid on that space's own open: see
//! [`AmdBackend::make_always_valid`].

use crate::space_vm::{Origin, always_valid_key};
use crate::{AmdBackend, Bo, memory, protocol};
use guesthouse_backend::{Backend, BackendError, MemoryId, MemoryKind, SpaceId};

/// What an always-valid buffer is, to make a plain one like it when it has to move.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AlwaysValidBuffer {
    pub(crate) space: SpaceId,
    pub(crate) size: u64,
    pub(crate) alignment: u64,
    pub(crate) buffer: protocol::tiling::HostBuffer,
}

/// An always-valid buffer becomes a plain one on the first open, its content copied and
/// its mappings made again at the same addresses, before anything outside its space reaches it.
impl AmdBackend {
    /// Makes memory only `space` uses always valid on that space's own open, or as before if it can't.
    pub(crate) fn allocate_always_valid(
        &mut self,
        size: u64,
        kind: MemoryKind,
        space: SpaceId,
    ) -> Result<(MemoryId, u64), BackendError> {
        if !self.always_valid || !self.spaces.contains_key(&space) {
            return self.allocate_video_memory(size, kind);
        }
        let buffer = protocol::tiling::host_buffer(kind.0, self.device.info().details.gfx_version);
        let alignment = self.device.info().va_alignment;
        let vm = &mut self.spaces.get_mut(&space).ok_or_else(|| BackendError::new("no such space"))?.vm;
        let made = memory::create_with(
            vm.file(),
            size,
            alignment,
            buffer.domain,
            buffer.cpu_access,
            memory::CREATE_VM_ALWAYS_VALID,
        );
        let handle = match made {
            Ok(handle) => handle,
            Err(error) => {
                log::debug!("an always-valid buffer was refused ({error}), so this one is made as before");
                return self.allocate_video_memory(size, kind);
            }
        };
        if buffer.tiling_info != 0
            && let Err(error) = memory::set_tiling(vm.file(), handle, buffer.tiling_info)
        {
            memory::close(vm.file(), handle);
            return Err(BackendError::new(format!("GEM_METADATA: {error}")));
        }
        vm.adopt_own(handle);
        let id = MemoryId(self.new_id());
        self.memory.insert(id, Bo { handle: always_valid_key(handle), origin: Origin::AlwaysValid });
        self.always_valid_buffers.insert(id, AlwaysValidBuffer { space, size, alignment, buffer });
        Ok((id, size))
    }

    pub(crate) fn make_plain(&mut self, id: MemoryId, why: &str) -> Result<(), String> {
        let Some(made) = self.always_valid_buffers.get(&id).copied() else { return Ok(()) };
        let key = self.memory.get(&id).ok_or("no such memory")?.handle;
        // Work of the space's own that is still on the card may use the buffer.
        let waited = std::time::Instant::now();
        loop {
            let vm = &mut self.spaces.get_mut(&made.space).ok_or("the buffer's space has closed")?.vm;
            if vm.oldest_on_card().is_none() {
                break;
            }
            if waited.elapsed() > std::time::Duration::from_secs(2) {
                return Err(format!("an always-valid buffer couldn't move ({why}): its space stayed busy"));
            }
            std::thread::sleep(std::time::Duration::from_micros(50));
        }
        let plain = memory::create(
            &self.device,
            made.size,
            made.alignment,
            made.buffer.domain,
            made.buffer.cpu_access,
        )
        .map_err(|error| format!("GEM_CREATE: {error}"))?;
        if made.buffer.tiling_info != 0
            && let Err(error) = memory::set_tiling(&self.device, plain, made.buffer.tiling_info)
        {
            memory::close(&self.device, plain);
            return Err(format!("GEM_METADATA: {error}"));
        }
        let from = Bo { handle: key, origin: Origin::AlwaysValid };
        let to = Bo { handle: plain, origin: Origin::Made };
        if self.dma_form().is_none() {
            memory::close(&self.device, plain);
            return Err("an always-valid buffer can't move without the DMA engine".into());
        }
        if let Err(reason) = self.move_with_dma(made.space, from, to, made.size) {
            memory::close(&self.device, plain);
            return Err(format!("moving an always-valid buffer ({why}): {reason}"));
        }
        let vm = &mut self.spaces.get_mut(&made.space).ok_or("the buffer's space has closed")?.vm;
        for (address, offset, length, flags) in vm.own_mappings(key) {
            vm.unmap(address).map_err(|error| format!("GEM_VA unmap: {error}"))?;
            vm.map(&self.device, plain, Origin::Made, None, address, offset, length, flags)
                .map_err(|error| format!("GEM_VA map: {error}"))?;
        }
        vm.close_own(key);
        self.memory.insert(id, to);
        self.always_valid_buffers.remove(&id);
        log::debug!(
            "an always-valid buffer of {:#x} bytes in space {} made plain, as it was {why}",
            made.size,
            made.space.0
        );
        Ok(())
    }
}
