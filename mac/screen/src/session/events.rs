// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Agent lifecycle event receiver for `ScreenSession`.

use super::{ScreenSession, apps};
use crate::agent_link::AgentEvents;
use crate::ffi::{cstr, gh_screen_app_terminate, gh_screen_ui_alert};
use crate::status::{MachineStatus, ShareStatus};
use std::collections::HashMap;
use std::sync::Weak;
use std::sync::atomic::Ordering;

pub(super) struct SessionAgentEvents {
    pub(super) weak: Weak<ScreenSession>,
}

impl AgentEvents for SessionAgentEvents {
    fn on_list_applied(
        &self,
        statuses: HashMap<String, MachineStatus>,
        shares: HashMap<String, ShareStatus>,
    ) {
        let Some(s) = self.weak.upgrade() else { return };
        let st = statuses.get(&s.machine.id).cloned().unwrap_or_else(MachineStatus::off);
        if st.is_alive() {
            s.was_alive.store(true, Ordering::Relaxed);
        }
        *s.status.lock().unwrap() = st;
        *s.share.lock().unwrap() = shares.get(&s.machine.id).cloned().unwrap_or_default();
        apps::notify_connected(&s);
        s.refresh_ui();
    }

    fn on_state_changed(&self, machine: String, status: MachineStatus) {
        let Some(s) = self.weak.upgrade() else { return };
        if machine != s.machine.id {
            return;
        }
        if status.is_alive() {
            s.was_alive.store(true, Ordering::Relaxed);
        } else if status.closes_window(s.was_alive.load(Ordering::Relaxed)) {
            unsafe { gh_screen_app_terminate() };
        }
        let before = std::mem::replace(&mut *s.status.lock().unwrap(), status.clone());
        apps::notify_state();
        if let Some(why) = status.held_up(&before) {
            unsafe { gh_screen_ui_alert(s.ui, cstr("May Not Shut Down").as_ptr(), cstr(why).as_ptr()) };
        }
        s.refresh_ui();
    }

    fn on_share_changed(&self, machine: String, share: ShareStatus) {
        let Some(s) = self.weak.upgrade() else { return };
        if machine != s.machine.id {
            return;
        }
        *s.share.lock().unwrap() = share;
        s.refresh_ui();
    }

    fn on_disconnected(&self) {
        if let Some(s) = self.weak.upgrade() {
            s.refresh_ui();
        }
    }
}
