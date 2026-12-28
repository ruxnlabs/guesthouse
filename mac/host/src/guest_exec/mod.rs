// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Strict v2 client for guest command execution and single-file copy over `<run_dir>/agent-v2.sock`.
//!
//! Uses the shared wire protocol v2 codecs from `guesthouse-guest-exec` with no fallback to the
//! legacy Channel-0 `<run_dir>/agent.sock` JSON-line protocol.

pub mod agent_sock;
pub mod connect;
pub mod copy;
pub(crate) mod copy_fs;
pub(crate) mod copy_io;
pub(crate) mod copy_mcp;
pub mod live;
mod v2_client;
mod v2_copy;

#[cfg(test)]
pub(crate) mod mock_v2;
#[cfg(test)]
mod tests;

pub use agent_sock::{AGENT_V2_SOCKET_ENV, AGENT_V2_SOCKET_NAME, AgentSockConnector};
pub use connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
pub use copy::{CpOptions, run_cp_get, run_cp_put};
pub(crate) use copy_fs::{AnchoredDir, OpenedLocalSource};
pub use live::LiveWriter;
pub use v2_client::{ExecOptions, Output, Timing, run_exec};
