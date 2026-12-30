//! Running a command in a guest from this PC, over whatever leads to the guest's agent.
//!
//! [`connect`] is that way as a trait: bytes in, bytes out. [`client`] runs one command over it, by
//! the rules of `guesthouse-guest-exec`, which the guest and the broker between them go by too, and
//! [`live`] writes the command's output on.
//! Nothing here knows whether a socket, a broker or a port of the VM is at the other end.

#[cfg(test)]
mod again_tests;
pub mod agent_sock;
#[cfg(test)]
mod agent_sock_race_tests;
#[cfg(test)]
mod agent_sock_stdin_tests;
#[cfg(test)]
mod agent_sock_tests;
#[cfg(test)]
pub(crate) mod another_run_tests;
pub mod client;
pub(crate) mod clock;
pub mod connect;
pub mod copy;
pub mod copy_dir;
#[cfg(test)]
mod copy_dir_e2e_tests;
pub(crate) mod copy_dir_fs;
#[cfg(test)]
mod copy_dir_tests;
mod copy_dir_unpack;
#[cfg(test)]
mod copy_edge_tests;
mod copy_fs;
mod copy_io;
#[cfg(test)]
mod copy_io_tests;
pub(crate) mod copy_mcp;
#[cfg(test)]
mod copy_mcp_tests;
mod copy_stage;
#[cfg(test)]
mod copy_stage_tests;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod hello_tests;
pub mod live;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod mock;
#[cfg(test)]
mod mock_guest;
pub(crate) mod promise;
#[cfg(test)]
mod promise_tests;
pub mod ssh;
#[cfg(test)]
mod ssh_tests;
pub mod stdin;
pub mod tcp;
#[cfg(test)]
mod tcp_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod time_tests;
#[cfg(test)]
mod untaken_tests;
mod v2_client;
#[cfg(test)]
mod v2_client_stdin_tests;
#[cfg(test)]
mod v2_client_tests;
mod v2_copy;
#[cfg(test)]
mod v2_copy_tests;
#[cfg(test)]
mod wait_tests;

pub use agent_sock::{AgentOrFallback, AgentSockConnector};
pub use client::{ExecOptions, Output, Timing, run_exec, run_exec_with_stdin};
pub use connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
pub use copy::{CpOptions, run_cp_get, run_cp_put};
pub use copy_dir::{run_cp_get_dir, run_cp_put_dir};
pub(crate) use copy_dir_fs::OpenedLocalDir;
#[cfg(test)]
pub(crate) use copy_fs::PUT_UNCONFIRMED_CLEANUP_WARNING;
pub(crate) use copy_fs::{AnchoredDir, OpenedLocalSource, RESOLVE_CONFINED, walk};
pub use live::LiveWriter;
pub use ssh::{SshExecConnector, SshStream};
pub use stdin::StdinSource;
pub use tcp::{TcpExecConnector, TcpGuestStream};
#[cfg(test)]
pub(crate) use v2_copy::V2_CP_PUT_CANCEL_WAIT;

/// For what was asked of a machine that has ended since, or of a run of it. Whatever runs under its name or at its
/// place now is not to hear of it.
pub(crate) fn ended_since(name: &str) -> ConnectError {
    let message = format!("{name} was turned off after it was asked. Nothing was started.");
    ConnectError { error: guesthouse_guest_exec::ExecError::VmNotRunning, message }
}

pub(crate) fn not_running_message(name: &str, state: crate::tasks::State) -> String {
    match state {
        crate::tasks::State::Off | crate::tasks::State::Failed => format!("{name} is not running."),
        crate::tasks::State::Paused => format!("{name} is paused."),
        other => format!("{name} is {}.", other.name().to_lowercase()),
    }
}

/// Marks the Lens events of a command's result as those of the machine it ran in, as a guest can send any.
pub(crate) fn mark_guest_events(result: &mut guesthouse_guest_exec::ExecResult, vm_name: &str) {
    let Some(lens) = &mut result.lens else { return };
    let primary_id = lens.lens_digest.as_mut().and_then(|digest| digest.primary_id.as_mut());
    guesthouse_lens_l0::mark_guest_events(&mut lens.lens_events, primary_id, vm_name);
}

/// What Lens saw while a command ran, in one line for a terminal. It is the guest's word.
pub(crate) fn lens_line(result: &guesthouse_guest_exec::ExecResult) -> Option<String> {
    /// More than a digest of a guest that keeps to its limit has.
    const LONGEST: usize = 600;
    let digest = serde_json::to_value(result.lens.as_ref()?.lens_digest.as_ref()?).ok()?;
    let line = guesthouse_lens_l0::digest_line(&digest)?;
    Some(guesthouse_basics::text::shown_short(&line, LONGEST))
}
