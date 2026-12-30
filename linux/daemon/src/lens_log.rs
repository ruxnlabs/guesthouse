//! Optional, off-by-default JSONL event writer for L0 Lens telemetry.
//!
//! Opens `<run_folder>/lens-events.jsonl` once before the seccomp jail goes on so writing never
//! needs `openat` or `rename` while the guest is running. Each start has a new file, and the one of
//! the start before stays beside it as `lens-events.1.jsonl`, also when the daemon is started again
//! while its VM runs on.
//!
//! Each line is capped at 4 KiB, and the file never goes past `max_bytes`. From three quarters of
//! that on, `gpu.present` is left out, which is nearly all there is, so that a fault much later still
//! has room. A `log.reduced` line says so. The room for a last line is kept free from the start, and
//! that one, `log.full`, says that the log ends. Nothing comes after it.

use guesthouse_core::{SessionEvent, StampedEvent, VideoUse};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const LENS_EVENTS_FILE: &str = "lens-events.jsonl";
pub const LENS_EVENTS_PREVIOUS_FILE: &str = "lens-events.1.jsonl";
pub const MAX_EVENT_LINE_BYTES: usize = 4096;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 16 << 20;
/// A log smaller than this keeps every kind of event to its end.
const REDUCED_FROM_FILE_BYTES: u64 = 8 << 20;
const PRESENT_KIND: &str = "gpu.present";
const LOG_REDUCED_KIND: &str = "log.reduced";
const LOG_FULL_KIND: &str = "log.full";
const OWNER_ONLY: u32 = 0o600;

pub struct LensLog {
    file: File,
    vm_escaped: String,
    pid: u32,
    next_id: u64,
    written_bytes: u64,
    max_bytes: u64,
    /// Bytes available for ordinary events before the reserved worst-case `log.full` line.
    event_limit: u64,
    /// From here on there is no `gpu.present` any more.
    present_limit: u64,
    /// The line that says so is written.
    reduced: bool,
    /// Once full, or after a write that failed, nothing more is written and no second warning is logged.
    full: bool,
}

impl LensLog {
    /// Opens a fresh `<run_folder>/lens-events.jsonl` (mode `0600`), rotating any existing
    /// non-empty regular file to `lens-events.1.jsonl` (mode `0600`). Call before the seccomp jail
    /// locks down calls.
    pub fn open(run_folder: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let file = open_fresh_file(run_folder)?;
        let vm_escaped = escape_json(vm_name);
        let pid = std::process::id();
        let reserve = max_full_line_bytes(pid, &vm_escaped, max_bytes);
        let event_limit = max_bytes.saturating_sub(reserve);
        let present_limit =
            if max_bytes >= REDUCED_FROM_FILE_BYTES { max_bytes - max_bytes / 4 } else { max_bytes };
        Ok(Self {
            file,
            vm_escaped,
            pid,
            next_id: 1,
            written_bytes: 0,
            max_bytes,
            event_limit,
            present_limit,
            reduced: false,
            full: false,
        })
    }

    pub fn write_events(&mut self, events: &[StampedEvent]) {
        for item in events {
            let (kind, data) = format_session_event(item.event);
            self.write_line(item.ts_ns, kind, &data);
        }
    }

    pub fn write_video_use(&mut self, video: VideoUse) {
        let ts_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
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
        let is_present = kind == PRESENT_KIND;
        if self.full || (self.reduced && is_present) {
            return;
        }
        if self.written_bytes >= self.event_limit {
            self.finish_full(ts_ns);
            return;
        }
        let line = format_line(self.pid, &self.vm_escaped, self.next_id, ts_ns, kind, data_json);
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
            let data = format!("{{\"left_out\":[\"{PRESENT_KIND}\"],\"max_bytes\":{}}}", self.max_bytes);
            log::info!("lens event log is three quarters full and goes on without {PRESENT_KIND}");
            return self.write_line(ts_ns, LOG_REDUCED_KIND, &data);
        }
        if end > self.event_limit {
            self.finish_full(ts_ns);
            return;
        }
        if let Err(error) = self.file.write_all(line.as_bytes()) {
            // Some of the line may be there, and another one would go on right after that.
            self.full = true;
            log::warn!("writing lens event log, which ends here: {error}");
            return;
        }
        self.written_bytes = self.written_bytes.saturating_add(line.len() as u64);
        self.next_id += 1;
    }

    fn finish_full(&mut self, ts_ns: u64) {
        self.full = true;
        let data = full_line_data(self.max_bytes);
        let line = format_line(self.pid, &self.vm_escaped, self.next_id, ts_ns, LOG_FULL_KIND, &data);
        if line.len() - 1 > MAX_EVENT_LINE_BYTES
            || self.written_bytes.saturating_add(line.len() as u64) > self.max_bytes
        {
            log::warn!(
                "lens event log reached its {} byte limit; closing line did not fit, dropping further events",
                self.max_bytes
            );
            return;
        }
        if let Err(error) = self.file.write_all(line.as_bytes()) {
            log::warn!("writing lens event log: {error}");
            return;
        }
        self.written_bytes = self.written_bytes.saturating_add(line.len() as u64);
        self.next_id += 1;
        log::warn!("lens event log reached its {} byte limit; dropping further events", self.max_bytes);
    }
}

