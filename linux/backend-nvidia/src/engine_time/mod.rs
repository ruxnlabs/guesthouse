//! How long this guest's work has run on the graphics engine.
//!
//! The host driver keeps no such count for a program to read. What the card does keep is a log of
//! its graphics engine's context switches: which context came on, which went off, and when, on the
//! card's own clock. Each channel made here is a context the log names by the RM's number for the
//! channel, so the time between a context's start and its end is the time that queue's address
//! space had the engine. A guest's statistics queries about a node's running time are answered
//! from those sums ([`guesthouse_backend::Backend::engine_time`]).
//!
//! Two things keep the sums honest. A context stays on the engine after its work ends, until
//! another needs the engine, so a stay is longer than the work in it: of each stay, only the part
//! of the time the host says the card was busy is counted as work. And a stay that hasn't ended
//! has no end record, so it is counted up to now on the card's clock, less the time the driver
//! takes to hand records on.
//!
//! Nothing is asked of the card until a guest first asks how long a node has run. Binding the log
//! turns the card's logging on for everyone, with a timer in the driver to read it, so a guest
//! that never asks costs nothing. The copy and video engines aren't in this log, and their nodes
//! read as having run nothing.

mod log;
mod tally;

use crate::NvidiaBackend;
use crate::rm::Rm;
use crate::rm::device::Device;
use guesthouse_backend::{SpaceId, Work};
use log::SwitchLog;
use std::time::{Duration, Instant};
use tally::Tally;

/// The driver reads the card's log about 30 times a second, so a record can be this old before it
/// is here. A stay still open is counted up to now less this.
const RECORD_LAG_NANOS: u64 = 50_000_000;
/// A guest that draws a graph asks about every node and process at once. The log is read for the
/// first question, and the rest within this long are answered from the same reading.
const READ_INTERVAL: Duration = Duration::from_millis(20);
/// How often the sums are said in the debug log.
const SAY_INTERVAL: Duration = Duration::from_secs(1);
const WHOLE_PERCENT: u32 = 100;

#[derive(Debug, Default)]
enum Log {
    #[default]
    Untried,
    Bound(SwitchLog),
    /// The card or the driver wouldn't give it, which was said once.
    Refused,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub(crate) struct EngineTime {
    log: Log,
    tally: Tally,
    read_at: Option<Instant>,
    /// The last reading that had records in it: how many, and how long reading and counting took.
    read_cost: (usize, Duration),
    /// When the sums were last said, with what they were then: stayed and counted.
    said: Option<(Instant, u64, u64)>,
}

impl EngineTime {
    pub fn disown(&mut self, context: Option<u32>) {
        if let Some(context) = context {
            self.tally.disown(context);
        }
    }

    pub fn space_gone(&mut self, space: SpaceId) {
        self.tally.space_gone(space);
    }

    /// The nanoseconds work has run on a node, of one space or of all. `busy_percent` is how busy
    /// the host says the card is right now, if it says. `None` when the card's log can't be had.
    pub fn ran<R: Rm>(
        &mut self,
        device: &mut Device<R>,
        busy_percent: Option<u32>,
        space: Option<SpaceId>,
        node: u32,
    ) -> Option<u64> {
        if matches!(self.log, Log::Untried) {
            self.log = match SwitchLog::bind(device) {
                Ok(log) => {
                    ::log::info!(
                        "the card's context switch log is read from here on, for how long work runs"
                    );
                    Log::Bound(log)
                }
                Err(error) => {
                    ::log::warn!(
                        "the card's context switch log can't be had, so how long work runs isn't known: {error}"
                    );
                    Log::Refused
                }
            };
        }
        let Log::Bound(log) = &mut self.log else { return None };
        let now = Instant::now();
        if self.read_at.is_none_or(|at| now.duration_since(at) >= READ_INTERVAL) {
            self.read_at = Some(now);
            let (records, whole) = log.read();
            if !whole {
                ::log::debug!(
                    "context switch records were lost, so the time until the next start isn't counted"
                );
                self.tally.lost();
            }
            // With no clock, only stays that have ended are counted.
            let until = device.gpu_time().map_or(0, |time| time.saturating_sub(RECORD_LAG_NANOS));
            self.tally.count(&records, until, busy_percent.unwrap_or(WHOLE_PERCENT));
            if !records.is_empty() {
                self.read_cost = (records.len(), now.elapsed());
            }
            self.say(now, busy_percent);
        }
        Some(self.tally.ran(space, node))
    }

    fn say(&mut self, now: Instant, busy_percent: Option<u32>) {
        if !::log::log_enabled!(::log::Level::Debug) {
            return;
        }
        let (stayed, counted) = (self.tally.stayed, self.tally.counted);
        let Some((at, stayed_then, counted_then)) = self.said else {
            self.said = Some((now, stayed, counted));
            return;
        };
        let since = now.duration_since(at);
        if since >= SAY_INTERVAL {
            ::log::debug!(
                "engine time over {} ms: on the engine {} µs, card busy {}, counted {} µs, the last {} records read in {} µs",
                since.as_millis(),
                (stayed - stayed_then) / 1000,
                busy_percent.map_or("not known".to_owned(), |busy| format!("{busy} %")),
                counted.saturating_sub(counted_then) / 1000,
                self.read_cost.0,
                self.read_cost.1.as_micros()
            );
            self.said = Some((now, stayed, counted));
        }
    }
}

impl<R: Rm> NvidiaBackend<R> {
    /// A queue's channel has just been made: its context's stays on the engine count for the
    /// queue's address space and node from here on.
    pub(crate) fn count_engine_time(&mut self, work: &Work<'_>) {
        let channel = self.queues.get(&work.queue).and_then(|queue| queue.channel.channel());
        if let Some(context) = channel.and_then(crate::channel::Channel::context_id) {
            self.engine_time.tally.own(context, work.space, work.node);
        }
    }
}

#[cfg(test)]
mod tests;
