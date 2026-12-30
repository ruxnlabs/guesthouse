//! What the host learns of a command beside its output, if it asks for that: slow frames and what took the
//! time, who holds video memory, where a crash was, and what every thread did when the time was up.

mod clock;
mod etw_parse;
mod gpu_pids;
mod minidump;
mod pe_debug;
mod symbols;
