//! Recursive directory copy (`cp -r`) to and from a guest over `agent.sock` v2.
//!
//! Single-file copy stays untouched in [`super::copy`]. Recursive copy always negotiates
//! [`FEATURE_CP_DIR`](guesthouse_guest_exec::v2::FEATURE_CP_DIR) via a client `HELLO` on stream 0
//! before sending `OPEN`, streams an uncompressed PAX tar archive over `DATA`/`CREDIT`, enforces
//! bounded files and bytes, refuses symlinks/special files/unsafe paths/overwrites, and cleans up
//! staging directories on abort or error.

use crate::guest_exec::clock::CopyWait;
use crate::guest_exec::connect::{
    AGENT_BACK_WITHIN, GuestConnector, GuestStream, Patience, WireMode, ask_until_there,
};
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_dir_fs::{
    AnchoredDirSink, DirPackReader, OpenedLocalDir, SharedDirState, new_shared_dir_state,
    open_local_source_dir, reopen_dir_handle, reset_dir_state, resolve_local_dst_dir, resolve_remote_dst_dir,
};
use crate::guest_exec::copy_fs::{AnchoredDir, cp_cancelled_before_start, cp_failed, merge_cleanup_warning};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource};
use crate::guest_exec::copy_mcp::in_time;
use crate::guest_exec::promise::{NO_CP_DIR_V1, ask_broker_cp_dir};
use crate::guest_exec::v2_client::{encode_open_for_mode, run_cp_get_dir_v2, run_cp_put_dir_v2};
use guesthouse_guest_exec::pax::PaxLimits;
use guesthouse_guest_exec::{CpOpen, CpPutOpen, CpResult, ExecError, OpenKind};
use std::sync::atomic::Ordering;
use std::time::Instant;

/// Copies a directory from the guest (`remote_src`) to the host (`local_dst`) over `agent.sock` v2.
pub fn run_cp_get_dir(
    connector: &dyn GuestConnector,
    remote_src: &str,
    local_dst: &str,
    options: &CpOptions,
) -> CpResult {
    if remote_src.is_empty() {
        return cp_failed(ExecError::StartFailed, "The remote source path cannot be empty.");
    }
    if options.cancel.load(Ordering::Acquire) {
        return cp_cancelled_before_start();
    }
    let (parent, final_name) = match resolve_local_dst_dir(remote_src, local_dst, connector.path_style()) {
        Ok(target) => target,
        Err(message) => return cp_failed(ExecError::StartFailed, message),
    };
    let state = new_shared_dir_state();
    run_cp_get_dir_anchored(connector, remote_src, parent, final_name, PaxLimits::default(), state, options)
}

pub(crate) fn run_cp_get_dir_anchored(
    connector: &dyn GuestConnector,
    remote_src: &str,
    parent: AnchoredDir,
    final_name: String,
    limits: PaxLimits,
    state: SharedDirState,
    options: &CpOptions,
) -> CpResult {
    if remote_src.is_empty() {
        return cp_failed(ExecError::StartFailed, "The remote source path cannot be empty.");
    }
    if options.cancel.load(Ordering::Acquire) {
        return cp_cancelled_before_start();
    }
    let get = OpenKind::CpGet(CpOpen { path: remote_src.to_owned(), recursive: true });
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    let patience = Patience::of(options.wait, AGENT_BACK_WITHIN);
    ask_until_there(connector, &options.cancel, patience, || {
        reset_dir_state(&state);
        let sink = AnchoredDirSink::new(parent.clone(), final_name.clone(), limits, state.clone());
        let mut async_sink = match AsyncCpSink::from_sink(sink, options.cancel.clone(), options.timing.look) {
            Ok(sink) => sink,
            Err(result) => return result,
        };
        let result = try_dir_copy(connector, &get, options, wait_until, |stream, open| {
            run_cp_get_dir_v2(stream, open, &mut async_sink, state.clone(), options)
        });
        let (_, warning) = async_sink.close();
        merge_cleanup_warning(result, warning)
    })
}

