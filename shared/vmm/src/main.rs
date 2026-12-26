// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vmm` native VMM executable entry point (Apple Silicon HVF on macOS, KVM on Linux, the
//! Hypervisor Platform on Windows).

use std::io::Write;
use std::process::ExitCode;

fn install_abort_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        eprintln!("guesthouse-vmm: fatal panic on thread '{name}': {info}");
        std::process::abort();
    }));
}

/// The exit status for a guest that restarts. Whoever started this process starts it again; the
/// agent knows the status and the line said with it (`NATIVE_RESTART_*` in `mac/host/src/vmm`).
/// On x86_64 KVM the guest restarts inside the process, and only a failure to do so ends here.
const EXIT_RESTART: u8 = 75;

fn new_tpm_state(path: &std::path::Path, made: std::io::Result<()>) -> ExitCode {
    match made {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("guesthouse-vmm: no TPM state was made in {}: {err}", path.display());
            ExitCode::FAILURE
        }
    }
}

/// Writes the last line of this process, whole and at once. By then `Machine::run` has ended every thread that says
/// anything. An agent that found this process running has only that line to tell the end by. Not with `eprintln!`: if
/// nobody reads the log any more, that panics, and the exit status would be that of a crash.
fn say_last(log: &mut impl Write, line: &str) {
    let _ = log.write_all(format!("{line}\n").as_bytes()).and_then(|()| log.flush());
}

fn exit_code_for_outcome(res: Result<guesthouse_vmm::ExitReason, String>) -> ExitCode {
    use guesthouse_vmm::ExitReason;
    let status = match res {
        Ok(ExitReason::PowerOff | ExitReason::Quit) => 0,
        Ok(ExitReason::Reset) => {
            say_last(&mut std::io::stderr().lock(), "guesthouse-vmm: the guest restarts");
            EXIT_RESTART
        }
        Ok(ExitReason::Fatal(msg)) => {
            say_last(&mut std::io::stderr().lock(), &format!("guesthouse-vmm: fatal VM exit: {msg}"));
            1
        }
        Err(err) => {
            say_last(&mut std::io::stderr().lock(), &format!("guesthouse-vmm: {err}"));
            1
        }
    };
    #[cfg(windows)]
    guesthouse_vmm::os::end_if_thread_was_left_behind(status);
    ExitCode::from(status)
}

