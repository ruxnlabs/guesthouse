// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Single-file copy to and from a guest strictly over the v2 broker protocol.

use crate::guest_exec::connect::GuestConnector;
use crate::guest_exec::copy_fs::{
    CpSink, cp_cancelled_before_start, cp_failed, merge_cleanup_warning, resolve_remote_dst,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource};
use crate::guest_exec::v2_client::Timing;
use crate::guest_exec::v2_copy::{run_cp_get_v2, run_cp_put_v2};
use guesthouse_guest_exec::v2::encode_open_v2;
use guesthouse_guest_exec::{CpOpen, CpPutOpen, CpResult, ExecError, OpenKind};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) const SOURCE_WAIT_CAP: Duration = Duration::from_millis(5);
pub(crate) const CP_PUT_CANCEL_WAIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default)]
pub struct CpOptions {
    pub cancel: Arc<AtomicBool>,
    pub timing: Timing,
    pub(crate) put_cancel_wait: Option<Duration>,
    /// Optional override for draining the rest of an in-flight `DATA` frame after mid-frame cancel.
    pub(crate) put_frame_wait: Option<Duration>,
}

/// Downloads one file from `remote_src` on the guest to `local_dst` on the Mac host.
pub fn run_cp_get(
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
    let sink = match AsyncCpSink::open_local(
        remote_src.to_owned(),
        local_dst.to_owned(),
        connector.path_style(),
        options.cancel.clone(),
        options.timing.look,
    ) {
        Ok(sink) => sink,
        Err(result) => return result,
    };
    let (result, _) = run_cp_get_with_async_sink(connector, remote_src, sink, options);
    result
}

pub(crate) fn run_cp_get_with_async_sink<S: CpSink + Send + 'static>(
    connector: &dyn GuestConnector,
    remote_src: &str,
    mut sink: AsyncCpSink<S>,
    options: &CpOptions,
) -> (CpResult, Option<S>) {
    if options.cancel.load(Ordering::Acquire) {
        let (returned, warning) = sink.close();
        return (merge_cleanup_warning(cp_cancelled_before_start(), warning), returned);
    }
    let open =
        match encode_open_v2(&OpenKind::CpGet(CpOpen { path: remote_src.to_owned(), recursive: false })) {
            Ok(open) => open,
            Err(error) => {
                let (returned, warning) = sink.close();
                return (
                    merge_cleanup_warning(cp_failed(ExecError::StartFailed, error.to_string()), warning),
                    returned,
                );
            }
        };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => {
            let (returned, warning) = sink.close();
            return (merge_cleanup_warning(cp_failed(error.error, error.message), warning), returned);
        }
    };
    let result = run_cp_get_v2(&mut *stream, &open, &mut sink, options);
    let _ = stream.shutdown_both();
    let (returned, warning) = sink.close();
    (merge_cleanup_warning(result, warning), returned)
}

/// Uploads one regular file from `local_src` on the Mac host to `remote_dst` on the guest.
pub fn run_cp_put(
    connector: &dyn GuestConnector,
    local_src: &str,
    remote_dst: &str,
    options: &CpOptions,
) -> CpResult {
    if options.cancel.load(Ordering::Acquire) {
        return cp_cancelled_before_start();
    }
    let (source, size, basename) =
        match AsyncCpSource::open_local(local_src.to_owned(), options.cancel.clone(), options.timing.look) {
            Ok(opened) => opened,
            Err(result) => return result,
        };
    let effective_dst = match resolve_remote_dst(remote_dst, &basename, connector.path_style()) {
        Ok(dst) => dst,
        Err(message) => {
            let _ = source.close();
            return cp_failed(ExecError::StartFailed, message);
        }
    };
    let (result, _) = run_cp_put_with_async_source(connector, source, &effective_dst, Some(size), options);
    result
}

pub(crate) fn run_cp_put_with_async_source<R: Read + Send + 'static>(
    connector: &dyn GuestConnector,
    mut source: AsyncCpSource<R>,
    remote_dst: &str,
    size_hint: Option<u64>,
    options: &CpOptions,
) -> (CpResult, Option<R>) {
    if remote_dst.is_empty() {
        let returned = source.close();
        return (cp_failed(ExecError::StartFailed, "The remote destination path cannot be empty."), returned);
    }
    if options.cancel.load(Ordering::Acquire) {
        let returned = source.close();
        return (cp_cancelled_before_start(), returned);
    }
    let put = CpPutOpen { path: remote_dst.to_owned(), size_hint, mode: None, recursive: false };
    let open = match encode_open_v2(&OpenKind::CpPut(put)) {
        Ok(open) => open,
        Err(error) => {
            let returned = source.close();
            return (cp_failed(ExecError::StartFailed, error.to_string()), returned);
        }
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => {
            let returned = source.close();
            return (cp_failed(error.error, error.message), returned);
        }
    };
    let result = run_cp_put_v2(&mut *stream, &open, &mut source, options);
    let _ = stream.shutdown_both();
    let returned = source.close();
    (result, returned)
}
