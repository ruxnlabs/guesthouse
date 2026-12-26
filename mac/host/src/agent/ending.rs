// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! How the agent determines why a machine's VMM exited.
//!
//! - For its own child the agent reads the exit status. A guest shutdown or `quit` normally
//!   returns 0. An external SIGTERM can also return 0, so the agent checks the log for
//!   "terminating on signal 15". A guest restart returns `NATIVE_RESTART_STATUS`.
//! - For an adopted VMM there is no wait status. The agent checks the log since adoption and
//!   whether the VMM removed its own `vmm.pid` on exit. A leftover pid file suggests a crash
//!   or a kill. If neither source explains the exit, the agent reports the cause as unknown.

use super::diagnostics;
use crate::process;
use crate::state::Ending;
use crate::vmm::{
    FoundProcess, NATIVE_GAVE_UP, NATIVE_NOT_SAVED_STATUS, NATIVE_RESTART_LINE, NATIVE_RESTART_STATUS,
    VmmKind,
};
use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitStatus;

/// The diagnostic `guesthouse-vmm` prints when it exits on SIGTERM or SIGINT.
const SIGNALLED: &str = "terminating on signal";

/// How our own VMM child ended, with the run folder it ran in.
pub(super) fn of_child(run_dir: &Path, status: io::Result<ExitStatus>) -> Ending {
    crate::vmm::backend_for_run_dir(run_dir).diagnose_child_exit(run_dir, status)
}

/// Backend-generalized child exit diagnosis using `kind`'s display name and log filename.
pub(crate) fn diagnose_child_exit(kind: VmmKind, run_dir: &Path, status: io::Result<ExitStatus>) -> Ending {
    let name = kind.display_name();
    let log = run_dir.join(kind.log_file_name());
    let mut ending = match status {
        Ok(status) if status.success() => Ending::new(true, ""),
        Ok(status) if status.code() == Some(NATIVE_RESTART_STATUS) => restarts(),
        Ok(status) if status.code() == Some(NATIVE_NOT_SAVED_STATUS) => not_saved(name),
        Ok(status) => Ending::new(false, process::how_ended(name, &status)),
        Err(error) => Ending::new(false, format!("cannot wait for {name}: {error}")),
    };
    ending.first_line = diagnostics::first(&log);
    ending.last_line = diagnostics::last(&log, 0, None, "");
    if ending.unsaved
        && let Some(gave_up) = diagnostics::find_tail(&log, 0, is_gave_up_line)
    {
        ending.last_line = Some(gave_up);
    }
    if ending.clean
        && let Some(sig_line) = diagnostics::find_tail(&log, 0, |line| line.contains(SIGNALLED))
    {
        ending.clean = false;
        ending.restarts = false;
        ending.how = format!("{name} was ended from outside");
        ending.last_line = Some(sig_line);
    }
    ending.log = log.is_file().then_some(log);
    ending
}

/// The end of a VMM whose guest restarts.
fn restarts() -> Ending {
    Ending { restarts: true, ..Ending::new(true, "") }
}

/// The end of a VMM that could not finish saving its disks, NVRAM, or TPM before exiting.
fn not_saved(name: &str) -> Ending {
    Ending {
        unsaved: true,
        ..Ending::new(
            false,
            format!(
                "{name} could not save everything before exiting; what the guest wrote last may be missing"
            ),
        )
    }
}

fn is_gave_up_line(line: &str) -> bool {
    let [before, after] = NATIVE_GAVE_UP;
    line.starts_with(before) && line.ends_with(after)
}

/// Captures run-folder state for an adopted VMM process of `kind`.
pub(crate) fn snapshot_found(kind: VmmKind, run_dir: &Path) -> FoundProcess {
    let log_len = fs::metadata(run_dir.join(kind.log_file_name())).map(|meta| meta.len()).unwrap_or(0);
    let own_pid_file = run_dir.join(kind.pid_file_name()).is_file();
    FoundProcess::new(kind, log_len, own_pid_file)
}

