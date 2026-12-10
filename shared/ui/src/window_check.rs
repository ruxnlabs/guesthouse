//! Whether GPUI can open a window here, asked before `run_window`: is there a display that
//! answers. GPUI 0.3 picks its GPU when a window opens (wgpu, Vulkan or GL) and says so with an
//! `Err` from `open_window` where 0.2.2 panicked, so no device is asked for here any more.

use crate::NoWindow;

pub fn check() -> Result<(), NoWindow> {
    display()
}

fn display() -> Result<(), NoWindow> {
    match gpui::guess_compositor() {
        "Wayland" => {
            if crate::desktop::wayland_globals().is_none() {
                let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
                return Err(NoWindow::NoCompositor(format!(
                    "the Wayland display \"{display}\" doesn't answer"
                )));
            }
        }
        "X11" => {}
        _ => return Err(NoWindow::NoDisplay),
    }
    Ok(())
}
