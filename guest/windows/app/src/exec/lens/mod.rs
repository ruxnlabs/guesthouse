//! What the host learns of a command beside its output, if it asks for that: slow frames and what took the
//! time, who holds video memory, where a crash was, and what every thread did when the time was up.

mod ask;
mod clock;
mod correlate;
mod crash;
#[cfg(windows)]
mod etw;
#[cfg(windows)]
mod etw_events;
mod etw_parse;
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
mod symbols;
#[cfg(windows)]
pub mod worker;
