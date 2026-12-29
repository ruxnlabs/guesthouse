//! VM-private buffers (`vm_id = space.vm`): lazy promotion to shared buffers (`vm_id = 0`) at
//! cross-VM and export boundaries, and in-space GPU copies.
//!
//! Linux `xe` locks and validates every external (`vm_id = 0`) BO on `vm->extobj.list` on every
//! `DRM_IOCTL_XE_EXEC`. A buffer created with `vm_id = space.vm` shares the VM's reservation lock
//! instead, so submissions avoid per-BO locking. Because `xe` refuses to bind such a buffer in any
//! other VM or export it as a PRIME fd, [`CardWork::make_shared`] promotes it before another space
//! maps it, before a long-running ring VM is created, or before `export_buffer`.

use super::CardWork;
use super::blits::COPY_PATIENCE;
use super::moves::{MOVE_PIECE, copy_instructions};
use crate::xe::abi::{self, BindOp, Keying};
use crate::xe::batch;
use crate::xe::plan::{self, Backing, BufferUse, Point, pat};
use crate::xe_query::Engine;
use guesthouse_backend::{BackendError, GPU_RANGES, MemoryId, SpaceId};

/// Scratch GPU virtual addresses in the hole between `GPU_RANGES[0]` and `GPU_RANGES[1]`, used for
/// temporary in-space promotion and first-lock copies.
const PROMOTE_BATCH_ADDR: u64 = 0x1_0000_0000;
const PROMOTE_BATCH_BYTES: u64 = 0x1000;
const PROMOTE_SOURCE_ADDR: u64 = 0x1_1000_0000;
const PROMOTE_TARGET_ADDR: u64 = 0x1_2000_0000;

const _: () = {
    assert!(GPU_RANGES[0].end <= PROMOTE_BATCH_ADDR);
    assert!(PROMOTE_BATCH_ADDR + PROMOTE_BATCH_BYTES <= PROMOTE_SOURCE_ADDR);
    assert!(PROMOTE_SOURCE_ADDR + MOVE_PIECE <= PROMOTE_TARGET_ADDR);
    assert!(PROMOTE_TARGET_ADDR + MOVE_PIECE <= GPU_RANGES[1].start);
};

const PROMOTE_WINDOWS: [(u64, u64); 3] = [
    (PROMOTE_BATCH_ADDR, PROMOTE_BATCH_BYTES),
    (PROMOTE_SOURCE_ADDR, MOVE_PIECE),
    (PROMOTE_TARGET_ADDR, MOVE_PIECE),
];

fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_end: u64) -> bool {
    let a_end = a_start.saturating_add(a_len);
    a_start < b_end && b_start < a_end
}

fn window_clear(space: &super::spaces::Space) -> bool {
    for &(addr, len) in &PROMOTE_WINDOWS {
        if space.ranges.iter().any(|range| ranges_overlap(addr, len, range.start, range.end)) {
            return false;
        }
        if space.overlaps(addr, len) {
            return false;
        }
    }
    true
}

impl CardWork {
    /// Whether this card can copy a buffer inside its owning VM using the copy engine.
    pub(super) fn can_copy_in_space(&self) -> bool {
        self.moves.copy_method().is_some() && plan::engine(&self.engines, Engine::COPY, 0).is_some()
    }

