// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Streaming recursive directory copy (`cp -r`) over `agent-v2.sock` using uncompressed PAX tar.
//!
//! Negotiates `FEATURE_CP_DIR` via client `HELLO` before sending `OPEN`, respects guest `CREDIT`
//! flow control, and cleans up staged `.gh-cp-*.tmp` folders on any error or cancellation.

use crate::guest_exec::connect::GuestConnector;
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_dir_fs::{
    AnchoredDirSink, OpenedLocalDir, StagedDirCleanup, open_local_source_dir, resolve_local_dir_dst,
};
use crate::guest_exec::copy_dir_get::{AsyncDirUnpacker, DirGetSession};
use crate::guest_exec::copy_dir_put::{AsyncDirPacker, DirPutSession};
use crate::guest_exec::copy_fs::{
    AnchoredDir, CommitGate, cp_cancelled_before_start, cp_failed, merge_cleanup_warning, resolve_remote_dst,
};
use crate::guest_exec::promise::{
    BrokerFeatureError, cp_no_dir_result, cp_old_broker_result, negotiate_feature,
};
use guesthouse_guest_exec::pax::PaxLimits;
use guesthouse_guest_exec::v2::{FEATURE_CP_DIR, encode_open_v2};
use guesthouse_guest_exec::{
    CpFailureKind, CpOpen, CpPutOpen, CpResult, CpResultPayload, ExecError, OpenKind,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Structured outcome of a recursive directory copy so MCP can map limits/permissions accurately.
#[derive(Debug)]
pub(crate) enum DirCopyOutcome {
    Ended(CpResult),
    TooLarge(String),
    PermissionDenied(String),
    PolicyRefused { skipped: Vec<String>, message: String },
    GuestFailure { cli: CpResult, kind: CpFailureKind, mcp_message: String },
    Invalid(String),
}

impl DirCopyOutcome {
    pub(crate) fn into_cp_result(self) -> CpResult {
        match self {
            Self::Ended(res) | Self::GuestFailure { cli: res, .. } => res,
            Self::PolicyRefused { skipped, message } => CpResult {
                error: Some(ExecError::StartFailed),
                message: Some(message),
                files: 0,
                bytes: 0,
                skipped,
            },
            Self::TooLarge(msg) | Self::PermissionDenied(msg) | Self::Invalid(msg) => {
                cp_failed(ExecError::StartFailed, msg)
            }
        }
    }
}

/// Maps a guest-reported copy failure onto a typed [`DirCopyOutcome`] so CLI callers preserve the
/// full guest diagnostic/warning/`skipped` fields while `mcp-agent` maps `size_limit_exceeded` and
/// `permission_denied` using host-authored messages without leaking guest paths.
pub(crate) fn guest_failure_to_outcome(
    said: CpResultPayload,
    failure_kind: Option<CpFailureKind>,
    limits: PaxLimits,
) -> DirCopyOutcome {
    let cli = CpResult::from(said);
    match failure_kind {
        Some(kind @ CpFailureKind::ByteLimit) => DirCopyOutcome::GuestFailure {
            cli,
            kind,
            mcp_message: format!(
                "The folder is larger than the copy limit of {}.",
                format_byte_limit(limits.max_bytes)
            ),
        },
        Some(kind @ CpFailureKind::EntryLimit) => DirCopyOutcome::GuestFailure {
            cli,
            kind,
            mcp_message: format!("The folder exceeds the copy limit of {} entries.", limits.max_entries),
        },
        Some(kind @ CpFailureKind::PolicyDenied) => DirCopyOutcome::GuestFailure {
            cli,
            kind,
            mcp_message:
                "The guest directory contains a disallowed entry (symbolic link, special file, or unsafe path)."
                    .into(),
        },
        None => DirCopyOutcome::Ended(cli),
    }
}

fn format_byte_limit(max_bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if max_bytes >= MIB && max_bytes.is_multiple_of(MIB) {
        format!("{} MiB", max_bytes / MIB)
    } else {
        format!("{max_bytes} bytes")
    }
}

fn append_warning(base: String, warning: Option<String>) -> String {
    match warning.filter(|text| !text.trim().is_empty()) {
        Some(extra) => format!("{base} {extra}"),
        None => base,
    }
}

/// Returns `true` iff `path` identifies a concrete destination leaf name (not empty, not ending
/// with `/` or `\`, not `.` or `..`, and not a bare Windows drive prefix like `C:`).
pub(crate) fn has_concrete_leaf(path: &str) -> bool {
    if path.is_empty() || path.ends_with(['/', '\\']) {
        return false;
    }
    let leaf = path.rsplit(['/', '\\']).next().unwrap_or("");
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return false;
    }
    !(leaf.len() == 2 && leaf.as_bytes()[0].is_ascii_alphabetic() && leaf.as_bytes()[1] == b':')
}

