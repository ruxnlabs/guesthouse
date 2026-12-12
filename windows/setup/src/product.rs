//! What this build of the setup program installs: its names, where it goes, and the words the
//! steps and the pages say about it. The steps themselves (src/engine.rs) and the pages
//! (src/ui_pages.rs) are the same for all of them; what the system is asked to do is in the
//! setup.ps1 the files to install carry.
//!
//! Without a feature it is Guesthouse for a Windows PC (src/product/host.rs). With `guest` it is
//! the graphics driver for a Windows machine on a Mac (src/product/guest.rs). With `tools` it is
//! the display driver and helpers for an x64 Windows machine on a Linux or Windows PC
//! (src/product/tools.rs).

#[cfg(all(feature = "guest", feature = "tools"))]
compile_error!("one product at a time: `guest` or `tools`, not both");

#[cfg(not(any(feature = "guest", feature = "tools")))]
mod host;
#[cfg(not(any(feature = "guest", feature = "tools")))]
pub use host::*;

#[cfg(feature = "guest")]
mod guest;
#[cfg(feature = "guest")]
pub use guest::*;

#[cfg(all(feature = "tools", not(feature = "guest")))]
mod tools;
#[cfg(all(feature = "tools", not(feature = "guest")))]
pub use tools::*;
