//! Linux guest-side Lens capture: private present-feed directory, clock sync,
//! process/crash/hang tracking, and bounded guest event reporting.

pub mod clock;
#[cfg(target_os = "linux")]
pub mod dir;
pub mod feed;
pub mod report;
#[cfg(target_os = "linux")]
pub mod session;

#[cfg(test)]
mod report_tests;
#[cfg(test)]
mod tests;