/// CLI entrypoint for recursive `cp -r LOCAL_DIR MACHINE:REMOTE_DST`.
pub fn run_cp_dir_put(
    connector: &dyn GuestConnector,
    local_src: &str,
    remote_dst: &str,
    options: &CpOptions,
) -> CpResult {
    if options.cancel.load(Ordering::Acquire) {
        return cp_cancelled_before_start();
    }
    let opened = match open_local_source_dir(local_src) {
        Ok(opened) => opened,
        Err(result) => return result,
    };
    let effective_dst = match &opened.basename {
        Some(base) => match resolve_remote_dst(remote_dst, base, connector.path_style()) {
            Ok(dst) => dst,
            Err(message) => return cp_failed(ExecError::StartFailed, message),
        },
        None => {
            if !has_concrete_leaf(remote_dst) {
                return cp_failed(
                    ExecError::StartFailed,
                    "Specify a concrete destination folder name when copying '.'.",
                );
            }
            remote_dst.to_owned()
        }
    };
    run_cp_dir_put_opened(connector, opened, &effective_dst, PaxLimits::default(), false, options)
        .into_cp_result()
}

/// CLI entrypoint for recursive `cp -r MACHINE:REMOTE_SRC LOCAL_DST`.
pub fn run_cp_dir_get(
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
    let (parent_dir, final_name) = match resolve_local_dir_dst(remote_src, local_dst, connector.path_style())
    {
        Ok(target) => target,
        Err(message) => return cp_failed(ExecError::StartFailed, message),
    };
    run_cp_dir_get_anchored(connector, remote_src, parent_dir, &final_name, PaxLimits::default(), options)
        .into_cp_result()
}

/// Recursive `cp_in` from an already-opened handle-confined directory (shared by CLI and MCP).
pub(crate) fn run_cp_dir_put_opened(
    connector: &dyn GuestConnector,
    opened: OpenedLocalDir,
    remote_dst: &str,
    limits: PaxLimits,
    enforce_same_dev: bool,
    options: &CpOptions,
) -> DirCopyOutcome {
    if remote_dst.is_empty() {
        return DirCopyOutcome::Invalid("The remote destination path cannot be empty.".into());
    }
    if options.cancel.load(Ordering::Acquire) {
        return DirCopyOutcome::Ended(cp_cancelled_before_start());
    }
    let put = CpPutOpen { path: remote_dst.to_owned(), size_hint: None, mode: None, recursive: true };
    let open = match encode_open_v2(&OpenKind::CpPut(put)) {
        Ok(open) => open,
        Err(error) => return DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, error.to_string())),
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return DirCopyOutcome::Ended(cp_failed(error.error, error.message)),
    };
    let look = options.timing.look;
    if let Err(err) = stream.set_timeouts(look, look) {
        return DirCopyOutcome::Ended(cp_failed(ExecError::AgentUnreachable, err.to_string()));
    }
    match negotiate_feature(&mut *stream, FEATURE_CP_DIR, &options.cancel, options.timing) {
        Ok(_) => {}
        Err(BrokerFeatureError::Cancelled) => return DirCopyOutcome::Ended(cp_cancelled_before_start()),
        Err(BrokerFeatureError::Unsupported) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_no_dir_result());
        }
        Err(BrokerFeatureError::OldBroker) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_old_broker_result());
        }
        Err(BrokerFeatureError::BrokerResult(res)) => {
            let _ = stream.shutdown_both();
            let err = res.error().unwrap_or(ExecError::AgentUnreachable);
            let msg = res.message.unwrap_or_else(|| err.to_string());
            return DirCopyOutcome::Ended(cp_failed(err, msg));
        }
        Err(BrokerFeatureError::Unreachable(msg)) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_failed(ExecError::AgentUnreachable, msg));
        }
    }

    let pack_stop = Arc::new(AtomicBool::new(false));
    let mut packer = match AsyncDirPacker::start(
        opened,
        limits,
        enforce_same_dev,
        options.cancel.clone(),
        pack_stop.clone(),
        look,
    ) {
        Ok(packer) => packer,
        Err(result) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(result);
        }
    };

    let outcome = DirPutSession::new(&mut *stream, options, limits).run(&open, &mut packer);
    let _ = stream.shutdown_both();
    pack_stop.store(true, Ordering::Release);
    packer.close();
    outcome
}

