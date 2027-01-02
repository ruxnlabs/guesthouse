//! Guest-to-Mac clock alignment.
//!
//! When the guest supplies `ClockSync.counter_start/end/freq` (`CNTVCT_EL0`) and the helper's
//! `lens-gpu.bin` supplies a `ClockLine` with `counter_offset` (`Mac counter - guest CNTVCT_EL0`)
//! within the same helper epoch, guest QPC timestamps map to Mac `mach_absolute_time` nanoseconds
//! exactly and stay immune to guest wall-clock jumps. Offsets are never borrowed across helper
//! epochs, and frames that cross or fall inside an uncertain offset-transition window are flagged
//! so they are excluded from all numbers.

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

/// Result of converting a guest QPC timestamp (+ optional nanosecond offset) to Mac `mach_ns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedTime {
    pub mach_ns: u64,
    /// Monotonic segment index across mid-run `counter_offset` jumps. Two endpoints with different
    /// segments crossed a VM pause or offset change.
    pub segment: usize,
    /// True when the timestamp falls inside an uncertain transition window between the last
    /// pre-jump clock line and the first post-jump clock line (or right on a pause boundary).
    pub uncertain: bool,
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
    /// Lower bound in segment-0 pre-jump coordinates (from the last clock line before the jump).
    uncertain_lo: i128,
    /// Upper bound in segment-0 pre-jump coordinates (from the first clock line after the jump).
    uncertain_hi: i128,
    /// Signed nanosecond shift added when moving past this offset jump.
    shift_ns: i128,
}

#[derive(Debug, Clone)]
enum QpcMap {
    Exact {
        qpc_start: u64,
        qpc_freq: u64,
        start_mach_ns: u64,
        end_mach_ns: u64,
        /// Linear slew correction (`cnt_dur_ns / qpc_dur_ns`) so NTP-slewed guest monotonic
        /// clocks (such as Linux `CLOCK_MONOTONIC`) stay aligned across long runs. Equal (`1/1`)
        /// when clocks share the same rate or the run is shorter than 10 ms.
        rate_num: i128,
        rate_den: i128,
        jumps: Vec<OffsetJump>,
    },
    Estimated {
        qpc_start: u64,
        qpc_freq: u64,
        guest_start_ns: u64,
        guest_ahead_ns: i128,
    },
    None,
}

/// Bidirectional clock converter between guest QPC, Mac `mach_ns`, and host/guest wall ns.
#[derive(Debug, Clone)]
pub struct ClockModel {
    clock_lines: Vec<ClockLine>,
    qpc_map: QpcMap,
    guest_ahead: Option<i128>,
    host: HostClockBracket,
    /// Command duration reported by guest QPC (used to trim the monotonic fallback bracket so
    /// post-command guest report generation time is excluded).
    qpc_dur_ns: Option<u64>,
    /// Helper epochs active during this command.
    active_epochs: Vec<u32>,
    offset_mismatch: bool,
}

impl ClockModel {
    /// Builds a clock model assuming all clock lines belong to a single epoch (epoch 1).
    pub fn build(sync: Option<&ClockSync>, clock_lines: &[ClockLine], host: HostClockBracket) -> Self {
        let with_epochs: Vec<(u32, ClockLine)> = clock_lines.iter().copied().map(|c| (1, c)).collect();
        Self::build_with_epochs(sync, &with_epochs, host)
    }

