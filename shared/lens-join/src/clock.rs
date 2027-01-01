//! Guest-to-Mac clock alignment.
//!
//! When the guest supplies `ClockSync.counter_start/end/freq` (`CNTVCT_EL0`) and the helper's
//! `lens-gpu.bin` supplies a `ClockLine` with `counter_offset` (`Mac counter - guest CNTVCT_EL0`),
//! guest QPC timestamps map to Mac `mach_absolute_time` nanoseconds exactly and stay immune to
//! guest wall-clock jumps. Otherwise alignment falls back to the wall-clock bracket estimate.

use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::ClockLine;

/// Sanity bounds for untrusted guest clock frequencies (1 Hz .. 10 GHz).
const MAX_CLOCK_FREQ_HZ: u64 = 10_000_000_000;
/// Maximum allowed discrepancy between guest QPC duration and guest counter duration before
/// rejecting hostile/mismatched `ClockSync` frequencies.
const MAX_FREQ_DRIFT_MIN_NS: i128 = 500_000_000;
/// Maximum allowed skew between guest counter-derived `mach_ns` and the host's own monotonic
/// bracket around `run_exec` before treating guest `counter_start` as hostile.
const MAX_BRACKET_SKEW_NS: u64 = 30_000_000_000;

/// How guest QPC timestamps were mapped to Mac `mach_absolute_time` nanoseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ClockAlignment {
    /// Exact via `ClockSync.counter_*` and the helper's `counter_offset`.
    Exact,
    /// Fallback via host/guest wall-clock bracketing (`guest_ahead_ns`).
    Estimated,
    /// No alignment available (missing clock lines or unusable guest clock sync).
    #[default]
    None,
}

impl ClockAlignment {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Estimated => "estimated",
            Self::None => "none",
        }
    }
}

/// Host wall-clock and optional monotonic bracket measured by the CLI around `run_exec`.
#[derive(Debug, Clone, Copy)]
pub struct HostClockBracket {
    pub from_wall_ns: u64,
    pub to_wall_ns: u64,
    pub from_mach_ns: Option<u64>,
    pub to_mach_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct OffsetJump {
    /// Pre-jump `mach_ns` coordinate at which the VM pause/offset change occurred
    /// (`line.mach_ns - shift_ns`). Comparing the running pre-jump timestamp against this threshold
    /// keeps post-resume guest QPC readings exact even across multi-second VM pauses.
    threshold_mach_ns: i128,
    /// Signed nanosecond shift added at this offset jump.
    shift_ns: i128,
}

#[derive(Debug, Clone)]
enum QpcMap {
    Exact { qpc_start: u64, qpc_freq: u64, start_mach_ns: u64, end_mach_ns: u64, jumps: Vec<OffsetJump> },
    Estimated { qpc_start: u64, qpc_freq: u64, guest_start_ns: u64, guest_ahead_ns: i128 },
    None,
}

/// Bidirectional clock converter between guest QPC, Mac `mach_ns`, and host/guest wall ns.
#[derive(Debug, Clone)]
pub struct ClockModel {
    clock_lines: Vec<ClockLine>,
    qpc_map: QpcMap,
    guest_ahead: Option<i128>,
    host: HostClockBracket,
    offset_mismatch: bool,
}

impl ClockModel {
    pub fn build(sync: Option<&ClockSync>, clock_lines: &[ClockLine], host: HostClockBracket) -> Self {
        let mut sorted: Vec<ClockLine> = clock_lines.iter().copied().filter(|c| c.mach_ns > 0).collect();
        sorted.sort_by_key(|c| c.mach_ns);

        let guest_ahead = sync.and_then(|s| guest_ahead_ns(s, host.from_wall_ns, host.to_wall_ns));
        let mut offset_mismatch = false;
        let qpc_map = match sync {
            Some(s) => match build_exact(s, &sorted, host) {
                ExactBuild::Ok(map) => map,
                ExactBuild::OffsetMismatch => {
                    offset_mismatch = true;
                    QpcMap::None
                }
                ExactBuild::Unavailable => build_estimated(s, &sorted, guest_ahead).unwrap_or(QpcMap::None),
            },
            None => QpcMap::None,
        };
        Self { clock_lines: sorted, qpc_map, guest_ahead, host, offset_mismatch }
    }

