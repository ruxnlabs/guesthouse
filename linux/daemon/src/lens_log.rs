//! Optional, off-by-default JSONL event writer for L0 Lens telemetry on Linux.
//!
//! Pre-opens BOTH `<run_folder>/lens-events.jsonl` (`slots[0]`) and
//! `<run_folder>/lens-events.1.jsonl` (`slots[1]`) once before Landlock/seccomp goes on, using
//! `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`, verifying `is_file() && nlink() == 1`, and enforcing
//! `0o600` permissions.
//!
//! By default (`RotationMode::Ring2` + 1-second `gpu.present` rollups):
//! - Routine `gpu.present` frames aggregate into compact 1-second rollup rows (`data.layer == "rollup"`).
//! - Slow spikes (`> 40 ms`), `gpu.vram`, `gpu.fault`, `gpu.queue_stall`, and `vm.pause` pass
//!   through immediately, and VM pause/resume resets the monotonic delta anchor.
//! - A `gpu.fault` or `gpu.queue_stall` comes after the rollup of the frames before it, and a window
//!   that no frame came to end is written once it is over.
//! - When `slots[0]` reaches `max_bytes`, it rotates in place into `slots[1]` using ONLY `lseek`,
//!   `pread`, `write`, and `ftruncate` (zero `open`/`rename`/`unlink`/`fstat` post-jail). There is no
//!   lock, as the daemon is the only one to write these files.
//!
//! The daemon writes through [`LensWriter`], whose thread keeps the disk out of the message loop.
//!
//! `RotationMode::StopAtCap` preserves bounded single-file `log.reduced` / `log.full` behavior.

mod writer;

use guesthouse_core::{SessionEvent, StampedEvent, VideoUse};
pub use guesthouse_lens_l0::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, MAX_EVENT_LINE_BYTES, RotationMode,
};
use guesthouse_lens_l0::{
    LOG_FULL_KIND, LOG_REDUCED_KIND, PRESENT_BUDGET_MIN_FILE_BYTES, PRESENT_KIND, PresentRollup, escape_json,
    format_host_line, full_line_data, max_full_line_bytes, open_fresh_ring2_slots, reduced_line_data,
    rotate_own_slots, seek_end_raw, truncate_raw, write_all_raw,
};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub use writer::LensWriter;

pub struct LensLog {
    /// Pre-opened `[active (lens-events.jsonl), archive (lens-events.1.jsonl)]` descriptors.
    slots: [File; 2],
    vm_escaped: String,
    pid: u32,
    next_id: u64,
    written_bytes: u64,
    max_bytes: u64,
    /// Bytes available for ordinary events before the reserved worst-case `log.full` line.
    event_limit: u64,
    /// From here on there is no `gpu.present` any more in `StopAtCap` mode.
    present_limit: u64,
    rotation_mode: RotationMode,
    rollup_presents: bool,
    rollup: PresentRollup,
    saw_frame_done: bool,
    /// The `log.reduced` line has been written (`StopAtCap` mode).
    reduced: bool,
    /// Once full (`StopAtCap`), or after a write that failed, nothing more is written.
    full: bool,
}

impl LensLog {
    /// Pre-opens `<run_folder>/lens-events.jsonl` and `<run_folder>/lens-events.1.jsonl` (mode `0600`),
    /// rotating any existing non-empty regular log to `.1.jsonl`. Defaults to `RotationMode::Ring2`
    /// and 1-second `gpu.present` rollups. Call before Landlock/seccomp locks down file opens.
    pub fn open(run_folder: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let slots = open_fresh_ring2_slots(run_folder)?;
        let vm_escaped = escape_json(vm_name);
        let pid = std::process::id();
        let reserve = max_full_line_bytes(pid, &vm_escaped, max_bytes);
        let event_limit = max_bytes.saturating_sub(reserve);
        let present_limit =
            if max_bytes >= PRESENT_BUDGET_MIN_FILE_BYTES { max_bytes - max_bytes / 4 } else { max_bytes };
        Ok(Self {
            slots,
            vm_escaped,
            pid,
            next_id: 1,
            written_bytes: 0,
            max_bytes,
            event_limit,
            present_limit,
            rotation_mode: RotationMode::Ring2,
            rollup_presents: true,
            rollup: PresentRollup::new(),
            saw_frame_done: false,
            reduced: false,
            full: false,
        })
    }

    pub fn with_rotation_mode(mut self, mode: RotationMode) -> Self {
        self.rotation_mode = mode;
        self
    }

    pub fn with_present_rollup(mut self, enabled: bool) -> Self {
        self.rollup_presents = enabled;
        self
    }

