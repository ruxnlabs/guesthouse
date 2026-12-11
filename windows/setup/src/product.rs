//! What this build of the setup program installs: its names, where it goes, and the words the
//! steps and the pages say about it. The steps themselves (src/engine.rs) and the pages
//! (src/ui_pages.rs) are the same for both; what the system is asked to do is in the setup.ps1
//! the files to install carry.
//!
//! Without a feature it is Guesthouse for a Windows PC (src/product/host.rs). With `guest` it is
//! the graphics driver for a Windows machine on a Mac (src/product/guest.rs).

#[cfg(not(feature = "guest"))]
mod host;
#[cfg(not(feature = "guest"))]
pub use host::*;

#[cfg(feature = "guest")]
mod guest;
#[cfg(feature = "guest")]
pub use guest::*;
