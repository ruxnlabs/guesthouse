//! The sums: which context was on the engine for how long, and whose work that was.

use guesthouse_backend::SpaceId;
use std::collections::HashMap;

/// `NV_EVENT_BUFFER_FECS_CTXSWTAG_SIMPLE_START` and `_SIMPLE_END`: a context is on the engine from
/// one to the other.
pub(crate) const TAG_START: u8 = 6;
pub(crate) const TAG_END: u8 = 7;

const WHOLE: u128 = 100;

/// One context switch, as the log gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Switch {
    pub tag: u8,
    /// The RM's number for a channel of the context.
    pub context: u32,
    /// On the card's clock, in nanoseconds.
    pub time: u64,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    /// The address space and node behind each context of this guest's.
    owners: HashMap<u32, (SpaceId, u32)>,
    /// The nanoseconds counted for each open address space on each node.
    ran: HashMap<(SpaceId, u32), u64>,
    /// The same for a node as a whole, with what closed spaces ran still in it.
    node_ran: HashMap<u32, u64>,
    /// The context the last record left on the engine, and the time its stay is counted up to.
    on_engine: Option<(u32, u64)>,
    /// All the time this guest's contexts were on the engine, and all of it counted as work, for
    /// the log.
    pub stayed: u64,
    pub counted: u64,
}

impl Tally {
    pub fn own(&mut self, context: u32, space: SpaceId, node: u32) {
        self.owners.insert(context, (space, node));
    }

    pub fn disown(&mut self, context: u32) {
        self.owners.remove(&context);
    }

    /// The space's sums go with it. The nodes' sums keep what it ran.
    pub fn space_gone(&mut self, space: SpaceId) {
        self.owners.retain(|_, (owner, _)| *owner != space);
        self.ran.retain(|(owner, _), _| *owner != space);
    }

    /// Records went missing, so nothing is known of who is on the engine until the next start.
    pub fn lost(&mut self) {
        self.on_engine = None;
    }

    /// Counts what the records say, oldest first, and then the stay that is still open, up to
    /// `until` on the card's clock. Of each stay, `busy_percent` is counted as work: a context
    /// stays on the engine after its work ends, until another needs it.
    pub fn count(&mut self, records: &[Switch], until: u64, busy_percent: u32) {
        for record in records {
            match record.tag {
                TAG_START => self.on_engine = Some((record.context, record.time)),
                TAG_END => {
                    if let Some((context, from)) = self.on_engine.take()
                        && context == record.context
                    {
                        self.add(context, record.time.saturating_sub(from), busy_percent);
                    }
                }
                _ => {}
            }
        }
        if let Some((context, from)) = self.on_engine
            && until > from
        {
            self.add(context, until - from, busy_percent);
            self.on_engine = Some((context, until));
        }
    }

    fn add(&mut self, context: u32, nanos: u64, busy_percent: u32) {
        let Some(&(space, node)) = self.owners.get(&context) else { return };
        self.stayed = self.stayed.saturating_add(nanos);
        let worked = u128::from(nanos) * u128::from(busy_percent.min(100)) / WHOLE;
        let worked = u64::try_from(worked).unwrap_or(u64::MAX);
        self.counted = self.counted.saturating_add(worked);
        for sum in [self.ran.entry((space, node)).or_default(), self.node_ran.entry(node).or_default()] {
            *sum = sum.saturating_add(worked);
        }
    }

    /// The nanoseconds counted on a node: one open space's, or with none named everyone's.
    pub fn ran(&self, space: Option<SpaceId>, node: u32) -> u64 {
        let sum = match space {
            Some(space) => self.ran.get(&(space, node)),
            None => self.node_ran.get(&node),
        };
        sum.copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: SpaceId = SpaceId(1);
    const DESKTOP: SpaceId = SpaceId(2);

    fn start(context: u32, time: u64) -> Switch {
        Switch { tag: TAG_START, context, time }
    }

    fn end(context: u32, time: u64) -> Switch {
        Switch { tag: TAG_END, context, time }
    }

    fn two_owners() -> Tally {
        let mut tally = Tally::default();
        tally.own(0x10, GAME, 0);
        tally.own(0x20, DESKTOP, 0);
        tally
    }

    #[test]
    fn a_stay_counts_for_its_space_and_its_node() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 1_000), end(0x10, 4_000), start(0x20, 4_100), end(0x20, 4_600)], 0, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 3_000);
        assert_eq!(tally.ran(Some(DESKTOP), 0), 500);
        assert_eq!(tally.ran(None, 0), 3_500);
        assert_eq!(tally.ran(None, 1), 0);
    }

    #[test]
    fn another_program_s_context_counts_for_nobody() {
        let mut tally = two_owners();
        tally.count(&[start(0x99, 0), end(0x99, 5_000)], 9_000, 100);
        assert_eq!(tally.ran(None, 0), 0);
        assert_eq!(tally.stayed, 0);
    }

    #[test]
    fn a_stay_still_open_counts_up_to_now_and_no_part_of_it_twice() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 1_000)], 3_000, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 2_000);
        tally.count(&[], 5_000, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 4_000);
        tally.count(&[end(0x10, 6_000)], 9_000, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 5_000);
    }

    #[test]
    fn an_end_before_what_was_counted_takes_nothing_back() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 1_000)], 3_000, 100);
        tally.count(&[end(0x10, 2_500)], 0, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 2_000);
    }

    #[test]
    fn only_the_busy_part_of_a_stay_is_work() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 0), end(0x10, 1_000_000)], 0, 25);
        assert_eq!(tally.ran(Some(GAME), 0), 250_000);
        assert_eq!(tally.stayed, 1_000_000);
        // A reading over the whole is the whole.
        tally.count(&[start(0x10, 2_000_000), end(0x10, 3_000_000)], 0, 250);
        assert_eq!(tally.ran(Some(GAME), 0), 1_250_000);
    }

    #[test]
    fn an_end_with_no_start_or_another_context_s_start_counts_nothing() {
        let mut tally = two_owners();
        tally.count(&[end(0x10, 5_000), start(0x20, 6_000), end(0x10, 9_000)], 0, 100);
        assert_eq!(tally.ran(None, 0), 0);
    }

    #[test]
    fn after_lost_records_the_open_stay_is_dropped() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 1_000)], 0, 100);
        tally.lost();
        tally.count(&[end(0x10, 9_000)], 20_000, 100);
        assert_eq!(tally.ran(None, 0), 0);
    }

    #[test]
    fn a_closed_space_leaves_its_time_in_the_node_s_sum() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 0), end(0x10, 700)], 0, 100);
        tally.space_gone(GAME);
        assert_eq!(tally.ran(Some(GAME), 0), 0);
        assert_eq!(tally.ran(None, 0), 700);
        // Its context is nobody's from then on.
        tally.count(&[start(0x10, 1_000), end(0x10, 2_000)], 0, 100);
        assert_eq!(tally.ran(None, 0), 700);
    }

    #[test]
    fn a_closed_queue_s_context_counts_no_more_and_its_space_keeps_its_sum() {
        let mut tally = two_owners();
        tally.count(&[start(0x10, 0), end(0x10, 700)], 0, 100);
        tally.disown(0x10);
        tally.count(&[start(0x10, 1_000), end(0x10, 2_000)], 0, 100);
        assert_eq!(tally.ran(Some(GAME), 0), 700);
    }
}
