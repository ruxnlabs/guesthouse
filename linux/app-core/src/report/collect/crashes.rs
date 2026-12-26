//! What systemd-coredump kept of a recent crash of Guesthouse's programs: the record and its stack
//! trace, as text. Never the core file, which holds the program's memory.

use super::Collection;
use super::command::output_of;
use crate::report::kind::ProblemKind;
use serde::Deserialize;
use std::path::Path;

const NAME: &str = "host/crashes.txt";
/// The app's own programs.
const OWN_PROGRAMS: [&str; 7] = [
    "guesthouse",
    "guesthouse-task",
    "guesthouse-daemon",
    "guesthouse-vm",
    "guesthouse-share",
    "guesthouse-check",
    "guesthouse-report",
];
/// What a crash report adds: the VM's programs, whose crashes are as often the system's as ours.
const VM_PROGRAMS: [&str; 8] = [
    "qemu-system-x86_64",
    "swtpm",
    "guesthouse-jail",
    crate::vmm_backend::NATIVE_VMM_BINARY,
    crate::vmm_backend::BUS_HELPER_BINARY,
    crate::vmm_backend::LEGACY_KOSM_HELPER_BINARY,
    crate::vmm_backend::VIRGL_WORKER_BINARY,
    crate::vmm_backend::NVFWD_WORKER_BINARY,
];
const RECENT: &str = "--since=-3d";
const LONGER: &str = "--since=-14d";
/// The newest few, as a crash that repeats has the same trace each time.
const MOST_CRASHES: usize = 3;
const SECONDS: u32 = 30;
/// Lines of a record that name this PC, its boot, where the core file is, or which of the user's
/// programs started the one that crashed, and nothing about the crash.
const PC_LINES: [&str; 6] =
    ["Machine ID:", "Boot ID:", "Hostname:", "Storage:", "Control Group:", "User Unit:"];

#[derive(Deserialize)]
struct Listed {
    pid: u32,
    exe: String,
}

pub fn collect(kind: ProblemKind, found: &mut Collection) {
    let every = kind.wants_every_crash();
    let since = if every { LONGER } else { RECENT };
    let listing = match output_of("coredumpctl", &["--no-pager", "--json=short", "list", since], SECONDS) {
        Ok(listing) => listing,
        // It says there's nothing by failing.
        Err(reason) if reason.contains("No coredumps found") => {
            found.notes.push("systemd-coredump has no recent crash of Guesthouse's programs.".to_owned());
            return;
        }
        Err(reason) => {
            found.miss(
                NAME,
                &format!("the system's crash records could not be read: {reason}"),
                Some("coredumpctl list"),
            );
            return;
        }
    };
    let listed: Vec<Listed> = serde_json::from_str(&listing).unwrap_or_default();
    let crashes: Vec<&Listed> = listed.iter().filter(|crash| is_our_crash(&crash.exe, every)).collect();
    if crashes.is_empty() {
        found.notes.push("systemd-coredump has no recent crash of Guesthouse's programs.".to_owned());
        return;
    }
    let mut text = String::new();
    for crash in crashes.iter().rev().take(MOST_CRASHES) {
        let pid = crash.pid.to_string();
        match output_of("coredumpctl", &["--no-pager", "info", &pid], SECONDS) {
            Ok(record) => text.push_str(&without_pc_lines(&record)),
            Err(reason) => {
                text.push_str(&format!("The record of process {pid} could not be read: {reason}\n"))
            }
        }
        text.push('\n');
    }
    found.add(NAME, text);
}

fn is_our_crash(exe: &str, every: bool) -> bool {
    let program = Path::new(exe).file_name().and_then(|name| name.to_str()).unwrap_or_default();
    OWN_PROGRAMS.contains(&program) || (every && VM_PROGRAMS.contains(&program))
}

fn without_pc_lines(record: &str) -> String {
    let wanted = |line: &&str| !PC_LINES.iter().any(|start| line.trim_start().starts_with(start));
    record.lines().filter(wanted).map(|line| format!("{line}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_keeps_the_crash_and_not_the_pcs_ids() {
        let record = "           PID: 4242 (guesthouse)\n\
                      \x20Control Group: /user.slice/user-1000.slice/app-org.example.Terminal-77.scope\n\
                      \x20    User Unit: app-org.example.Terminal-77.scope\n\
                      \x20      Boot ID: 981906ea9dfc43e7ade3e79a95c6d2d9\n\
                      \x20   Machine ID: b0160524751c40ef9abb4386a64016fd\n\
                      \x20     Hostname: marrowbox\n\
                      \x20      Storage: /var/lib/systemd/coredump/core.guesthouse.1000.981906ea.zst (present)\n\
                      \x20      Message: Process 4242 (guesthouse) of user 1000 dumped core.\n\
                      \x20               #0  0x00007f1b07caf22b pthread_kill (libc.so.6 + 0xaf22b)\n";
        let kept = without_pc_lines(record);
        for gone in ["981906ea", "b0160524", "marrowbox", "coredump/core", "example.Terminal"] {
            assert!(!kept.contains(gone), "{gone} is still in:\n{kept}");
        }
        assert!(kept.contains("PID: 4242") && kept.contains("pthread_kill"));
    }

    #[test]
    fn crash_reports_include_native_vmm_and_its_helpers() {
        for exe in [
            "/usr/lib/guesthouse/guesthouse-vmm",
            "/usr/lib/guesthouse/guesthouse-bus-helper",
            "/usr/lib/guesthouse/guesthouse-kosm-helper",
            "/usr/lib/guesthouse/guesthouse-virgl-worker",
            "/usr/lib/guesthouse/guesthouse-nvfwd-worker",
        ] {
            assert!(is_our_crash(exe, true), "crash report must include {exe}");
            assert!(!is_our_crash(exe, false), "non-crash report leaves out VM programs: {exe}");
        }
        assert!(is_our_crash("/usr/bin/guesthouse", false));
        assert!(!is_our_crash("/usr/bin/firefox", true));
    }
}
