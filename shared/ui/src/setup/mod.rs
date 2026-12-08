//! The installers' pages: the Windows installer's (`windows/setup`) and the Linux AppImage's install
//! window (`linux/app/src/installer`) are built from these pieces, so both look the same. Each host
//! keeps its own steps, words and buttons' actions; what is here only draws.

mod chrome;
mod list;
mod pages;
mod parts;
mod steps;

pub use chrome::{page, titlebar};
pub use list::{State, badge, button, card, row};
pub use pages::{failure, progress};
pub use parts::{NoticeKind, caption, heading, notice_banner};
pub use steps::{Row, steps_card};
