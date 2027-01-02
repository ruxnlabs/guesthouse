//! The folder of AMD's driver that the guest gets. The AMD daemon tells Windows where each driver is
//! by its file name in that one folder, so every file it names has to be in it.
//!
//! AMD's package for RDNA1 and RDNA2 keeps them in the user-mode driver's folder, all but OpenCL. The
//! package for RDNA3 and later keeps Vulkan and OpenGL as components of their own too. A component is
//! in a folder beside that one, which AMD's installer puts in place separately. Their files are added
//! to the user-mode driver's folder here, so the guest gets one complete folder from either package.

use crate::failure::Result;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// A component with a folder of its own, and the starts of the names of its files the guest gets.
struct Component {
    folder: &'static str,
    wanted: &'static [&'static str],
}

/// Every file of a component.
const ALL: &[&str] = &[""];
/// Vulkan, OpenGL and OpenCL. OpenCL's folder has HIP's runtime as well, which programs look for in
/// Windows' system folders and would not find here. Of it the guest gets OpenCL's driver and the
/// compilers the driver loads: `amd_comgr`, whose number in the name differs between the packages,
/// and `amdhsail`, which only the older cards' has. AMD's installer puts `amd_comgr` in the system
/// folders, but the driver finds it beside itself, so those stay as they are.
const COMPONENTS: [Component; 3] = [
    Component { folder: "amdvlk", wanted: ALL },
    Component { folder: "amdogl", wanted: ALL },
    Component { folder: "amdocl", wanted: &["amdocl", "amd_comgr", "amdhsail"] },
];
/// What a component has only for installing it, which nothing in the guest reads.
const INSTALL_ONLY: [&str; 2] = ["inf", "cat"];
/// Every file the AMD daemon names to Windows: the Direct3D drivers, the kernel driver the adapter is
/// said to have, and the Vulkan, OpenGL and OpenCL drivers. A test holds the daemon to this list.
pub const NAMED_FILES: [&str; 15] = [
    "amdxc64.dll",
    "amdxc32.dll",
    "amdxx64.dll",
    "amdxx32.dll",
    "atidx9loader64.dll",
    "atidx9loader32.dll",
    "amdkmdag.sys",
    "amd-vulkan64.json",
    "amd-vulkan32.json",
    "atig6pxx.dll",
    "atiglpxx.dll",
    "atio6axx.dll",
    "atioglxx.dll",
    "amdocl64.dll",
    "amdocl32.dll",
];
/// Vulkan's manifests name the library the loader opens, beside them.
const VULKAN_MANIFESTS: [&str; 2] = ["amd-vulkan64.json", "amd-vulkan32.json"];
const SAME_FOLDER: &str = ".\\";
/// A copy is written under this name first, so a half-made one is never taken for the file.
const PART: &str = ".part";

impl Component {
    /// Whether the guest gets the file `name` of this component. Windows' file names ignore case.
    fn gives(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        let install_only =
            name.rsplit_once('.').is_some_and(|(_, extension)| INSTALL_ONLY.contains(&extension));
        !install_only && self.wanted.iter().any(|start| name.starts_with(start))
    }
}

/// Adds the files of the components beside `user_driver` to it. A file already there stays, as the
/// user-mode driver's own copy is the one it was built with. Doing it again changes nothing.
pub fn add_components(user_driver: &Path) -> Result<()> {
    let Some(driver) = user_driver.parent() else { return Ok(()) };
    for component in COMPONENTS {
        let Ok(entries) = fs::read_dir(driver.join(component.folder)) else { continue };
        for entry in entries.flatten() {
            let from = entry.path();
            let to = user_driver.join(entry.file_name());
            let given = component.gives(&entry.file_name().to_string_lossy());
            if given && from.is_file() && !to.exists() {
                link_or_copy(&from, &to)?;
            }
        }
    }
    Ok(())
}

/// A link where it can be, as the files are big and nothing writes to them.
fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    let part = to.with_file_name(format!("{}{PART}", to.file_name().unwrap_or_default().to_string_lossy()));
    fs::copy(from, &part)?;
    fs::rename(&part, to)?;
    Ok(())
}

/// The libraries a Vulkan manifest in the folder names, for its driver and its layer.
fn manifest_libraries(user_driver: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for manifest in VULKAN_MANIFESTS {
        let Ok(text) = fs::read_to_string(user_driver.join(manifest)) else { continue };
        let Ok(manifest) = serde_json::from_str::<Value>(&text) else { continue };
        for part in ["ICD", "layer"] {
            if let Some(path) = manifest[part]["library_path"].as_str() {
                found.push(path.strip_prefix(SAME_FOLDER).unwrap_or(path).to_owned());
            }
        }
    }
    found.dedup();
    found
}

