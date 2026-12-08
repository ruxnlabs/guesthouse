//! DRM node matching (`VK_EXT_physical_device_drm`) for NVIDIA, AMD, Intel, and hybrid GPU offload.

use ash::khr::surface as khr_surface;
use ash::vk;
use std::ffi::CStr;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmNodes {
    pub primary: Option<(i64, i64)>,
    pub render: Option<(i64, i64)>,
}

/// Parses `"226:130\n"` from `/sys/bus/pci/devices/<pci>/drm/<node>/dev`.
fn parse_dev_file(path: &Path) -> Option<(i64, i64)> {
    let text = fs::read_to_string(path).ok()?;
    let (maj, min) = text.trim().split_once(':')?;
    Some((maj.parse().ok()?, min.parse().ok()?))
}

/// Resolves the DRM primary & render node major/minor numbers for a PCI address (e.g. `"0000:01:00.0"`).
pub fn drm_nodes_for_pci(pci: &str) -> Option<DrmNodes> {
    if pci.is_empty() {
        return None;
    }
    let dir = Path::new("/sys/bus/pci/devices").join(pci).join("drm");
    let entries = fs::read_dir(dir).ok()?;
    let mut nodes = DrmNodes { primary: None, render: None };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let dev_path = entry.path().join("dev");
        if name.starts_with("card") && !name.contains('-') {
            nodes.primary = parse_dev_file(&dev_path);
        } else if name.starts_with("renderD") {
            nodes.render = parse_dev_file(&dev_path);
        }
    }
    (nodes.primary.is_some() || nodes.render.is_some()).then_some(nodes)
}

/// Encodes `(major, minor)` into Linux `dev_t` (`makedev`) matching `zwp_linux_dmabuf_feedback_v1::main_device`.
pub fn make_dev_t(major: i64, minor: i64) -> u64 {
    let maj = major as u64;
    let min = minor as u64;
    ((maj & 0xffff_f000) << 32) | ((maj & 0x0000_0fff) << 8) | ((min & 0xffff_ff00) << 12) | (min & 0xff)
}

/// Returns `true` when the compositor's dmabuf `main_device` is a different DRM card than `guest_pci`.
pub fn is_cross_gpu(guest_pci: &str, compositor_main_device: Option<u64>) -> bool {
    let (Some(comp_dev), Some(nodes)) = (compositor_main_device, drm_nodes_for_pci(guest_pci)) else {
        return false;
    };
    let matches_primary = nodes.primary.is_some_and(|(ma, mi)| make_dev_t(ma, mi) == comp_dev);
    let matches_render = nodes.render.is_some_and(|(ma, mi)| make_dev_t(ma, mi) == comp_dev);
    !(matches_primary || matches_render)
}

pub struct ChosenDevice {
    pub physical: vk::PhysicalDevice,
    pub queue_family: u32,
    pub matched_guest_gpu: bool,
    pub name: String,
    pub supports_dmabuf: bool,
}

/// Selects the best Vulkan physical device:
/// 1. Exact DRM render/primary node match for `guest_card_pci` via `VK_EXT_physical_device_drm`
/// 2. Any discrete GPU supporting graphics + present + `VK_KHR_swapchain`
/// 3. Any GPU supporting graphics + present + `VK_KHR_swapchain`
pub fn pick_physical_device(
    instance: &ash::Instance,
    surface_loader: &khr_surface::Instance,
    surface: vk::SurfaceKHR,
    guest_card_pci: &str,
) -> Option<ChosenDevice> {
    let wanted = drm_nodes_for_pci(guest_card_pci);
    // SAFETY: `instance` is valid.
    let devices = unsafe { instance.enumerate_physical_devices().ok()? };
    let mut best: Option<(u32, ChosenDevice)> = None;

    for pd in devices {
        // SAFETY: `pd` belongs to `instance`.
        let exts = unsafe { instance.enumerate_device_extension_properties(pd).unwrap_or_default() };
        let has_ext = |target: &CStr| {
            exts.iter().any(|e| {
                // SAFETY: Vulkan guarantees NUL-terminated extension name.
                unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == target }
            })
        };
        if !has_ext(ash::khr::swapchain::NAME) {
            continue;
        }
        let supports_dmabuf = has_ext(ash::khr::external_memory_fd::NAME)
            && has_ext(ash::ext::external_memory_dma_buf::NAME)
            && has_ext(ash::ext::image_drm_format_modifier::NAME);

        // SAFETY: `pd` and `surface` are valid.
        let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let queue_family = families.iter().enumerate().find_map(|(i, f)| {
            let idx = i as u32;
            let graphics = f.queue_flags.contains(vk::QueueFlags::GRAPHICS);
            // SAFETY: `pd`, `idx`, `surface` are valid.
            let present = unsafe {
                surface_loader.get_physical_device_surface_support(pd, idx, surface).unwrap_or(false)
            };
            (graphics && present).then_some(idx)
        });
        let Some(queue_family) = queue_family else { continue };

        let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default();
        let has_drm_ext = has_ext(ash::ext::physical_device_drm::NAME);
        if has_drm_ext {
            props2 = props2.push_next(&mut drm_props);
        }
        // SAFETY: `pd` is valid and `props2` pointer chain lives through the call.
        unsafe { instance.get_physical_device_properties2(pd, &mut props2) };
        let props = props2.properties;
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy().into_owned();

        let matched_guest_gpu = has_drm_ext
            && wanted.is_some_and(|w| {
                let r_ok = drm_props.has_render == vk::TRUE
                    && w.render == Some((drm_props.render_major, drm_props.render_minor));
                let p_ok = drm_props.has_primary == vk::TRUE
                    && w.primary == Some((drm_props.primary_major, drm_props.primary_minor));
                r_ok || p_ok
            });

        let mut score = 10u32;
        if matched_guest_gpu {
            score += 1000;
        }
        if supports_dmabuf {
            score += 100;
        }
        match props.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => score += 40,
            vk::PhysicalDeviceType::INTEGRATED_GPU => score += 20,
            _ => {}
        }

        let cand = ChosenDevice { physical: pd, queue_family, matched_guest_gpu, name, supports_dmabuf };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, cand));
        }
    }
    best.map(|(_, c)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_dev_t_matches_linux_makedev_encoding() {
        // major 226 (DRM), minor 130 (renderD130)
        assert_eq!(make_dev_t(226, 130), (226u64 << 8) | 130u64);
    }
}
