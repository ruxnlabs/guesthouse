//! How many bytes one end may still send on a stream.
//!
//! STDOUT, STDERR and DATA take from a stream's window, by the length of their payload, and CREDIT
//! puts back what the reader has dealt with. So a stream whose reader stands still stops on its own,
//! with a bounded number of bytes on the way, and holds up no other. A RESULT and a CANCEL need no
//! credit, so a stream can always be ended.

use crate::frame::MAX_PAYLOAD_LEN;
use std::fmt;

/// What a stream starts with, in each direction, without a CREDIT.
pub const INITIAL_CREDIT: u32 = 256 * 1024;
/// More than this is never outstanding, so a peer can't be talked into holding more.
pub const MAX_OUTSTANDING_CREDIT: u32 = 16 * 1024 * 1024;

/// Given back once this much was dealt with, and not for each frame. The rest of the window still
/// takes a frame of the biggest size, so a sender never waits for a CREDIT that isn't coming.
const GIVE_BACK_AT: u32 = INITIAL_CREDIT / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreditError {
    /// More bytes than there was credit for.
    Exhausted {
        wanted: usize,
        left: u32,
    },
    EmptyGrant,
    /// The grant would take the window past [`MAX_OUTSTANDING_CREDIT`].
    TooMuch {
        granted: u32,
        left: u32,
    },
}

impl fmt::Display for CreditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted { wanted, left } => write!(f, "{wanted} bytes were sent with credit for {left}"),
            Self::EmptyGrant => f.write_str("a credit of no bytes was given"),
            Self::TooMuch { granted, left } => write!(
                f,
                "a credit of {granted} bytes on top of {left} is over the {MAX_OUTSTANDING_CREDIT} allowed"
            ),
        }
    }
}

impl std::error::Error for CreditError {}

/// One direction of a stream. The sender keeps one to know what it may send, and the reader keeps the
/// same one to catch a sender that doesn't.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditWindow {
    left: u32,
}

impl Default for CreditWindow {
    fn default() -> Self {
        Self { left: INITIAL_CREDIT }
    }
}

impl CreditWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// One that starts with what both ends agreed on, which is at least a byte and at most
    /// [`MAX_OUTSTANDING_CREDIT`].
    pub fn with_initial(initial: u32) -> Self {
        Self { left: initial.clamp(1, MAX_OUTSTANDING_CREDIT) }
    }

    pub fn left(&self) -> u32 {
        self.left
    }

    /// Takes `bytes` out, or leaves the window as it was if they are more than is left.
    pub fn consume(&mut self, bytes: usize) -> Result<(), CreditError> {
        let left = u32::try_from(bytes).ok().and_then(|bytes| self.left.checked_sub(bytes));
        self.left = left.ok_or(CreditError::Exhausted { wanted: bytes, left: self.left })?;
        Ok(())
    }

    pub fn grant(&mut self, bytes: u32) -> Result<(), CreditError> {
        if bytes == 0 {
            return Err(CreditError::EmptyGrant);
        }
        let left = self.left.checked_add(bytes).filter(|left| *left <= MAX_OUTSTANDING_CREDIT);
        self.left = left.ok_or(CreditError::TooMuch { granted: bytes, left: self.left })?;
        Ok(())
    }
}

/// Gathers what a reader has dealt with, until it is worth a CREDIT frame.
#[derive(Debug, Clone)]
pub struct CreditReturn {
    owed: u32,
    give_back_at: u32,
}

impl Default for CreditReturn {
    fn default() -> Self {
        Self { owed: 0, give_back_at: GIVE_BACK_AT }
    }
}

impl CreditReturn {
    /// One for a stream that started with `window` bytes, which gives back once half of them were dealt
    /// with, or sooner if the rest of the window would no longer take a frame of [`MAX_PAYLOAD_LEN`].
    /// That is so under twice that length, and with a window of just that length each byte is given
    /// back at once. So a sender whose reader keeps up can always send a frame of any size, unless the
    /// window itself is smaller than one.
    pub fn with_window(window: u32) -> Self {
        let window = window.min(MAX_OUTSTANDING_CREDIT);
        let spare = window.saturating_sub(MAX_PAYLOAD_LEN as u32);
        Self { owed: 0, give_back_at: (window / 2).min(spare).max(1) }
    }

