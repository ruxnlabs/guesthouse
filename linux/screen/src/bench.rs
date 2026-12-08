//! Lightweight viewer latency & frame telemetry (receive -> commit, commit -> present, input -> send).

use std::time::Duration;

const MAX_SAMPLES: usize = 8192;

#[derive(Default)]
pub struct LatencyTracker {
    recv_to_commit_us: Vec<u32>,
    commit_to_present_us: Vec<u32>,
    input_to_send_us: Vec<u32>,
    pub frames_committed: u64,
    pub input_events: u64,
}

impl LatencyTracker {
    pub fn record_recv_to_commit(&mut self, d: Duration) {
        self.frames_committed += 1;
        if self.recv_to_commit_us.len() < MAX_SAMPLES {
            self.recv_to_commit_us.push(d.as_micros().min(u128::from(u32::MAX)) as u32);
        }
    }

    pub fn record_commit_to_present(&mut self, d: Duration) {
        if self.commit_to_present_us.len() < MAX_SAMPLES {
            self.commit_to_present_us.push(d.as_micros().min(u128::from(u32::MAX)) as u32);
        }
    }

    pub fn record_input_to_send(&mut self, d: Duration) {
        self.input_events += 1;
        if self.input_to_send_us.len() < MAX_SAMPLES {
            self.input_to_send_us.push(d.as_micros().min(u128::from(u32::MAX)) as u32);
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "bench: frames={} inputs={} recv->commit(us)={} commit->present(us)={} input->send(us)={}",
            self.frames_committed,
            self.input_events,
            percentiles(&self.recv_to_commit_us),
            percentiles(&self.commit_to_present_us),
            percentiles(&self.input_to_send_us),
        )
    }
}

fn percentiles(samples: &[u32]) -> String {
    if samples.is_empty() {
        return "none".to_owned();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |p: usize| sorted[(sorted.len() - 1) * p / 100];
    format!("n={} p50={} p95={} p99={}", sorted.len(), at(50), at(95), at(99))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_report_p50_p95_p99() {
        let mut t = LatencyTracker::default();
        for us in 1..=100 {
            t.record_recv_to_commit(Duration::from_micros(us));
        }
        assert!(t.summary().contains("p50=50 p95=95 p99=99"));
    }
}
