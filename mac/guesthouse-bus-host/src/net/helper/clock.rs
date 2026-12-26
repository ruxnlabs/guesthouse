// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Session control stays off the guest-writable rings.

use super::*;

impl ActiveNetSession {
    fn wake_engine(&self) {
        if let Some(ref dbs) = self.engine_doorbells
            && let Some(Some(db0)) = dbs.first()
        {
            db0.kick();
        }
    }
}

impl HelperLoop {
    pub(super) fn set_clock(&self, flags: u8) -> bool {
        let Some(sess) = &self.active else { return false };
        let Some(paused) = &sess.paused else { return false };
        if !sess.hello_done || flags > 1 {
            return false;
        }
        paused.store(flags != 0, Ordering::Release);
        sess.wake_engine();
        true
    }

    pub(super) fn handle_reset(&mut self, seq: u64) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        let sock_fd = sess.sock.as_raw_fd();
        if !sess.hello_done {
            let _ = send_frame_timeout(
                sock_fd,
                &NetHelperRep::err(NET_REQ_RESET, seq, libc::EINVAL).to_bytes(),
                &[],
                REPLY_TIMEOUT,
            );
            return false;
        }
        if let Some(ref flag) = sess.reset_flag {
            flag.store(true, Ordering::Release);
        }
        sess.wake_engine();
        self.shared.reset_count.fetch_add(1, Ordering::AcqRel);
        send_frame_timeout(sock_fd, &NetHelperRep::ok(NET_REQ_RESET, seq, 0).to_bytes(), &[], REPLY_TIMEOUT)
            .is_ok()
    }

    pub(super) fn handle_ping(&mut self, seq: u64) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        let sock_fd = sess.sock.as_raw_fd();
        let aux = u64::from(sess.hello_done);
        send_frame_timeout(sock_fd, &NetHelperRep::ok(NET_REQ_PING, seq, aux).to_bytes(), &[], REPLY_TIMEOUT)
            .is_ok()
    }
}