    pub fn alignment(&self) -> ClockAlignment {
        match self.qpc_map {
            QpcMap::Exact { .. } => ClockAlignment::Exact,
            QpcMap::Estimated { .. } => ClockAlignment::Estimated,
            QpcMap::None => ClockAlignment::None,
        }
    }

    /// True when `counter_offset` differed between the clock lines at command start and end
    /// without an in-window clock line pinning down when the shift occurred.
    pub fn has_offset_mismatch(&self) -> bool {
        self.offset_mismatch
    }

    pub fn has_clock_lines(&self) -> bool {
        !self.clock_lines.is_empty()
    }

    pub fn guest_ahead(&self) -> Option<i128> {
        self.guest_ahead
    }

    /// Converts a guest QPC reading to Mac `mach_absolute_time` nanoseconds.
    pub fn qpc_to_mach_ns(&self, qpc: u64) -> Option<u64> {
        match &self.qpc_map {
            QpcMap::Exact { qpc_start, qpc_freq, start_mach_ns, jumps, .. } => {
                let delta_qpc = i128::from(qpc) - i128::from(*qpc_start);
                let delta_ns = delta_qpc.checked_mul(1_000_000_000)? / i128::from(*qpc_freq);
                let mut mach = i128::from(*start_mach_ns).checked_add(delta_ns)?;
                for jump in jumps {
                    if mach >= jump.threshold_mach_ns {
                        mach = mach.checked_add(jump.shift_ns)?;
                    }
                }
                u64::try_from(mach).ok()
            }
            QpcMap::Estimated { qpc_start, qpc_freq, guest_start_ns, guest_ahead_ns } => {
                let delta_qpc = i128::from(qpc) - i128::from(*qpc_start);
                let delta_ns = delta_qpc.checked_mul(1_000_000_000)? / i128::from(*qpc_freq);
                let guest_wall = i128::from(*guest_start_ns).checked_add(delta_ns)?;
                let host_wall = guest_wall.checked_sub(*guest_ahead_ns)?;
                let host_wall_u64 = u64::try_from(host_wall).ok()?;
                self.wall_to_mach_ns(host_wall_u64)
            }
            QpcMap::None => None,
        }
    }

    /// Converts a Mac `mach_ns` timestamp to host Unix wall nanoseconds via the nearest clock line.
    pub fn mach_to_wall_ns(&self, mach_ns: u64) -> Option<u64> {
        let line = nearest_by_mach(&self.clock_lines, mach_ns)?;
        let wall = i128::from(line.wall_ns) + (i128::from(mach_ns) - i128::from(line.mach_ns));
        u64::try_from(wall).ok()
    }

    /// Converts a host Unix wall nanosecond timestamp to Mac `mach_ns` via the nearest clock line.
    pub fn wall_to_mach_ns(&self, wall_ns: u64) -> Option<u64> {
        let line = nearest_by_wall(&self.clock_lines, wall_ns)?;
        let mach = i128::from(line.mach_ns) + (i128::from(wall_ns) - i128::from(line.wall_ns));
        u64::try_from(mach).ok()
    }

    /// Converts a host Unix wall timestamp to guest wall nanoseconds when guest wall clock is sane.
    pub fn host_wall_to_guest_ns(&self, host_wall_ns: u64) -> Option<u64> {
        let ahead = self.guest_ahead?;
        u64::try_from(i128::from(host_wall_ns).checked_add(ahead)?).ok()
    }

