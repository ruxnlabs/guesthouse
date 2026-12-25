// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! GameController (`GCController`) passthrough bridge forwarding up to 4 gamepads into `guesthouse-vmm`.

use crate::ffi::{
    GHGamepadBridgeHandle, GHGamepadState, gh_screen_gamepad_set_active, gh_screen_gamepad_start,
    gh_screen_gamepad_stop,
};
use guesthouse_core::gamepad::{GamepadLink, GamepadState};
use libc::c_void;
use std::path::Path;
use std::sync::Mutex;

unsafe extern "C" fn cb_gamepad_state(ctx: *mut c_void, raw: *const GHGamepadState) {
    if ctx.is_null() || raw.is_null() {
        return;
    }
    // SAFETY: `ctx` is a valid `GamepadLink` reference outliving `gh_screen_gamepad_stop`.
    let link = unsafe { &*(ctx as *const GamepadLink) };
    let s = unsafe { *raw };
    link.send(GamepadState {
        pad: s.pad,
        connected: s.connected,
        buttons: s.buttons,
        lt: s.lt,
        rt: s.rt,
        lx: s.lx,
        ly: s.ly,
        rx: s.rx,
        ry: s.ry,
    });
}

/// Owns the `GCController` Objective-C bridge and background `vmm.sock` gamepad sender.
pub struct GamepadPassthrough {
    handle: Mutex<*mut GHGamepadBridgeHandle>,
    link: Box<GamepadLink>,
}

// SAFETY: Objective-C handle methods synchronize internally on a dedicated serial GCD queue;
// `stop()` runs before `link` is dropped.
unsafe impl Send for GamepadPassthrough {}
unsafe impl Sync for GamepadPassthrough {}

impl GamepadPassthrough {
    pub fn start(qmp_path: Option<&str>) -> Option<Self> {
        let link = Box::new(GamepadLink::open(Path::new(qmp_path?))?);
        let ctx = (&*link as *const GamepadLink) as *mut c_void;
        let handle = unsafe { gh_screen_gamepad_start(Some(cb_gamepad_state), ctx) };
        if handle.is_null() {
            return None;
        }
        Some(Self { handle: Mutex::new(handle), link })
    }

    pub fn set_active(&self, active: bool) {
        let guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.is_null() {
            unsafe { gh_screen_gamepad_set_active(*guard, active) };
        }
    }

    pub fn stop(&self) {
        let ptr = {
            let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, std::ptr::null_mut())
        };
        if !ptr.is_null() {
            // `gh_screen_gamepad_stop` synchronously drains the GCD queue so `cb_gamepad_state`
            // can never access `self.link` after this returns.
            unsafe { gh_screen_gamepad_stop(ptr) };
        }
    }
}

impl Drop for GamepadPassthrough {
    fn drop(&mut self) {
        self.stop();
        let _ = &self.link;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_gamepad_quantization_and_coalescer_self_test() {
        assert_eq!(unsafe { crate::ffi::gh_screen_test_gamepad() }, 0);
    }
}
