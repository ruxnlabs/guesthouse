// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared `EMFILE`/`ENFILE` accept backoff for level-triggered Unix pollers (`epoll`/`kqueue`).

use std::io::{self, ErrorKind};
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use crate::os::EventPoller;

/// How long to disarm a Unix listener after a transient `accept(2)` resource error (`EMFILE`/`ENFILE`).
pub(crate) const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

#[inline]
pub(crate) fn is_accept_retryable_now(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset)
}

#[inline]
pub(crate) fn combine_timeouts(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Disarms a Unix listener in [`EventPoller`] briefly when `accept(2)` fails due to descriptor
/// exhaustion, preventing a 100% CPU busy-spin while a peer waits in the listen backlog.
pub(crate) struct AcceptBackoff {
    watching: bool,
    retry_at: Option<Instant>,
}

impl AcceptBackoff {
    pub(crate) const fn new(watching: bool) -> Self {
        Self { watching, retry_at: None }
    }

    pub(crate) fn arm(&mut self, poller: &EventPoller, fd: RawFd) {
        if self.watching {
            let _ = poller.deregister(fd);
            self.watching = false;
        }
        self.retry_at = Some(Instant::now() + ACCEPT_BACKOFF);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pause(&mut self, poller: &EventPoller, fd: RawFd) {
        self.retry_at = None;
        if self.watching {
            let _ = poller.deregister(fd);
            self.watching = false;
        }
    }

    pub(crate) fn sync_timeout(
        &mut self,
        poller: &EventPoller,
        fd: RawFd,
        token: u64,
        want_listen: bool,
        other: Option<Duration>,
    ) -> Option<Duration> {
        if !want_listen {
            return other;
        }
        if let Some(deadline) = self.retry_at {
            let now = Instant::now();
            if now >= deadline {
                self.retry_at = None;
                if !self.watching {
                    if poller.register(fd, token, true, false).is_ok() {
                        self.watching = true;
                    } else {
                        self.retry_at = Some(now + ACCEPT_BACKOFF);
                        return combine_timeouts(other, Some(ACCEPT_BACKOFF));
                    }
                }
            } else {
                let rem = deadline.saturating_duration_since(now).max(Duration::from_millis(1));
                return combine_timeouts(other, Some(rem));
            }
        } else if !self.watching {
            if poller.register(fd, token, true, false).is_ok() {
                self.watching = true;
            } else {
                self.retry_at = Some(Instant::now() + ACCEPT_BACKOFF);
                return combine_timeouts(other, Some(ACCEPT_BACKOFF));
            }
        }
        other
    }
}