/// Copies a local directory (`local_src`) to the guest (`remote_dst`) over `agent.sock` v2.
pub fn run_cp_put_dir(
    connector: &dyn GuestConnector,
    local_src: &str,
    remote_dst: &str,
    options: &CpOptions,
) -> CpResult {
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    let patience = Patience::of(options.wait, AGENT_BACK_WITHIN);
    ask_until_there(connector, &options.cancel, patience, || {
        if options.cancel.load(Ordering::Acquire) {
            return cp_cancelled_before_start();
        }
        let opened = match open_local_source_dir(local_src) {
            Ok(opened) => opened,
            Err(result) => return result,
        };
        let state = new_shared_dir_state();
        put_dir_once(connector, &opened, remote_dst, PaxLimits::default(), state, options, wait_until)
    })
}

pub(crate) fn run_cp_put_dir_opened_loop(
    connector: &dyn GuestConnector,
    opened: &OpenedLocalDir,
    remote_dst: &str,
    limits: PaxLimits,
    state: SharedDirState,
    options: &CpOptions,
) -> CpResult {
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    let patience = Patience::of(options.wait, AGENT_BACK_WITHIN);
    ask_until_there(connector, &options.cancel, patience, || {
        put_dir_once(connector, opened, remote_dst, limits, state.clone(), options, wait_until)
    })
}

fn put_dir_once(
    connector: &dyn GuestConnector,
    opened: &OpenedLocalDir,
    remote_dst: &str,
    limits: PaxLimits,
    state: SharedDirState,
    options: &CpOptions,
    wait_until: Option<Instant>,
) -> CpResult {
    if options.cancel.load(Ordering::Acquire) {
        return cp_cancelled_before_start();
    }
    reset_dir_state(&state);
    let effective_dst =
        match resolve_remote_dst_dir(remote_dst, opened.basename.as_deref(), connector.path_style()) {
            Ok(dst) => dst,
            Err(message) => return cp_failed(ExecError::StartFailed, message),
        };
    let root_fd = match reopen_dir_handle(&opened.dir_fd) {
        Ok(fd) => fd,
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let reader = match DirPackReader::new(root_fd, limits, state.clone()) {
        Ok(reader) => reader,
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let mut source = match AsyncCpSource::from_reader(reader, options.cancel.clone(), options.timing.look) {
        Ok(source) => source,
        Err(result) => return result,
    };
    let put =
        OpenKind::CpPut(CpPutOpen { path: effective_dst, size_hint: None, mode: None, recursive: true });
    let result = try_dir_copy(connector, &put, options, wait_until, |stream, open| {
        run_cp_put_dir_v2(stream, open, &mut source, state, options)
    });
    let _ = source.close();
    result
}

/// Runs one recursive directory copy attempt over `agent.sock` v2, verifying `FEATURE_CP_DIR` via
/// broker `HELLO` before sending `OPEN`. Refuses non-v2 transports immediately (or retries while
/// waiting for a starting VM's v2 socket via [`GuestConnector::connect_v2`]).
fn try_dir_copy(
    connector: &dyn GuestConnector,
    kind: &OpenKind,
    options: &CpOptions,
    wait_until: Option<Instant>,
    run_v2: impl FnOnce(&mut dyn GuestStream, &[u8]) -> CpResult,
) -> CpResult {
    let open = match encode_open_for_mode(WireMode::V2Broker, kind) {
        Ok(open) => open,
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let mut wait_try = match CopyWait::start(wait_until, &options.cancel) {
        Ok(wait_try) => wait_try,
        Err(result) => return result,
    };
    let mut stream = match connector.connect_v2(NO_CP_DIR_V1) {
        Ok(stream) => stream,
        Err(error) => return wait_try.end(cp_failed(error.error, error.message)),
    };
    let result = match ask_broker_cp_dir(&mut *stream, options).and_then(|()| wait_try.open()) {
        Ok(()) => in_time(options.each_try, options, || run_v2(&mut *stream, &open)),
        Err(result) => result,
    };
    let _ = stream.shutdown_both();
    wait_try.end(result)
}
