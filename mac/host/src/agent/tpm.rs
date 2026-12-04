// SPDX-License-Identifier: GPL-2.0-or-later
//! Manages the per-VM `swtpm` TPM 2.0 emulator subprocess alongside QEMU.

use super::Agent;
use crate::launch::Launch;
use crate::process::{self, Pid};
use crate::security;
use std::fs::{self, File};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const SOCKET_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

impl Agent {
    /// Starts `swtpm` when `launch.tpm_state` / `launch.tpm_socket` are configured.
    pub(super) fn start_tpm(&self, launch: &Launch) -> Result<(), String> {
        let (Some(state_dir), Some(socket)) = (&launch.tpm_state, &launch.tpm_socket) else {
            return Ok(());
        };
        let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
        let swtpm = security::find_swtpm(exe.as_deref(), self.shared.config.signed).ok_or_else(|| {
            "This machine has vTPM 2.0 enabled, but swtpm was not found (install with: brew install swtpm)."
                .to_owned()
        })?;
        fs::create_dir_all(state_dir)
            .map_err(|e| format!("Cannot create TPM state folder {}: {e}", state_dir.display()))?;
        let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));

        let run_dir = &launch.run_dir;
        let pid_file = run_dir.join(security::TPM_PID_FILE);
        let log_path = run_dir.join(security::TPM_LOG_FILE);
        for stale in [socket, &pid_file, &log_path] {
            let _ = fs::remove_file(stale);
        }

        let log = File::create(&log_path)
            .map_err(|e| format!("Cannot create {}: {e}", log_path.display()))?;
        let mut child = Command::new(&swtpm)
            .args(security::swtpm_args(state_dir, socket, &log_path))
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .spawn()
            .map_err(|e| format!("Cannot start swtpm ({}): {e}", swtpm.display()))?;

        let pid = process::identify(child.id() as i32)
            .unwrap_or(Pid { pid: child.id() as i32, started: "0.000000".into() });
        let _ = process::write_file(&pid_file, &pid);

        let deadline = Instant::now() + SOCKET_WAIT;
        while Instant::now() < deadline {
            if fs::symlink_metadata(socket)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false)
            {
                // Reap swtpm in the background once QEMU exits and --terminate closes it.
                thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            if let Ok(Some(status)) = child.try_wait() {
                let tail = fs::read_to_string(&log_path).unwrap_or_default();
                let line = tail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                let _ = fs::remove_file(&pid_file);
                return Err(if line.is_empty() {
                    format!("swtpm exited early ({status}).")
                } else {
                    format!("swtpm failed to start: {line}")
                });
            }
            thread::sleep(POLL);
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&pid_file);
        Err("swtpm did not open its control socket in time.".to_owned())
    }

    /// Stops any `swtpm` process recorded in `run_dir`.
    pub(super) fn stop_tpm(&self, run_dir: &Path) {
        let pid_file = run_dir.join(security::TPM_PID_FILE);
        if let Some(pid) = process::read_file(&pid_file)
            && process::is_running(&pid)
        {
            let _ = process::terminate(&pid);
        }
        let _ = fs::remove_file(&pid_file);
        let _ = fs::remove_file(run_dir.join(security::TPM_SOCKET));
    }
}
