//! Whether GPUI can open a window here, asked before `run_window`: GPUI panics where it can't
//! (`WaylandClient::new` and the X11 client `expect` their Vulkan context), and a host should say
//! why instead. It asks what GPUI will ask, in its order: which display, then a Vulkan device that
//! can present, with the same `ContextDesc` GPUI's `BladeContext::new` uses.

use crate::NoWindow;

pub fn check() -> Result<(), NoWindow> {
    display()?;
    vulkan()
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

fn vulkan() -> Result<(), NoWindow> {
    let desc = blade_graphics::ContextDesc {
        presentation: true,
        validation: false,
        device_id: std::env::var("ZED_DEVICE_ID").map_or(0, |id| device_id(&id)),
        ..Default::default()
    };
    // SAFETY: as GPUI's `BladeContext::new` calls it: a context made, asked nothing, and dropped
    // before GPUI makes its own; no other Vulkan object is alive in this process yet.
    match unsafe { blade_graphics::Context::init(desc) } {
        Ok(context) => {
            drop(context);
            Ok(())
        }
        Err(err) => Err(NoWindow::NoVulkan(format!("{err:?}"))),
    }
}

/// `ZED_DEVICE_ID`, the PCI device id GPUI is told to draw on ("0x2684" or "2684"), as GPUI
/// reads it; 0, any device, when it isn't one.
fn device_id(id: &str) -> u32 {
    let id = id.trim();
    let id = id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")).unwrap_or(id);
    if id.len() != 4 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return 0;
    }
    u32::from_str_radix(id, 16).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "GUESTHOUSE_UI_CHECK_CHILD";

    /// With no Vulkan driver to load (`VK_DRIVER_FILES` naming none), the check is an `Err`, not
    /// GPUI's panic. Run in a child of this test binary, as the variable has to be there before the
    /// Vulkan loader starts.
    #[test]
    fn no_vulkan_driver_is_an_error() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "window_check::tests::child_vulkan", "--nocapture"])
            .env(CHILD, "1")
            .env("VK_DRIVER_FILES", "/nonexistent/icd.json")
            .env("VK_ICD_FILENAMES", "/nonexistent/icd.json")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    fn child_vulkan() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let err = vulkan().expect_err("Vulkan with no driver");
        assert!(err.to_string().contains("Vulkan"), "{err}");
    }

    #[test]
    fn device_ids_as_gpui_reads_them() {
        assert_eq!(device_id("0x2684"), 0x2684);
        assert_eq!(device_id(" 2684\n"), 0x2684);
        assert_eq!(device_id("+684"), 0);
        assert_eq!(device_id("26845"), 0);
    }
}
