// SPDX-License-Identifier: GPL-2.0-or-later
//! What the guard refused, counted: in all, and by the reason, with a line in the log for the
//! first few of each reason.
//!
//! A guest can make any number of refusals, so a reason's lines are few. A flood of one reason
//! must not hide the first of another, which is why the lines are counted for each reason and not
//! for all of them. The counts are never limited: `status` says them all.

use guesthouse_pvg_sys::Refusal;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// How many refusals of one reason get a line in the log.
pub const LINES_PER_REASON: u64 = 8;

#[derive(Default)]
pub struct Refusals {
    all: AtomicU64,
    by_reason: Mutex<BTreeMap<&'static str, u64>>,
}

impl Refusals {
    /// Counts a refusal and says what to write to the log for it, if anything.
    pub fn count(&self, refusal: &Refusal) -> Option<String> {
        self.all.fetch_add(1, Ordering::Relaxed);
        let key = refusal.why.key();
        let seen = {
            let mut counts = self.by_reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let seen = counts.entry(key).or_insert(0);
            *seen += 1;
            *seen
        };
        if seen <= LINES_PER_REASON {
            Some(format!("not passed on ({key}, {seen} so far): {refusal}"))
        } else if seen == LINES_PER_REASON + 1 {
            Some(format!("more refusals for {key}, not shown"))
        } else {
            None
        }
    }

    pub fn all(&self) -> u64 {
        self.all.load(Ordering::Relaxed)
    }

    /// The counts of each reason seen, as ` refused_REASON N` words for the end of the `status`
    /// line, where a word followed by a number is a count to whoever reads it. Empty with none.
    pub fn words(&self) -> String {
        let counts = self.by_reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.iter().fold(String::new(), |mut line, (key, count)| {
            let _ = write!(line, " refused_{key} {count}");
            line
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_pvg_sys::guard::{What, Why};

    fn early(why: Why) -> Refusal {
        Refusal { what: What::DeviceWrite { offset: 0x1214, value: 0x3E_8000 }, why }
    }

    #[test]
    fn a_refusal_is_counted_and_its_line_names_the_reason_and_the_write() {
        let refusals = Refusals::default();
        assert_eq!(refusals.words(), "");
        let line = refusals.count(&early(Why::EarlyBlock)).expect("the first has a line");
        assert!(line.contains("early_block"), "{line}");
        assert!(line.contains("0x3e8000") && line.contains("0x1214"), "{line}");
        assert_eq!(refusals.all(), 1);
        assert_eq!(refusals.words(), " refused_early_block 1");
    }

    #[test]
    fn each_reason_has_its_own_few_lines_and_all_are_counted() {
        let refusals = Refusals::default();
        let lines = (0..100).filter_map(|_| refusals.count(&early(Why::EarlyBlock))).count();
        // The lines, and one that says there are more.
        assert_eq!(lines as u64, LINES_PER_REASON + 1);
        // Another reason is not hidden by the flood.
        assert!(refusals.count(&early(Why::EarlyMode)).is_some());
        assert_eq!(refusals.all(), 101);
        assert_eq!(refusals.words(), " refused_early_block 100 refused_early_mode 1");
    }
}