    /// Command execution window `[start_mach_ns, end_mach_ns]` on the Mac `mach_absolute_time`
    /// clock. Prefers exact guest counter bounds (clamped within host bounds) and falls back to
    /// the host CLI's own monotonic or wall-clock bracket.
    pub fn command_window_mach_ns(&self) -> Option<(u64, u64)> {
        if let QpcMap::Exact { start_mach_ns, end_mach_ns, .. } = self.qpc_map {
            let mut from = start_mach_ns;
            let mut to = end_mach_ns.max(start_mach_ns);
            if let (Some(h_from), Some(h_to)) = (self.host.from_mach_ns, self.host.to_mach_ns) {
                from = from.clamp(h_from.saturating_sub(1_000_000_000), h_to);
                to = to.clamp(from, h_to);
            }
            return Some((from, to));
        }
        if let (Some(h_from), Some(h_to)) = (self.host.from_mach_ns, self.host.to_mach_ns) {
            return Some((h_from, h_to.max(h_from)));
        }
        let from = self.wall_to_mach_ns(self.host.from_wall_ns)?;
        let to = self.wall_to_mach_ns(self.host.to_wall_ns)?;
        Some((from, to.max(from)))
    }
}

/// How far the guest's wall clock is ahead of the Mac's, in nanoseconds (matches `host_lens.rs`).
pub fn guest_ahead_ns(sync: &ClockSync, from_wall_ns: u64, to_wall_ns: u64) -> Option<i128> {
    let most = i128::from(sync.guest_start_ns) - i128::from(from_wall_ns);
    let least = i128::from(sync.guest_end_ns) - i128::from(to_wall_ns);
    let is_sane = sync.guest_start_ns != 0 && sync.guest_end_ns >= sync.guest_start_ns;
    (is_sane && least <= most).then_some(most)
}

fn ticks_to_mach_ns(ticks: i128, line: &ClockLine, counter_freq: u64) -> Option<u64> {
    if ticks < 0 {
        return None;
    }
    let ns = if line.timebase_numer > 0 && line.timebase_denom > 0 {
        (ticks as u128).checked_mul(u128::from(line.timebase_numer))? / u128::from(line.timebase_denom)
    } else if counter_freq > 0 {
        (ticks as u128).checked_mul(1_000_000_000)? / u128::from(counter_freq)
    } else {
        return None;
    };
    u64::try_from(ns).ok()
}

fn signed_ticks_to_ns(delta_ticks: i128, line: &ClockLine, counter_freq: u64) -> Option<i128> {
    if line.timebase_numer > 0 && line.timebase_denom > 0 {
        Some(delta_ticks.checked_mul(i128::from(line.timebase_numer))? / i128::from(line.timebase_denom))
    } else if counter_freq > 0 {
        Some(delta_ticks.checked_mul(1_000_000_000)? / i128::from(counter_freq))
    } else {
        None
    }
}

enum ExactBuild {
    Ok(QpcMap),
    /// `counter_offset` changed between command start and end without an in-window clock line to
    /// place the jump, so guest and host timestamps do not fit reliably.
    OffsetMismatch,
    Unavailable,
}

fn build_exact(sync: &ClockSync, lines: &[ClockLine], host: HostClockBracket) -> ExactBuild {
    let (Some(counter_start), Some(counter_end), Some(counter_freq)) =
        (sync.counter_start, sync.counter_end, sync.counter_freq)
    else {
        return ExactBuild::Unavailable;
    };
    if sync.qpc_freq == 0
        || sync.qpc_freq > MAX_CLOCK_FREQ_HZ
        || counter_freq == 0
        || counter_freq > MAX_CLOCK_FREQ_HZ
        || sync.qpc_end < sync.qpc_start
        || counter_end < counter_start
    {
        return ExactBuild::Unavailable;
    }

    // Verify QPC elapsed time agrees roughly with CNTVCT_EL0 elapsed time to reject hostile frequencies.
    let Some(qpc_num) = u128::from(sync.qpc_end - sync.qpc_start).checked_mul(1_000_000_000) else {
        return ExactBuild::Unavailable;
    };
    let Some(cnt_num) = u128::from(counter_end - counter_start).checked_mul(1_000_000_000) else {
        return ExactBuild::Unavailable;
    };
    let qpc_dur_ns = (qpc_num / u128::from(sync.qpc_freq)) as i128;
    let cnt_dur_ns = (cnt_num / u128::from(counter_freq)) as i128;
    let max_drift = MAX_FREQ_DRIFT_MIN_NS.max(qpc_dur_ns / 10);
    if (qpc_dur_ns - cnt_dur_ns).abs() > max_drift {
        return ExactBuild::Unavailable;
    }

    let offset_lines: Vec<&ClockLine> = lines.iter().filter(|l| l.has_counter_offset()).collect();
    if offset_lines.is_empty() {
        return ExactBuild::Unavailable;
    }

    // Pick the clock line closest to command start (preferring the host monotonic bracket if known).
    let start_ref_line = if let Some(h_from) = host.from_mach_ns {
        nearest_ref_by_mach(&offset_lines, h_from)
    } else {
        nearest_ref_by_wall(&offset_lines, host.from_wall_ns)
    };
    let end_ref_line = if let Some(h_to) = host.to_mach_ns {
        nearest_ref_by_mach(&offset_lines, h_to)
    } else {
        nearest_ref_by_wall(&offset_lines, host.to_wall_ns)
    };

    let (Some(start_ticks), Some(end_ticks)) = (
        i128::from(counter_start).checked_add(i128::from(start_ref_line.counter_offset)),
        i128::from(counter_end).checked_add(i128::from(end_ref_line.counter_offset)),
    ) else {
        return ExactBuild::Unavailable;
    };
    let (Some(start_mach_ns), Some(end_mach_ns)) = (
        ticks_to_mach_ns(start_ticks, start_ref_line, counter_freq),
        ticks_to_mach_ns(end_ticks, end_ref_line, counter_freq),
    ) else {
        return ExactBuild::Unavailable;
    };
    if start_mach_ns == 0 || end_mach_ns < start_mach_ns {
        return ExactBuild::Unavailable;
    }

    // Reject hostile guest counter_start wildly outside the host CLI's own monotonic bracket.
    if let (Some(h_from), Some(h_to)) = (host.from_mach_ns, host.to_mach_ns) {
        let lo = h_from.saturating_sub(MAX_BRACKET_SKEW_NS);
        let hi = h_to.saturating_add(MAX_BRACKET_SKEW_NS);
        if start_mach_ns < lo || start_mach_ns > hi {
            return ExactBuild::Unavailable;
        }
    }

    // Track any mid-run `counter_offset` jumps (e.g. VM pause/resume during the command) strictly
    // within `(start_mach_ns, end_mach_ns]`. If `counter_offset` differed between start and end
    // without an in-window clock line placing the jump, report `OffsetMismatch` rather than
    // silently misaligning timestamps.
    let mut jumps = Vec::new();
    let mut prev_offset = start_ref_line.counter_offset;
    for line in &offset_lines {
        if line.mach_ns > start_mach_ns && line.mach_ns <= end_mach_ns && line.counter_offset != prev_offset {
            let delta_ticks = i128::from(line.counter_offset) - i128::from(prev_offset);
            let Some(shift_ns) = signed_ticks_to_ns(delta_ticks, line, counter_freq) else {
                return ExactBuild::OffsetMismatch;
            };
            let threshold_mach_ns = i128::from(line.mach_ns).saturating_sub(shift_ns);
            jumps.push(OffsetJump { threshold_mach_ns, shift_ns });
            prev_offset = line.counter_offset;
        }
    }
    if prev_offset != end_ref_line.counter_offset {
        return ExactBuild::OffsetMismatch;
    }

    ExactBuild::Ok(QpcMap::Exact {
        qpc_start: sync.qpc_start,
        qpc_freq: sync.qpc_freq,
        start_mach_ns,
        end_mach_ns,
        jumps,
    })
}

fn build_estimated(sync: &ClockSync, lines: &[ClockLine], guest_ahead: Option<i128>) -> Option<QpcMap> {
    let ahead = guest_ahead?;
    if lines.is_empty()
        || sync.qpc_freq == 0
        || sync.qpc_freq > MAX_CLOCK_FREQ_HZ
        || sync.qpc_end < sync.qpc_start
    {
        return None;
    }
    Some(QpcMap::Estimated {
        qpc_start: sync.qpc_start,
        qpc_freq: sync.qpc_freq,
        guest_start_ns: sync.guest_start_ns,
        guest_ahead_ns: ahead,
    })
}

fn nearest_by_mach(lines: &[ClockLine], mach_ns: u64) -> Option<&ClockLine> {
    if lines.is_empty() {
        return None;
    }
    let idx = lines.partition_point(|l| l.mach_ns < mach_ns);
    let cand_a = idx.checked_sub(1).and_then(|i| lines.get(i));
    let cand_b = lines.get(idx);
    match (cand_a, cand_b) {
        (Some(a), Some(b)) => {
            if mach_ns.abs_diff(a.mach_ns) <= mach_ns.abs_diff(b.mach_ns) {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn nearest_by_wall(lines: &[ClockLine], wall_ns: u64) -> Option<&ClockLine> {
    lines.iter().min_by_key(|l| l.wall_ns.abs_diff(wall_ns))
}

fn nearest_ref_by_mach<'a>(lines: &[&'a ClockLine], mach_ns: u64) -> &'a ClockLine {
    lines.iter().copied().min_by_key(|l| l.mach_ns.abs_diff(mach_ns)).expect("non-empty")
}

fn nearest_ref_by_wall<'a>(lines: &[&'a ClockLine], wall_ns: u64) -> &'a ClockLine {
    lines.iter().copied().min_by_key(|l| l.wall_ns.abs_diff(wall_ns)).expect("non-empty")
}
