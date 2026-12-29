//! What a session is told at startup.

use guesthouse_backend::AdapterFacts;
use std::time::Duration;

const GIB: u64 = 1 << 30;
/// The host's desktop keeps an eighth of the card, and never less than this, but never more than
/// half of it either.
const HOST_SHARE: u64 = 8;
const HOST_MINIMUM_GIB: u64 = 2;
const HOST_MOST_PART: u64 = 2;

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

/// What a guest may use of a card with this much dedicated memory, in bytes. The 2 GiB the host
/// keeps at the least would be all of a 2 GiB card, so a card that small keeps half for the host,
/// and one under 2 GiB keeps nothing.
pub fn video_budget(dedicated: u64) -> u64 {
    (video_budget_gib(dedicated) * GIB).min(dedicated)
}

/// The same in whole GiB, which is how the app offers it as a cap.
fn video_budget_gib(dedicated: u64) -> u64 {
    let card = dedicated.div_ceil(GIB);
    let host = (card / HOST_SHARE).max(HOST_MINIMUM_GIB).min(card / HOST_MOST_PART);
    card - host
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

/// The most memory mappings a process may have, where Linux doesn't say: its own default.
const USUAL_MOST_MAPPINGS: usize = 65_530;
/// A range of the window with video memory in it is a mapping, and splits the window around it into
/// another, here and in the VMM alike. That is half of what each may have, and the rest is for the
/// guest's pages here and for everything else in the VMM.
const MAPPINGS_PER_WINDOW_LOCK: usize = 2 * 2;

/// How many ranges of the window may hold video memory at once, where a process may have
/// `most_mappings`. The daemon could go on past that, but the VMM would lose the whole window.
pub fn window_locks_within(most_mappings: Option<usize>) -> usize {
    most_mappings.unwrap_or(USUAL_MOST_MAPPINGS) / MAPPINGS_PER_WINDOW_LOCK
}

/// Settings for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub limits: MemoryLimits,
    /// Tell the guest it may send without waiting. The guest reads this once, as it boots.
    pub async_messages: bool,
    /// A CPU lock leaves an allocation the driver asked to have in CPU-visible video memory there,
    /// laid into the window, when QEMU can do that. See `session/window_lock.rs`.
    pub vram_lock: bool,
    /// The most ranges of the window that may hold video memory at once: see [`window_locks_within`].
    pub window_locks: usize,
    /// Tell the guest to keep a locked allocation's CPU view until the allocation is destroyed.
    /// A lock's address never changes here, so this costs the host nothing.
    pub keep_cpu_views: bool,
    /// The longest a copy to the screen waits for its frame, on the message thread.
    pub frame_wait: Duration,
    pub copy_order: CopyOrder,
    /// Video memory kept free on the card: an allocation that would leave less goes to system
    /// memory, where the backend has that and can say what the card has free. Zero keeps none.
    pub card_reserve: u64,
}

impl Config {
    /// The usual wait for a frame. It must stay short, as a fence could depend on a later message.
    pub const FRAME_WAIT: Duration = Duration::from_millis(50);

    pub fn new(limits: MemoryLimits) -> Self {
        Self {
            limits,
            async_messages: false,
            vram_lock: false,
            window_locks: window_locks_within(None),
            keep_cpu_views: true,
            frame_wait: Self::FRAME_WAIT,
            copy_order: CopyOrder::Blocking,
            card_reserve: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_takes_at_most_half_of_the_mappings_a_process_may_have() {
        assert_eq!(window_locks_within(None), 16_382);
        assert_eq!(window_locks_within(Some(65_530)), 16_382);
        // What newer systems allow has room for every allocation a guest may have.
        assert_eq!(window_locks_within(Some(1 << 20)), crate::session::MOST_ALLOCATIONS);
        assert_eq!(window_locks_within(Some(0)), 0);
    }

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
    fn a_card_of_four_gib_keeps_the_minimum_and_half() {
        assert_eq!(video_budget(4 * GIB), 2 * GIB);
    }

    #[test]
    fn a_card_of_two_or_three_gib_keeps_half_for_the_host() {
        // A Radeon 610M's carve-out, as amdgpu reads it.
        assert_eq!(video_budget(2_147_483_648), GIB);
        assert_eq!(video_budget(3 * GIB), 2 * GIB);
    }

    #[test]
    fn a_card_under_two_gib_is_the_guests() {
        assert_eq!(video_budget(GIB), GIB);
        assert_eq!(video_budget(512 << 20), 512 << 20);
        assert_eq!(video_budget(0), 0);
    }

    #[test]
    fn a_bigger_card_never_gives_less() {
        let budgets: Vec<u64> = (0..=64).map(|gib| video_budget_gib(gib * GIB)).collect();
        assert!(budgets.windows(2).all(|pair| pair[0] <= pair[1]), "{budgets:?}");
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
