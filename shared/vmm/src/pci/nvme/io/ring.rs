// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Keep the CQ reservation with a Linux ring command, even across a
//! partial transfer, disk-full pause or guest queue deletion.

use super::*;
use crate::storage::uring::{Batch, Done, Spans};
use crate::virtio::blk::pool::WriteBarrier;

pub(super) struct Command {
    slot: CqSlotReservation,
    cid: u16,
}

pub(super) struct Queue<'a> {
    pub sqid: u16,
    pub page_size: u64,
    pub cq: &'a CompletionQueue,
    pub head: &'a AtomicU16,
    pub mem: &'a Arc<GuestMemory>,
    pub irq: &'a IrqCoordinator,
    pub counters: &'a IoCounters,
    pub backend: &'a dyn BlockBackend,
    pub barrier: &'a Arc<WriteBarrier>,
    pub vwc: &'a AtomicBool,
}

impl Queue<'_> {
    pub(super) fn complete(&self, c: Done<Command>) {
        let Command { slot, cid } = c.tag;
        let status = if c.write {
            if c.ok {
                self.counters.add_wr(c.bytes as u64);
                NVME_SUCCESS
            } else {
                NVME_WRITE_FAULT | NVME_DNR
            }
        } else if c.ok {
            self.counters.add_rd(c.bytes as u64);
            NVME_SUCCESS
        } else {
            NVME_UNRECOVERED_READ | NVME_DNR
        };
        self.irq.stats().leave_op();
        self.cq.post_reserved_cqe_io(
            slot,
            self.mem,
            self.head,
            self.sqid,
            cid,
            0,
            status,
            self.irq,
            Completion::Batch,
        );
    }

    /// Hand the reservation back for a command that still needs the pool.
    pub(super) fn enqueue(
        &self,
        batch: &mut Batch<'_, Command>,
        slot: CqSlotReservation,
        cmd: &NvmeCmd,
        scratch: &mut IoScratch,
    ) -> Result<(), CqSlotReservation> {
        let write = cmd.opcode == IO_WRITE;
        if !(write || cmd.opcode == IO_READ)
            || cmd.nsid != NVME_NSID_PRIMARY
            || (write && self.backend.read_only())
        {
            return Err(slot);
        }
        let Ok((offset, bytes)) = decode_lba_range(cmd, self.backend) else { return Err(slot) };
        if !batch.accepts(bytes) {
            return Err(slot);
        }
        let dma = self.mem.begin_owned_dma();
        let stats = self.irq.stats();
        let walked = if write {
            walk_prp_into(
                self.mem,
                self.page_size,
                cmd.prp1,
                cmd.prp2,
                bytes,
                &mut scratch.wr_slices,
                &mut scratch.raw_list,
            )
        } else {
            walk_prp_into(
                self.mem,
                self.page_size,
                cmd.prp1,
                cmd.prp2,
                bytes,
                &mut scratch.rd_slices,
                &mut scratch.raw_list,
            )
        };
        if let Err(st) = walked {
            self.cq.post_reserved_cqe_io(
                slot,
                self.mem,
                self.head,
                self.sqid,
                cmd.cid,
                0,
                st,
                self.irq,
                Completion::Immediate,
            );
            return Ok(());
        }
        let spans = if write {
            let ticket = self.barrier.begin_write();
            let fua = cmd.dw12 & (1 << 30) != 0;
            // The admin path waits for our ticket after disabling the cache.
            let flush = fua || (self.backend.writeback() && !self.vwc.load(Ordering::SeqCst));
            stats.record_write(bytes as u64, fua);
            Spans::Write { src: &scratch.wr_slices, ticket, flush }
        } else {
            stats.record_read(bytes as u64);
            Spans::Read(&scratch.rd_slices)
        };
        stats.record_inline_dispatch();
        stats.enter_op();
        self.cq.begin_fast_op();
        let tag = Command { slot, cid: cmd.cid };
        // SAFETY: the LBA range and all PRPs were checked under this guard.
        unsafe { batch.push(tag, dma, offset, bytes, spans, &|c| self.complete(c)) };
        Ok(())
    }
}
