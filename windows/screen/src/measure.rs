//! Measuring a guest's screen from the viewer, all on the host's clock:
//!
//! - the round trip: the viewer moves the guest's pointer itself, between two points five times a
//!   second, and times each move until the guest says its cursor plane moved (a Hyper-V socket each
//!   way, the presenter, uinput, the compositor and its commit);
//! - a frame to the screen: from a frame's arrival to the vblank that showed it (DXGI's frame
//!   statistics for the swap chain);
//! - the gaps between frames as they arrive.
//!
//! Only with `--measure`: it moves the guest's pointer on its own.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use guesthouse_frames_core::input::Input;
use guesthouse_frames_core::timing::Samples;

use crate::window_input::Place;

/// How often the pointer is moved.
const EVERY: Duration = Duration::from_millis(200);
/// How often a summary is logged.
const REPORT: Duration = Duration::from_secs(5);

pub struct Measure {
    next_move: Instant,
    left: bool,
    /// When the last move went out, until the guest's cursor answers it.
    sent: Option<Instant>,
    round_trips: Samples,
    /// Frames drawn and presented, by present count, with when each arrived (QPC ticks).
    presented: VecDeque<(u32, i64)>,
    to_screen: Samples,
    last_arrival: Option<Instant>,
    gaps: Samples,
    reported: Instant,
    ticks_per_second: i64,
}

impl Measure {
    pub fn new(ticks_per_second: i64) -> Self {
        let now = Instant::now();
        Self {
            next_move: now + EVERY,
            left: false,
            sent: None,
            round_trips: Samples::default(),
            presented: VecDeque::new(),
            to_screen: Samples::default(),
            last_arrival: None,
            gaps: Samples::default(),
            reported: now,
            ticks_per_second,
        }
    }

    /// How long until [`Measure::tick`] has something to do.
    pub fn wait(&self, now: Instant) -> Duration {
        self.next_move.min(self.reported + REPORT).saturating_duration_since(now)
    }

    /// A pointer move to send now, when one is due. Between two points a fifth of the way in from
    /// each side, on the picture's middle line.
    pub fn tick(&mut self, now: Instant, place: Option<Place>) -> Option<Input> {
        if now < self.next_move {
            return None;
        }
        self.next_move = now + EVERY;
        let place = place?;
        self.left = !self.left;
        let (width, height) = (f64::from(place.picture.0), f64::from(place.picture.1));
        let x = if self.left { width * 0.2 } else { width * 0.8 };
        self.sent = Some(now);
        Some(Input::MoveTo { x: x.round(), y: (height / 2.0).round() })
    }

    /// The guest's cursor moved.
    pub fn cursor_moved(&mut self, now: Instant) {
        if let Some(sent) = self.sent.take() {
            self.round_trips.add(now - sent);
        }
    }

    /// A new frame came.
    pub fn frame_arrived(&mut self, now: Instant) {
        if let Some(last) = self.last_arrival.replace(now) {
            self.gaps.add(now - last);
        }
    }

    /// A frame that arrived at `arrived` (QPC ticks) went out as present `count`.
    pub fn presented(&mut self, count: u32, arrived: i64) {
        self.presented.push_back((count, arrived));
        while self.presented.len() > 64 {
            self.presented.pop_front();
        }
    }

    /// The swap chain says present `count` reached the screen at the vblank at `vblank` ticks.
    pub fn on_screen(&mut self, count: u32, vblank: i64) {
        while let Some(&(presented, arrived)) = self.presented.front() {
            if presented > count {
                break;
            }
            self.presented.pop_front();
            if presented == count && vblank >= arrived {
                let ticks = (vblank - arrived) as f64 / self.ticks_per_second as f64;
                self.to_screen.add(Duration::from_secs_f64(ticks));
            }
        }
    }

    /// The summaries, every few seconds.
    pub fn report(&mut self, now: Instant) -> Vec<String> {
        if now < self.reported + REPORT {
            return Vec::new();
        }
        self.reported = now;
        let mut lines = Vec::new();
        if let Some(summary) = self.round_trips.take() {
            lines.push(format!("measure: pointer move to the guest's cursor, round trip: {summary}"));
        }
        if let Some(summary) = self.to_screen.take() {
            lines.push(format!("measure: frame's arrival to the screen: {summary}"));
        }
        if let Some(summary) = self.gaps.take() {
            lines.push(format!("measure: gaps between frames: {summary}"));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_present_counts_from_its_frames_arrival_to_its_vblank() {
        let mut measure = Measure::new(1000);
        measure.presented(5, 100);
        measure.presented(6, 110);
        measure.presented(7, 120);
        measure.on_screen(6, 125);
        let lines = measure.report(Instant::now() + REPORT);
        assert_eq!(
            lines,
            [
                "measure: frame's arrival to the screen: 1 samples, median 15.00 ms, 95% 15.00 ms, most 15.00 ms"
            ]
        );
        assert_eq!(measure.presented.len(), 1, "5 was passed over, 6 counted, 7 waits");
    }

    #[test]
    fn moves_alternate_and_only_when_due() {
        let mut measure = Measure::new(1000);
        let start = measure.next_move - EVERY;
        let place = Place { left: 0.0, top: 0.0, width: 1000.0, height: 500.0, picture: (1000, 500) };
        assert_eq!(measure.tick(start, Some(place)), None);
        assert_eq!(measure.tick(start + EVERY, Some(place)), Some(Input::MoveTo { x: 200.0, y: 250.0 }));
        assert_eq!(measure.tick(start + EVERY * 2, Some(place)), Some(Input::MoveTo { x: 800.0, y: 250.0 }));
    }
}