/// The files Windows will be told to load that aren't in the folder.
pub fn missing_files(user_driver: &Path) -> Vec<String> {
    let mut wanted: Vec<String> = NAMED_FILES.iter().map(|name| (*name).to_owned()).collect();
    wanted.extend(manifest_libraries(user_driver));
    wanted.retain(|name| !user_driver.join(name).is_file());
    wanted
}

/// Says what the folder lacks, if it lacks anything.
pub fn folder_problem(user_driver: &Path) -> Option<String> {
    let missing = missing_files(user_driver);
    (!missing.is_empty()).then(|| {
        format!(
            "AMD's display driver lacks {}, which Windows is told to load, so Vulkan, OpenGL or OpenCL \
             won't work.",
            missing.join(", ")
        )
    })
}

#[cfg(test)]
pub mod stand_in {
    use super::*;
    use crate::testing::Scratch;

    /// A Vulkan manifest whose driver and layer are `library`, beside it, as AMD's are.
    pub fn manifest(library: &str) -> String {
        let path = format!("{SAME_FOLDER}{library}");
        guesthouse_basics::json_text::compact(
            &serde_json::json!({"ICD": {"library_path": path}, "layer": {"library_path": path}}),
        )
    }

    /// The files of each kind, laid out as AMD's packages for 26.10.2 have them: the Direct3D and
    /// kernel drivers and OpenGL's loaders in the user-mode driver's folder, and Vulkan, OpenGL and
    /// OpenCL with their install files and a tool they all carry.
    const USER_DRIVER_FILES: [&str; 10] = [
        "amdxc64.dll",
        "amdxc32.dll",
        "amdxx64.dll",
        "amdxx32.dll",
        "atidx9loader64.dll",
        "atidx9loader32.dll",
        "amdkmdag.sys",
        "atig6pxx.dll",
        "atiglpxx.dll",
        "regamdcomp.exe",
    ];
    const VULKAN_FILES: [&str; 6] =
        ["amdvlk64.dll", "amdvlk32.dll", "vulkan64.dll", "amdvlk.inf", "amdvlk.cat", "regamdcomp.exe"];
    const OPENGL_FILES: [&str; 5] =
        ["atio6axx.dll", "atioglxx.dll", "amdogl.inf", "amdogl.cat", "regamdcomp.exe"];
    /// OpenCL's folder in either package, with HIP's runtime and a tool.
    const OPENCL_FILES: [&str; 8] = [
        "amdocl64.dll",
        "amdocl32.dll",
        "amd_comgr32.dll",
        "amdhip64_6.dll",
        "clinfo.exe",
        "amdocl.inf",
        "amdocl.cat",
        "regamdcomp.exe",
    ];
    /// The compilers the newer cards' OpenCL folder has besides, and the older cards'.
    const NEWER_COMPILERS: [&str; 2] = ["amd_comgr_2.dll", "amd_comgr_3.dll"];
    const OLDER_COMPILERS: [&str; 3] = ["amd_comgr_2.dll", "amdhsail64.dll", "amdhsail32.dll"];

