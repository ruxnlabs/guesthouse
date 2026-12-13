// SPDX-License-Identifier: GPL-2.0-or-later
//! Locates, spawns, and tracks standalone `Guesthouse.app/Contents/Helpers/guesthouse-screen`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use guesthouse_core::tools;

/// Tracks spawned `guesthouse-screen` helper processes keyed by machine ID.
#[derive(Default)]
pub struct ScreenManager {
    children: HashMap<String, Child>,
}

impl ScreenManager {
    pub(super) fn has_children(&self) -> bool {
        !self.children.is_empty()
    }

    /// Returns true if a previously launched viewer child for `machine_id` is still alive.
    pub fn is_open(&mut self, machine_id: &str) -> bool {
        let alive = match self.children.get_mut(machine_id) {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        };
        if !alive {
            self.children.remove(machine_id);
        }
        alive
    }

    /// Launches `guesthouse-screen --machine <machine_id>` or brings an already-open viewer forward.
    pub fn open(
        &mut self,
        machine_id: &str,
        support_dir: &Path,
        force_socket: bool,
        shell: &dyn crate::shell::Shell,
    ) -> Result<(), String> {
        if self.is_open(machine_id) {
            if let Some(pid) = self.children.get(machine_id).map(Child::id) {
                let _ = shell.activate_pid(pid);
            }
            return Ok(());
        }
        let bin = locate_screen_binary().ok_or_else(|| {
            "guesthouse-screen helper binary not found (checked beside app and GUESTHOUSE_SCREEN_BIN)"
                .to_string()
        })?;

        let mut cmd = Command::new(&bin);
        cmd.args(["--machine", machine_id])
            .env("GUESTHOUSE_SUPPORT_DIR", support_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if force_socket {
            cmd.env("GUESTHOUSE_AGENT", "socket");
        }
        let child =
            cmd.spawn().map_err(|e| format!("failed to start guesthouse-screen ({}): {e}", bin.display()))?;
        self.children.insert(machine_id.to_string(), child);
        Ok(())
    }

    /// Prunes exited `guesthouse-screen` children and returns whether any tracked state changed.
    pub fn reap(&mut self) -> bool {
        let mut exited = Vec::new();
        for (id, child) in &mut self.children {
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                exited.push(id.clone());
            }
        }
        if exited.is_empty() {
            return false;
        }
        for id in exited {
            self.children.remove(&id);
        }
        true
    }
}

/// Locates `guesthouse-screen` checking `GUESTHOUSE_SCREEN_BIN`, `<bundle>/Contents/Helpers/`, and sibling build dirs.
pub fn locate_screen_binary() -> Option<PathBuf> {
    if let Some(env) = std::env::var_os("GUESTHOUSE_SCREEN_BIN") {
        let p = PathBuf::from(env);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(helpers) = tools::helpers_beside(&exe) {
            let in_helpers = helpers.join("guesthouse-screen");
            if in_helpers.is_file() {
                return Some(in_helpers);
            }
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("guesthouse-screen");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let app_helper = PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers/guesthouse-screen");
    app_helper.is_file().then_some(app_helper)
}
