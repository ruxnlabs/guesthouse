// SPDX-License-Identifier: GPL-2.0-or-later
//! Single-instance Unix domain socket coordinator for second-launch handoff.

use std::io::{BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;

use guesthouse_basics::capped_line::read_capped_line;

use crate::args::SecondLaunchAsk;

/// Guard holding the listening instance socket until the app exits.
pub struct InstanceGuard {
    socket_path: PathBuf,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl SecondLaunchAsk {
    fn encode(&self) -> String {
        match self {
            Self::Focus => "focus".to_string(),
            Self::Start(id) => format!("start:{id}"),
            Self::ShutDown(id) => format!("shut_down:{id}"),
            Self::ForceOff(id) => format!("force_off:{id}"),
            Self::Screen(id) => format!("screen:{id}"),
            Self::Import(path) => format!("import:{}", path.display()),
        }
    }

    /// Parses one encoded single-instance message line.
    pub fn decode(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if trimmed == "focus" {
            return Some(Self::Focus);
        }
        if let Some(rest) = trimmed.strip_prefix("start:") {
            return (!rest.is_empty()).then(|| Self::Start(rest.to_string()));
        }
        if let Some(rest) = trimmed.strip_prefix("shut_down:") {
            return (!rest.is_empty()).then(|| Self::ShutDown(rest.to_string()));
        }
        if let Some(rest) = trimmed.strip_prefix("force_off:") {
            return (!rest.is_empty()).then(|| Self::ForceOff(rest.to_string()));
        }
        if let Some(rest) = trimmed.strip_prefix("screen:") {
            return (!rest.is_empty()).then(|| Self::Screen(rest.to_string()));
        }
        if let Some(rest) = trimmed.strip_prefix("import:") {
            return (!rest.is_empty()).then(|| Self::Import(PathBuf::from(rest)));
        }
        None
    }
}

/// Returns the socket path `<support_dir>/Run/app.sock`.
pub fn socket_path(support_dir: &Path) -> PathBuf {
    support_dir.join("Run").join("app.sock")
}

/// Attempts to forward an ask to an already-running primary instance.
/// Returns `Ok(true)` if delivered to a live instance, `Ok(false)` if none is listening.
pub fn try_forward(support_dir: &Path, ask: &SecondLaunchAsk) -> Result<bool, String> {
    let sock = socket_path(support_dir);
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return Ok(false);
    };
    let line = format!("{}\n", ask.encode());
    stream.write_all(line.as_bytes()).map_err(|e| format!("failed to contact running instance: {e}"))?;
    let _ = stream.flush();
    Ok(true)
}

/// Claims the single-instance socket and spawns a reader thread forwarding asks to `tx`.
pub fn claim(support_dir: &Path, tx: Sender<SecondLaunchAsk>) -> Result<InstanceGuard, String> {
    let sock = socket_path(support_dir);
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create Run directory failed: {e}"))?;
    }
    if sock.exists() {
        if UnixStream::connect(&sock).is_ok() {
            return Err("another Guesthouse instance is already listening".to_string());
        }
        let _ = std::fs::remove_file(&sock);
    }
    let listener =
        UnixListener::bind(&sock).map_err(|e| format!("bind single-instance socket failed: {e}"))?;
    thread::Builder::new()
        .name("instance-listener".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut reader = BufReader::new(conn);
                if let Ok(Some(line)) = read_capped_line(&mut reader, 64 * 1024)
                    && let Some(ask) = SecondLaunchAsk::decode(&line)
                {
                    let _ = tx.send(ask);
                }
            }
        })
        .map_err(|e| format!("spawn instance listener failed: {e}"))?;
    Ok(InstanceGuard { socket_path: sock })
}