    /// Waits for all in-flight ordinary runs in `space` (on live and closing queues) and any
    /// queued VM binds to finish.
    pub(super) fn drain_space(&mut self, space: SpaceId) -> Result<(), BackendError> {
        let mut waits: Vec<(u32, u64)> = Vec::new();
        for queue in self.queues.values() {
            if queue.space != space {
                continue;
            }
            let Some((_, done)) = queue.ordinary else { continue };
            if let Some(point) =
                queue.in_flight.iter().filter(|run| run.point != 0).map(|run| run.point).max()
            {
                waits.push((done, point));
            }
        }
        for closing in &self.closing {
            if closing.space == space && closing.point != 0 {
                waits.push((closing.done, closing.point));
            }
        }
        if let Some(held) = self.spaces.get(&space)
            && !held.gone
            && held.bind_point > 0
        {
            waits.push((held.binds, held.bind_point));
        }
        for (timeline, point) in waits {
            match self.xe.point_reached(timeline, point, COPY_PATIENCE) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(BackendError::new(format!(
                        "space {space:?} stayed busy waiting for timeline point {point}"
                    )));
                }
                Err(error) => {
                    return Err(BackendError::new(format!(
                        "waiting for space {space:?} timeline point {point}: {error}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Copies `size` bytes from `from` to `to` using a temporary copy-engine queue in `space_id`'s
    /// VM, mapping chunks into the reserved non-guest windows between `GPU_RANGES[0]` and
    /// `GPU_RANGES[1]`.
    pub(super) fn copy_in_space(
        &mut self,
        space_id: SpaceId,
        from: Backing,
        to: Backing,
        size: u64,
    ) -> Result<(), BackendError> {
        if size == 0 {
            return Ok(());
        }
        let copy =
            self.moves.copy_method().ok_or_else(|| BackendError::new("copy engine moves are unavailable"))?;
        let engine = plan::engine(&self.engines, Engine::COPY, 0)
            .ok_or_else(|| BackendError::new("the card lists no copy engine"))?;
        let (vm, binds) = {
            let space = self
                .spaces
                .get(&space_id)
                .ok_or_else(|| BackendError::new("the buffer's owning address space is closed"))?;
            if space.gone || space.failed {
                return Err(BackendError::new("the buffer's owning address space is unusable"));
            }
            if !window_clear(space) {
                return Err(BackendError::new("the in-space copy window is occupied"));
            }
            (space.vm, space.binds)
        };

        let batch_req = self.placements.buffer_in(PROMOTE_BATCH_BYTES, BufferUse::HostFilled, 0);
        let batch_handle = self
            .xe
            .create_buffer(&batch_req)
            .map_err(|error| BackendError::new(format!("xe made no in-space copy batch: {error}")))?;
        let mut batch_map = match self.xe.map_buffer(batch_handle, batch_req.size) {
            Ok(map) => map,
            Err(error) => {
                let _ = self.xe.close_buffer(batch_handle);
                return Err(BackendError::new(format!("mapping in-space copy batch: {error}")));
            }
        };
        let done = match self.xe.create_syncobj() {
            Ok(done) => done,
            Err(error) => {
                drop(batch_map);
                let _ = self.xe.close_buffer(batch_handle);
                return Err(BackendError::new(format!("xe made no timeline for in-space copy: {error}")));
            }
        };
        let queue = match self.xe.create_queue(vm, engine, Keying::BindingIndex) {
            Ok(queue) => queue,
            Err(error) => {
                let _ = self.xe.destroy_syncobj(done);
                drop(batch_map);
                let _ = self.xe.close_buffer(batch_handle);
                return Err(BackendError::new(format!("xe made no copy queue in owning VM: {error}")));
            }
        };

        let batch_op = BindOp {
            op: abi::BIND_MAP,
            buffer: batch_handle,
            offset_or_host_address: 0,
            length: batch_req.size,
            address: PROMOTE_BATCH_ADDR,
            pat_index: pat::for_buffer(batch_req.cpu_caching, BufferUse::HostFilled),
        };
        let mut batch_bound = false;
        let mut src_bound: Option<u64> = None;
        let mut dst_bound: Option<u64> = None;
        let mut timed_out = false;
        let mocs = self.copy_mocs();

        let result = (|| -> Result<(), BackendError> {
            self.bind_in_vm(space_id, &batch_op)
                .map_err(|error| BackendError::new(format!("binding in-space copy batch: {error}")))?;
            batch_bound = true;

            let mut offset = 0u64;
            let mut point = 0u64;
            while offset < size {
                let length = (size - offset).min(MOVE_PIECE);
                let mut words =
                    copy_instructions(copy, (PROMOTE_SOURCE_ADDR, PROMOTE_TARGET_ADDR), length, mocs)?;
                words.push(batch::BATCH_END);
                if !batch_map.write(0, &batch::bytes(&words)) {
                    return Err(BackendError::new("the in-space copy batch does not fit its page"));
                }
                let src_op = bind_window(from, PROMOTE_SOURCE_ADDR, offset, length)?;
                let dst_op = bind_window(to, PROMOTE_TARGET_ADDR, offset, length)?;
                self.bind_in_vm(space_id, &src_op)
                    .map_err(|error| BackendError::new(format!("binding in-space copy source: {error}")))?;
                src_bound = Some(length);
                self.bind_in_vm(space_id, &dst_op)
                    .map_err(|error| BackendError::new(format!("binding in-space copy target: {error}")))?;
                dst_bound = Some(length);

                let last_bind = self
                    .spaces
                    .get(&space_id)
                    .filter(|held| held.bind_point > 0)
                    .map(|held| Point { timeline: binds, point: held.bind_point });
                point += 1;
                let syncs = plan::exec_syncs(last_bind, None, Point { timeline: done, point });
                self.xe
                    .exec(queue, PROMOTE_BATCH_ADDR, &syncs)
                    .map_err(|error| BackendError::new(format!("xe refused in-space copy: {error}")))?;
                match self.xe.point_reached(done, point, COPY_PATIENCE) {
                    Ok(true) => {}
                    Ok(false) => {
                        timed_out = true;
                        self.moves.mark_stuck();
                        log::warn!("intel work: an in-space copy never finished, leaving its window mapped");
                        return Err(BackendError::new(format!(
                            "an in-space copy had not finished after {COPY_PATIENCE:?}"
                        )));
                    }
                    Err(error) => {
                        timed_out = true;
                        self.moves.mark_stuck();
                        log::warn!(
                            "intel work: waiting for an in-space copy failed ({error}), leaving its window mapped"
                        );
                        return Err(BackendError::new(format!("waiting for in-space copy: {error}")));
                    }
                }
                match self.xe.queue_banned(queue) {
                    Ok(false) => {}
                    Ok(true) => {
                        return Err(BackendError::new("xe banned the in-space copy queue"));
                    }
                    Err(error) => {
                        return Err(BackendError::new(format!(
                            "asking whether xe banned the in-space copy queue: {error}"
                        )));
                    }
                }
                let _ = self.bind_in_vm(space_id, &unbind_window(PROMOTE_SOURCE_ADDR, length));
                src_bound = None;
                let _ = self.bind_in_vm(space_id, &unbind_window(PROMOTE_TARGET_ADDR, length));
                dst_bound = None;
                offset += length;
            }
            Ok(())
        })();

        if !timed_out {
            if let Some(length) = src_bound {
                let _ = self.bind_in_vm(space_id, &unbind_window(PROMOTE_SOURCE_ADDR, length));
            }
            if let Some(length) = dst_bound {
                let _ = self.bind_in_vm(space_id, &unbind_window(PROMOTE_TARGET_ADDR, length));
            }
            if batch_bound {
                let _ = self.bind_in_vm(space_id, &unbind_window(PROMOTE_BATCH_ADDR, batch_req.size));
            }
            if let Some(held) = self.spaces.get(&space_id)
                && !held.gone
                && held.bind_point > 0
            {
                let _ = self.xe.point_reached(binds, held.bind_point, COPY_PATIENCE);
            }
            if let Err(error) = self.xe.destroy_queue(queue) {
                log::warn!("intel work: destroying temporary in-space copy queue failed: {error}");
            }
            if let Err(error) = self.xe.destroy_syncobj(done) {
                log::warn!("intel work: destroying temporary in-space copy timeline failed: {error}");
            }
            drop(batch_map);
            if let Err(error) = self.xe.close_buffer(batch_handle) {
                log::warn!("intel work: closing temporary in-space copy batch failed: {error}");
            }
        }
        result
    }

    fn copy_handle_by_cpu(
        &mut self,
        old_handle: u32,
        new_handle: u32,
        size: u64,
    ) -> Result<(), BackendError> {
        let from = self
            .xe
            .map_buffer(old_handle, size)
            .map_err(|error| BackendError::new(format!("mapping VM-private buffer for CPU copy: {error}")))?;
        let mut to = self
            .xe
            .map_buffer(new_handle, size)
            .map_err(|error| BackendError::new(format!("mapping shared buffer for CPU copy: {error}")))?;
        const STEP: usize = 1 << 20;
        let mut step = vec![0u8; STEP.min(size as usize)];
        let mut done = 0u64;
        while done < size {
            let length = step.len().min((size - done) as usize);
            let chunk = &mut step[..length];
            if !from.read(done, chunk) {
                return Err(BackendError::new("VM-private buffer is smaller than its size"));
            }
            if !to.write(done, chunk) {
                return Err(BackendError::new("shared buffer is smaller than its size"));
            }
            done += length as u64;
        }
        Ok(())
    }

    /// Promotes a VM-private buffer (`vm_id = space.vm`) to a shared buffer (`vm_id = 0`), copying
    /// contents only when CPU or GPU activity may have written non-zero data, and rebinding all
    /// mappings in place inside the owning VM.
    pub(super) fn make_shared(&mut self, memory: MemoryId, why: &str) -> Result<(), BackendError> {
        let (owner_space, old_backing, touched_by_cpu, mapped_since_run) = {
            let block = self.blocks.get(&memory).ok_or_else(|| BackendError::new("this memory is gone"))?;
            let Some(owner) = block.owner else { return Ok(()) };
            (owner, block.backing, block.touched_by_cpu, block.mapped_since_run)
        };
        let Backing::Buffer { handle: old_handle, size, page, usage, .. } = old_backing else {
            return Ok(());
        };
        let needs_copy = touched_by_cpu
            || match mapped_since_run {
                None => false,
                Some(since) => self.spaces.get(&owner_space).is_none_or(|space| {
                    space.gone || space.failed || space.ring.is_some() || space.runs_sent != since
                }),
            };
        let mappings: Vec<(u64, BindOp)> = self
            .spaces
            .get(&owner_space)
            .map(|space| {
                space
                    .mappings
                    .iter()
                    .filter(|(_, mapping)| mapping.memory == memory)
                    .map(|(&address, mapping)| (address, mapping.op))
                    .collect()
            })
            .unwrap_or_default();
        let owner_alive = self.spaces.get(&owner_space).is_some_and(|space| !space.gone);
        if !owner_alive && (!mappings.is_empty() || (needs_copy && usage == BufferUse::CompressedCard)) {
            return Err(BackendError::new(format!(
                "cannot promote VM-private buffer ({why}): owning space is closed"
            )));
        }
        // Only drain when the buffer may have been touched by GPU work; untouched buffers have no
        // runs submitted since mapping, so waiting on unrelated in-flight work would stall frames.
        if needs_copy {
            self.drain_space(owner_space)?;
        }

        let new_req = self.placements.buffer(size, usage);
        let new_handle = self.xe.create_buffer(&new_req).map_err(|error| {
            BackendError::new(format!("xe made no shared buffer to promote {size:#x} bytes ({why}): {error}"))
        })?;
        let new_backing = Backing::Buffer {
            handle: new_handle,
            size: new_req.size,
            page,
            usage,
            cpu_caching: new_req.cpu_caching,
        };

        if needs_copy {
            let copied = if owner_alive {
                match self.copy_in_space(owner_space, old_backing, new_backing, size) {
                    Ok(()) => Ok(()),
                    Err(copy_err) if usage == BufferUse::CompressedCard => Err(copy_err),
                    Err(copy_err) => {
                        log::debug!(
                            "intel work: promoting VM-private buffer ({why}) by CPU instead: {copy_err}"
                        );
                        self.copy_handle_by_cpu(old_handle, new_handle, size)
                    }
                }
            } else {
                log::debug!(
                    "intel work: promoting VM-private buffer ({why}) by CPU after owning space closed"
                );
                self.copy_handle_by_cpu(old_handle, new_handle, size)
            };
            if let Err(error) = copied {
                let _ = self.xe.close_buffer(new_handle);
                return Err(error);
            }
        }

        for (done, &(_address, old_op)) in mappings.iter().enumerate() {
            let new_op = BindOp { buffer: new_handle, ..old_op };
            if let Err(error) = self.bind_in_vm(owner_space, &new_op) {
                for &(_back_addr, back_op) in &mappings[..done] {
                    if let Err(undo) = self.bind_in_vm(owner_space, &back_op) {
                        self.lose_bindings(
                            owner_space,
                            &format!("rolling back promotion bind at {:#x} failed: {undo}", back_op.address),
                        );
                        break;
                    }
                }
                if let Some(held) = self.spaces.get(&owner_space)
                    && !held.gone
                    && held.bind_point > 0
                {
                    let _ = self.xe.point_reached(held.binds, held.bind_point, COPY_PATIENCE);
                }
                let _ = self.xe.close_buffer(new_handle);
                return Err(BackendError::new(format!(
                    "moving a VM-private buffer's mapping ({why}): {error}"
                )));
            }
        }
        if !mappings.is_empty()
            && let Some(held) = self.spaces.get(&owner_space)
            && !held.gone
            && held.bind_point > 0
            && !matches!(self.xe.point_reached(held.binds, held.bind_point, COPY_PATIENCE), Ok(true))
        {
            log::warn!("intel work: timed out waiting for promotion rebind ({why})");
        }
        if let Some(space) = self.spaces.get_mut(&owner_space) {
            for &(address, old_op) in &mappings {
                if let Some(mapping) = space.mappings.get_mut(&address) {
                    mapping.op = BindOp { buffer: new_handle, ..old_op };
                }
            }
        }
        if let Some(block) = self.blocks.get_mut(&memory) {
            drop(block.map.take());
            block.backing = new_backing;
            block.owner = None;
            block.mapped_since_run = None;
        }
        if let Err(error) = self.xe.close_buffer(old_handle) {
            log::warn!("intel work: closing promoted VM-private buffer failed: {error}");
        }
        Ok(())
    }
}

fn bind_window(backing: Backing, address: u64, offset: u64, length: u64) -> Result<BindOp, BackendError> {
    match backing {
        Backing::Buffer { handle, usage, cpu_caching, size, page } => {
            if !offset.is_multiple_of(page)
                || !length.is_multiple_of(page)
                || offset.saturating_add(length) > size
            {
                return Err(BackendError::new("in-space copy buffer range is unaligned or out of bounds"));
            }
            Ok(BindOp {
                op: abi::BIND_MAP,
                buffer: handle,
                offset_or_host_address: offset,
                length,
                address,
                pat_index: pat::for_buffer(cpu_caching, usage),
            })
        }
        Backing::HostPages { address: host_address, size } => {
            let page = plan::HOST_PAGE;
            if !offset.is_multiple_of(page)
                || !length.is_multiple_of(page)
                || offset.saturating_add(length) > size
            {
                return Err(BackendError::new("in-space copy host range is unaligned or out of bounds"));
            }
            Ok(BindOp {
                op: abi::BIND_MAP_USERPTR,
                buffer: 0,
                offset_or_host_address: host_address + offset,
                length,
                address,
                pat_index: pat::SHARED_WITH_CPU,
            })
        }
    }
}

fn unbind_window(address: u64, length: u64) -> BindOp {
    BindOp { op: abi::BIND_UNMAP, buffer: 0, offset_or_host_address: 0, length, address, pat_index: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::Stage;
    use crate::work::testing::{self, FakeHost, Pages, map_request};
    use crate::xe::fake::Call;
    use std::io::Read;

    fn buffer_vm_ids(xe: &crate::xe::fake::FakeXe) -> Vec<u32> {
        xe.calls_named("create_buffer")
            .into_iter()
            .filter_map(|call| match call {
                Call::CreateBuffer(buf) => Some(buf.vm_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn allocate_in_uses_owning_vm_only_for_eligible_buffers_and_falls_back_on_einval() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let vm = work.spaces[&space].vm;

        let (card, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let (compressed, _) = work.allocate_in(0x2000, BufferUse::CompressedCard, space).unwrap();
        let (scanout, _) = work.allocate_in(0x2000, BufferUse::Scanout, space).unwrap();
        let (host_filled, _) = work.allocate_in(0x2000, BufferUse::HostFilled, space).unwrap();
        let (unknown, _) = work.allocate_in(0x2000, BufferUse::Card, SpaceId(99)).unwrap();

        assert_eq!(work.blocks[&card].owner, Some(space));
        assert_eq!(work.blocks[&compressed].owner, Some(space));
        assert_eq!(work.blocks[&scanout].owner, None);
        assert_eq!(work.blocks[&host_filled].owner, None);
        assert_eq!(work.blocks[&unknown].owner, None);
        assert_eq!(buffer_vm_ids(&xe), [vm, vm, 0, 0, 0]);

        // EINVAL on VM-private create falls back cleanly to a shared buffer.
        let next = xe.calls().len();
        xe.fail_call(next, libc::EINVAL);
        let (fallback, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        assert_eq!(work.blocks[&fallback].owner, None);
        assert_eq!(buffer_vm_ids(&xe)[5..], [vm, 0]);
    }

    #[test]
    fn export_promotes_untouched_private_bo_without_copying_and_rebinds_in_place() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (memory, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();

        let _fd = work.export(memory).unwrap();
        assert_eq!(work.blocks[&memory].owner, None);
        assert_eq!(buffer_vm_ids(&xe), [work.spaces[&space].vm, 0]);
        assert_eq!(xe.calls_named("exec").len(), 0, "untouched BO must not copy");
        assert!(xe.is_bound(work.spaces[&space].vm, 0x400_0000));
    }

    #[test]
    fn export_promotes_touched_private_bo_preserving_contents() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (memory, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();
        let pattern: Vec<u8> = (0..0x2000u32).map(|i| (i * 13 + 7) as u8).collect();
        assert!(work.cpu_view(memory).unwrap().write(0, &pattern));

        let fd = work.export(memory).unwrap();
        assert_eq!(work.blocks[&memory].owner, None);
        assert!(!xe.calls_named("exec").is_empty(), "touched BO copies on GPU");
        let mut out = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut out).unwrap();
        assert_eq!(out, pattern);
        // Subsequent CPU reads see the new shared buffer, not the closed old one.
        let mut read_back = vec![0u8; 0x2000];
        assert!(work.cpu_view(memory).unwrap().read(0, &mut read_back));
        assert_eq!(read_back, pattern);
    }

    #[test]
    fn mapping_in_another_space_promotes_gpu_touched_card_and_compressed_bos() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let first = work.create_space(&GPU_RANGES).unwrap();
        let second = work.create_space(&GPU_RANGES).unwrap();
        let (card, _) = work.allocate_in(0x2000, BufferUse::Card, first).unwrap();
        let (comp, _) = work.allocate_in(0x2000, BufferUse::CompressedCard, first).unwrap();
        work.map(&map_request(first, card, 0x400_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(first, comp, 0x500_0000, 0, 0x2000)).unwrap();
        // Simulate GPU activity since mapping without opening a CPU view.
        work.spaces.get_mut(&first).unwrap().runs_sent += 1;

        work.map(&map_request(second, card, 0x600_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(second, comp, 0x700_0000, 0, 0x2000)).unwrap();
        assert_eq!(work.blocks[&card].owner, None);
        assert_eq!(work.blocks[&comp].owner, None);
        assert!(xe.calls_named("exec").len() >= 2, "both GPU-touched BOs copied");
        assert!(xe.is_bound(work.spaces[&first].vm, 0x400_0000));
        assert!(xe.is_bound(work.spaces[&second].vm, 0x600_0000));
        assert!(xe.is_bound(work.spaces[&first].vm, 0x500_0000));
        assert!(xe.is_bound(work.spaces[&second].vm, 0x700_0000));
    }

    #[test]
    fn ring_vm_promotes_existing_private_bos_and_future_allocs_are_shared() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (memory, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();
        assert_eq!(work.blocks[&memory].owner, Some(space));

        let ring = work.ring_vm(space).unwrap();
        assert_eq!(work.blocks[&memory].owner, None);
        assert!(xe.is_bound(ring, 0x400_0000));

        let (after, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        assert_eq!(work.blocks[&after].owner, None);
    }

    #[test]
    fn preserve_copies_private_bo_directly_without_allocating_a_shared_copy() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let owner = work.create_space(&GPU_RANGES).unwrap();
        let own_space = work.create_space(&GPU_RANGES).unwrap();
        let (from, _) = work.allocate_in(0x4000, BufferUse::Card, owner).unwrap();
        let pattern: Vec<u8> = (0..0x4000u32).map(|i| (i * 5 + 1) as u8).collect();
        assert!(work.cpu_view(from).unwrap().write(0, &pattern));
        let pages = Pages::new(0x4000);
        let to = work.adopt(pages.address(), 0x4000).unwrap();
        let creates_before = xe.calls_named("create_buffer").len();

        let mut host = FakeHost::default();
        work.preserve(&mut host, own_space, from, to, 0x4000).unwrap();
        assert_eq!(pages.bytes(), pattern);
        let created_sizes: Vec<u64> = xe.calls_named("create_buffer")[creates_before..]
            .iter()
            .filter_map(|call| match call {
                Call::CreateBuffer(buf) => Some(buf.size),
                _ => None,
            })
            .collect();
        assert_eq!(created_sizes, [PROMOTE_BATCH_BYTES], "only the temporary 4 KiB batch BO");
    }

    #[test]
    fn failed_rebind_rolls_back_and_keeps_original_private_bo() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (memory, _) = work.allocate_in(0x4000, BufferUse::Card, space).unwrap();
        let Backing::Buffer { handle: old_handle, .. } = work.blocks[&memory].backing else { panic!() };
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(space, memory, 0x500_0000, 0x2000, 0x2000)).unwrap();

        // Fail the second rebind call during promotion (first rebind succeeds and must roll back).
        let first_rebind = xe.calls().len() + 1; // +1 for create_buffer of shared BO
        xe.fail_call(first_rebind + 1, libc::ENOMEM);
        assert!(work.make_shared(memory, "rollback test").is_err());
        assert_eq!(work.blocks[&memory].owner, Some(space));
        let Backing::Buffer { handle: after_handle, .. } = work.blocks[&memory].backing else { panic!() };
        assert_eq!(after_handle, old_handle);
        assert_eq!(work.spaces[&space].mappings[&0x400_0000].op.buffer, old_handle);
        assert_eq!(work.spaces[&space].mappings[&0x500_0000].op.buffer, old_handle);
    }

    #[test]
    fn without_gpu_copy_card_promotes_by_cpu_and_compressed_stays_shared() {
        let (mut work, xe) = testing::work(Stage::Everything);
        work.move_by_cpu_only();
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (card, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let (comp, _) = work.allocate_in(0x2000, BufferUse::CompressedCard, space).unwrap();
        assert_eq!(work.blocks[&card].owner, Some(space));
        assert_eq!(work.blocks[&comp].owner, None);

        let pattern: Vec<u8> = (0..0x2000u32).map(|i| (i * 3 + 11) as u8).collect();
        assert!(work.cpu_view(card).unwrap().write(0, &pattern));
        let fd = work.export(card).unwrap();
        assert_eq!(xe.calls_named("exec").len(), 0);
        let mut out = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut out).unwrap();
        assert_eq!(out, pattern);
    }

    #[test]
    fn export_of_untouched_mapped_bo_does_not_wait_for_earlier_runs() {
        use crate::xe::device::Xe;
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let held_syncobj = xe.clone().create_syncobj().unwrap();
        work.closing.push(crate::work::queues::Closing {
            space,
            queue: 1,
            done: held_syncobj,
            point: 1,
            number: 1,
        });
        let (memory, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();

        let _fd = work.export(memory).unwrap();
        assert_eq!(work.blocks[&memory].owner, None);
        assert!(
            !xe.calls_named("point_reached").iter().any(|call| matches!(
                call,
                Call::PointReached { syncobj, .. } if *syncobj == held_syncobj
            )),
            "exporting an untouched mapped BO must not wait on unrelated in-flight runs"
        );
        let _ = xe.clone().destroy_syncobj(held_syncobj);
    }

    #[test]
    fn mapping_unmapped_private_bo_after_ring_vm_promotes_and_binds_in_ring() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (unmapped, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let (remapped, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let pattern: Vec<u8> = (0..0x2000u32).map(|i| (i * 17 + 3) as u8).collect();
        work.map(&map_request(space, remapped, 0x500_0000, 0, 0x2000)).unwrap();
        assert!(work.cpu_view(remapped).unwrap().write(0, &pattern));
        work.unmap(&guesthouse_backend::UnmapRequest {
            space,
            memory: remapped,
            address: 0x500_0000,
            length: 0x2000,
        })
        .unwrap();

        let ring = work.ring_vm(space).unwrap();
        assert_eq!(work.blocks[&unmapped].owner, Some(space));
        assert_eq!(work.blocks[&remapped].owner, Some(space));

        work.map(&map_request(space, unmapped, 0x400_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(space, remapped, 0x500_0000, 0, 0x2000)).unwrap();
        assert_eq!(work.blocks[&unmapped].owner, None);
        assert_eq!(work.blocks[&remapped].owner, None);
        let vm = work.spaces[&space].vm;
        assert!(xe.is_bound(vm, 0x400_0000) && xe.is_bound(ring, 0x400_0000));
        assert!(xe.is_bound(vm, 0x500_0000) && xe.is_bound(ring, 0x500_0000));
        let mut read_back = vec![0u8; 0x2000];
        assert!(work.cpu_view(remapped).unwrap().read(0, &mut read_back));
        assert_eq!(read_back, pattern);
    }

    #[test]
    fn destroy_space_promotes_surviving_private_card_and_compressed_buffers() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let owner = work.create_space(&GPU_RANGES).unwrap();
        let second = work.create_space(&GPU_RANGES).unwrap();
        let (card, _) = work.allocate_in(0x2000, BufferUse::Card, owner).unwrap();
        let (comp, _) = work.allocate_in(0x2000, BufferUse::CompressedCard, owner).unwrap();
        let card_pat: Vec<u8> = (0..0x2000u32).map(|i| (i * 7 + 1) as u8).collect();
        let comp_pat: Vec<u8> = (0..0x2000u32).map(|i| (i * 11 + 5) as u8).collect();
        assert!(work.cpu_view(card).unwrap().write(0, &card_pat));
        assert!(work.cpu_view(comp).unwrap().write(0, &comp_pat));

        work.destroy_space(owner);
        assert_eq!(work.blocks[&card].owner, None);
        assert_eq!(work.blocks[&comp].owner, None);
        assert!(xe.calls_named("exec").len() >= 2, "both surviving BOs copied on GPU before destroy_vm");

        work.map(&map_request(second, card, 0x400_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(second, comp, 0x500_0000, 0, 0x2000)).unwrap();
        let vm = work.spaces[&second].vm;
        assert!(xe.is_bound(vm, 0x400_0000) && xe.is_bound(vm, 0x500_0000));
        let mut card_out = Vec::new();
        std::fs::File::from(work.export(card).unwrap()).read_to_end(&mut card_out).unwrap();
        assert_eq!(card_out, card_pat);
        let mut comp_out = vec![0u8; 0x2000];
        assert!(work.cpu_view(comp).unwrap().read(0, &mut comp_out));
        assert_eq!(comp_out, comp_pat);
    }

    #[test]
    fn make_shared_falls_back_to_cpu_for_card_when_owning_space_is_gone() {
        let (mut work, _xe) = testing::work(Stage::Everything);
        let owner = work.create_space(&GPU_RANGES).unwrap();
        let second = work.create_space(&GPU_RANGES).unwrap();
        let (card, _) = work.allocate_in(0x2000, BufferUse::Card, owner).unwrap();
        let (comp, _) = work.allocate_in(0x2000, BufferUse::CompressedCard, owner).unwrap();
        let card_pat: Vec<u8> = (0..0x2000u32).map(|i| (i * 9 + 2) as u8).collect();
        let comp_pat: Vec<u8> = (0..0x2000u32).map(|i| (i * 13 + 4) as u8).collect();
        assert!(work.cpu_view(card).unwrap().write(0, &card_pat));
        assert!(work.cpu_view(comp).unwrap().write(0, &comp_pat));

        work.lose_bindings(owner, "test lost vm");
        assert!(work.spaces[&owner].gone);
        work.map(&map_request(second, card, 0x400_0000, 0, 0x2000)).unwrap();
        assert_eq!(work.blocks[&card].owner, None);
        let mut out = Vec::new();
        std::fs::File::from(work.export(card).unwrap()).read_to_end(&mut out).unwrap();
        assert_eq!(out, card_pat);
        assert!(work.export(comp).is_err(), "compressed buffer cannot CPU-copy once VM is gone");
    }

    #[test]
    fn failed_rebind_rollback_failure_loses_space_bindings() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (memory, _) = work.allocate_in(0x4000, BufferUse::Card, space).unwrap();
        work.map(&map_request(space, memory, 0x400_0000, 0, 0x2000)).unwrap();
        work.map(&map_request(space, memory, 0x500_0000, 0x2000, 0x2000)).unwrap();

        let first_rebind = xe.calls().len() + 1; // +1 for create_buffer of shared BO
        xe.fail_call(first_rebind + 1, libc::ENOMEM);
        xe.fail_call(first_rebind + 2, libc::ENOMEM);
        assert!(work.make_shared(memory, "rollback fail test").is_err());
        assert!(work.spaces[&space].gone);
        assert!(work.spaces[&space].failed);
        assert!(work.spaces[&space].mappings.is_empty());
    }

    #[test]
    fn copy_in_space_leaves_window_and_queue_when_wait_errors() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let vm = work.spaces[&space].vm;
        let (from, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let (to, _) = work.allocate(0x2000, BufferUse::Card).unwrap();
        let (from_backing, to_backing) = (work.blocks[&from].backing, work.blocks[&to].backing);

        xe.fail("point_reached", libc::EIO);
        assert!(work.copy_in_space(space, from_backing, to_backing, 0x2000).is_err());
        assert!(!work.can_copy_in_space());
        assert!(xe.is_bound(vm, PROMOTE_BATCH_ADDR));
        assert!(xe.is_bound(vm, PROMOTE_SOURCE_ADDR));
        assert!(xe.is_bound(vm, PROMOTE_TARGET_ADDR));
        assert!(xe.calls_named("destroy_queue").is_empty());
    }

    #[test]
    fn copy_in_space_unbinds_actual_chunk_length_on_exec_error() {
        let (mut work, xe) = testing::work(Stage::Everything);
        let space = work.create_space(&GPU_RANGES).unwrap();
        let (from, _) = work.allocate_in(0x2000, BufferUse::Card, space).unwrap();
        let (to, _) = work.allocate(0x2000, BufferUse::Card).unwrap();
        let (from_backing, to_backing) = (work.blocks[&from].backing, work.blocks[&to].backing);

        xe.fail("exec", libc::EINVAL);
        assert!(work.copy_in_space(space, from_backing, to_backing, 0x2000).is_err());
        assert!(work.can_copy_in_space());
        let unbinds: Vec<(u64, u64)> = xe
            .calls_named("bind")
            .into_iter()
            .filter_map(|call| match call {
                Call::Bind { op, .. } if op.op == abi::BIND_UNMAP => Some((op.address, op.length)),
                _ => None,
            })
            .collect();
        assert!(unbinds.contains(&(PROMOTE_SOURCE_ADDR, 0x2000)), "got {unbinds:?}");
        assert!(unbinds.contains(&(PROMOTE_TARGET_ADDR, 0x2000)), "got {unbinds:?}");
    }
}
