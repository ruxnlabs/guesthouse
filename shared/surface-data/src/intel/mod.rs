//! Shared Intel Windows-driver protocol types, parsers, and checks.
//!
//! Pure byte-slice logic shared by the Linux and Windows hosts.

pub mod allocation;
pub mod bytes;
pub mod command_header;
pub mod context;
pub mod hw_queue;
