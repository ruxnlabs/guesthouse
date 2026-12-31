// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::time::{Duration, Instant};

/// Keep the last picture reasonably recent even if nobody is watching.
pub(super) const IDLE_INTERVAL: Duration = Duration::from_millis(100);

/// How a try at handing the picture out went.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Drawn into a slot, and sent to every reader there is.
    Published,
    /// No reader yet. The last surface still needs a copy, even if the guest stops.
    Deferred,
    /// No slot available yet, including while a resize must wait for an old copy.
    NoSlot,
    /// The display drew nothing: the picture changed size, or there is none yet.
    NotDrawn,
    /// The surface Kosmodrom's display was to show is not there, or not of the slots' size.
    Refused,
}

/// When the newest picture is owed to the readers. No calls in it, so it can be tested alone.
#[derive(Default)]
pub(super) struct Plan {
    /// The display has a picture of the slots' size to give.
    picture: bool,
    /// The newest picture has not been submitted yet.
    owed: bool,
    /// Only set when unwatched exports may be deferred.
    last_submit: Option<Instant>,
}

impl Plan {
    pub(super) fn frame(&mut self) {
        self.picture = true;
    }

    /// Whether to try again now, while the guest shows nothing new.
    pub(super) fn try_again(&self) -> bool {
        self.picture && self.owed
    }

    /// The picture on show is to be handed out once more, though the guest shows nothing new.
    pub(super) fn again(&mut self) {
        self.owed = true;
    }

    pub(super) fn submitted(&mut self, now: Instant) {
        self.last_submit = Some(now);
    }

    pub(super) fn defer(&self, now: Instant, readers: u32, snapshot: bool, resize: bool) -> bool {
        readers == 0
            && !snapshot
            && !resize
            && self.last_submit.is_some_and(|last| now.duration_since(last) < IDLE_INTERVAL)
    }

    pub(super) fn tried(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Published => self.owed = false,
            Outcome::NoSlot | Outcome::Deferred => self.owed = true,
            Outcome::NotDrawn | Outcome::Refused => {
                // Not again until the guest shows something: the display would say no again.
                self.picture = false;
                self.owed = false;
                self.last_submit = None;
            }
        }
    }
}

/// Decides whether `GUESTHOUSE_KOSM_IDLE_EXPORT` enables unwatched export coalescing.
/// `1` requires the frame sync broker to be disabled; `sync` enables it unconditionally.
pub(super) fn idle_export_enabled(idle_var: Option<&str>, no_broker_var: Option<&str>) -> bool {
    match idle_var {
        Some("1") => no_broker_var == Some("1"),
        Some("sync") => true,
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReplyAction {
    Refused,
    HoldForSlot,
    AnswerNow,
}

/// Decides how `try_now` answers `self.untold` for a given `hand_out()` outcome.
/// A `NoSlot` on a wait-pipelined frame waits for a free slot so `told` stays ordered after GPU
/// work, whereas `Deferred` (unwatched idle coalescing) answers immediately so guest flips never
/// hang when no reader is attached.
pub(super) fn reply_action(outcome: &Outcome, has_wait: bool) -> ReplyAction {
    match outcome {
        Outcome::Refused => ReplyAction::Refused,
        Outcome::NoSlot if has_wait => ReplyAction::HoldForSlot,
        Outcome::Published | Outcome::Deferred | Outcome::NoSlot | Outcome::NotDrawn => {
            ReplyAction::AnswerNow
        }
    }
}

/// The slots' format for a picture of `format`. An encoder or an older viewer can't take `l10b`:
/// while there is one, the picture is drawn into `l10r` slots.
pub(super) fn slot_format(format: u32, all_read_rgb10: bool) -> u32 {
    if format == super::FORMAT_L10B && !all_read_rgb10 { super::FORMAT_L10R } else { format }
}

/// Returns whether slots need to be recreated for `(width, height, format)`.
pub(super) fn needs_new_slots(
    current: Option<(u32, u32, u32)>,
    width: u32,
    height: u32,
    format: u32,
) -> bool {
    current != Some((width, height, format))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_flips_do_not_push_out_the_last_copy_or_delay_a_reader() {
        let mut plan = Plan::default();
        let start = Instant::now();
        plan.frame();
        assert!(!plan.defer(start, 0, false, false));
        plan.submitted(start);
        for ms in [4, 8, 92, 99] {
            plan.frame();
            let now = start + Duration::from_millis(ms);
            assert!(plan.defer(now, 0, false, false));
            plan.tried(&Outcome::Deferred);
            assert!(plan.try_again());
            assert!(!plan.defer(now, 0, true, false));
            assert!(!plan.defer(now, 0, false, true));
            for readers in [1, 2, 4, 1] {
                assert!(!plan.defer(now, readers, false, false));
            }
        }
        assert!(!plan.defer(start + IDLE_INTERVAL, 0, false, false));
        plan.tried(&Outcome::NoSlot);
        assert!(plan.try_again());
        plan.tried(&Outcome::Published);
        assert!(!plan.try_again());
    }

    #[test]
    fn a_forgotten_or_refused_picture_never_gets_a_delayed_copy() {
        for outcome in [Outcome::NotDrawn, Outcome::Refused] {
            let mut plan = Plan::default();
            let now = Instant::now();
            plan.frame();
            plan.submitted(now);
            plan.tried(&Outcome::Deferred);
            plan.tried(&outcome);
            assert!(!plan.try_again());
            plan.frame();
            assert!(!plan.defer(now, 0, false, false));
        }
    }

    #[test]
    fn nothing_is_tried_again_before_the_guest_shows_a_picture() {
        let mut plan = Plan::default();
        assert!(!plan.try_again());
        plan.tried(&Outcome::NoSlot);
        assert!(!plan.try_again(), "no picture of the slots' size yet");
        plan.frame();
        assert!(plan.try_again());
    }

    #[test]
    fn a_frame_that_found_no_slot_is_owed_until_it_is_published() {
        let mut plan = Plan::default();
        plan.frame();
        assert!(!plan.try_again(), "a frame handed out with the guest's word is owed nothing");
        plan.tried(&Outcome::NoSlot);
        assert!(plan.try_again());
        plan.tried(&Outcome::NoSlot);
        assert!(plan.try_again(), "still owed after another try");
        plan.tried(&Outcome::Published);
        assert!(!plan.try_again());
    }

    #[test]
    fn a_picture_the_display_would_not_draw_waits_for_the_next_frame() {
        let mut plan = Plan::default();
        plan.frame();
        plan.tried(&Outcome::NoSlot);
        plan.tried(&Outcome::NotDrawn);
        assert!(!plan.try_again(), "no retry the display would refuse again");
        plan.frame();
        plan.tried(&Outcome::NoSlot);
        assert!(plan.try_again(), "and owed once there is one");
    }
}
