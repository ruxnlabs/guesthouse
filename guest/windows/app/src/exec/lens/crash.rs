//! What a run says of a crash, and which of Windows' dumps is the crashed process's.
//!
//! Windows Error Reporting writes a dump if it is told to, named for the program and its process. The
//! [worker](super::worker) looks for it and reads it.

use super::ask::DumpTold;
use super::report::{CrashReport, make_event_id};
use super::symbols::stem_before;
use guesthouse_lens_capture::first_own_frame;
use std::time::{Duration, SystemTime};

/// Maximum number of faulting frames included in `crash.dump.data.top_frames`.
pub const MAX_CRASH_TOP_FRAMES: usize = 16;
/// How much earlier than the run a dump's file may say it was written, and how much later than now, as a
/// file's time is not that exact.
const SLACK_BEFORE: Duration = Duration::from_secs(2);
const SLACK_AFTER: Duration = Duration::from_secs(5);

/// How the frames were named: `"local_pdb"` if one of the caller's PDBs knew at least one of them (`!`), and
/// otherwise `"module_offset_fallback"`.
pub fn classify_symbol_resolution(frames: &[String]) -> &'static str {
    if frames.iter().any(|frame| frame.contains('!')) { "local_pdb" } else { "module_offset_fallback" }
}

/// Builds the canonical `crash.dump.data` JSON object with bounded `top_frames` (`<= 16`) and
/// zero forbidden `"frames"` field.
pub fn build_crash_event_data(
    exit_code: i64,
    exception: &str,
    exception_code: &str,
    dump_path: Option<&str>,
    first_own_frame: Option<&str>,
    frames: &[String],
) -> serde_json::Value {
    let top_frames: Vec<&str> = frames.iter().take(MAX_CRASH_TOP_FRAMES).map(String::as_str).collect();
    let symbol_resolution = classify_symbol_resolution(frames);
    serde_json::json!({
        "exception": exception,
        "exception_code": exception_code,
        "exit_code": exit_code,
        "dump_path": dump_path,
        "first_own_frame": first_own_frame,
        "symbol_resolution": symbol_resolution,
        "top_frames": top_frames,
    })
}

/// The name of the program that a command starts, if it is a program and no script. Windows takes one without an
/// ending for an `.exe`.
pub fn program_of(command: &str) -> Option<String> {
    let name = command.rsplit(['\\', '/']).next().unwrap_or(command).trim_matches(['"', ' ']);
    if name.contains(char::is_control) {
        return None;
    }
    match name.rsplit_once('.') {
        None if !name.is_empty() => Some(format!("{name}.exe")),
        Some((stem, ending)) if !stem.is_empty() && ending.eq_ignore_ascii_case("exe") => {
            Some(name.to_owned())
        }
        _ => None,
    }
}

/// Parses a WER LocalDumps filename (`<ImageName>.<PID>.dmp`) into `(image_name, pid)`.
pub fn parse_wer_dump_filename(file_name: &str) -> Option<(&str, u32)> {
    let (image, pid_str) = stem_before(file_name, ".dmp")?.rsplit_once('.')?;
    if image.is_empty() {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    (pid != 0).then_some((image, pid))
}

/// A file in the folder of the dumps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpFile {
    pub path: String,
    pub written: SystemTime,
}

/// The newest dump of one of these processes that was written during the run, with the process and its
/// program's name. A dump of another process doesn't count, whatever its program is called, as any program
/// can have that name and any other run of it too.
pub fn choose_dump(
    files: &[DumpFile],
    pids: &[u32],
    since: SystemTime,
    now: SystemTime,
) -> Option<(String, u32, String)> {
    let earliest = since.checked_sub(SLACK_BEFORE).unwrap_or(SystemTime::UNIX_EPOCH);
    let latest = now.checked_add(SLACK_AFTER).unwrap_or(now);
    let of_the_run = files.iter().filter(|file| (earliest..=latest).contains(&file.written));
    let known = of_the_run.filter_map(|file| {
        let (image, pid) = parse_wer_dump_filename(file.path.rsplit('\\').next()?)?;
        pids.contains(&pid).then_some((file, pid, image))
    });
    let (file, pid, image) = known.max_by_key(|(file, ..)| file.written)?;
    Some((file.path.clone(), pid, image.to_owned()))
}

/// What the run says of a crash with this exit code, with what its dump says if there is one.
pub fn crash_report(exit_code: i64, dump: Option<DumpTold>, ts_ns: u64) -> CrashReport {
    // The exit code can be another than that of the exception that the process ended for.
    let of_dump = dump.as_ref().and_then(|dump| dump.exception_code);
    let code = of_dump.map_or(exit_code, i64::from);
    let (exception, exception_code) = (format_exception_code(code), format_exception_hex(code));
    let frames = dump.as_ref().map_or(&[][..], |dump| &dump.frames);
    let own_frame = first_own_frame(frames);
    let path = dump.as_ref().map(|dump| dump.path.as_str());
    let event_data =
        build_crash_event_data(exit_code, &exception, &exception_code, path, own_frame.as_deref(), frames);
    CrashReport {
        event_id: make_event_id(),
        ts_ns,
        exception,
        own_frame,
        pid: dump.as_ref().map(|dump| dump.pid),
        proc_name: dump.map(|dump| dump.proc_name),
        event_data,
    }
}

/// Returns `true` when `exit_code` represents a Windows NTSTATUS crash exception.
pub fn is_windows_crash_exit_code(code: i64) -> bool {
    let Ok(raw) = u32::try_from(code) else {
        return false;
    };
    matches!(
        raw,
        0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_0025 // STATUS_NONCONTINUABLE_EXCEPTION
            | 0xC000_008C // STATUS_ARRAY_BOUNDS_EXCEEDED
            | 0xC000_008E // STATUS_FLOAT_DIVIDE_BY_ZERO
            | 0xC000_0094 // STATUS_INTEGER_DIVIDE_BY_ZERO
            | 0xC000_0096 // STATUS_PRIVILEGED_INSTRUCTION
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_0374 // STATUS_HEAP_CORRUPTION
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN
            | 0xC000_041D // STATUS_FATAL_USER_CALLBACK_EXCEPTION
            | 0x8000_0003 // STATUS_BREAKPOINT
    ) || (raw & 0xF000_0000 == 0xC000_0000 && raw >= 0xC000_0005 && raw != 0xC000_013A)
}

/// Compact hex Windows exception code (e.g. `"0xC0000005"`).
pub fn format_exception_hex(code: i64) -> String {
    match u32::try_from(code) {
        Ok(raw) => format!("0x{raw:08X}"),
        Err(_) => format!("exit:{code}"),
    }
}

/// Human-readable Windows exception label for a crash exit code.
pub fn format_exception_code(code: i64) -> String {
    let Ok(raw) = u32::try_from(code) else {
        return format!("exit:{code}");
    };
    let name = match raw {
        0xC000_0005 => "ACCESS_VIOLATION",
        0xC000_001D => "ILLEGAL_INSTRUCTION",
        0xC000_0094 => "INTEGER_DIVIDE_BY_ZERO",
        0xC000_00FD => "STACK_OVERFLOW",
        0xC000_0374 => "HEAP_CORRUPTION",
        0xC000_0409 => "STACK_BUFFER_OVERRUN",
        0x8000_0003 => "BREAKPOINT",
        _ => "NTSTATUS",
    };
    format!("0x{raw:08X} ({name})")
}

#[cfg(test)]
#[path = "crash_tests.rs"]
mod tests;
