// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Strict v2 client for guest command execution and single-file copy over `<run_dir>/agent-v2.sock`.
//!
//! Uses the shared wire protocol v2 codecs from `guesthouse-guest-exec` with no fallback to the
//! legacy Channel-0 `<run_dir>/agent.sock` JSON-line protocol.

pub mod agent_sock;
pub mod connect;
pub mod copy;
pub(crate) mod copy_dir;
pub(crate) mod copy_dir_fs;
mod copy_dir_get;
mod copy_dir_put;
pub(crate) mod copy_fs;
pub(crate) mod copy_io;
pub(crate) mod copy_mcp;
mod host_lens;
pub mod live;
pub(crate) mod promise;
pub mod stdin;
mod v2_client;
mod v2_copy;

#[cfg(test)]
mod copy_cancel_tests;
#[cfg(test)]
pub(crate) mod mock_v2;
#[cfg(test)]
mod tests;

pub use agent_sock::{AGENT_V2_SOCKET_ENV, AGENT_V2_SOCKET_NAME, AgentSockConnector};
pub use connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
pub use copy::{CpOptions, run_cp_get, run_cp_put};
pub use copy_dir::{run_cp_dir_get, run_cp_dir_put};
pub(crate) use copy_fs::{AnchoredDir, OpenedLocalSource};
pub use live::LiveWriter;
pub use stdin::StdinSource;
pub use v2_client::{ExecOptions, Output, Timing, run_exec, run_exec_with_stdin};

/// Runs a command as [`run_exec_with_stdin`] does. What Lens says of it is marked as the word of the machine it
/// ran in, and what the Mac saw of that machine's graphics meanwhile is put beside it.
pub(crate) fn run_exec_with_lens(
    connector: &dyn GuestConnector,
    command: guesthouse_guest_exec::ExecOpen,
    stdin: StdinSource,
    output: Output,
    options: &ExecOptions,
    (run_dir, vm_name): (&std::path::Path, &str),
) -> guesthouse_guest_exec::ExecResult {
    let ask_depth = command.lens.as_ref().and_then(|lens| match lens.mode {
        guesthouse_guest_exec::LensMode::Off => None,
        _ if lens.is_deep() => Some(guesthouse_helper_mac::lens_ask::AskDepth::Deep),
        _ => Some(guesthouse_helper_mac::lens_ask::AskDepth::Light),
    });
    let is_deep = ask_depth == Some(guesthouse_helper_mac::lens_ask::AskDepth::Deep);
    let mut handshake = host_lens::HostHandshake::default();
    let lens_lease = match ask_depth {
        Some(depth) => match guesthouse_helper_mac::lens_ask::LensAskLease::acquire(run_dir, depth, 0) {
            Ok(Some(lease)) => {
                handshake.has_ask_file = true;
                handshake.always_on = lease.always_on();
                Some(lease)
            }
            Ok(None) => None,
            Err(err) => {
                handshake.has_ask_file = true;
                handshake.ask_error = Some(err.to_string());
                None
            }
        },
        None => None,
    };
    if let Some(lease) = &lens_lease {
        handshake.start_wait =
            Some(lease.wait_for_activation(run_dir, std::time::Duration::from_millis(200)));
    }
    let from_ns = host_lens::now_ns();
    let from_mach_ns = guesthouse_helper_mac::lens_ask::mach_now_ns();
    let mut result = run_exec_with_stdin(connector, command, stdin, output, options);
    let to_ns = host_lens::now_ns();
    let to_mach_ns = guesthouse_helper_mac::lens_ask::mach_now_ns();
    // Keep the lease active while requesting and awaiting the helper's end-of-command flush.
    if let Some(lease) = &lens_lease {
        match lease.request_flush() {
            Ok(Some(flush_seq)) => {
                handshake.end_wait = Some(lease.wait_for_end_flush(
                    run_dir,
                    flush_seq,
                    to_mach_ns,
                    std::time::Duration::from_millis(300),
                ));
            }
            Ok(None) => {
                handshake.flush_error = Some("lens-ask lease table rejected flush renewal".to_owned());
            }
            Err(err) => {
                handshake.flush_error = Some(err.to_string());
            }
        }
    }
    mark_guest_events(&mut result, vm_name);
    host_lens::add_host_events_at(
        &mut result,
        run_dir,
        vm_name,
        from_ns,
        to_ns,
        from_mach_ns,
        to_mach_ns,
        is_deep,
        &handshake,
    );
    drop(lens_lease);
    result
}

/// Marks the Lens events of a command's result as those of the machine it ran in, as a guest can send any.
pub(crate) fn mark_guest_events(result: &mut guesthouse_guest_exec::ExecResult, vm_name: &str) {
    let Some(lens) = &mut result.lens else { return };
    if let Some(digest) = lens.lens_digest.as_mut() {
        if let Some(vram) = digest.vram.as_mut() {
            vram.source = None;
        }
        // `digest.gpu` is owned exclusively by the Mac host join; never trust a guest-supplied verdict.
        digest.gpu = None;
    }
    let primary_id = lens.lens_digest.as_mut().and_then(|digest| digest.primary_id.as_mut());
    guesthouse_lens_l0::mark_guest_events(&mut lens.lens_events, primary_id, vm_name);
}

/// What Lens saw while a command ran, in one line for a terminal. It is the guest's word.
pub(crate) fn lens_line(result: &guesthouse_guest_exec::ExecResult) -> Option<String> {
    /// More than a digest of a guest that keeps to its limit has.
    const LONGEST: usize = 600;
    let lens = result.lens.as_ref()?;
    let digest = serde_json::to_value(lens.lens_digest.as_ref()?).ok()?;
    let line = guesthouse_lens_l0::digest_line_with_events(&digest, &lens.lens_events)?;
    Some(guesthouse_basics::text::shown_short(&line, LONGEST))
}