/// Backend-generalized exit diagnosis for an adopted VMM process.
pub(crate) fn diagnose_found_exit(found: &FoundProcess, run_dir: &Path) -> Ending {
    let kind = found.kind();
    let name = kind.display_name();
    let log = run_dir.join(kind.log_file_name());
    let last = diagnostics::last(&log, found.log_len, None, "");
    let gave_up = diagnostics::find_tail(&log, found.log_len, is_gave_up_line);
    let signalled = diagnostics::find_tail(&log, found.log_len, |line| line.contains(SIGNALLED));
    // Teardown statistics can follow the restart marker. Only trust it for
    // this run, after ruling out failures and checking the VMM removed its pid.
    let restart = diagnostics::find_tail(&log, found.log_len, |line| line == NATIVE_RESTART_LINE);
    let left_pid_file = run_dir.join(kind.pid_file_name()).is_file();
    let (mut ending, chosen_line) = match (&gave_up, &signalled, &last, found.own_pid_file, left_pid_file) {
        (Some(line), _, _, _, _) => (not_saved(name), Some(line.clone())),
        (None, Some(line), _, _, _) => {
            (Ending::new(false, format!("{name} was ended from outside")), Some(line.clone()))
        }
        (None, None, _, true, true) => (
            Ending::new(
                false,
                format!(
                    "{name} ended without being asked and without its own way out, as when it crashes or is killed"
                ),
            ),
            last,
        ),
        // Removing its pid file is evidence of a normal exit. Only an explicit fatal
        // diagnostic overrides it, since harmless warnings may be hours old.
        (None, None, Some(line), true, false) if fatal_error(line) => {
            (Ending::new(false, format!("{name} ended without being asked")), last)
        }
        (None, None, _, true, false) if restart.is_some() => (restarts(), restart),
        (None, None, _, true, false) => (Ending::new(true, ""), last),
        (None, None, _, false, _) => (
            Ending::new(
                false,
                format!("{name} ended without being asked; how is not known, as the agent found it running"),
            ),
            last,
        ),
    };
    ending.last_line = chosen_line;
    ending.log = log.is_file().then_some(log);
    ending
}

/// What the agent saw of a VMM it found running, to judge its end by.
#[derive(Debug, Clone, Default)]
pub(crate) struct Found(FoundProcess);

impl Found {
    /// What the run folder `run_dir` holds now.
    pub(crate) fn now(run_dir: &Path) -> Found {
        Found(crate::vmm::backend_for_run_dir(run_dir).snapshot_found(run_dir))
    }

    /// A CLI start publishes machine.pid before the VMM creates its own pid file.
    /// Remember the latter once the monitor answers, keeping the original log offset.
    pub(super) fn observe_pid(&mut self, run_dir: &Path, pid: &process::Pid) {
        if !self.0.own_pid_file {
            let path = run_dir.join(self.0.kind().pid_file_name());
            self.0.own_pid_file = path.is_file()
                && fs::read_to_string(path).is_ok_and(|text| text.trim() == pid.pid.to_string());
        }
    }

    /// How the VMM found then ended, by what it left in `run_dir`.
    pub(crate) fn ending(&self, run_dir: &Path) -> Ending {
        crate::vmm::backend_for_kind(self.0.kind()).diagnose_found_exit(&self.0, run_dir)
    }
}

