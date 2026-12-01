//! What a session is told at startup.

use guesthouse_backend::AdapterFacts;
use std::time::Duration;

const GIB: u64 = 1 << 30;
/// The host's desktop keeps an eighth of the card, and never less than this.
const HOST_SHARE: u64 = 8;
const HOST_MINIMUM_GIB: u64 = 2;

/// How much memory the guest is told about, and may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    /// A hard limit on video memory, or `None` for only what the card has.
    pub video_cap: Option<u64>,
    pub video_budget: u64,
    pub system_budget: u64,
    /// The dedicated memory the guest is told the card has.
    pub video_told: u64,
}

impl MemoryLimits {
    /// The limits for a card with `video_cap` as the person's own cap, if they set one.
    pub fn new(facts: &AdapterFacts, video_cap: Option<u64>, guest_ram: u64) -> Self {
        Self {
            video_cap,
            video_budget: video_cap.unwrap_or_else(|| video_budget(facts.video_memory)),
            system_budget: guest_ram,
            video_told: video_cap.unwrap_or(facts.video_memory),
        }
    }

    /// These limits held to the most the backend lets a guest take, if it sets a most. That most is
    /// the guest's budget and hard limit, and the card keeps its real size in what the guest is told.
    /// A cap the person set is the smaller of the two and is told as the card's size, as it always
    /// was.
    pub fn within_the_card(self, card: Option<u64>) -> Self {
        let Some(card) = card else { return self };
        let cap = self.video_cap.map_or(card, |asked| asked.min(card));
        let video_told = if self.video_cap.is_some() { cap } else { self.video_told };
        Self { video_cap: Some(cap), video_budget: cap, video_told, ..self }
    }
}

/// What a guest may use of a card with this much dedicated memory, in bytes.
pub fn video_budget(dedicated: u64) -> u64 {
    let card = dedicated.div_ceil(GIB);
    card.saturating_sub((card / HOST_SHARE).max(HOST_MINIMUM_GIB)) * GIB
}

/// How a copy to the staging surface waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOrder {
    /// On the message thread, so nothing else happens until the copy is done. This is slower, and
    /// it is the order the prototype has been proven in.
    Blocking,
    /// With the reply held, while other messages are served.
    Held,
}

/// Settings for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub limits: MemoryLimits,
    /// Tell the guest it may send without waiting. The guest reads this once, as it boots.
    pub async_messages: bool,
    /// Tell the guest to keep a locked allocation's CPU view until the allocation is destroyed.
    /// A lock's address never changes here, so this costs the host nothing.
    pub keep_cpu_views: bool,
    /// The longest a copy to the screen waits for its frame, on the message thread.
    pub frame_wait: Duration,
    pub copy_order: CopyOrder,
}

impl Config {
    /// The usual wait for a frame. It must stay short, as a fence could depend on a later message.
    pub const FRAME_WAIT: Duration = Duration::from_millis(50);

    pub fn new(limits: MemoryLimits) -> Self {
        Self {
            limits,
            async_messages: false,
            keep_cpu_views: true,
            frame_wait: Self::FRAME_WAIT,
            copy_order: CopyOrder::Blocking,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_card_keeps_an_eighth_for_the_host() {
        assert_eq!(video_budget(32 * GIB), 28 * GIB);
    }

    #[test]
    fn a_small_card_keeps_the_minimum() {
        assert_eq!(video_budget(8 * GIB), 6 * GIB);
    }

    #[test]
    fn a_card_slightly_under_a_round_size_counts_as_that_size() {
        assert_eq!(video_budget(32 * GIB - 4096), 28 * GIB);
    }

    #[test]
    fn a_tiny_card_leaves_nothing() {
        assert_eq!(video_budget(GIB), 0);
    }

    fn card(video_memory: u64) -> AdapterFacts {
        use guesthouse_backend::Backend as _;
        let facts = guesthouse_backend_standin::StandIn::new().facts().clone();
        AdapterFacts { video_memory, ..facts }
    }

    fn limits(asked: Option<u64>, backend: Option<u64>) -> MemoryLimits {
        MemoryLimits::new(&card(12 * GIB), asked, 16 * GIB).within_the_card(backend)
    }

    #[test]
    fn a_backends_cap_is_the_budget_and_limit_but_the_card_keeps_its_size() {
        let limits = limits(None, Some(8 * GIB));
        assert_eq!((limits.video_cap, limits.video_budget), (Some(8 * GIB), 8 * GIB));
        assert_eq!(limits.video_told, 12 * GIB);
    }

    #[test]
    fn a_persons_cap_is_told_as_the_cards_size() {
        let limits = limits(Some(4 * GIB), None);
        assert_eq!(
            (limits.video_cap, limits.video_budget, limits.video_told),
            (Some(4 * GIB), 4 * GIB, 4 * GIB)
        );
    }

    #[test]
    fn a_persons_cap_and_a_backends_meet_at_the_smaller() {
        let under = limits(Some(4 * GIB), Some(8 * GIB));
        assert_eq!(
            (under.video_cap, under.video_budget, under.video_told),
            (Some(4 * GIB), 4 * GIB, 4 * GIB)
        );
        let over = limits(Some(10 * GIB), Some(8 * GIB));
        assert_eq!((over.video_cap, over.video_budget, over.video_told), (Some(8 * GIB), 8 * GIB, 8 * GIB));
    }

    #[test]
    fn with_no_cap_the_guest_is_told_the_whole_card() {
        let limits = limits(None, None);
        assert_eq!((limits.video_cap, limits.video_budget, limits.video_told), (None, 10 * GIB, 12 * GIB));
    }
}
