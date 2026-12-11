//! Reading a guest's submission: its private data checked, and the command buffers it names.

use crate::info::DeviceInfo;
use crate::nodes::{Node, nodes};
use crate::submit::Ib;
use crate::{protocol, traffic};
use guesthouse_backend::Work;

/// The DMA buffer a submission message names, or zero. The core gives a context's submission its
/// commands only for a backend that runs them, so on AMD only a hardware queue's names one.
pub(crate) fn named_dma_buffer(work: &Work<'_>) -> u64 {
    work.commands.map_or(0, |commands| commands.address)
}

/// Reads a submission as far as the card's readings go, and logs what its private data holds: the
/// engine behind its node and the command buffers it names, or `None` for one its queue fails on.
pub(crate) fn submission_read(info: &DeviceInfo, work: &Work<'_>) -> Option<(Node, Vec<Ib>, Vec<Ib>)> {
    // The kernel driver fails a submission whose private data is wrong, and the guest then
    // treats the device as lost, so the queue stops here the same way.
    let submission = match protocol::command_data::check(work.private, named_dma_buffer(work)) {
        Ok(submission) => submission,
        Err(refused) => {
            log::warn!("refused a submission on queue {:#x}: {}", work.queue, refused.0);
            traffic::submission_refused(work, refused.0);
            return None;
        }
    };
    let Some(node) = nodes(&info.engines).get(work.node as usize).copied() else {
        log::warn!("work for node {}, which this card hasn't got", work.node);
        return None;
    };
    // The buffers for the compute engine are set apart: sent to this node's engine they stop it.
    let (compute, own): (Vec<_>, Vec<_>) =
        protocol::command_data::command_buffers(work.private).into_iter().partition(|buffer| buffer.compute);
    let ib =
        |buffer: protocol::command_data::CommandBuffer| Ib { address: buffer.address, bytes: buffer.bytes };
    let ibs: Vec<Ib> = own.into_iter().map(ib).collect();
    let compute: Vec<Ib> = compute.into_iter().map(ib).collect();
    traffic::submission(work, node.ip_type, &submission, &ibs);
    if !compute.is_empty() {
        log::debug!("queue {:#x}: {} more buffers for the compute engine", work.queue, compute.len());
    }
    Some((node, ibs, compute))
}
