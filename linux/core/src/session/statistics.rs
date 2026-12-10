//! Statistics a guest asks for (`D3DKMT_QUERYSTATISTICS`). On real hardware the guest's graphics
//! kernel keeps these itself. Here the memory lives on this side, so the kinds about memory are
//! answered from the session's own books, and the rest are refused.
//!
//! The guest is shown two segments, as a Windows PC with one card has: the card's own memory, and
//! system memory the card reaches. Each is a segment group of its own.

use super::Session;
use guesthouse_backend::{Backend, GuestMemory};
use guesthouse_messages::statistics::{
    ADAPTER, PROCESS_ADAPTER, PROCESS_SEGMENT, PROCESS_SEGMENT_GROUP, SEGMENT, SegmentUse, StatisticsQuery,
    adapter_statistics, process_adapter_statistics, process_group_statistics, process_segment_statistics,
    segment_statistics,
};
use guesthouse_messages::wire::put_u32;
use guesthouse_messages::{MessageHeader, Status};

/// The card's own memory and system memory.
const SEGMENTS: u32 = 2;
const SYSTEM_SEGMENT: u32 = 1;

/// The kinds by number, as Microsoft's header for Linux guests names them. Windows has later
/// ones, which that header doesn't list.
const KINDS: [&str; 11] = [
    "adapter",
    "process",
    "process and adapter",
    "segment",
    "process and segment",
    "node",
    "process and node",
    "screen",
    "process and screen",
    "process and segment group",
    "physical adapter",
];
/// A guest picks the number, so only this many kinds are each said once in the log.
const MOST_KINDS_SAID: usize = 32;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    pub(super) fn query_statistics(&mut self, message: &[u8], out: &mut Vec<u8>) {
        let Ok(query) = StatisticsQuery::parse(message) else {
            return self.refuse_statistics(message, "the message is too short", out);
        };
        let nodes = self.backend.facts().node_count;
        match query.kind {
            ADAPTER => adapter_statistics(SEGMENTS, nodes, u64::from(SEGMENTS), out),
            PROCESS_ADAPTER => process_adapter_statistics(SEGMENTS, nodes, out),
            SEGMENT if query.index < SEGMENTS => {
                segment_statistics(&self.segment_use(query.index, None), out)
            }
            PROCESS_SEGMENT | PROCESS_SEGMENT_GROUP if query.index < SEGMENTS => {
                let Some(process) = self.process_asked(message, &query) else {
                    return self.refuse_statistics(message, "the process isn't one known here", out);
                };
                let segment = self.segment_use(query.index, Some(process));
                if query.kind == PROCESS_SEGMENT {
                    process_segment_statistics(segment.held, out);
                } else {
                    process_group_statistics(segment.limit, segment.held, out);
                }
            }
            SEGMENT | PROCESS_SEGMENT | PROCESS_SEGMENT_GROUP => put_u32(out, Status::INVALID_PARAMETER.0),
            _ => self.refuse_statistics(message, "that kind isn't kept here", out),
        }
    }

    /// A segment as a whole, with its size, or one process's part of it, with the process's
    /// budget in the segment's group.
    fn segment_use(&self, segment: u32, process: Option<u32>) -> SegmentUse {
        let shared = segment == SYSTEM_SEGMENT;
        let limits = self.config.limits;
        let limit = match (shared, process) {
            (true, _) => limits.system_budget,
            (false, None) => limits.video_told,
            (false, Some(_)) => self.video_budget_now(),
        };
        let (held, allocations) = self.memory_held(process, shared);
        SegmentUse { limit, held, allocations, shared }
    }

    /// The process a query is about: the one named, where it is a process of this guest's by the
    /// handle this side gave it, or the asker where none is named.
    fn process_asked(&self, message: &[u8], query: &StatisticsQuery) -> Option<u32> {
        if query.process == 0 {
            return MessageHeader::process_of(message).ok();
        }
        u32::try_from(query.process).ok().filter(|process| self.guest_pids.contains_key(process))
    }

    /// Says no, which is the honest answer for numbers nothing here keeps. A tool that polls would
    /// fill the log, so each kind refused is said once, with what the guest named.
    fn refuse_statistics(&mut self, message: &[u8], why: &str, out: &mut Vec<u8>) {
        let kind = StatisticsQuery::kind_of(message);
        if self.statistics_refused.len() < MOST_KINDS_SAID && self.statistics_refused.insert(kind) {
            let name = kind.and_then(|kind| KINDS.get(kind as usize)).copied().unwrap_or("not known");
            let (process, index) =
                StatisticsQuery::parse(message).map_or((0, 0), |query| (query.process, query.index));
            log::warn!(
                "the guest asked for statistics of kind {} ({name}), process {process:#x}, index {index}, \
                 and was refused: {why}",
                kind.map_or("none".to_owned(), |kind| kind.to_string())
            );
        }
        put_u32(out, Status::NOT_SUPPORTED.0);
    }
}