    /// Builds a clock model preserving each `ClockLine`'s `helper_epoch` so `counter_offset` is
    /// strictly isolated to the active helper epoch(s) and never borrowed from an older helper.
    pub fn build_with_epochs(
        sync: Option<&ClockSync>,
        clock_lines: &[(u32, ClockLine)],
        host: HostClockBracket,
    ) -> Self {
        let mut epoch_lines: Vec<(u32, ClockLine)> =
            clock_lines.iter().copied().filter(|(_, c)| c.mach_ns > 0).collect();
        epoch_lines.sort_by_key(|&(epoch, c)| (c.mach_ns, epoch));
        let sorted: Vec<ClockLine> = epoch_lines.iter().map(|&(_, c)| c).collect();

        let active_epochs = select_active_epochs(&epoch_lines, host);
        let guest_ahead = sync.and_then(|s| guest_ahead_ns(s, host.from_wall_ns, host.to_wall_ns));
        let qpc_dur_ns = sync.and_then(valid_qpc_duration_ns);
        let mut offset_mismatch = false;
        let qpc_map = match sync {
            Some(s) => match build_exact(s, &epoch_lines, &active_epochs, host) {
                ExactBuild::Ok(map) => map,
                ExactBuild::OffsetMismatch => {
                    offset_mismatch = true;
                    QpcMap::None
                }
                ExactBuild::Unavailable => build_estimated(s, &sorted, guest_ahead).unwrap_or(QpcMap::None),
            },
            None => QpcMap::None,
        };
        Self { clock_lines: sorted, qpc_map, guest_ahead, host, qpc_dur_ns, active_epochs, offset_mismatch }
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

    pub fn active_epochs(&self) -> &[u32] {
        &self.active_epochs
    }

    pub fn guest_ahead(&self) -> Option<i128> {
        self.guest_ahead
    }

    /// Converts `base_qpc + add_ns` (in guest QPC time) to Mac `mach_absolute_time` nanoseconds,
    /// preserving the offset-jump `segment` and `uncertain` flag so callers can exclude frames
    /// crossing a VM pause or offset transition.
    pub fn qpc_plus_ns_to_mach_ns(&self, base_qpc: u64, add_ns: u64) -> Option<MappedTime> {
        match &self.qpc_map {
            QpcMap::Exact { qpc_start, qpc_freq, start_mach_ns, rate_num, rate_den, jumps, .. } => {
                let delta_qpc = i128::from(base_qpc) - i128::from(*qpc_start);
                let delta_ns = delta_qpc.checked_mul(1_000_000_000)? / i128::from(*qpc_freq);
                let raw_offset_ns = delta_ns.checked_add(i128::from(add_ns))?;
                let scaled_offset_ns = if *rate_num == *rate_den {
                    raw_offset_ns
                } else {
                    raw_offset_ns.checked_mul(*rate_num)? / *rate_den
                };
                let pre_mach = i128::from(*start_mach_ns).checked_add(scaled_offset_ns)?;
                let mut total_shift = 0i128;
                let mut segment = 0usize;
                let mut uncertain = false;
                for jump in jumps {
                    if pre_mach < jump.uncertain_lo
                        || (jump.uncertain_lo < jump.uncertain_hi && pre_mach == jump.uncertain_lo)
                    {
                        break;
                    } else if pre_mach > jump.uncertain_hi {
                        total_shift = total_shift.checked_add(jump.shift_ns)?;
                        segment += 1;
                    } else {
                        uncertain = true;
                        break;
                    }
                }
                let mach_ns = u64::try_from(pre_mach.checked_add(total_shift)?).ok()?;
                Some(MappedTime { mach_ns, segment, uncertain })
            }
            QpcMap::Estimated { qpc_start, qpc_freq, guest_start_ns, guest_ahead_ns } => {
                let delta_qpc = i128::from(base_qpc) - i128::from(*qpc_start);
                let delta_ns = delta_qpc.checked_mul(1_000_000_000)? / i128::from(*qpc_freq);
                let guest_wall =
                    i128::from(*guest_start_ns).checked_add(delta_ns)?.checked_add(i128::from(add_ns))?;
                let host_wall = guest_wall.checked_sub(*guest_ahead_ns)?;
                let host_wall_u64 = u64::try_from(host_wall).ok()?;
                let mach_ns = self.wall_to_mach_ns(host_wall_u64)?;
                Some(MappedTime { mach_ns, segment: 0, uncertain: false })
            }
            QpcMap::None => None,
        }
    }

    /// Converts a guest QPC reading to Mac `mach_absolute_time` nanoseconds, returning `None` if
    /// alignment is unavailable or the reading falls inside an uncertain offset-jump window.
    pub fn qpc_to_mach_ns(&self, qpc: u64) -> Option<u64> {
        self.qpc_plus_ns_to_mach_ns(qpc, 0).filter(|m| !m.uncertain).map(|m| m.mach_ns)
    }

    /// Scales a guest QPC nanosecond duration onto the host `mach_ns` clock rate (exact identity
    /// unless `Exact` alignment applied linear NTP/chrony slew correction).
    pub fn scale_dur_ns(&self, dur_ns: u64) -> Option<u64> {
        match &self.qpc_map {
            QpcMap::Exact { rate_num, rate_den, .. } if rate_num != rate_den => {
                let scaled = i128::from(dur_ns).checked_mul(*rate_num)? / *rate_den;
                u64::try_from(scaled).ok()
            }
            _ => Some(dur_ns),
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
    /// clock. Prefers exact guest counter bounds (clamped within host bounds); in monotonic
    /// fallback, trims the end to `from_mach_ns + qpc_dur_ns` so post-command guest report
    /// generation time is excluded.
    pub fn command_window_mach_ns(&self) -> Option<(u64, u64)> {
        if let QpcMap::Exact { start_mach_ns, end_mach_ns, .. } = self.qpc_map {
            let mut from = start_mach_ns;
            let mut to = end_mach_ns.max(start_mach_ns);
            if let (Some(h_from), Some(h_to)) = (self.host.from_mach_ns, self.host.to_mach_ns) {
                let h_hi = h_to.max(h_from);
                from = from.clamp(h_from.saturating_sub(1_000_000_000), h_hi);
                to = to.clamp(from, h_hi);
            }
            return Some((from, to));
        }
        if let (Some(h_from), Some(h_to)) = (self.host.from_mach_ns, self.host.to_mach_ns) {
            let mut to = h_to.max(h_from);
            if let Some(qpc_dur) = self.qpc_dur_ns {
                to = to.min(h_from.saturating_add(qpc_dur));
            }
            return Some((h_from, to));
        }
        let from = self.wall_to_mach_ns(self.host.from_wall_ns)?;
        let to = self.wall_to_mach_ns(self.host.to_wall_ns.max(self.host.from_wall_ns))?;
        let mut end = to.max(from);
        if let Some(qpc_dur) = self.qpc_dur_ns {
            end = end.min(from.saturating_add(qpc_dur));
        }
        Some((from, end))
    }
}

/// How far the guest's wall clock is ahead of the Mac's, in nanoseconds (matches `host_lens.rs`).
pub fn guest_ahead_ns(sync: &ClockSync, from_wall_ns: u64, to_wall_ns: u64) -> Option<i128> {
    let most = i128::from(sync.guest_start_ns) - i128::from(from_wall_ns);
    let least = i128::from(sync.guest_end_ns) - i128::from(to_wall_ns);
    let is_sane = sync.guest_start_ns != 0 && sync.guest_end_ns >= sync.guest_start_ns;
    (is_sane && least <= most).then_some(most)
}

fn valid_qpc_duration_ns(sync: &ClockSync) -> Option<u64> {
    if sync.qpc_freq == 0 || sync.qpc_freq > MAX_CLOCK_FREQ_HZ || sync.qpc_end < sync.qpc_start {
        return None;
    }
    let num = u128::from(sync.qpc_end - sync.qpc_start).checked_mul(1_000_000_000)?;
    u64::try_from(num / u128::from(sync.qpc_freq)).ok()
}

/// Selects the helper epoch(s) active during the command's host bracket.
///
/// Any clock line landing inside the host bracket designates an active epoch; if none landed
/// inside the bracket, the single epoch of the clock line nearest the bracket (preferring the
/// higher epoch on ties) is selected. An older helper's epoch is never mixed into a newer one.
fn select_active_epochs(lines: &[(u32, ClockLine)], host: HostClockBracket) -> Vec<u32> {
    if lines.is_empty() {
        return Vec::new();
    }
    let (use_mach, lo, hi) = match (host.from_mach_ns, host.to_mach_ns) {
        (Some(f), Some(t)) => (true, f, t.max(f)),
        _ => (false, host.from_wall_ns, host.to_wall_ns.max(host.from_wall_ns)),
    };
    let ts_of = |c: &ClockLine| if use_mach { c.mach_ns } else { c.wall_ns };

    let mut in_win: Vec<u32> = lines
        .iter()
        .filter(|(_, c)| {
            let t = ts_of(c);
            t >= lo && t <= hi
        })
        .map(|&(e, _)| e)
        .collect();
    // Also include the helper epoch that was running right at `lo` (the epoch of the latest clock
    // line at or before `lo`), unless already superseded by a clock line right at `lo` — `max_by_key`
    // breaks ties in favor of the higher epoch so `oldstale`/`conflict` stay strictly on the new
    // epoch while mid-window restarts (`uncertain`) retain both epochs that ran during `[lo, hi]`.
    if let Some(&(start_epoch, _)) =
        lines.iter().filter(|(_, c)| ts_of(c) <= lo).max_by_key(|&&(e, ref c)| (ts_of(c), e))
    {
        in_win.push(start_epoch);
    }
    in_win.sort_unstable();
    in_win.dedup();
    if !in_win.is_empty() {
        return in_win;
    }

    // No clock line landed inside `[lo, hi]`: pick the single epoch closest to `[lo, hi]`,
    // preferring the higher epoch on ties so a restarted helper never borrows an older epoch.
    let dist = |c: &ClockLine| {
        let t = ts_of(c);
        if t < lo { lo - t } else { t.saturating_sub(hi) }
    };
    let best_epoch = lines
        .iter()
        .min_by_key(|&&(epoch, ref c)| (dist(c), std::cmp::Reverse(epoch)))
        .map(|&(epoch, _)| epoch);
    best_epoch.into_iter().collect()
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

fn build_exact(
    sync: &ClockSync,
    lines: &[(u32, ClockLine)],
    active_epochs: &[u32],
    host: HostClockBracket,
) -> ExactBuild {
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
        || active_epochs.is_empty()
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

    // Every active helper epoch must supply its own `counter_offset`; never borrow an offset from
    // an older helper epoch!
    for &epoch in active_epochs {
        if !lines.iter().any(|&(e, ref c)| e == epoch && c.has_counter_offset()) {
            return ExactBuild::Unavailable;
        }
    }

    let offset_lines: Vec<(u32, &ClockLine)> = lines
        .iter()
        .filter(|&&(e, ref c)| active_epochs.contains(&e) && c.has_counter_offset())
        .map(|(e, c)| (*e, c))
        .collect();
    if offset_lines.is_empty() {
        return ExactBuild::Unavailable;
    }

    let start_epoch = *active_epochs.first().expect("non-empty");
    let end_epoch = *active_epochs.last().expect("non-empty");
    let start_epoch_lines: Vec<&ClockLine> =
        offset_lines.iter().filter(|&&(e, _)| e == start_epoch).map(|&(_, c)| c).collect();
    let end_epoch_lines: Vec<&ClockLine> =
        offset_lines.iter().filter(|&&(e, _)| e == end_epoch).map(|&(_, c)| c).collect();

    let start_ref_line = if let Some(h_from) = host.from_mach_ns {
        nearest_ref_by_mach(&start_epoch_lines, h_from)
    } else {
        nearest_ref_by_wall(&start_epoch_lines, host.from_wall_ns)
    };
    let end_ref_line = if let Some(h_to) = host.to_mach_ns {
        nearest_ref_by_mach(&end_epoch_lines, h_to)
    } else {
        nearest_ref_by_wall(&end_epoch_lines, host.to_wall_ns)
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
        let hi = h_to.max(h_from).saturating_add(MAX_BRACKET_SKEW_NS);
        if start_mach_ns < lo || start_mach_ns > hi {
            return ExactBuild::Unavailable;
        }
    }

    // Track mid-run `counter_offset` jumps strictly within `(start_mach_ns, end_mach_ns]`.
    // Each jump carries an uncertainty window `[prev_pre, jump_pre]` bounded by the last clock
    // line observing the old offset and the first clock line observing the new offset.
    let mut jumps = Vec::new();
    let mut prev_offset = start_ref_line.counter_offset;
    let mut prev_mach_ns = start_ref_line.mach_ns.min(start_mach_ns);
    let mut cum_shift_ns = 0i128;

    for &(_, line) in &offset_lines {
        if line.mach_ns <= start_mach_ns {
            if line.counter_offset == prev_offset {
                prev_mach_ns = prev_mach_ns.max(line.mach_ns);
            }
            continue;
        }
        if line.mach_ns > end_mach_ns {
            break;
        }
        if line.counter_offset == prev_offset {
            prev_mach_ns = line.mach_ns;
            continue;
        }
        let delta_ticks = i128::from(line.counter_offset) - i128::from(prev_offset);
        let Some(shift_ns) = signed_ticks_to_ns(delta_ticks, line, counter_freq) else {
            return ExactBuild::OffsetMismatch;
        };
        let prev_pre = i128::from(prev_mach_ns).saturating_sub(cum_shift_ns);
        let next_cum = cum_shift_ns.saturating_add(shift_ns);
        let jump_pre = i128::from(line.mach_ns).saturating_sub(next_cum);
        let uncertain_lo = prev_pre.min(jump_pre);
        let uncertain_hi = prev_pre.max(jump_pre);
        jumps.push(OffsetJump { uncertain_lo, uncertain_hi, shift_ns });
        cum_shift_ns = next_cum;
        prev_offset = line.counter_offset;
        prev_mach_ns = line.mach_ns;
    }
    if prev_offset != end_ref_line.counter_offset {
        return ExactBuild::OffsetMismatch;
    }

    // Scale QPC deltas by `cnt_dur_ns / qpc_dur_ns` on runs >= 10 ms so steady NTP/chrony slew
    // on Linux `CLOCK_MONOTONIC` does not accumulate milliseconds of drift over long runs.
    let (rate_num, rate_den) =
        if qpc_dur_ns >= 10_000_000 && cnt_dur_ns > 0 { (cnt_dur_ns, qpc_dur_ns) } else { (1, 1) };

    ExactBuild::Ok(QpcMap::Exact {
        qpc_start: sync.qpc_start,
        qpc_freq: sync.qpc_freq,
        start_mach_ns,
        end_mach_ns,
        rate_num,
        rate_den,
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
