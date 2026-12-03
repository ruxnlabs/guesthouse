//! Delays measured along a guest's screen (input to the guest's commit, a round trip, a frame to
//! the screen), summed up for a log line. Both ends use it: the presenter in the guest and the
//! viewer on the host.

use std::time::Duration;

/// Delays gathered since the last summary.
#[derive(Debug, Default)]
pub struct Samples {
    values: Vec<Duration>,
}

/// What a set of samples came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub median: Duration,
    /// The 95th percentile: one sample in twenty is slower.
    pub p95: Duration,
    pub most: Duration,
}

impl Samples {
    pub fn add(&mut self, value: Duration) {
        self.values.push(value);
    }

    /// The summary of what was gathered, which then starts over; `None` with nothing gathered.
    pub fn take(&mut self) -> Option<Summary> {
        let mut values = std::mem::take(&mut self.values);
        if values.is_empty() {
            return None;
        }
        values.sort();
        let at = |fraction: f64| values[((values.len() - 1) as f64 * fraction).round() as usize];
        Some(Summary { count: values.len(), median: at(0.5), p95: at(0.95), most: values[values.len() - 1] })
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |value: Duration| value.as_secs_f64() * 1000.0;
        write!(
            f,
            "{} samples, median {:.2} ms, 95% {:.2} ms, most {:.2} ms",
            self.count,
            ms(self.median),
            ms(self.p95),
            ms(self.most)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_of_twenty_and_then_none() {
        let mut samples = Samples::default();
        for ms in (1..=20).rev() {
            samples.add(Duration::from_millis(ms));
        }
        let summary = samples.take().unwrap();
        assert_eq!(summary.count, 20);
        assert_eq!(summary.median, Duration::from_millis(11));
        assert_eq!(summary.p95, Duration::from_millis(19));
        assert_eq!(summary.most, Duration::from_millis(20));
        assert_eq!(
            summary.to_string(),
            "20 samples, median 11.00 ms, 95% 19.00 ms, most 20.00 ms"
        );
        assert_eq!(samples.take(), None);
    }
}