    /// How much to give back now, if it is time to.
    pub fn dealt_with(&mut self, bytes: usize) -> Option<u32> {
        self.owed = self.owed.saturating_add(u32::try_from(bytes).unwrap_or(u32::MAX));
        (self.owed >= self.give_back_at).then(|| std::mem::take(&mut self.owed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_gives_out_what_it_has_and_no_more() {
        let mut window = CreditWindow::new();
        window.consume(INITIAL_CREDIT as usize - 1).unwrap();
        assert_eq!(window.consume(2), Err(CreditError::Exhausted { wanted: 2, left: 1 }));
        assert_eq!(window.left(), 1);
        window.consume(1).unwrap();
        window.consume(0).unwrap();
        assert_eq!(window.left(), 0);
        assert!(window.consume(usize::MAX).is_err());
        window.grant(5).unwrap();
        assert_eq!(window.left(), 5);
    }

    #[test]
    fn no_grant_takes_a_window_past_the_most_or_over_its_number() {
        let mut window = CreditWindow::new();
        assert_eq!(window.grant(0), Err(CreditError::EmptyGrant));
        window.grant(MAX_OUTSTANDING_CREDIT - INITIAL_CREDIT).unwrap();
        assert_eq!(window.left(), MAX_OUTSTANDING_CREDIT);
        for granted in [1, u32::MAX] {
            let refused = CreditError::TooMuch { granted, left: MAX_OUTSTANDING_CREDIT };
            assert_eq!(window.grant(granted), Err(refused));
        }
        assert_eq!(window.left(), MAX_OUTSTANDING_CREDIT);
    }

    #[test]
    fn a_window_starts_with_what_was_agreed_on_within_its_bounds() {
        for (asked, left) in [
            (0, 1),
            (1, 1),
            (MAX_PAYLOAD_LEN as u32, MAX_PAYLOAD_LEN as u32),
            (MAX_OUTSTANDING_CREDIT, MAX_OUTSTANDING_CREDIT),
            (MAX_OUTSTANDING_CREDIT + 1, MAX_OUTSTANDING_CREDIT),
            (u32::MAX, MAX_OUTSTANDING_CREDIT),
        ] {
            assert_eq!(CreditWindow::with_initial(asked).left(), left);
        }
        assert_eq!(CreditWindow::with_initial(INITIAL_CREDIT), CreditWindow::new());
    }

    #[test]
    fn credit_comes_back_at_half_of_the_window_or_while_a_whole_frame_still_fits() {
        for (window, at) in [
            (0, 1),
            (10, 1),
            (65_536, 1),
            (65_537, 1),
            (65_538, 2),
            (100_000, 34_464),
            (131_071, 65_535),
            (131_072, 65_536),
            (131_074, 65_537),
            (256 * 1024, 128 * 1024),
            (MAX_OUTSTANDING_CREDIT, MAX_OUTSTANDING_CREDIT / 2),
            (u32::MAX, MAX_OUTSTANDING_CREDIT / 2),
        ] {
            let mut back = CreditReturn::with_window(window);
            assert_eq!(back.dealt_with(at as usize - 1), None, "a window of {window}");
            assert_eq!(back.dealt_with(1), Some(at), "a window of {window}");
            assert_eq!(back.dealt_with(0), None, "nothing is given back twice");
        }
        let mut default = CreditReturn::default();
        assert_eq!(default.dealt_with(INITIAL_CREDIT as usize / 2 - 1), None);
        assert_eq!(default.dealt_with(1), Some(INITIAL_CREDIT / 2));
    }

    #[test]
    fn a_small_window_keeps_going_for_a_sender_that_cuts_its_frames_to_it() {
        for initial in [1, 2, 7, MAX_PAYLOAD_LEN as u32] {
            let mut window = CreditWindow::with_initial(initial);
            let mut back = CreditReturn::with_window(initial);
            for wanted in [MAX_PAYLOAD_LEN, 1, 30_000].into_iter().cycle().take(1000) {
                let length = wanted.min(window.left() as usize);
                assert!(length > 0, "a window of {initial} is stuck");
                window.consume(length).unwrap();
                if let Some(bytes) = back.dealt_with(length) {
                    window.grant(bytes).unwrap();
                }
                assert!(window.left() <= initial);
            }
        }
    }

    #[test]
    fn credit_comes_back_before_a_whole_frame_no_longer_fits() {
        let agreed_on = |window| (CreditWindow::with_initial(window), CreditReturn::with_window(window));
        for (mut window, mut back) in [
            (CreditWindow::new(), CreditReturn::default()),
            agreed_on(65_536),
            agreed_on(65_537),
            agreed_on(100_000),
            agreed_on(131_071),
            agreed_on(256 * 1024),
        ] {
            let initial = window.left();
            let lengths = [MAX_PAYLOAD_LEN, 1, MAX_PAYLOAD_LEN - 1, 7, 30_000, 34_463, MAX_PAYLOAD_LEN];
            for length in lengths.into_iter().cycle().take(10_000) {
                window.consume(length).expect("a sender with a reader that keeps up never waits");
                if let Some(bytes) = back.dealt_with(length) {
                    window.grant(bytes).unwrap();
                }
                assert!(window.left() as usize >= MAX_PAYLOAD_LEN, "a window of {initial} is stuck");
                assert!(window.left() <= initial);
            }
        }
    }
}