/// Recursive `cp_out` into an already-anchored parent directory + non-existing target name.
pub(crate) fn run_cp_dir_get_anchored(
    connector: &dyn GuestConnector,
    remote_src: &str,
    parent_dir: AnchoredDir,
    final_name: &str,
    limits: PaxLimits,
    options: &CpOptions,
) -> DirCopyOutcome {
    if remote_src.is_empty() {
        return DirCopyOutcome::Invalid("The remote source path cannot be empty.".into());
    }
    if options.cancel.load(Ordering::Acquire) {
        return DirCopyOutcome::Ended(cp_cancelled_before_start());
    }
    let effective_limits = limits.with_case_insensitive(parent_dir.is_case_insensitive());
    let open = match encode_open_v2(&OpenKind::CpGet(CpOpen { path: remote_src.to_owned(), recursive: true }))
    {
        Ok(open) => open,
        Err(error) => return DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, error.to_string())),
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return DirCopyOutcome::Ended(cp_failed(error.error, error.message)),
    };
    let look = options.timing.look;
    if let Err(err) = stream.set_timeouts(look, look) {
        return DirCopyOutcome::Ended(cp_failed(ExecError::AgentUnreachable, err.to_string()));
    }
    match negotiate_feature(&mut *stream, FEATURE_CP_DIR, &options.cancel, options.timing) {
        Ok(_) => {}
        Err(BrokerFeatureError::Cancelled) => return DirCopyOutcome::Ended(cp_cancelled_before_start()),
        Err(BrokerFeatureError::Unsupported) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_no_dir_result());
        }
        Err(BrokerFeatureError::OldBroker) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_old_broker_result());
        }
        Err(BrokerFeatureError::BrokerResult(res)) => {
            let _ = stream.shutdown_both();
            let err = res.error().unwrap_or(ExecError::AgentUnreachable);
            let msg = res.message.unwrap_or_else(|| err.to_string());
            return DirCopyOutcome::Ended(cp_failed(err, msg));
        }
        Err(BrokerFeatureError::Unreachable(msg)) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(cp_failed(ExecError::AgentUnreachable, msg));
        }
    }

    let cleanup = StagedDirCleanup::new();
    let gate = CommitGate::new();
    let sink = AnchoredDirSink::new(parent_dir, final_name.to_owned(), cleanup.clone(), gate.clone());
    let mut unpacker = match AsyncDirUnpacker::start(
        sink,
        effective_limits,
        options.cancel.clone(),
        cleanup.clone(),
        gate.clone(),
        look,
    ) {
        Ok(worker) => worker,
        Err(result) => {
            let _ = stream.shutdown_both();
            return DirCopyOutcome::Ended(result);
        }
    };

    let outcome = DirGetSession::new(&mut *stream, options, effective_limits).run(&open, &mut unpacker);
    let _ = stream.shutdown_both();
    let warning = unpacker.close();
    match outcome {
        DirCopyOutcome::Ended(res) => DirCopyOutcome::Ended(merge_cleanup_warning(res, warning)),
        DirCopyOutcome::TooLarge(msg) => DirCopyOutcome::TooLarge(append_warning(msg, warning)),
        DirCopyOutcome::PermissionDenied(msg) => {
            DirCopyOutcome::PermissionDenied(append_warning(msg, warning))
        }
        DirCopyOutcome::PolicyRefused { skipped, message } => {
            DirCopyOutcome::PolicyRefused { skipped, message: append_warning(message, warning) }
        }
        DirCopyOutcome::GuestFailure { cli, kind, mcp_message } => DirCopyOutcome::GuestFailure {
            cli: merge_cleanup_warning(cli, warning.clone()),
            kind,
            mcp_message: append_warning(mcp_message, warning),
        },
        DirCopyOutcome::Invalid(msg) => DirCopyOutcome::Invalid(append_warning(msg, warning)),
    }
}
