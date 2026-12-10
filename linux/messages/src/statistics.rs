//! Statistics queries (`D3DKMT_QUERYSTATISTICS`): what a guest's Task Manager and a game's memory
//! readout ask, and the answers for the kinds about memory.
//!
//! The request is the guest's own structure after the header: the kind, the adapter, a process,
//! 0x308 bytes for the result, and last which segment or group is meant. The answer is a status,
//! four spare bytes and those 0x308 bytes, laid out for the kind asked. Field positions are as
//! the Windows driver kit's `d3dkmthk.h` compiles for a 64-bit guest.

use crate::wire::{Malformed, put_u32, set_u32, set_u64, u32_at, u64_at};
use crate::{HEADER_SIZE, Status};

/// The adapter as a whole: how many segments and nodes it has.
pub const ADAPTER: u32 = 0;
/// The same counts, asked for one process.
pub const PROCESS_ADAPTER: u32 = 2;
/// One segment: its size and what is held in it.
pub const SEGMENT: u32 = 3;
/// What one process holds in one segment.
pub const PROCESS_SEGMENT: u32 = 4;
/// One node: how long work has run on it.
pub const NODE: u32 = 5;
/// How long one process's work has run on one node.
pub const PROCESS_NODE: u32 = 6;
/// One process's budget and use in a segment group: the card's memory, or system memory.
pub const PROCESS_SEGMENT_GROUP: u32 = 9;
// The same kinds asked of one physical adapter.
const ADAPTER2: u32 = 11;
const SEGMENT2: u32 = 12;
const PROCESS_ADAPTER2: u32 = 13;
const PROCESS_SEGMENT2: u32 = 14;
const NODE2: u32 = 18;
const PROCESS_NODE2: u32 = 19;
/// The guest counts running time in these, as it does its own clock.
pub const RUNNING_TIME_TICK_NANOS: u64 = 100;

const KIND: usize = HEADER_SIZE;
const PROCESS: usize = HEADER_SIZE + 0x10;
const INDEX: usize = HEADER_SIZE + 0x320;
const RESULT_SIZE: usize = 0x308;
/// The status and the spare bytes before the result.
const RESULT: usize = 8;

const ADAPTER_FLAGS: usize = RESULT + 0x2C8;
const SEGMENT_HELD: usize = RESULT + 0x08;
const SEGMENT_RESIDENT: usize = RESULT + 0x10;
const SEGMENT_ALLOCATIONS: usize = RESULT + 0x20;
const SEGMENT_ALLOCATIONS_RESIDENT: usize = RESULT + 0x24;
const SEGMENT_APERTURE: usize = RESULT + 0x28;
const SEGMENT_PROPERTIES: usize = RESULT + 0x68;
const GROUP_USAGE: usize = RESULT + 0x10;

/// In a segment's properties: its type is memory of the card's own, not an aperture.
const TYPE_MEMORY: u64 = 1 << 2;
/// In a segment's properties: it is in the group of memory that isn't the card's own.
const GROUP_NON_LOCAL: u64 = 1 << 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatisticsQuery {
    pub kind: u32,
    /// The process asked about, as the guest names it, or zero.
    pub process: u64,
    /// The segment or the segment group, for the kinds that are about one.
    pub index: u32,
}

impl StatisticsQuery {
    pub fn parse(message: &[u8]) -> Result<Self, Malformed> {
        Ok(Self {
            kind: u32_at(message, KIND)?,
            process: u64_at(message, PROCESS)?,
            index: u32_at(message, INDEX)?,
        })
    }

    /// A kind asked of one physical adapter, as the kind asked of the whole adapter, which is
    /// the same here as the guest sees one physical adapter. The physical adapter is in the low 16
    /// bits of the index, and the segment or node, where there is one, in the high 16. `None`
    /// for another physical adapter.
    pub fn of_whole_adapter(self) -> Option<Self> {
        let (kind, whole) = match self.kind {
            ADAPTER2 => (ADAPTER, true),
            PROCESS_ADAPTER2 => (PROCESS_ADAPTER, true),
            SEGMENT2 => (SEGMENT, false),
            PROCESS_SEGMENT2 => (PROCESS_SEGMENT, false),
            NODE2 => (NODE, false),
            PROCESS_NODE2 => (PROCESS_NODE, false),
            _ => return Some(self),
        };
        let (physical, index) = if whole { (self.index, 0) } else { (self.index & 0xffff, self.index >> 16) };
        (physical == 0).then_some(Self { kind, index, ..self })
    }

    /// The kind alone, which a message too short for the rest may still have.
    pub fn kind_of(message: &[u8]) -> Option<u32> {
        u32_at(message, KIND).ok()
    }
}

/// One segment, or what one process holds of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentUse {
    pub limit: u64,
    pub held: u64,
    pub allocations: u32,
    /// System memory the card reaches, which Windows shows as shared memory.
    pub shared: bool,
}

/// A success and an empty result. Returns where the answer starts in `out`.
fn empty_result(out: &mut Vec<u8>) -> usize {
    let start = out.len();
    put_u32(out, Status::SUCCESS.0);
    out.resize(start + RESULT + RESULT_SIZE, 0);
    start
}

/// Answers for the adapter, and for a process on it: the counts are the same.
pub fn adapter_statistics(segments: u32, nodes: u32, groups: u64, out: &mut Vec<u8>) {
    let start = empty_result(out);
    let answer = &mut out[start..];
    set_u32(answer, RESULT, segments);
    set_u32(answer, RESULT + 4, nodes);
    set_u64(answer, ADAPTER_FLAGS, groups);
}