    /// Writes the user-mode driver's folder `folder`, with Vulkan and OpenGL beside it or inside it and
    /// OpenCL beside it, in the display driver's folder `driver` of `scratch`. Each file holds its own
    /// path.
    pub fn lay_out_driver(scratch: &Scratch, driver: &str, folder: &str, components_inside: bool) {
        let write = |path: String| {
            scratch.write(&path, &path);
        };
        for name in USER_DRIVER_FILES {
            write(format!("{driver}/{folder}/{name}"));
        }
        let place = |component: &str| {
            if components_inside { format!("{driver}/{folder}") } else { format!("{driver}/{component}") }
        };
        for (component, files) in [("amdvlk", &VULKAN_FILES[..]), ("amdogl", &OPENGL_FILES[..])] {
            for name in files {
                // The older cards' folder has no component install files.
                let skipped = name.ends_with(".inf") || name.ends_with(".cat") || *name == "regamdcomp.exe";
                if !(components_inside && skipped) {
                    write(format!("{}/{name}", place(component)));
                }
            }
        }
        let vulkan = place("amdvlk");
        scratch.write(&format!("{vulkan}/amd-vulkan64.json"), manifest("amdvlk64.dll"));
        scratch.write(&format!("{vulkan}/amd-vulkan32.json"), manifest("amdvlk32.dll"));
        let compilers = if components_inside { &OLDER_COMPILERS[..] } else { &NEWER_COMPILERS[..] };
        for name in OPENCL_FILES.iter().chain(compilers) {
            write(format!("{driver}/amdocl/{name}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::lay_out_driver;
    use super::*;
    use crate::testing::Scratch;
    use regex::Regex;
    use std::collections::BTreeSet;

    const NEWER: &str = "Display/WT6A_INF";
    const OLDER: &str = "Display2/WT6A_INF";

    fn names(folder: &Path) -> BTreeSet<String> {
        let entries = fs::read_dir(folder).unwrap().flatten();
        entries.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn the_newer_cards_folder_lacks_vulkan_opengl_and_opencl_until_their_components_are_added() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, NEWER, "B026716", false);
        let folder = scratch.path(&format!("{NEWER}/B026716"));
        let missing = missing_files(&folder);
        for name in ["amd-vulkan64.json", "amd-vulkan32.json", "atio6axx.dll", "atioglxx.dll", "amdocl64.dll"]
        {
            assert!(missing.contains(&name.to_owned()), "{name} in {missing:?}");
        }
        assert!(folder_problem(&folder).unwrap().contains("atio6axx.dll"));
        add_components(&folder).unwrap();
        assert_eq!(missing_files(&folder), Vec::<String>::new());
        assert!(folder.join("amdvlk64.dll").is_file() && folder.join("amdvlk32.dll").is_file());
        assert!(folder.join("vulkan64.dll").is_file(), "all of a component, as the older folder has");
        for name in ["amdocl64.dll", "amdocl32.dll", "amd_comgr_3.dll", "amd_comgr32.dll"] {
            assert!(folder.join(name).is_file(), "{name}");
        }
        let left_out = [
            "amdvlk.inf",
            "amdvlk.cat",
            "amdogl.inf",
            "amdocl.inf",
            "amdocl.cat",
            "amdhip64_6.dll",
            "clinfo.exe",
        ];
        for name in left_out {
            assert!(!folder.join(name).exists(), "{name}");
        }
        let kept = fs::read_to_string(folder.join("regamdcomp.exe")).unwrap();
        assert!(kept.ends_with("B026716/regamdcomp.exe"), "the folder's own copy stays: {kept}");
    }

    #[test]
    fn the_older_cards_folder_lacks_only_opencl_and_its_compilers() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, OLDER, "B026715", true);
        let folder = scratch.path(&format!("{OLDER}/B026715"));
        let before = names(&folder);
        assert_eq!(missing_files(&folder), ["amdocl64.dll", "amdocl32.dll"]);
        add_components(&folder).unwrap();
        assert_eq!(missing_files(&folder), Vec::<String>::new());
        let added: Vec<String> = names(&folder).difference(&before).cloned().collect();
        assert_eq!(
            added,
            [
                "amd_comgr32.dll",
                "amd_comgr_2.dll",
                "amdhsail32.dll",
                "amdhsail64.dll",
                "amdocl32.dll",
                "amdocl64.dll"
            ]
        );
    }

    #[test]
    fn a_component_s_file_is_known_in_any_case_of_its_name() {
        let opencl = &COMPONENTS[2];
        assert!(opencl.gives("AMDOCL64.DLL") && opencl.gives("amd_comgr_4.dll"));
        assert!(!opencl.gives("AMDOCL.INF") && !opencl.gives("amd_opencl64.dll"));
    }

    #[test]
    fn adding_the_components_again_changes_nothing() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, NEWER, "B026716", false);
        let folder = scratch.path(&format!("{NEWER}/B026716"));
        add_components(&folder).unwrap();
        let once = names(&folder);
        add_components(&folder).unwrap();
        assert_eq!(names(&folder), once);
        assert!(!once.iter().any(|name| name.ends_with(PART)));
    }

    #[test]
    fn a_library_a_vulkan_manifest_names_has_to_be_there() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, OLDER, "B026715", true);
        let folder = scratch.path(&format!("{OLDER}/B026715"));
        add_components(&folder).unwrap();
        fs::remove_file(folder.join("amdvlk32.dll")).unwrap();
        assert_eq!(missing_files(&folder), ["amdvlk32.dll"]);
    }

    /// The file names in the daemon's answers, from its source: a name the daemon gives that isn't
    /// here would never be checked for.
    #[test]
    fn the_named_files_are_the_ones_the_daemon_names() {
        let file_name = Regex::new(r#""([A-Za-z0-9_-]+\.(?:dll|json|sys))""#).unwrap();
        let mut named = BTreeSet::new();
        for source in ["guest_driver.rs", "api_drivers.rs"] {
            let path = format!("{}/../backend-amd/src/protocol/{source}", env!("CARGO_MANIFEST_DIR"));
            let text = fs::read_to_string(path).unwrap();
            named.extend(file_name.captures_iter(&text).map(|found| found[1].to_owned()));
        }
        let ours: BTreeSet<String> = NAMED_FILES.iter().map(|name| (*name).to_owned()).collect();
        assert_eq!(named, ours);
    }
}