/// A VMM diagnostic can start with the program and subsystem names, e.g.
/// `"guesthouse-vmm: hvf: fatal error"`, `"guesthouse-vmm: fatal VM exit: ..."`,
/// or `"guesthouse-vmm: fatal panic on thread 'vcpu0': ..."`.
fn fatal_error(line: &str) -> bool {
    const FATAL_PANIC: &str = "fatal panic";
    line.split(": ").take_while(|part| !part.eq_ignore_ascii_case("warning")).any(|part| {
        part.eq_ignore_ascii_case("fatal error")
            || part.eq_ignore_ascii_case("fatal")
            || part.eq_ignore_ascii_case("fatal VM exit")
            || part.get(..FATAL_PANIC.len()).is_some_and(|head| head.eq_ignore_ascii_case(FATAL_PANIC))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::LOG_FILE;
    use crate::state::{Event, Stage, Status, next};
    use crate::vmm::NATIVE_PID_FILE;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "gh-ending-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn signal(number: i32) -> io::Result<ExitStatus> {
        Ok(ExitStatus::from_raw(number))
    }

    fn exit(code: i32) -> io::Result<ExitStatus> {
        Ok(ExitStatus::from_raw(code << 8))
    }

    /// The state a running machine is in after `ending`.
    fn after_running(ending: Ending) -> Status {
        next(&Status::Running, &Event::Exited(ending)).unwrap()
    }

    #[test]
    fn a_child_killed_mid_run_is_failed_with_the_signal_and_its_log() {
        let dir = scratch();
        fs::write(dir.0.join(LOG_FILE), "guesthouse-vmm: warning: early\n").unwrap();
        let status = after_running(of_child(&dir.0, signal(libc::SIGKILL)));
        assert_eq!(status.stage(), Some(Stage::Run));
        assert_eq!(
            status.reason(),
            Some(
                "guesthouse-vmm was ended by signal 9 (SIGKILL). Its log ends: guesthouse-vmm: warning: early"
            )
        );
        assert_eq!(status.log(), Some(dir.0.join(LOG_FILE).as_path()));
        let crashed = after_running(of_child(&dir.0, signal(libc::SIGSEGV)));
        assert!(
            crashed.reason().unwrap().starts_with("guesthouse-vmm crashed (signal 11, SIGSEGV)"),
            "{crashed:?}"
        );
        let status = after_running(of_child(&dir.0, exit(1)));
        assert!(status.reason().unwrap().starts_with("guesthouse-vmm exited with status 1"), "{status:?}");
    }

    #[test]
    fn a_child_that_left_with_status_0_is_stopped_unless_it_said_a_signal_ended_it() {
        let dir = scratch();
        assert_eq!(after_running(of_child(&dir.0, exit(0))), Status::Stopped);
        fs::write(dir.0.join(LOG_FILE), "guesthouse-vmm: terminating on signal 15 from pid 77 (kill)\n")
            .unwrap();
        let status = after_running(of_child(&dir.0, exit(0)));
        assert_eq!(status.stage(), Some(Stage::Run));
        assert_eq!(
            status.reason(),
            Some(
                "guesthouse-vmm was ended from outside. Its log ends: guesthouse-vmm: terminating on signal 15 from pid 77 (kill)"
            )
        );
    }

    #[test]
    fn a_vmm_whose_guest_restarts_is_told_from_one_that_powered_off() {
        let dir = scratch();
        assert!(of_child(&dir.0, exit(NATIVE_RESTART_STATUS)).restarts);
        assert!(!of_child(&dir.0, exit(0)).restarts);
        assert!(!of_child(&dir.0, exit(1)).restarts);

        // One found running gives no status, so its last words tell.
        let (log, own_pid) = (dir.0.join(LOG_FILE), dir.0.join(NATIVE_PID_FILE));
        fs::write(&log, "guesthouse-vmm: sandbox=applied\n").unwrap();
        fs::write(&own_pid, "123\n").unwrap();
        let found = Found::now(&dir.0);
        fs::write(&log, format!("guesthouse-vmm: sandbox=applied\n{NATIVE_RESTART_LINE}\n")).unwrap();
        // With its pid file still there it did not get to leave its own way.
        assert!(!found.ending(&dir.0).restarts);
        fs::remove_file(&own_pid).unwrap();
        assert_eq!(after_running(found.ending(&dir.0)), Status::Starting);
    }

    #[test]
    fn an_adopted_restart_marker_must_be_exact_recent_and_followed_by_a_clean_exit() {
        let dir = scratch();
        let (log, pid) = (dir.0.join(LOG_FILE), dir.0.join(NATIVE_PID_FILE));
        let before = format!("{NATIVE_RESTART_LINE}\nold statistics\n");
        fs::write(&log, &before).unwrap();
        fs::write(&pid, "123\n").unwrap();
        let found = Found::now(&dir.0);
        let teardown = "nvme0: reads=5 writes=2";
        fs::write(&log, format!("{before}{NATIVE_RESTART_LINE}\n{teardown}\n")).unwrap();
        let left_pid = found.ending(&dir.0);
        assert!(!left_pid.restarts && !left_pid.clean);
        fs::remove_file(pid).unwrap();
        let restart = found.ending(&dir.0);
        assert!(restart.restarts && restart.clean);
        assert_eq!(restart.last_line.as_deref(), Some(NATIVE_RESTART_LINE));
        assert_eq!(after_running(restart), Status::Starting);

        for line in [
            teardown,
            "warning: guesthouse-vmm: the guest restarts",
            "guesthouse-vmm: the guest restarts soon",
        ] {
            fs::write(&log, format!("{before}{line}\n")).unwrap();
            assert_eq!(after_running(found.ending(&dir.0)), Status::Stopped);
        }
        // The log shrank since adoption. The new file starts at byte zero.
        fs::write(&log, format!("{NATIVE_RESTART_LINE}\nlate\n")).unwrap();
        assert!(found.ending(&dir.0).restarts);
    }

    #[test]
    fn a_restart_marker_cannot_override_a_failed_save_signal_or_fatal_exit() {
        let dir = scratch();
        let (log, pid) = (dir.0.join(LOG_FILE), dir.0.join(NATIVE_PID_FILE));
        fs::write(&pid, "123\n").unwrap();
        let found = Found::now(&dir.0);
        fs::remove_file(pid).unwrap();
        let [before, after] = NATIVE_GAVE_UP;
        let unsaved = format!("{before}NVMe disk 0 15{after}");
        let signal = "guesthouse-vmm: terminating on signal 15";
        let fatal = "guesthouse-vmm: fatal VM exit: HVF_ERROR";
        for (tail, expected) in [
            (format!("{signal}\n{NATIVE_RESTART_LINE}\nlate"), signal),
            (format!("{NATIVE_RESTART_LINE}\n{unsaved}\n{signal}\nlate"), unsaved.as_str()),
            (format!("{NATIVE_RESTART_LINE}\n{fatal}"), fatal),
        ] {
            fs::write(&log, tail).unwrap();
            let ending = found.ending(&dir.0);
            assert!(!ending.clean && !ending.restarts);
            assert_eq!(ending.unsaved, expected == unsaved);
            assert_eq!(ending.last_line.as_deref(), Some(expected));
            assert_eq!(after_running(ending).stage(), Some(Stage::Run));
        }
        fs::write(&log, format!("{signal}\n{NATIVE_RESTART_LINE}\n")).unwrap();
        let child = of_child(&dir.0, exit(NATIVE_RESTART_STATUS));
        assert!(!child.clean && !child.restarts);
        assert_eq!(after_running(child).stage(), Some(Stage::Run));
    }

    #[test]
    fn a_bad_byte_in_the_middle_does_not_hide_a_signal_or_the_start_message() {
        let dir = scratch();
        let log = dir.0.join(LOG_FILE);
        fs::write(&log, b"guesthouse-vmm: starting\n\xff\nguesthouse-vmm: terminating on signal 15\n")
            .unwrap();
        let ending = of_child(&dir.0, exit(0));
        assert_eq!(ending.first_line.as_deref(), Some("guesthouse-vmm: starting"));
        assert!(!ending.clean);
        assert_eq!(ending.last_line.as_deref(), Some("guesthouse-vmm: terminating on signal 15"));
    }

    #[test]
    fn a_child_that_fails_its_start_says_its_first_line() {
        let dir = scratch();
        fs::write(dir.0.join(LOG_FILE), "guesthouse-vmm: cannot open disk\nmore\n").unwrap();
        let status = next(&Status::Starting, &Event::Exited(of_child(&dir.0, exit(1)))).unwrap();
        assert_eq!(status.stage(), Some(Stage::Start));
        assert_eq!(status.reason(), Some("guesthouse-vmm: cannot open disk"));
    }

    #[test]
    fn a_found_vmm_that_left_its_pid_file_behind_crashed_or_was_killed() {
        let dir = scratch();
        fs::write(dir.0.join(LOG_FILE), "guesthouse-vmm: warning: from before\n").unwrap();
        fs::write(dir.0.join(NATIVE_PID_FILE), "123\n").unwrap();
        let found = Found::now(&dir.0);
        let status = after_running(found.ending(&dir.0));
        assert_eq!(status.stage(), Some(Stage::Run));
        // Its words from before it was found are not its last words.
        assert_eq!(
            status.reason(),
            Some(
                "guesthouse-vmm ended without being asked and without its own way out, as when it crashes or is killed"
            )
        );
    }

    #[test]
    fn a_found_vmm_that_removed_its_pid_file_is_stopped_even_after_a_warning() {
        let dir = scratch();
        fs::write(dir.0.join(LOG_FILE), "guesthouse-vmm: warning: from before\n").unwrap();
        fs::write(dir.0.join(NATIVE_PID_FILE), "123\n").unwrap();
        let found = Found::now(&dir.0);
        fs::remove_file(dir.0.join(NATIVE_PID_FILE)).unwrap();
        assert_eq!(after_running(found.ending(&dir.0)), Status::Stopped);
        fs::write(
            dir.0.join(LOG_FILE),
            "guesthouse-vmm: warning: from before\nguesthouse-vmm: warning: audio unavailable\n",
        )
        .unwrap();
        assert_eq!(after_running(found.ending(&dir.0)), Status::Stopped);
        // A fatal error or termination by signal is still a failure.
        fs::write(
            dir.0.join(LOG_FILE),
            "guesthouse-vmm: warning: from before\nguesthouse-vmm: hvf: fatal error\n",
        )
        .unwrap();
        let status = after_running(found.ending(&dir.0));
        assert_eq!(
            status.reason(),
            Some("guesthouse-vmm ended without being asked. Its log ends: guesthouse-vmm: hvf: fatal error")
        );
        fs::write(
            dir.0.join(LOG_FILE),
            "guesthouse-vmm: warning: from before\nguesthouse-vmm: terminating on signal 15\n",
        )
        .unwrap();
        let status = after_running(found.ending(&dir.0));
        assert!(status.reason().unwrap().starts_with("guesthouse-vmm was ended from outside"), "{status:?}");
    }

    #[test]
    fn a_found_vmm_without_its_own_pid_file_ends_as_not_known_never_as_stopped() {
        let dir = scratch();
        let found = Found::now(&dir.0);
        let status = after_running(found.ending(&dir.0));
        assert_eq!(status.stage(), Some(Stage::Run));
        assert_eq!(
            status.reason(),
            Some("guesthouse-vmm ended without being asked; how is not known, as the agent found it running")
        );
    }

    #[test]
    fn native_vmm_backend_diagnoses_child_and_found_exits_with_its_own_files_and_name() {
        let dir = scratch();
        fs::write(dir.0.join(crate::vmm::NATIVE_LOG_FILE), "guesthouse-vmm: warning: early\n").unwrap();
        fs::write(dir.0.join(crate::vmm::NATIVE_PID_FILE), "456\n").unwrap();
        let status = after_running(of_child(&dir.0, signal(libc::SIGKILL)));
        assert_eq!(status.stage(), Some(Stage::Run));
        assert_eq!(
            status.reason(),
            Some(
                "guesthouse-vmm was ended by signal 9 (SIGKILL). Its log ends: guesthouse-vmm: warning: early"
            )
        );
        assert_eq!(status.log(), Some(dir.0.join(crate::vmm::NATIVE_LOG_FILE).as_path()));

        let found = Found::now(&dir.0);
        let crashed = after_running(found.ending(&dir.0));
        assert_eq!(
            crashed.reason(),
            Some(
                "guesthouse-vmm ended without being asked and without its own way out, as when it crashes or is killed"
            )
        );
        fs::remove_file(dir.0.join(crate::vmm::NATIVE_PID_FILE)).unwrap();
        assert_eq!(after_running(found.ending(&dir.0)), Status::Stopped);
    }

    #[test]
    fn native_vmm_fatal_vm_exit_fatal_panic_and_signal_lines_diagnose_as_failed_for_child_and_found() {
        // Direct fatal_error matching cases (including case-insensitivity and warning guard).
        assert!(fatal_error("guesthouse-vmm: fatal VM exit: HVF_ERROR"));
        assert!(fatal_error("guesthouse-vmm: FATAL VM EXIT: unhandled trap"));
        assert!(fatal_error("guesthouse-vmm: fatal panic on thread 'vcpu0': index out of bounds"));
        assert!(fatal_error("guesthouse-vmm: Fatal Panic on thread 'main': panicked"));
        assert!(fatal_error("guesthouse-vmm: fatal panic: boom"));
        assert!(!fatal_error("guesthouse-vmm: warning: fatal VM exit: ignored"));
        assert!(!fatal_error("guesthouse-vmm: warning: fatal panic on thread 'x': ignored"));
        assert!(!fatal_error("guesthouse-vmm: clean shutdown"));

        // Child exits for native VMM: fatal VM exit, fatal panic, and terminating on signal 15.
        for (line, status_in, expected_prefix) in [
            (
                "guesthouse-vmm: fatal VM exit: HVF_UNSUPPORTED",
                exit(1),
                "guesthouse-vmm exited with status 1",
            ),
            (
                "guesthouse-vmm: fatal panic on thread 'vcpu-0': unwrap on None",
                exit(101),
                "guesthouse-vmm exited with status 101",
            ),
            ("guesthouse-vmm: terminating on signal 15", exit(0), "guesthouse-vmm was ended from outside"),
        ] {
            let dir = scratch();
            fs::write(dir.0.join(crate::vmm::NATIVE_LOG_FILE), format!("{line}\n")).unwrap();
            let status = after_running(of_child(&dir.0, status_in));
            assert_eq!(status.stage(), Some(Stage::Run), "{line}: {status:?}");
            let reason = status.reason().expect("failed reason");
            assert!(reason.starts_with(expected_prefix), "{line}: {reason}");
            assert!(reason.contains(line), "{line}: {reason}");
        }

        // Adopted (found) exits where native VMM removed its pid file: fatal VM exit, fatal panic,
        // and terminating on signal 15 must all override the removed-pid-file clean exit heuristic.
        for (line, expected_prefix) in [
            ("guesthouse-vmm: fatal VM exit: HVF_ERROR", "guesthouse-vmm ended without being asked"),
            (
                "guesthouse-vmm: fatal panic on thread 'vcpu0': boom",
                "guesthouse-vmm ended without being asked",
            ),
            ("guesthouse-vmm: terminating on signal 15", "guesthouse-vmm was ended from outside"),
        ] {
            let dir = scratch();
            let log = dir.0.join(crate::vmm::NATIVE_LOG_FILE);
            let pid = dir.0.join(crate::vmm::NATIVE_PID_FILE);
            fs::write(&log, "guesthouse-vmm: started\n").unwrap();
            fs::write(&pid, "789\n").unwrap();
            let found = Found::now(&dir.0);
            fs::write(&log, format!("guesthouse-vmm: started\n{line}\n")).unwrap();
            fs::remove_file(&pid).unwrap();
            let status = after_running(found.ending(&dir.0));
            assert_eq!(status.stage(), Some(Stage::Run), "{line}: {status:?}");
            let reason = status.reason().expect("failed reason");
            assert!(reason.starts_with(expected_prefix), "{line}: {reason}");
            assert!(reason.contains(line), "{line}: {reason}");
        }
    }

    #[test]
    fn exit_74_and_gave_up_line_fail_even_during_requested_shutdown_and_match_vmm_wording() {
        let vmm_last_saves =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../shared/vmm/src/storage/last_saves.rs");
        let source = fs::read_to_string(vmm_last_saves).unwrap();
        let [before, after] = NATIVE_GAVE_UP;
        let (program, words) = before.split_once(' ').unwrap();
        assert!(source.contains(&format!("eprintln!(\"{program} {{why}}\")")));
        assert!(source.contains(&format!("\"{words}{{what}} {{}}{after}\"")));

        let gave_up = "guesthouse-vmm: gave up on NVMe disk 0, NVRAM 15 s after the end was \
             asked for. What the guest wrote there last may be missing";

        // Child exit 74 during ShuttingDown must become Failed (not Stopped), preventing restart.
        let dir = scratch();
        fs::write(
            dir.0.join(crate::vmm::NATIVE_LOG_FILE),
            format!("{gave_up}\nnvme primary: reads=10 writes=20\n"),
        )
        .unwrap();
        let ending = of_child(&dir.0, exit(NATIVE_NOT_SAVED_STATUS));
        assert!(ending.unsaved);
        assert!(!ending.clean);
        assert!(!ending.restarts);
        assert_eq!(ending.last_line.as_deref(), Some(gave_up));
        let status = next(&Status::ShuttingDown { stalled: false }, &Event::Exited(ending)).unwrap();
        assert_eq!(status.stage(), Some(Stage::Run));
        assert!(status.reason().unwrap().contains("could not save everything"), "{status:?}");
        assert!(status.reason().unwrap().contains(gave_up), "{status:?}");

        // Adopted VMM with gave-up line and leftover pid file also reports unsaved -> Failed.
        let dir2 = scratch();
        let log = dir2.0.join(crate::vmm::NATIVE_LOG_FILE);
        let pid = dir2.0.join(crate::vmm::NATIVE_PID_FILE);
        fs::write(&log, "guesthouse-vmm: sandbox=applied unlink_rules=3\n").unwrap();
        fs::write(&pid, "321\n").unwrap();
        let found = Found::now(&dir2.0);
        fs::write(&log, format!("guesthouse-vmm: sandbox=applied unlink_rules=3\n{gave_up}\nlate line\n"))
            .unwrap();
        let found_end = found.ending(&dir2.0);
        assert!(found_end.unsaved);
        let status = next(&Status::ShuttingDown { stalled: false }, &Event::Exited(found_end)).unwrap();
        assert_eq!(status.stage(), Some(Stage::Run));
        assert!(status.reason().unwrap().contains(gave_up), "{status:?}");

        // Late NVMe stats printed after a signal marker must not mask external SIGTERM.
        let dir3 = scratch();
        fs::write(
            dir3.0.join(crate::vmm::NATIVE_LOG_FILE),
            "guesthouse-vmm: terminating on signal 15\nnvme0: reads=5 writes=2\n",
        )
        .unwrap();
        let sig_end = of_child(&dir3.0, exit(0));
        assert!(!sig_end.clean);
        assert_eq!(sig_end.last_line.as_deref(), Some("guesthouse-vmm: terminating on signal 15"));
        let status = after_running(sig_end);
        assert!(status.reason().unwrap().starts_with("guesthouse-vmm was ended from outside"), "{status:?}");
    }
}