pub fn process_adapter_statistics(segments: u32, nodes: u32, out: &mut Vec<u8>) {
    let start = empty_result(out);
    let answer = &mut out[start..];
    set_u32(answer, RESULT, segments);
    set_u32(answer, RESULT + 4, nodes);
}

pub fn segment_statistics(segment: &SegmentUse, out: &mut Vec<u8>) {
    let start = empty_result(out);
    let answer = &mut out[start..];
    set_u64(answer, RESULT, segment.limit);
    set_u64(answer, SEGMENT_HELD, segment.held);
    set_u64(answer, SEGMENT_RESIDENT, segment.held);
    set_u32(answer, SEGMENT_ALLOCATIONS, segment.allocations);
    set_u32(answer, SEGMENT_ALLOCATIONS_RESIDENT, segment.allocations);
    set_u32(answer, SEGMENT_APERTURE, u32::from(segment.shared));
    set_u64(answer, SEGMENT_PROPERTIES, if segment.shared { GROUP_NON_LOCAL } else { TYPE_MEMORY });
}

/// What a process holds in a segment. Its working set limits are left at zero.
pub fn process_segment_statistics(held: u64, out: &mut Vec<u8>) {
    let start = empty_result(out);
    set_u64(&mut out[start..], RESULT, held);
}

/// How long work has run on a node, in the guest's ticks: a node's own answer, where this is the
/// time of every process together, and a process's. Both start with it.
pub fn node_statistics(running_ticks: u64, out: &mut Vec<u8>) {
    let start = empty_result(out);
    set_u64(&mut out[start..], RESULT, running_ticks);
}

/// A process's budget and use in a segment group.
pub fn process_group_statistics(budget: u64, usage: u64, out: &mut Vec<u8>) {
    let start = empty_result(out);
    let answer = &mut out[start..];
    set_u64(answer, RESULT, budget);
    set_u64(answer, GROUP_USAGE, usage);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_of_one_physical_adapter_is_the_whole_adapter_s() {
        let query = |kind, index| StatisticsQuery { kind, process: 0, index };
        assert_eq!(query(SEGMENT2, 0x1_0000).of_whole_adapter(), Some(query(SEGMENT, 1)));
        assert_eq!(query(NODE2, 0x5_0000).of_whole_adapter(), Some(query(NODE, 5)));
        assert_eq!(query(ADAPTER2, 0).of_whole_adapter(), Some(query(ADAPTER, 0)));
        assert_eq!(query(SEGMENT2, 1).of_whole_adapter(), None);
        assert_eq!(query(SEGMENT, 1).of_whole_adapter(), Some(query(SEGMENT, 1)));
    }

    #[test]
    fn a_query_is_read_from_where_the_guest_puts_it() {
        let mut message = vec![0; HEADER_SIZE + 0x328];
        set_u32(&mut message, HEADER_SIZE, SEGMENT);
        set_u64(&mut message, HEADER_SIZE + 0x10, 0x4000_2000);
        set_u32(&mut message, HEADER_SIZE + 0x320, 1);
        let query = StatisticsQuery::parse(&message).unwrap();
        assert_eq!(query, StatisticsQuery { kind: SEGMENT, process: 0x4000_2000, index: 1 });
        assert!(StatisticsQuery::parse(&message[..HEADER_SIZE + 0x320]).is_err());
        assert_eq!(StatisticsQuery::kind_of(&message[..HEADER_SIZE + 4]), Some(SEGMENT));
    }

    #[test]
    fn a_segment_s_answer_has_the_size_and_the_fields_the_guest_reads() {
        let mut out = vec![0xAA; 3];
        let card = SegmentUse { limit: 8 << 30, held: 0x5000, allocations: 2, shared: false };
        segment_statistics(&card, &mut out);
        let answer = &out[3..];
        assert_eq!(answer.len(), 0x310);
        assert_eq!(u32_at(answer, 0), Ok(Status::SUCCESS.0));
        assert_eq!(u64_at(answer, 8), Ok(8 << 30));
        assert_eq!(u64_at(answer, 0x10), Ok(0x5000));
        assert_eq!(u64_at(answer, 0x18), Ok(0x5000));
        assert_eq!(u32_at(answer, 0x28), Ok(2));
        assert_eq!(u32_at(answer, 0x30), Ok(0));
        assert_eq!(u64_at(answer, 0x70), Ok(TYPE_MEMORY));
        out.clear();
        segment_statistics(&SegmentUse { shared: true, ..card }, &mut out);
        assert_eq!(u32_at(&out, 0x30), Ok(1));
        assert_eq!(u64_at(&out, 0x70), Ok(GROUP_NON_LOCAL));
    }

    #[test]
    fn a_node_s_answer_starts_with_its_running_time() {
        let mut out = Vec::new();
        node_statistics(0x1234_5678_9ABC, &mut out);
        assert_eq!((out.len(), u64_at(&out, 8)), (0x310, Ok(0x1234_5678_9ABC)));
    }

    #[test]
    fn the_adapter_s_answer_says_how_many_memory_groups_there_are() {
        let mut out = Vec::new();
        adapter_statistics(2, 4, 2, &mut out);
        assert_eq!((u32_at(&out, 8), u32_at(&out, 12), u64_at(&out, 0x2D0)), (Ok(2), Ok(4), Ok(2)));
    }
}