fn format_line(pid: u32, vm_escaped: &str, id: u64, ts_ns: u64, kind: &str, data_json: &str) -> String {
    format!(
        "{{\"id\":\"h{pid}-{id}\",\"ts_ns\":{ts_ns},\"guest_ts_ns\":null,\"source\":\"host\",\
         \"vm\":\"{vm_escaped}\",\"kind\":\"{kind}\",\"pid\":null,\"proc\":null,\"data\":{data_json}}}\n"
    )
}

fn full_line_data(max_bytes: u64) -> String {
    format!("{{\"max_bytes\":{max_bytes}}}")
}

fn max_full_line_bytes(pid: u32, vm_escaped: &str, max_bytes: u64) -> u64 {
    let data = full_line_data(max_bytes);
    format_line(pid, vm_escaped, u64::MAX, u64::MAX, LOG_FULL_KIND, &data).len() as u64
}

/// The new, empty log. One of an earlier start goes to [`LENS_EVENTS_PREVIOUS_FILE`] first and takes the place of the
/// one there, unless nothing is in it. No link is followed: opening one fails, and a rename replaces one. Anything
/// else that isn't a file is left as it is, and the daemon doesn't start then.
fn open_fresh_file(run_folder: &Path) -> io::Result<File> {
    let path = run_folder.join(LENS_EVENTS_FILE);
    let mut options = OpenOptions::new();
    // Not to wait for the other end of a pipe.
    options.append(true).mode(OWNER_ONLY).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match options.open(&path) {
        Ok(earlier) => {
            let metadata = earlier.metadata()?;
            if !metadata.file_type().is_file() || metadata.nlink() != 1 {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "lens event log path must be a regular file with a single link",
                ));
            }
            earlier.set_permissions(Permissions::from_mode(OWNER_ONLY))?;
            if metadata.len() == 0 {
                return Ok(earlier);
            }
            fs::rename(&path, run_folder.join(LENS_EVENTS_PREVIOUS_FILE))?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    options.create_new(true).open(&path)
}

