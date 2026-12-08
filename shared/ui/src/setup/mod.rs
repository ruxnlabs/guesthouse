//! The installers' pages: the Windows installer's (`windows/setup`) and the Linux AppImage's install
//! window (`linux/app/src/installer`) are built from these pieces, so both look the same. Each host
//! keeps its own steps, words and buttons' actions; what is here only draws.

mod chrome;
mod list;
mod pages;
mod parts;
mod steps;

#[cfg(target_os = "linux")]
pub use crate::blur::BlurRequest;
#[cfg(target_os = "linux")]
pub use crate::client_frame::framed;
#[cfg(target_os = "linux")]
pub use crate::desktop::watch_button_layout;
#[cfg(target_os = "linux")]
pub use chrome::{OnClose, linux_titlebar};
pub use chrome::{page, titlebar, titlebar_with};
pub use list::{State, badge, button, card, plain_row, row};
pub use pages::{failure, progress};
pub use parts::{NoticeKind, caption, heading, notice_banner};
pub use steps::{Row, steps_card};
