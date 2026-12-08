//! Which GTK this PC has, without loading it, as `guesthouse-check` runs before GTK may be here. The
//! library's own file name says, as 4.14.2 is `libgtk-4.so.1.1400.2`. GTK is the screen's; the app's
//! window is GPUI's, on Vulkan, and whether its loader and a driver for it are here is said the same
//! way, by their files, with nothing loaded.

use crate::linux::driver_host::{libraries_in, loader_listing};
use std::fs;
use std::path::Path;

const GTK_LIBRARY: &str = "libgtk-4.so.1";
const VULKAN_LIBRARY: &str = "libvulkan.so.1";
/// Where Vulkan's loader looks for a driver's file, as install.sh does.
const VULKAN_DRIVER_FOLDERS: [&str; 3] =
    ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d", "/usr/local/share/vulkan/icd.d"];
const MINORS_ARE_HUNDREDS: u32 = 100;

fn version_in_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix(GTK_LIBRARY)?.strip_prefix('.')?;
    let number: u32 = rest.split('.').next()?.parse().ok()?;
    Some(format!("4.{}", number / MINORS_ARE_HUNDREDS))
}

fn version_of(library: &Path) -> Option<String> {
    let real = fs::canonicalize(library).ok()?;
    version_in_name(real.file_name()?.to_str()?)
}

/// The version of the GTK the loader would use, like `4.14`.
pub fn gtk_version() -> Option<String> {
    let libraries = libraries_in(&loader_listing());
    let library = libraries.iter().find(|path| path.file_name().is_some_and(|name| name == GTK_LIBRARY))?;
    version_of(library)
}

/// Whether Vulkan's loader and a driver's file for it are on this PC. A device that works with them
/// shows only when a window opens on it: the install window falls back to a terminal when none does.
pub fn vulkan_found() -> bool {
    let libraries = libraries_in(&loader_listing());
    let loader = libraries.iter().any(|path| path.file_name().is_some_and(|name| name == VULKAN_LIBRARY));
    loader && VULKAN_DRIVER_FOLDERS.iter().any(|folder| has_driver_file(Path::new(folder)))
}

fn has_driver_file(folder: &Path) -> bool {
    fs::read_dir(folder).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_name_gives_the_version() {
        assert_eq!(version_in_name("libgtk-4.so.1.1400.2").as_deref(), Some("4.14"));
        assert_eq!(version_in_name("libgtk-4.so.1.2000.1").as_deref(), Some("4.20"));
    }

    #[test]
    fn a_driver_is_a_json_file_in_its_folder() {
        let scratch = crate::testing::Scratch::new();
        let folder = scratch.path("icd.d");
        fs::create_dir_all(&folder).unwrap();
        assert!(!has_driver_file(&folder), "an empty folder has a driver");
        fs::write(folder.join("README"), "").unwrap();
        assert!(!has_driver_file(&folder), "a file that isn't JSON is a driver");
        fs::write(folder.join("radeon_icd.json"), "{}").unwrap();
        assert!(has_driver_file(&folder));
        assert!(!has_driver_file(&scratch.path("nothing")));
    }

    #[test]
    fn a_name_with_no_version_says_nothing() {
        assert_eq!(version_in_name("libgtk-4.so.1"), None);
        assert_eq!(version_in_name("libgtk-3.so.0.2400.1"), None);
    }
}
