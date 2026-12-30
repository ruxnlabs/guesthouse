// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Offloaded control-plane operations worker (`vmm-control-op`).
//!
//! Blocking barrier, removable-media and picture RPCs (`stop`, `cont`, `disc_change`, `disc_eject`,
//! `screendump`) run on this dedicated worker thread so the main [`crate::os::EventPoller`] loop keeps serving
//! `status` and `quit` without stalling even during slow vCPU barriers or bounded disc swaps.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use serde_json::Value;

use super::MAX_CLIENTS;
use super::ops::dispatch_rpc_with_fd;
use crate::os::{OwnedObject, RawObject};
use crate::traits::VmControlTarget;

pub(super) struct OpRequest {
    pub(super) client_id: u64,
    pub(super) fd: RawObject,
    pub(super) req: Value,
    pub(super) attached_fd: Option<OwnedObject>,
}

/// The control loop's end of the worker.
pub(super) struct OpSender {
    requests: mpsc::SyncSender<OpRequest>,
    #[cfg(target_os = "linux")]
    disk_errors: Option<crate::storage::write_errors::DiskErrors>,
    #[cfg(target_os = "linux")]
    _disk_watch: Option<crate::storage::write_errors::Watch>,
    /// The worker is at a `stop` of a guest that ran.
    stopping: Arc<AtomicBool>,
}

impl OpSender {
    pub(super) fn try_send(&self, request: OpRequest) -> Result<(), mpsc::TrySendError<OpRequest>> {
        self.requests.try_send(request)
    }

    /// Answers what isn't for the worker. While a `stop` waits for the disks the guest stands, and what it wrote
    /// isn't on them. Whoever gave up on the answer and asks for the status then is told neither: held, they
    /// would copy the disks, and running, nobody would let the guest go on.
    pub(super) fn answer(
        &self,
        req: &Value,
        attached_fd: Option<OwnedObject>,
        target: &dyn VmControlTarget,
    ) -> (Value, bool) {
        #[cfg(target_os = "linux")]
        if matches!(req["op"].as_str(), Some("reset" | "powerdown"))
            && let Some(space) = self.disk_errors.as_ref().and_then(|e| e.space.as_ref())
            && let Some(why) = space.held_message()
        {
            return (serde_json::json!({"ok": false, "error": why}), false);
        }
        let (mut reply, quit) = dispatch_rpc_with_fd(req, attached_fd, target);
        if req["op"] == "status" && reply["paused"] == true && self.stopping.load(Ordering::Acquire) {
            (reply["running"], reply["paused"]) = (Value::Null, Value::Null);
        }
        #[cfg(target_os = "linux")]
        if req["op"] == "status"
            && reply["ok"] == true
            && let Some(errors) = &self.disk_errors
        {
            if let Some(space) = &errors.space {
                if let Some(reason) = space.reason() {
                    reply["pause_reason"] = reason;
                }
                if let Some(warning) = space.flush_warning() {
                    reply["disk_flush_error"] = warning.into();
                }
            }
            let failed = errors.snapshot();
            if !failed.is_empty() {
                reply["disk_errors"] = serde_json::json!(failed);
            }
        }
        (reply, quit)
    }
}

pub(super) struct PendingReply {
    pub(super) client_id: u64,
    pub(super) fd: RawObject,
    pub(super) bytes: Vec<u8>,
}

/// Returns `true` for RPCs offloaded onto `vmm-control-op` so they never block the event loop.
pub(super) fn is_offloaded_op(req: &Value) -> bool {
    matches!(
        req["op"].as_str(),
        Some(
            "stop"
                | "cont"
                | "disc_change"
                | "disc_eject"
                | "screendump"
                | "usb_list"
                | "usb_attach"
                | "usb_detach"
        )
    )
}

#[cfg(test)]
use serde_json::json;

#[test]
fn usb_operations_run_off_the_poll_loop() {
    for op in ["usb_list", "usb_attach", "usb_detach"] {
        assert!(is_offloaded_op(&json!({"op": op})));
    }
}

/// Spawn the bounded `vmm-control-op` worker thread for offloaded control RPCs.
pub(super) fn spawn_op_worker(
    target: Arc<dyn VmControlTarget>,
    stop: Arc<AtomicBool>,
    pending_replies: Arc<Mutex<Vec<PendingReply>>>,
    #[cfg(target_os = "linux")] disk_errors: Option<crate::storage::write_errors::DiskErrors>,
    wake: impl Fn() + Send + 'static,
) -> io::Result<(OpSender, JoinHandle<()>)> {
    let (requests, op_rx) = mpsc::sync_channel::<OpRequest>(MAX_CLIENTS);
    let stopping = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let space = disk_errors.as_ref().and_then(|e| e.space.clone());
    let op_tx = OpSender {
        requests,
        stopping: Arc::clone(&stopping),
        #[cfg(target_os = "linux")]
        _disk_watch: disk_errors.as_ref().map(|e| e.start(target.clone())).transpose()?.flatten(),
        #[cfg(target_os = "linux")]
        disk_errors,
    };
    let handle = thread::Builder::new().name("vmm-control-op".into()).spawn(move || {
        while let Ok(item) = op_rx.recv() {
            if stop.load(Ordering::Acquire) {
                break;
            }
            stopping.store(item.req["op"] == "stop" && !target.status().paused, Ordering::Release);
            let dispatch = || dispatch_rpc_with_fd(&item.req, item.attached_fd, target.as_ref()).0;
            #[cfg(target_os = "linux")]
            let reply = if item.req["op"] == "cont"
                && let Some(space) = &space
            {
                space
                    .continue_with(item.req["automatic"] == true, || target.stop(), dispatch)
                    .unwrap_or_else(|why| serde_json::json!({"ok": false, "error": why}))
            } else {
                dispatch()
            };
            #[cfg(not(target_os = "linux"))]
            let reply = dispatch();
            stopping.store(false, Ordering::Release);
            let mut bytes = reply.to_string().into_bytes();
            bytes.push(b'\n');
            pending_replies.lock().unwrap_or_else(|e| e.into_inner()).push(PendingReply {
                client_id: item.client_id,
                fd: item.fd,
                bytes,
            });
            wake();
        }
    })?;
    Ok((op_tx, handle))
}