fn main() -> ExitCode {
    use guesthouse_vmm::{CLI_USAGE, CliParseOutcome, MachineConfig};

    install_abort_panic_hook();
    #[cfg(unix)]
    guesthouse_vmm::os::ignore_sigpipe();
    // SAFETY: `umask` is safe at single-threaded startup and restricts newly created
    // sockets, PID files, and logs to owner-only permissions (`0600`/`0700`).
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }

    #[cfg(windows)]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == guesthouse_vmm::virtio::NET_HELPER) {
        // It has told the VMM that started it already, and nobody else is there to be told.
        return guesthouse_bus_host::net::run_net_helper().map_or(ExitCode::FAILURE, |()| ExitCode::SUCCESS);
    }

    #[cfg(windows)]
    if let Some(done) = std::env::args_os().nth(1).and_then(|arg| guesthouse_gpupv::run_as(&arg)) {
        return done.map_or(ExitCode::FAILURE, |()| ExitCode::SUCCESS);
    }

    let outcome = match MachineConfig::parse_args(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("guesthouse-vmm: {err}");
            return ExitCode::FAILURE;
        }
    };

    match outcome {
        CliParseOutcome::Version => {
            println!("guesthouse-vmm {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliParseOutcome::Help => {
            println!("guesthouse-vmm {}\n\n{CLI_USAGE}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliParseOutcome::ProbeKvm { json } => match guesthouse_vmm::probe::run_probe_cli(json) {
            Ok(report) => {
                print!("{report}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("guesthouse-vmm: --probe-kvm failed: {err}");
                ExitCode::FAILURE
            }
        },
        CliParseOutcome::NewTpmState(path) => {
            new_tpm_state(&path, guesthouse_vmm::BuiltinTpm2Backend::make_state(&path))
        }
        CliParseOutcome::NewFullTpmState(path) => {
            new_tpm_state(&path, guesthouse_vmm::make_full_tpm_state(&path))
        }
        CliParseOutcome::Run(cfg) => {
            #[cfg(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "linux", target_arch = "aarch64"),
                all(windows, target_arch = "x86_64")
            ))]
            {
                exit_code_for_outcome(guesthouse_vmm::Machine::run(*cfg))
            }
            #[cfg(all(target_os = "linux", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
            {
                let _ = cfg;
                exit_code_for_outcome(Err(
                    "Linux KVM machine execution is only supported on x86_64 and aarch64".into(),
                ))
            }
            #[cfg(not(any(
                all(target_os = "macos", target_arch = "aarch64"),
                target_os = "linux",
                all(windows, target_arch = "x86_64")
            )))]
            {
                let _ = cfg;
                exit_code_for_outcome(Err("unsupported host platform/architecture for guesthouse-vmm".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    const PANIC_CHILD_ENV: &str = "GUESTHOUSE_VMM_TEST_PANIC_ABORT";
    const RESTART_CHILD_ENV: &str = "GUESTHOUSE_VMM_TEST_RESTART";

    #[test]
    fn the_last_line_is_written_at_once_and_then_flushed() {
        #[derive(Default)]
        struct Log(Vec<Option<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.push(Some(bytes.to_vec()));
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.push(None);
                Ok(())
            }
        }
        let mut log = Log::default();
        say_last(&mut log, "the end");
        assert_eq!(log.0, [Some(b"the end\n".to_vec()), None]);
    }

    #[test]
    fn restart_child_ends_like_the_vmm() {
        if std::env::var_os(RESTART_CHILD_ENV).is_none() {
            return;
        }
        install_abort_panic_hook();
        #[cfg(unix)]
        guesthouse_vmm::os::ignore_sigpipe();
        guesthouse_vmm::os::write_stderr_line("guesthouse-vmm: a diagnostic of the teardown");
        assert_eq!(
            exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::Reset)),
            ExitCode::from(EXIT_RESTART)
        );
        std::process::exit(EXIT_RESTART.into());
    }

    fn restart_child() -> Command {
        let mut child = Command::new(std::env::current_exe().expect("locate current test executable"));
        child.args(["--exact", "tests::restart_child_ends_like_the_vmm", "--nocapture"]);
        child.env(RESTART_CHILD_ENV, "1");
        child
    }

    #[test]
    fn a_restart_is_the_last_line_of_the_log() {
        let output = restart_child().output().expect("spawn restart child process");
        assert_eq!(output.status.code(), Some(75));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.ends_with("a diagnostic of the teardown\nguesthouse-vmm: the guest restarts\n"),
            "{stderr}"
        );
    }

    /// The agent may be gone, and its end of the log with it — teardown diagnostics must not abort exit 75.
    #[cfg(unix)]
    #[test]
    fn a_restart_keeps_its_exit_status_when_nobody_reads_the_log() {
        let (read, write) = std::io::pipe().unwrap();
        drop(read);
        let status = restart_child().stderr(write).status().unwrap();
        assert_eq!(status.code(), Some(75), "{status:?}");
    }

    #[test]
    fn t_panic_1_fatal_exit_reason_returns_nonzero_exit_code() {
        assert_eq!(exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::Quit)), ExitCode::SUCCESS);
        assert_eq!(exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::PowerOff)), ExitCode::SUCCESS);
        for msg in ["vcpu panicked", "vCPU 0 triple fault (KVM_EXIT_SHUTDOWN)"] {
            assert_eq!(
                exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::Fatal(msg.into()))),
                ExitCode::FAILURE
            );
        }
        assert_eq!(exit_code_for_outcome(Err("startup error".into())), ExitCode::FAILURE);
    }

    #[test]
    fn a_guest_that_restarts_is_told_from_one_that_powers_off_by_the_exit_status() {
        let restart = exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::Reset));
        assert_eq!(restart, ExitCode::from(75));
        assert_ne!(restart, exit_code_for_outcome(Ok(guesthouse_vmm::ExitReason::PowerOff)));
        assert_ne!(restart, exit_code_for_outcome(Err("startup error".into())));
    }

    #[test]
    fn panic_hook_child_triggers_abort() {
        if std::env::var_os(PANIC_CHILD_ENV).is_none() {
            return;
        }
        install_abort_panic_hook();
        panic!("t-panic-1 intentional abort verification");
    }

    #[test]
    fn t_panic_1_panic_hook_aborts_process_with_sigabrt() {
        let exe = std::env::current_exe().expect("locate current test executable");
        let output = Command::new(exe)
            .args(["--exact", "tests::panic_hook_child_triggers_abort", "--nocapture"])
            .env(PANIC_CHILD_ENV, "1")
            .output()
            .expect("spawn panic hook child process");

        assert!(!output.status.success(), "child must terminate abnormally on panic");
        // Windows has no signals: there it is the exit code of a process that ends itself at once.
        #[cfg(windows)]
        assert_eq!(output.status.code(), Some(0xc000_0409_u32 as i32));
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&output.status),
            Some(libc::SIGABRT),
            "panic hook must abort process with SIGABRT, got status {:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("t-panic-1 intentional abort verification"),
            "expected panic message in stderr, got: {stderr}"
        );
    }
}