    pub fn write_events(&mut self, events: &[StampedEvent]) {
        for &item in events {
            match item.event {
                SessionEvent::VmPaused => {
                    if self.rollup_presents
                        && let Some(row) = self.rollup.on_pause()
                    {
                        self.write_line(row.ts_ns, PRESENT_KIND, &row.to_data_json());
                    }
                    let (kind, data) = format_session_event(item.event);
                    self.write_line(item.ts_ns, kind, &data);
                }
                SessionEvent::VmResumed { .. } => {
                    if self.rollup_presents {
                        self.rollup.on_resume();
                    }
                    let (kind, data) = format_session_event(item.event);
                    self.write_line(item.ts_ns, kind, &data);
                }
                SessionEvent::FrameDone { .. } if self.rollup_presents => {
                    self.saw_frame_done = true;
                    let outcome = self.rollup.on_present(item.ts_ns, item.mono_ns);
                    if let Some(row) = outcome.completed_rollup {
                        self.write_line(row.ts_ns, PRESENT_KIND, &row.to_data_json());
                    }
                    if outcome.is_spike {
                        let (kind, data) = format_session_event(item.event);
                        self.write_line(item.ts_ns, kind, &data);
                    }
                }
                SessionEvent::PresentToken { .. } if self.rollup_presents => {
                    if self.saw_frame_done {
                        continue;
                    }
                    let outcome = self.rollup.on_present(item.ts_ns, item.mono_ns);
                    if let Some(row) = outcome.completed_rollup {
                        self.write_line(row.ts_ns, PRESENT_KIND, &row.to_data_json());
                    }
                    if outcome.is_spike {
                        let (kind, data) = format_session_event(item.event);
                        self.write_line(item.ts_ns, kind, &data);
                    }
                }
                _ => {
                    if matches!(item.event, SessionEvent::GpuFault { .. } | SessionEvent::QueueTimeout { .. })
                    {
                        self.flush_rollup();
                    }
                    let (kind, data) = format_session_event(item.event);
                    self.write_line(item.ts_ns, kind, &data);
                }
            }
        }
    }

    /// Flushes any accumulated frames in the current partial 1-second rollup window.
    pub fn flush_rollup(&mut self) {
        if self.rollup_presents
            && let Some(row) = self.rollup.flush()
        {
            self.write_line(row.ts_ns, PRESENT_KIND, &row.to_data_json());
        }
    }

    /// Writes the rollup window if it is over at `now_mono_ns` and no frame came to end it.
    fn flush_rollup_if_over(&mut self, now_mono_ns: u64) {
        if self.rollup_presents
            && let Some(row) = self.rollup.flush_if_over(now_mono_ns)
        {
            self.write_line(row.ts_ns, PRESENT_KIND, &row.to_data_json());
        }
    }

    pub fn write_video_use(&mut self, video: VideoUse) {
        self.write_video_use_at(now_ns(), video);
    }

