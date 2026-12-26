// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Serves this worker's own DRM `fdinfo` entries to same-UID peers over a pre-bound Unix socket.
//! The worker stays non-dumpable (`PR_SET_DUMPABLE=0`), so external readers cannot open
//! `/proc/<pid>/fdinfo`, while Landlock grants read access only to this process's own `fdinfo`.

use crate::jail::verify_peer;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_ENTRY_BYTES: u64 = 16 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// Cap how many stats peers are served per poll wakeup so a caller cannot starve GPU commands.
const MAX_ACCEPTS_PER_WAKE: usize = 8;

pub(crate) struct StatsListener {
    listener: UnixListener,
    retry_at: Option<Instant>,
    fdinfo_dir: Option<PathBuf>,
    /// Keeps the folder the jail's rule is for. The kernel could drop it when memory is short, and make
    /// another that the rule doesn't hold for.
    _kept: Option<File>,
}

impl StatsListener {
    /// Before the jail is entered.
    pub fn new(listener: UnixListener, fdinfo_dir: Option<PathBuf>) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let kept = fdinfo_dir.as_deref().map(File::open).transpose()?;
        Ok(Self { listener, retry_at: None, fdinfo_dir, _kept: kept })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Returns the descriptor to watch (or `-1` while temporarily backed off after `EMFILE`/`ENFILE`)
    /// along with any active backoff deadline.
    pub fn poll_fd(&mut self, now: Instant) -> (RawFd, Option<Instant>) {
        if let Some(deadline) = self.retry_at {
            if now < deadline {
                return (-1, Some(deadline));
            }
            self.retry_at = None;
        }
        (self.as_raw_fd(), None)
    }

    /// Wait until either the VMM stream is readable or a stats client connects (serving stats
    /// inline without waking the command path).
    pub fn wait(&mut self, stream: &UnixStream) -> io::Result<bool> {
        let (stats_fd, stats_retry) = self.poll_fd(Instant::now());
        let mut fds = [
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stats_fd, events: libc::POLLIN, revents: 0 },
        ];
        let deadlines = [stats_retry];
        loop {
            let now = Instant::now();
            if stats_retry.is_some_and(|deadline| now >= deadline) {
                break;
            }
            let timeout = crate::poll_timeout_ms(&deadlines, now);
            // SAFETY: both descriptors remain live for the duration of poll.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } >= 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
        if fds[1].revents != 0 {
            self.serve_pending();
        }
        Ok(fds[0].revents != 0)
    }

    pub fn serve_pending(&mut self) {
        for _ in 0..MAX_ACCEPTS_PER_WAKE {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    if verify_peer(stream.as_fd()).is_ok() {
                        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
                        let payload = self.fdinfo_dir.as_deref().map(collect_drm_fdinfo).unwrap_or_default();
                        let _ = stream.write_all(&payload);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if crate::is_accept_retryable_now(&e) => continue,
                Err(_) => {
                    self.retry_at = Some(Instant::now() + crate::ACCEPT_BACKOFF);
                    break;
                }
            }
        }
    }
}

fn is_drm_fdinfo(text: &str) -> bool {
    text.contains("drm-driver:") && text.contains("drm-client-id:")
}

pub(crate) fn collect_drm_fdinfo(dir: &Path) -> Vec<u8> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    let mut buf = Vec::new();
    for entry in entries.flatten() {
        let Ok(file) = File::open(entry.path()) else { continue };
        buf.clear();
        if file.take(MAX_ENTRY_BYTES).read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        if !is_drm_fdinfo(&text) {
            continue;
        }
        let trimmed = text.trim();
        let extra = usize::from(!out.is_empty()) * 2 + trimmed.len();
        if out.len().saturating_add(extra) > MAX_SNAPSHOT_BYTES {
            break;
        }
        if !out.is_empty() {
            out.extend_from_slice(b"\n\n");
        }
        out.extend_from_slice(trimmed.as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_only_drm_clients_and_caps_total_size() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("3"), "pos:\t0\nflags:\t02\n").unwrap();
        let drm_a = "drm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-engine-gfx:\t100 ns\n";
        let drm_b = "drm-driver:\txe\ndrm-client-id:\t9\ndrm-cycles-rcs:\t50\n";
        fs::write(dir.path().join("4"), drm_a).unwrap();
        fs::write(dir.path().join("5"), drm_b).unwrap();

        let collected = String::from_utf8(collect_drm_fdinfo(dir.path())).unwrap();
        let blocks: Vec<&str> = collected.split("\n\n").collect();
        assert_eq!(blocks.len(), 2, "{collected}");
        assert!(collected.contains("drm-client-id:\t7") && collected.contains("drm-client-id:\t9"));
        assert!(!collected.contains("pos:\t0"));

        // Flood with many DRM entries and confirm output stays within MAX_SNAPSHOT_BYTES.
        let big_entry = format!("drm-driver:\tamdgpu\ndrm-client-id:\t1\n{}", "x".repeat(4000));
        for i in 10..40 {
            fs::write(dir.path().join(i.to_string()), &big_entry).unwrap();
        }
        assert!(collect_drm_fdinfo(dir.path()).len() <= MAX_SNAPSHOT_BYTES);
    }
}