fn format_session_event(event: SessionEvent) -> (&'static str, String) {
    match event {
        SessionEvent::VramCapExceeded { wanted_bytes, on_card_bytes, cap_bytes } => (
            "gpu.vram",
            format!(
                "{{\"cap_exceeded\":true,\"wanted_bytes\":{wanted_bytes},\
                 \"used_bytes\":{on_card_bytes},\"cap_bytes\":{cap_bytes}}}"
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

fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("guesthouse-lens-log-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_owner_only_jsonl_with_all_event_kinds_and_escaping() {
        let dir = temp_dir("kinds");
        let mut log = LensLog::open(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES).unwrap();
        let mode = fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        log.write_events(&[
            StampedEvent {
                ts_ns: 100,
                event: SessionEvent::VramCapExceeded {
                    wanted_bytes: 512,
                    on_card_bytes: 4096,
                    cap_bytes: 4096,
                },
            },
            StampedEvent { ts_ns: 101, event: SessionEvent::GpuFault { space: Some(7), stopped: false } },
            StampedEvent { ts_ns: 102, event: SessionEvent::QueueTimeout { queue: 3, fence_value: 9 } },
            StampedEvent { ts_ns: 103, event: SessionEvent::PresentToken { context: 12, token: [1, 2, 3] } },
            StampedEvent {
                ts_ns: 104,
                event: SessionEvent::FrameDone { windows_frame: 55, present_time: 999, slot: Some(2) },
            },
            StampedEvent { ts_ns: 105, event: SessionEvent::VmPaused },
            StampedEvent { ts_ns: 106, event: SessionEvent::VmResumed { paused_ms: 420 } },
        ]);
        log.write_video_use(VideoUse { on_card: 2048, spilled: 128, cap: Some(8192) });

        let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(lines.iter().all(|l| l.len() <= MAX_EVENT_LINE_BYTES));
        assert!(lines.iter().all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()));
        let pid = std::process::id();
        assert!(lines[0].contains(&format!("\"id\":\"h{pid}-1\"")), "{}", lines[0]);
        assert!(lines[0].contains("\"vm\":\"win\\\"test\\\\1\""));
        assert!(lines[0].contains("\"kind\":\"gpu.vram\""));
        assert!(lines[1].contains("\"kind\":\"gpu.fault\""));
        assert!(lines[2].contains("\"kind\":\"gpu.queue_stall\""));
        assert!(lines[3].contains("\"layer\":\"present_token\""));
        assert!(lines[4].contains("\"layer\":\"frame_done\""));
        assert!(lines[5].contains("\"state\":\"paused\""));
        assert!(lines[6].contains("\"paused_ms\":420"));
        assert!(lines[7].contains("\"spilled_bytes\":128"));
        // Reopening rotates the non-empty log to `.1` and starts a fresh file with PID-prefixed
        // IDs, so IDs stay unique across both files once a new daemon (with its own PID) starts.
        drop(log);
        let mut reopened = LensLog::open(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES).unwrap();
        reopened.write_events(&[StampedEvent { ts_ns: 200, event: SessionEvent::VmPaused }]);
        let rotated = fs::read_to_string(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
        assert_eq!(rotated, text);
        let text2 = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert_eq!(text2.lines().count(), 1);
        assert!(text2.lines().last().unwrap().contains(&format!("\"id\":\"h{pid}-1\"")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_of_any_letters_is_one_json_string() {
        assert_eq!(escape_json("Büro \"PC\" 1 \\ 部屋\n\u{1}"), "Büro \\\"PC\\\" 1 \\\\ 部屋\\n\\u0001");
    }

    #[test]
    fn stops_writing_at_max_bytes() {
        let dir = temp_dir("cap");
        let mut log = LensLog::open(&dir, "vm", 200).unwrap();
        for i in 0..10 {
            log.write_events(&[StampedEvent { ts_ns: i, event: SessionEvent::VmPaused }]);
        }
        let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert_eq!(text.lines().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_symlink_at_log_path() {
        let dir = temp_dir("symlink");
        let target = dir.join("target.jsonl");
        fs::write(&target, "untouched\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(LENS_EVENTS_FILE)).unwrap();

        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        fs::remove_dir_all(dir).unwrap();
    }

    mod limit_and_start {
        use super::*;
        use serde_json::Value;
        use std::cell::RefCell;
        use std::sync::Once;

        thread_local! {
            static THREAD_WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        }

        struct TestLogger;

        impl log::Log for TestLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() <= log::Level::Warn
            }

            fn log(&self, record: &log::Record<'_>) {
                if record.level() == log::Level::Warn {
                    THREAD_WARNINGS.with(|warnings| warnings.borrow_mut().push(record.args().to_string()));
                }
            }

            fn flush(&self) {}
        }

        static TEST_LOGGER: TestLogger = TestLogger;
        static LOGGER_INIT: Once = Once::new();

        fn capture_warnings<R>(run: impl FnOnce() -> R) -> (R, Vec<String>) {
            LOGGER_INIT.call_once(|| {
                log::set_logger(&TEST_LOGGER).expect("unit tests install one logger");
                log::set_max_level(log::LevelFilter::Warn);
            });
            THREAD_WARNINGS.with(|warnings| warnings.borrow_mut().clear());
            let result = run();
            let warnings = THREAD_WARNINGS.with(|warnings| std::mem::take(&mut *warnings.borrow_mut()));
            (result, warnings)
        }

        fn parse_jsonl(text: &str) -> Vec<Value> {
            if !text.is_empty() {
                assert!(text.ends_with('\n'), "JSONL must end with newline: {text:?}");
            }
            text.lines()
                .map(|line| {
                    assert!(
                        line.len() <= MAX_EVENT_LINE_BYTES,
                        "line of {} bytes exceeds {MAX_EVENT_LINE_BYTES}",
                        line.len()
                    );
                    let value: Value = serde_json::from_str(line)
                        .unwrap_or_else(|error| panic!("invalid JSON line ({error}): {line}"));
                    for key in ["id", "ts_ns", "guest_ts_ns", "source", "vm", "kind", "pid", "proc", "data"] {
                        assert!(value.get(key).is_some(), "missing {key} in {line}");
                    }
                    value
                })
                .collect()
        }

        fn mode_of(path: &Path) -> u32 {
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
        }

        #[test]
        fn cap_exact_line_end_just_fits_and_one_byte_short() {
            let pid = std::process::id();
            let vm = "vm";
            let vm_escaped = escape_json(vm);
            let short_event = SessionEvent::VmPaused;
            let long_event = SessionEvent::VramCapExceeded {
                wanted_bytes: 1_048_576,
                on_card_bytes: 4_294_967_296,
                cap_bytes: 4_294_967_296,
            };
            let (short_kind, short_data) = format_session_event(short_event);
            let (long_kind, long_data) = format_session_event(long_event);
            let line1_len = format_line(pid, &vm_escaped, 1, 10, short_kind, &short_data).len() as u64;
            let line2_len = format_line(pid, &vm_escaped, 2, 20, long_kind, &long_data).len() as u64;
            assert!(line2_len > line1_len, "second event must be longer than a later short event");

            // Pick a cap with a fixed digit width by solving against `max_full_line_bytes`.
            let cap_for = |event_bytes: u64| -> u64 {
                let mut guess = event_bytes + max_full_line_bytes(pid, &vm_escaped, event_bytes);
                loop {
                    let exact = event_bytes + max_full_line_bytes(pid, &vm_escaped, guess);
                    if exact == guess {
                        return exact;
                    }
                    guess = exact;
                }
            };

            // 1. Cap falls exactly on a line end: event 1 fills `event_limit` cleanly with no
            //    `log.full` and no warning until a later event arrives.
            {
                let dir = temp_dir("exact-end");
                let cap = cap_for(line1_len);
                let mut log = LensLog::open(&dir, vm, cap).unwrap();
                let (_, w1) = capture_warnings(|| {
                    log.write_events(&[StampedEvent { ts_ns: 10, event: short_event }]);
                });
                assert!(w1.is_empty(), "no warning before anything is dropped: {w1:?}");
                assert_eq!(log.written_bytes(), line1_len);
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                let rows = parse_jsonl(&text);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["kind"], "vm.pause");

                let (_, w2) = capture_warnings(|| {
                    log.write_events(&[
                        StampedEvent { ts_ns: 20, event: short_event },
                        StampedEvent { ts_ns: 30, event: short_event },
                    ]);
                });
                assert_eq!(w2.len(), 1, "expected exactly one warning: {w2:?}");
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                assert_eq!(text.len() as u64, log.written_bytes());
                assert!(text.len() as u64 <= cap, "{} > {cap}", text.len());
                let rows = parse_jsonl(&text);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[1]["id"], format!("h{pid}-2"));
                assert_eq!(rows[1]["ts_ns"], 20);
                assert!(rows[1]["guest_ts_ns"].is_null());
                assert_eq!(rows[1]["source"], "host");
                assert_eq!(rows[1]["vm"], vm);
                assert_eq!(rows[1]["kind"], "log.full");
                assert!(rows[1]["pid"].is_null());
                assert!(rows[1]["proc"].is_null());
                assert_eq!(rows[1]["data"], serde_json::json!({ "max_bytes": cap }));
                fs::remove_dir_all(dir).unwrap();
            }

            // 2. Next line just barely fits (`event_limit == line1_len + line2_len`).
            {
                let dir = temp_dir("just-fits");
                let cap = cap_for(line1_len + line2_len);
                let mut log = LensLog::open(&dir, vm, cap).unwrap();
                let (_, w1) = capture_warnings(|| {
                    log.write_events(&[
                        StampedEvent { ts_ns: 10, event: short_event },
                        StampedEvent { ts_ns: 20, event: long_event },
                    ]);
                });
                assert!(w1.is_empty(), "{w1:?}");
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                let rows = parse_jsonl(&text);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[1]["kind"], "gpu.vram");

                let (_, w2) = capture_warnings(|| {
                    log.write_events(&[StampedEvent { ts_ns: 30, event: short_event }]);
                });
                assert_eq!(w2.len(), 1, "{w2:?}");
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                assert!(text.len() as u64 <= cap);
                let rows = parse_jsonl(&text);
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[2]["id"], format!("h{pid}-3"));
                assert_eq!(rows[2]["ts_ns"], 30);
                assert_eq!(rows[2]["kind"], "log.full");
                assert_eq!(rows[2]["data"]["max_bytes"], cap);
                fs::remove_dir_all(dir).unwrap();
            }

            // 3. Next line misses by one byte; `log.full` is written instead, and a later shorter
            //    line that would still have fit is dropped with no second warning.
            {
                let dir = temp_dir("one-byte-short");
                let cap = cap_for(line1_len + line2_len - 1);
                let mut log = LensLog::open(&dir, vm, cap).unwrap();
                let (_, warnings) = capture_warnings(|| {
                    log.write_events(&[
                        StampedEvent { ts_ns: 10, event: short_event },
                        StampedEvent { ts_ns: 20, event: long_event },
                        StampedEvent { ts_ns: 30, event: short_event },
                    ]);
                    log.write_video_use(VideoUse { on_card: 1, spilled: 0, cap: None });
                });
                assert_eq!(warnings.len(), 1, "expected exactly one warning: {warnings:?}");
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                assert_eq!(text.len() as u64, log.written_bytes());
                assert!(text.len() as u64 <= cap, "{} > {cap}", text.len());
                let rows = parse_jsonl(&text);
                assert_eq!(rows.len(), 2, "nothing after log.full, not even a shorter line: {text}");
                assert_eq!(rows[0]["kind"], "vm.pause");
                assert_eq!(rows[1]["id"], format!("h{pid}-2"));
                assert_eq!(rows[1]["ts_ns"], 20);
                assert!(rows[1]["guest_ts_ns"].is_null());
                assert_eq!(rows[1]["source"], "host");
                assert_eq!(rows[1]["vm"], vm);
                assert_eq!(rows[1]["kind"], "log.full");
                assert!(rows[1]["pid"].is_null());
                assert!(rows[1]["proc"].is_null());
                assert_eq!(rows[1]["data"], serde_json::json!({ "max_bytes": cap }));
                fs::remove_dir_all(dir).unwrap();
            }
        }

        #[test]
        fn umlauts_and_quotes_and_max_timestamp_stay_within_cap() {
            let dir = temp_dir("umlauts-cap");
            let pid = std::process::id();
            let vm = "Büro \"ÄÖÜ\" \\ ß\n1";
            let vm_escaped = escape_json(vm);
            let (kind, data) = format_session_event(SessionEvent::VmPaused);
            let line1_len = format_line(pid, &vm_escaped, 1, 1, kind, &data).len() as u64;
            let mut cap = line1_len + max_full_line_bytes(pid, &vm_escaped, line1_len);
            while line1_len + max_full_line_bytes(pid, &vm_escaped, cap) != cap {
                cap = line1_len + max_full_line_bytes(pid, &vm_escaped, cap);
            }

            let mut log = LensLog::open(&dir, vm, cap).unwrap();
            let (_, warnings) = capture_warnings(|| {
                log.write_events(&[
                    StampedEvent { ts_ns: 1, event: SessionEvent::VmPaused },
                    StampedEvent { ts_ns: u64::MAX, event: SessionEvent::VmPaused },
                    StampedEvent { ts_ns: u64::MAX, event: SessionEvent::VmPaused },
                ]);
            });
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
            assert_eq!(text.len() as u64, log.written_bytes());
            assert!(text.len() as u64 <= cap, "{} > {cap}", text.len());
            let rows = parse_jsonl(&text);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["vm"], vm);
            assert_eq!(rows[1]["vm"], vm);
            assert_eq!(rows[1]["kind"], "log.full");
            assert_eq!(rows[1]["ts_ns"], u64::MAX);
            assert_eq!(rows[1]["data"]["max_bytes"], cap);
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn too_small_cap_writes_nothing_and_warns_once() {
            let pid = std::process::id();
            let vm = "vm";
            let actual_min = format_line(pid, vm, 1, 1, LOG_FULL_KIND, &full_line_data(100)).len() as u64;
            assert_eq!(
                format_line(pid, vm, 1, 1, LOG_FULL_KIND, &full_line_data(actual_min - 1)).len() as u64,
                actual_min
            );
            for cap in [0, 1, 50, actual_min - 1] {
                let dir = temp_dir(&format!("tiny-cap-{cap}"));
                let mut log = LensLog::open(&dir, vm, cap).unwrap();
                let (_, warnings) = capture_warnings(|| {
                    for ts_ns in 1..=5 {
                        log.write_events(&[StampedEvent { ts_ns, event: SessionEvent::VmPaused }]);
                    }
                });
                assert_eq!(warnings.len(), 1, "cap={cap}: {warnings:?}");
                let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
                assert!(text.is_empty(), "cap={cap} wrote {text:?}");
                assert_eq!(log.written_bytes(), 0);
                fs::remove_dir_all(dir).unwrap();
            }
        }

        /// As if so much of it was written before, which would take a while.
        fn log_with_written(dir: &Path, max_bytes: u64, written_bytes: u64) -> LensLog {
            LensLog { written_bytes, ..LensLog::open(dir, "vm", max_bytes).unwrap() }
        }

        #[test]
        fn from_three_quarters_on_only_the_frames_are_left_out() {
            let present = SessionEvent::PresentToken { context: 1, token: [1, 2, 3] };
            let fault = SessionEvent::GpuFault { space: Some(7), stopped: true };
            let write = |log: &mut LensLog, ts_ns, event| log.write_events(&[StampedEvent { ts_ns, event }]);
            let max_bytes = REDUCED_FROM_FILE_BYTES;
            let limit = max_bytes / 4 * 3;
            let dir = temp_dir("reduced");
            let mut log = LensLog::open(&dir, "vm", max_bytes).unwrap();
            write(&mut log, 1, present);
            let length = log.written_bytes();

            // The first ends right at the limit, and the next one would go past it.
            log.written_bytes = limit - length;
            write(&mut log, 2, present);
            assert_eq!(log.written_bytes(), limit);
            for ts_ns in 3..6 {
                write(&mut log, ts_ns, present);
            }
            write(&mut log, 6, fault);
            log.write_video_use(VideoUse { on_card: 1, spilled: 0, cap: None });
            write(&mut log, 7, SessionEvent::VmPaused);
            write(&mut log, 8, present);
            // All of the rest is for the others.
            log.written_bytes = log.event_limit;
            write(&mut log, 9, fault);
            write(&mut log, 10, present);
            write(&mut log, 11, fault);
            assert!(log.written_bytes() <= max_bytes);

            let rows = parse_jsonl(&fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap());
            let kinds: Vec<&str> = rows.iter().map(|row| row["kind"].as_str().unwrap()).collect();
            assert_eq!(
                kinds,
                [
                    PRESENT_KIND,
                    PRESENT_KIND,
                    LOG_REDUCED_KIND,
                    "gpu.fault",
                    "gpu.vram",
                    "vm.pause",
                    LOG_FULL_KIND
                ]
            );
            assert_eq!(rows[2]["ts_ns"], 3, "it says since when");
            assert_eq!(
                rows[2]["data"],
                serde_json::json!({ "left_out": [PRESENT_KIND], "max_bytes": max_bytes })
            );
            let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            let expected: Vec<String> = (1..=7).map(|id| format!("h{}-{id}", std::process::id())).collect();
            assert_eq!(ids, expected);
            fs::remove_dir_all(dir).unwrap();
        }

        /// Other events can have taken it past there, and a full log says only that.
        #[test]
        fn a_log_that_is_small_or_all_but_full_has_no_line_about_frames() {
            let present = [StampedEvent {
                ts_ns: 1,
                event: SessionEvent::PresentToken { context: 1, token: [1, 2, 3] },
            }];
            let small = REDUCED_FROM_FILE_BYTES - 1;
            for (max_bytes, written, wanted) in [
                (small, small / 4 * 3 + 1000, PRESENT_KIND),
                (REDUCED_FROM_FILE_BYTES, REDUCED_FROM_FILE_BYTES / 4 * 3 + 1000, LOG_REDUCED_KIND),
                (REDUCED_FROM_FILE_BYTES, REDUCED_FROM_FILE_BYTES - 200, LOG_FULL_KIND),
            ] {
                let dir = temp_dir("reduced-or-not");
                let mut log = log_with_written(&dir, max_bytes, written);
                log.write_events(&present);
                log.write_events(&present);
                let rows = parse_jsonl(&fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap());
                assert_eq!(rows[0]["kind"], wanted, "{written} of {max_bytes}");
                assert_eq!(rows.len(), if wanted == PRESENT_KIND { 2 } else { 1 });
                assert!(log.written_bytes() <= max_bytes);
                fs::remove_dir_all(dir).unwrap();
            }
        }

        #[test]
        fn a_failed_write_ends_the_log_with_one_warning() {
            let dir = temp_dir("failed-write");
            let ((), warnings) = capture_warnings(|| {
                let mut log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
                let events = |ts_ns| [StampedEvent { ts_ns, event: SessionEvent::VmPaused }];
                log.write_events(&events(1));
                let there = std::mem::replace(
                    &mut log.file,
                    OpenOptions::new().write(true).open("/dev/full").unwrap(),
                );
                log.write_events(&events(2));
                log.file = there;
                log.write_events(&events(3));
            });
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let rows = parse_jsonl(&fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap());
            assert_eq!(rows.len(), 1, "nothing goes on after a line that may be cut off: {rows:?}");
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn oversized_closing_line_writes_nothing_incomplete_and_warns_once() {
            let dir = temp_dir("oversized-full");
            let pid = std::process::id();
            let (pause_kind, pause_data) = format_session_event(SessionEvent::VmPaused);
            let cap = 10_000;
            // Choose a name length where `VmPaused` fits in `MAX_EVENT_LINE_BYTES` while `log.full`
            // (whose data is 2 bytes longer for `cap = 10_000`) exceeds `MAX_EVENT_LINE_BYTES`.
            let base_pause = format_line(pid, "", 1, 1, pause_kind, &pause_data).len() - 1;
            let vm = "a".repeat(MAX_EVENT_LINE_BYTES - base_pause);
            let pause_len = format_line(pid, &vm, 1, 1, pause_kind, &pause_data).len() - 1;
            let full_len = format_line(pid, &vm, 2, 2, LOG_FULL_KIND, &full_line_data(cap)).len() - 1;
            assert_eq!(pause_len, MAX_EVENT_LINE_BYTES);
            assert!(full_len > MAX_EVENT_LINE_BYTES);

            let mut log = LensLog::open(&dir, &vm, cap).unwrap();
            let (_, warnings) = capture_warnings(|| {
                for ts_ns in 1..=4 {
                    log.write_events(&[StampedEvent { ts_ns, event: SessionEvent::VmPaused }]);
                }
            });
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
            assert!(text.len() as u64 <= cap);
            let rows = parse_jsonl(&text);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["kind"], "vm.pause");
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn full_log_from_last_run_rotates_and_next_run_gets_full_budget() {
            let dir = temp_dir("rotate-full");
            let cap = 512;

            let mut first = LensLog::open(&dir, "vm-a", cap).unwrap();
            let (_, w1) = capture_warnings(|| {
                for ts_ns in 1..=10 {
                    first.write_events(&[StampedEvent { ts_ns, event: SessionEvent::VmPaused }]);
                }
            });
            assert_eq!(w1.len(), 1, "{w1:?}");
            drop(first);
            let run1_text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
            let run1_rows = parse_jsonl(&run1_text);
            assert!(run1_rows.len() >= 2);
            assert_eq!(run1_rows.last().unwrap()["kind"], "log.full");

            let mut second = LensLog::open(&dir, "vm-b", cap).unwrap();
            assert_eq!(second.written_bytes(), 0);
            assert_eq!(fs::read_to_string(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap(), run1_text);
            assert_eq!(fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap(), "");
            assert_eq!(mode_of(&dir.join(LENS_EVENTS_PREVIOUS_FILE)), 0o600);
            assert_eq!(mode_of(&dir.join(LENS_EVENTS_FILE)), 0o600);

            let (_, w2) = capture_warnings(|| {
                second.write_events(&[StampedEvent { ts_ns: 100, event: SessionEvent::VmPaused }]);
            });
            assert!(w2.is_empty(), "{w2:?}");
            let run2_text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
            let run2_rows = parse_jsonl(&run2_text);
            assert_eq!(run2_rows.len(), 1);
            assert_eq!(run2_rows[0]["vm"], "vm-b");
            assert_eq!(run2_rows[0]["kind"], "vm.pause");
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn empty_log_does_not_displace_previous_log() {
            let dir = temp_dir("empty-keeps-prev");
            let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
            let log_path = dir.join(LENS_EVENTS_FILE);
            fs::write(&prev_path, "previous-run\n").unwrap();
            fs::write(&log_path, "").unwrap();
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

            let log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
            assert_eq!(fs::read_to_string(&prev_path).unwrap(), "previous-run\n");
            assert_eq!(mode_of(&log_path), 0o600);

            // Opening again while still empty still keeps the predecessor intact.
            drop(log);
            let mut log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
            assert_eq!(fs::read_to_string(&prev_path).unwrap(), "previous-run\n");
            log.write_events(&[StampedEvent { ts_ns: 7, event: SessionEvent::VmPaused }]);
            let rows = parse_jsonl(&fs::read_to_string(&log_path).unwrap());
            assert_eq!(rows.len(), 1);
            assert_eq!(fs::read_to_string(&prev_path).unwrap(), "previous-run\n");
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn rotation_replaces_previous_log_and_sets_0600_on_both() {
            let dir = temp_dir("replace-prev");
            let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
            let log_path = dir.join(LENS_EVENTS_FILE);

            let mut run1 = LensLog::open(&dir, "run1", DEFAULT_MAX_FILE_BYTES).unwrap();
            run1.write_events(&[StampedEvent { ts_ns: 1, event: SessionEvent::VmPaused }]);
            drop(run1);

            let mut run2 = LensLog::open(&dir, "run2", DEFAULT_MAX_FILE_BYTES).unwrap();
            run2.write_events(&[StampedEvent { ts_ns: 2, event: SessionEvent::VmPaused }]);
            drop(run2);
            let run2_text = fs::read_to_string(&log_path).unwrap();
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

            let mut run3 = LensLog::open(&dir, "run3", DEFAULT_MAX_FILE_BYTES).unwrap();
            assert_eq!(mode_of(&prev_path), 0o600);
            assert_eq!(mode_of(&log_path), 0o600);
            assert_eq!(fs::read_to_string(&prev_path).unwrap(), run2_text);
            let prev_rows = parse_jsonl(&fs::read_to_string(&prev_path).unwrap());
            assert_eq!(prev_rows.len(), 1, "previous file must be replaced, not appended");
            assert_eq!(prev_rows[0]["vm"], "run2");

            run3.write_events(&[StampedEvent { ts_ns: 3, event: SessionEvent::VmPaused }]);
            let cur_rows = parse_jsonl(&fs::read_to_string(&log_path).unwrap());
            assert_eq!(cur_rows.len(), 1);
            assert_eq!(cur_rows[0]["vm"], "run3");
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn symlink_at_previous_path_is_replaced_without_following() {
            let dir = temp_dir("symlink-prev");
            let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
            let log_path = dir.join(LENS_EVENTS_FILE);
            let target = dir.join("target.jsonl");

            let mut run1 = LensLog::open(&dir, "run1", DEFAULT_MAX_FILE_BYTES).unwrap();
            run1.write_events(&[StampedEvent { ts_ns: 1, event: SessionEvent::VmPaused }]);
            drop(run1);
            let run1_text = fs::read_to_string(&log_path).unwrap();
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

            fs::write(&target, "untouched\n").unwrap();
            std::os::unix::fs::symlink(&target, &prev_path).unwrap();

            let mut run2 = LensLog::open(&dir, "run2", DEFAULT_MAX_FILE_BYTES).unwrap();
            assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
            let prev_meta = fs::symlink_metadata(&prev_path).unwrap();
            assert!(prev_meta.file_type().is_file(), "symlink must be replaced by regular file");
            assert_eq!(prev_meta.permissions().mode() & 0o7777, 0o600);
            assert_eq!(fs::read_to_string(&prev_path).unwrap(), run1_text);
            assert_eq!(mode_of(&log_path), 0o600);

            run2.write_events(&[StampedEvent { ts_ns: 2, event: SessionEvent::VmPaused }]);
            let rows = parse_jsonl(&fs::read_to_string(&log_path).unwrap());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["vm"], "run2");
            fs::remove_dir_all(dir).unwrap();

            // A dangling symlink at `lens-events.jsonl` is refused without creating its target.
            let dir = temp_dir("dangling-symlink-log");
            let missing_target = dir.join("never-created.jsonl");
            std::os::unix::fs::symlink(&missing_target, dir.join(LENS_EVENTS_FILE)).unwrap();
            assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
            assert!(!missing_target.exists());
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn refuses_directory_and_fifo_without_touching_them() {
            // Directory at `lens-events.jsonl`.
            {
                let dir = temp_dir("dir-at-log");
                let log_path = dir.join(LENS_EVENTS_FILE);
                let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
                fs::create_dir(&log_path).unwrap();
                fs::write(&prev_path, "kept\n").unwrap();

                assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
                assert!(fs::symlink_metadata(&log_path).unwrap().is_dir());
                assert_eq!(fs::read_to_string(&prev_path).unwrap(), "kept\n");
                fs::remove_dir_all(dir).unwrap();
            }

            // Directory at `lens-events.1.jsonl` makes rotation fail and leaves both untouched.
            {
                let dir = temp_dir("dir-at-prev");
                let log_path = dir.join(LENS_EVENTS_FILE);
                let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
                fs::write(&log_path, "existing\n").unwrap();
                fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).unwrap();
                fs::create_dir(&prev_path).unwrap();

                assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
                assert_eq!(fs::read_to_string(&log_path).unwrap(), "existing\n");
                assert!(fs::symlink_metadata(&prev_path).unwrap().is_dir());
                fs::remove_dir_all(dir).unwrap();
            }

            // Named pipe (FIFO) at `lens-events.jsonl` is refused without blocking or touching it.
            {
                let dir = temp_dir("fifo-at-log");
                let log_path = dir.join(LENS_EVENTS_FILE);
                assert!(std::process::Command::new("mkfifo").arg(&log_path).status().unwrap().success());

                assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
                assert!(!fs::symlink_metadata(&log_path).unwrap().is_file());
                fs::remove_dir_all(dir).unwrap();
            }

            // Hardlink at `lens-events.jsonl` is refused without changing its permissions.
            {
                let dir = temp_dir("hardlink-at-log");
                let target = dir.join("other.jsonl");
                let log_path = dir.join(LENS_EVENTS_FILE);
                fs::write(&target, "keep\n").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
                fs::hard_link(&target, &log_path).unwrap();

                let err = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).err().expect("hardlink rejected");
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert_eq!(mode_of(&target), 0o644);
                assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }
}