    fn write_video_use_at(&mut self, ts_ns: u64, video: VideoUse) {
        let cap = match video.cap {
            Some(bytes) => bytes.to_string(),
            None => "null".to_owned(),
        };
        let data = format!(
            "{{\"used_bytes\":{},\"spilled_bytes\":{},\"cap_bytes\":{cap}}}",
            video.on_card, video.spilled
        );
        self.write_line(ts_ns, "gpu.vram", &data);
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    fn write_line(&mut self, ts_ns: u64, kind: &str, data_json: &str) {
        if self.full {
            return;
        }
        match self.rotation_mode {
            RotationMode::Ring2 => self.write_line_ring2(ts_ns, kind, data_json),
            RotationMode::StopAtCap => self.write_line_stop_at_cap(ts_ns, kind, data_json),
        }
    }

    fn write_line_ring2(&mut self, ts_ns: u64, kind: &str, data_json: &str) {
        let line = format_host_line(self.pid, &self.vm_escaped, self.next_id, ts_ns, kind, data_json);
        if line.len() - 1 > MAX_EVENT_LINE_BYTES {
            log::warn!(
                "dropping lens event {kind}: line of {} bytes exceeds {MAX_EVENT_LINE_BYTES}",
                line.len()
            );
            return;
        }
        if (line.len() as u64) > self.max_bytes {
            log::warn!("dropping lens event {kind}: line exceeds max_bytes {}", self.max_bytes);
            return;
        }
        let fd0 = self.slots[0].as_raw_fd();
        let fd1 = self.slots[1].as_raw_fd();
        let current_len = seek_end_raw(fd0).unwrap_or(self.written_bytes);
        if current_len.saturating_add(line.len() as u64) > self.max_bytes {
            if let Err(error) = rotate_own_slots(fd0, fd1, current_len) {
                self.full = true;
                log::warn!("rotating lens event log failed, stopping writes: {error}");
                return;
            }
            self.written_bytes = 0;
        } else {
            self.written_bytes = current_len;
        }
        let write_start = self.written_bytes;
        if !commit_raw_with(
            write_start,
            line.as_bytes(),
            |bytes| write_all_raw(fd0, bytes),
            |len| truncate_raw(fd0, len),
        ) {
            self.full = true;
            return;
        }
        self.written_bytes = write_start.saturating_add(line.len() as u64);
        self.next_id += 1;
    }

    fn write_line_stop_at_cap(&mut self, ts_ns: u64, kind: &str, data_json: &str) {
        let is_present = kind == PRESENT_KIND;
        if self.reduced && is_present {
            return;
        }
        if self.written_bytes >= self.event_limit {
            self.finish_full(ts_ns);
            return;
        }
        let line = format_host_line(self.pid, &self.vm_escaped, self.next_id, ts_ns, kind, data_json);
        if line.len() - 1 > MAX_EVENT_LINE_BYTES {
            log::warn!(
                "dropping lens event {kind}: line of {} bytes exceeds {MAX_EVENT_LINE_BYTES}",
                line.len()
            );
            return;
        }
        let end = self.written_bytes.saturating_add(line.len() as u64);
        if is_present && end > self.present_limit {
            self.reduced = true;
            let data = reduced_line_data(self.max_bytes);
            log::info!("lens event log is three quarters full and goes on without {PRESENT_KIND}");
            return self.write_line_stop_at_cap(ts_ns, LOG_REDUCED_KIND, &data);
        }
        if end > self.event_limit {
            self.finish_full(ts_ns);
            return;
        }
        let fd0 = self.slots[0].as_raw_fd();
        let write_start = self.written_bytes;
        if !commit_raw_with(
            write_start,
            line.as_bytes(),
            |bytes| write_all_raw(fd0, bytes),
            |len| truncate_raw(fd0, len),
        ) {
            self.full = true;
            return;
        }
        self.written_bytes = end;
        self.next_id += 1;
    }

    fn finish_full(&mut self, ts_ns: u64) {
        self.full = true;
        let data = full_line_data(self.max_bytes);
        let line = format_host_line(self.pid, &self.vm_escaped, self.next_id, ts_ns, LOG_FULL_KIND, &data);
        if line.len() - 1 > MAX_EVENT_LINE_BYTES
            || self.written_bytes.saturating_add(line.len() as u64) > self.max_bytes
        {
            log::warn!(
                "lens event log reached its {} byte limit; closing line did not fit, dropping further events",
                self.max_bytes
            );
            return;
        }
        let fd0 = self.slots[0].as_raw_fd();
        let write_start = self.written_bytes;
        if !commit_raw_with(
            write_start,
            line.as_bytes(),
            |bytes| write_all_raw(fd0, bytes),
            |len| truncate_raw(fd0, len),
        ) {
            return;
        }
        self.written_bytes = self.written_bytes.saturating_add(line.len() as u64);
        self.next_id += 1;
        log::warn!("lens event log reached its {} byte limit; dropping further events", self.max_bytes);
    }
}

fn commit_raw_with<FW, FT>(write_start: u64, bytes: &[u8], mut write_raw: FW, mut truncate_to: FT) -> bool
where
    FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
    FT: FnMut(u64) -> io::Result<()>,
{
    match write_raw(bytes) {
        Ok(()) => true,
        Err((partial, error)) => {
            if partial > 0
                && let Err(trunc_err) = truncate_to(write_start)
            {
                log::warn!(
                    "writing lens event log ({error}); rollback truncate failed ({trunc_err}); stopping writes"
                );
            } else {
                log::warn!("writing lens event log, which ends here: {error}");
            }
            false
        }
    }
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

impl Drop for LensLog {
    fn drop(&mut self) {
        self.flush_rollup();
    }
}

fn format_session_event(event: SessionEvent) -> (&'static str, String) {
    match event {
        SessionEvent::VramCapExceeded { wanted_bytes, on_card_bytes, cap_bytes, skipped } => (
            "gpu.vram",
            format!(
                "{{\"cap_exceeded\":true,\"wanted_bytes\":{wanted_bytes},\
                 \"used_bytes\":{on_card_bytes},\"cap_bytes\":{cap_bytes},\"skipped\":{skipped}}}"
            ),
        ),
        SessionEvent::GpuFault { space, stopped } => {
            let space_json = space.map_or_else(|| "null".to_owned(), |id| id.to_string());
            ("gpu.fault", format!("{{\"space\":{space_json},\"stopped\":{stopped}}}"))
        }
        SessionEvent::QueueTimeout { queue, fence_value } => {
            ("gpu.queue_stall", format!("{{\"queue\":{queue},\"fence_value\":{fence_value}}}"))
        }
        SessionEvent::PresentToken { context, token } => (
            PRESENT_KIND,
            format!(
                "{{\"layer\":\"present_token\",\"context\":{context},\
                 \"token\":[{},{},{}]}}",
                token[0], token[1], token[2]
            ),
        ),
        SessionEvent::FrameDone { windows_frame, present_time, slot } => {
            let slot_json = slot.map_or_else(|| "null".to_owned(), |s| s.to_string());
            (
                PRESENT_KIND,
                format!(
                    "{{\"layer\":\"frame_done\",\"windows_frame\":{windows_frame},\
                     \"present_time\":{present_time},\"slot\":{slot_json}}}"
                ),
            )
        }
        SessionEvent::VmPaused => ("vm.pause", "{\"state\":\"paused\"}".to_owned()),
        SessionEvent::VmResumed { paused_ms } => {
            ("vm.pause", format!("{{\"state\":\"resumed\",\"paused_ms\":{paused_ms}}}"))
        }
    }
}

#[cfg(test)]
#[path = "lens_log/tests.rs"]
mod tests;
