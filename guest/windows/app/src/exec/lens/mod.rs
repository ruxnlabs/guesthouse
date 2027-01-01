//! What the host learns of a command beside its output, if it asks for that: slow frames and what took the
//! time, who holds video memory, where a crash was, and what every thread did when the time was up.
//!
//! - [`run`] is what the command sees of it, which never waits for it for long. [`session`] is the capture
//!   itself, in a thread of its own. [`etw`] holds Windows' sessions of events, with
//!   [`etw_session`], [`etw_events`] and [`etw_tdh`], and [`correlate`] is what the events come to.
//! - The agent is SYSTEM, so it opens no image, no PDB and no dump, and names no address. [`ask`] is what it
//!   asks of the [`worker`], which runs as the command's user, and [`helper`] starts that and doesn't wait
//!   longer than it says. Without an answer an address stays module and offset, and the result says so.
//! - Windows writes a crashed program's dump only if it is told to, which is what [`dump_setting`] does.
//! - [`crash`], [`hang`], [`names`] and [`report`] make the events and the digest of it all.
//!
//! What has no Windows in it is tested everywhere.

#[cfg(windows)]
mod arrivals;
mod ask;
mod clock;
mod correlate;
mod crash;
mod dump_setting;
#[cfg(windows)]
mod etw;
mod etw_drain;
#[cfg(windows)]
mod etw_events;
mod etw_kosm;
#[cfg(windows)]
mod etw_marker;
mod etw_parse;
mod etw_render;
#[cfg(windows)]
mod etw_session;
mod etw_tdh;
mod gpu_pids;
mod hang;
#[cfg(windows)]
mod helper;
mod minidump;
mod names;
mod pe_debug;
#[cfg(windows)]
pub mod processes;
mod report;
mod run;
#[cfg(windows)]
mod session;
mod symbols;
#[cfg(windows)]
pub mod worker;

#[cfg(windows)]
pub use arrivals::Arrivals;
#[cfg_attr(not(windows), allow(unused_imports))]
pub use run::{LensRun, drain, set_disabled, start_for_request};
#[cfg(test)]
pub(crate) use run::{is_disabled, lock_test_state};
#[cfg(windows)]
pub use session::{capture, force_cleanup_on_shutdown, stop_leftovers};
