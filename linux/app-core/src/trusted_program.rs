// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Finds the system's programs that put others in a jail or are handed open disks. `PATH` can name any folder, and
//! NixOS has these programs nowhere else, so one is only taken if root alone decides what it is: each folder on
//! the way to it, each link and what the links lead to are root's, and nobody else can write there.
//!
//! The way is walked one part at a time. What a path leads to in the end says nothing of who chose that, as a
//! link in the user's own folder can lead to any program of the system.

use crate::vmm_backend::is_executable_file;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Where programs are looked for before `PATH`, in this order.
pub(crate) const SYSTEM_FOLDERS: [&str; 3] = ["/usr/bin", "/bin", "/run/current-system/sw/bin"];
/// Nix's packages. Those who build them can add to the folder, and its sticky bit keeps them from replacing
/// what root has there.
pub(crate) const STORE: &str = "/nix/store";

const ROOT: u32 = 0;
const OTHERS_WRITE: u32 = 0o022;
const STICKY: u32 = 0o1000;
/// As many as the kernel follows.
const MOST_LINKS: usize = 40;

/// The program of this name in the system's folders or on `PATH`, as [`resolve`] gives it.
pub(crate) fn find(name: &str) -> Option<PathBuf> {
    find_in(name, &env::var_os("PATH").unwrap_or_default(), resolve)
}

fn find_in(name: &str, path: &OsStr, resolve: impl Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
    let folders = SYSTEM_FOLDERS.map(PathBuf::from).into_iter().chain(env::split_paths(path));
    folders.filter_map(|folder| resolve(&folder.join(name))).next()
}

/// The program this absolute path leads to, if only root decides which that is: the last of its files that still
/// has its name. NixOS's `env` leads to one program for all of coreutils, which goes by the name it is started with.
pub(crate) fn resolve(program: &Path) -> Option<PathBuf> {
    follow(program, look).filter(|found| is_executable_file(found))
}

struct Found {
    owner: u32,
    mode: u32,
    /// Where it leads, if it is a link.
    link: Option<PathBuf>,
}

impl Found {
    fn is_roots_alone(&self, at: &Path) -> bool {
        // A link has all bits set. Whoever can write to its folder can put another in its place.
        let kept = self.link.is_some()
            || self.mode & OTHERS_WRITE == 0
            || (at == Path::new(STORE) && self.mode & STICKY != 0);
        self.owner == ROOT && kept
    }
}

fn look(at: &Path) -> Option<Found> {
    let found = fs::symlink_metadata(at).ok()?;
    let link = found.is_symlink().then(|| fs::read_link(at)).transpose().ok()?;
    Some(Found { owner: found.uid(), mode: found.mode(), link })
}

fn follow(path: &Path, look: impl Fn(&Path) -> Option<Found>) -> Option<PathBuf> {
    let top = Path::new("/");
    if !path.is_absolute() || !look(top)?.is_roots_alone(top) {
        return None;
    }
    // The way so far, on which there is no link, so a `..` is the folder above.
    let mut at = top.to_owned();
    let mut left = parts_last_first(path);
    let mut links = 0;
    let mut named = None;
    while let Some(part) = left.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(part);
        let found = look(&next)?;
        if !found.is_roots_alone(&next) {
            return None;
        }
        if left.is_empty() && next.file_name() == path.file_name() {
            named = Some(next.clone());
        }
        let Some(to) = found.link else {
            at = next;
            continue;
        };
        links += 1;
        if links > MOST_LINKS {
            return None;
        }
        if to.is_absolute() {
            at = top.to_owned();
        }
        left.extend(parts_last_first(&to));
    }
    named.or(Some(at))
}

fn parts_last_first(path: &Path) -> Vec<OsString> {
    let parts = path.components().rev();
    parts
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .map(|part| part.as_os_str().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    const USER: u32 = 1000;
    const LINK: u32 = 0o777;

    /// A made-up system: root's own with one user, a store, and links that are root's and that aren't.
    fn system(at: &Path) -> Option<Found> {
        let (owner, mode, link) = match at.to_str()? {
            "/" | "/usr" | "/usr/bin" | "/usr/lib" | "/home" | "/run" | "/nix" | "/opt" => (ROOT, 0o755, ""),
            "/usr/bin/true" | "/usr/bin/bwrap" | "/usr/lib/multi" => (ROOT, 0o755, ""),
            "/bin" => (ROOT, LINK, "usr/bin"),
            "/usr/bin/env" => (ROOT, LINK, "../lib/multi"),
            "/nix/store" => (ROOT, 0o1775, ""),
            "/nix/store/sys" | "/nix/store/sys/bin" | "/nix/store/b" | "/nix/store/b/bwrap" => {
                (ROOT, 0o555, "")
            }
            "/nix/store/sys/bin/bwrap" => (ROOT, LINK, "/nix/store/b/bwrap"),
            "/run/current" => (ROOT, LINK, "/nix/store/sys"),
            "/home/u" | "/home/u/own" => (USER, 0o755, ""),
            "/home/u/bwrap" => (USER, LINK, "/usr/bin/true"),
            "/tmp" => (ROOT, 0o1777, ""),
            "/tmp/bwrap" => (USER, LINK, "/usr/bin/true"),
            "/tmp/roots" => (ROOT, LINK, "/usr/bin/true"),
            "/opt/group" => (ROOT, 0o775, ""),
            "/opt/group/bwrap" => (ROOT, 0o755, ""),
            "/opt/written" => (ROOT, 0o757, ""),
            // Root's, and through a folder where the user decides what is next.
            "/opt/by-user" => (ROOT, LINK, "/home/u/bwrap"),
            "/opt/users-link" => (USER, LINK, "/usr/bin/bwrap"),
            "/opt/loop" => (ROOT, LINK, "loop"),
            _ => return None,
        };
        Some(Found { owner, mode, link: (!link.is_empty()).then(|| link.into()) })
    }

    #[test]
    fn a_program_is_only_taken_where_root_alone_decides_which_it_is() {
        for (path, found) in [
            ("/usr/bin/bwrap", Some("/usr/bin/bwrap")),
            ("/bin/bwrap", Some("/usr/bin/bwrap")),
            ("/usr/bin/env", Some("/usr/bin/env")),
            ("/bin/env", Some("/usr/bin/env")),
            ("/nix/store/b/bwrap", Some("/nix/store/b/bwrap")),
            ("/run/current/bin/bwrap", Some("/nix/store/b/bwrap")),
            ("/usr/lib/../bin/./bwrap", Some("/usr/bin/bwrap")),
            // Each of these ends at a program of root's.
            ("/home/u/bwrap", None),
            ("/home/u/../../usr/bin/bwrap", None),
            ("/tmp/bwrap", None),
            ("/tmp/roots", None),
            ("/opt/group/bwrap", None),
            ("/opt/by-user", None),
            ("/opt/users-link", None),
            // And these nowhere, or at what others can write to.
            ("/opt/written", None),
            ("/opt/loop", None),
            ("/usr/bin/missing", None),
            ("usr/bin/bwrap", None),
        ] {
            assert_eq!(follow(Path::new(path), system).as_deref(), found.map(Path::new), "{path}");
        }
        let writable = |at: &Path| system(at).map(|found| Found { mode: found.mode & !STICKY, ..found });
        assert_eq!(follow(Path::new("/nix/store/b/bwrap"), writable), None, "a store without the sticky bit");
        let not_roots = |at: &Path| system(at).map(|found| Found { owner: USER, ..found });
        assert_eq!(follow(Path::new("/usr/bin/bwrap"), not_roots), None);
    }

    #[test]
    fn a_folder_on_the_path_that_is_not_roots_is_passed_over() {
        let found = |name: &str, path: &str| {
            // As on NixOS, which has no bubblewrap in the system's folders.
            let elsewhere = |program: &Path| {
                let is_usual = SYSTEM_FOLDERS.iter().any(|folder| program.starts_with(folder));
                follow(program, system).filter(|_| !is_usual)
            };
            find_in(name, OsStr::new(path), elsewhere)
        };
        let nix = "/home/u:/tmp::bin:/run/current/bin:/nix/store/b";
        assert_eq!(found("bwrap", nix), Some("/nix/store/b/bwrap".into()));
        assert_eq!(found("bwrap", "/home/u:/tmp:/opt/group"), None);
        // The system's own is taken before any that `PATH` names.
        let first = find_in("bwrap", OsStr::new("/nix/store/b"), |program| follow(program, system));
        assert_eq!(first, Some("/usr/bin/bwrap".into()));
    }

    #[test]
    fn a_link_of_the_users_to_a_program_of_the_system_is_refused_on_a_real_drive() {
        let scratch = Scratch::new();
        let link = scratch.path("bwrap");
        std::os::unix::fs::symlink("/usr/bin/true", &link).unwrap();
        assert_eq!(resolve(&link), None);
        assert_eq!(resolve(&scratch.program("own", "#!/bin/sh\nexit 0\n")), None);
        // In a container the system's files can be another's than root's.
        let owners = ["/", "/usr", "/usr/bin", "/usr/bin/true"].map(|at| look(Path::new(at)).unwrap().owner);
        if owners == [ROOT; 4] {
            // One program can be all of coreutils, and is then still named by its link.
            let found = resolve(Path::new("/usr/bin/true")).unwrap();
            assert_eq!(found.file_name().unwrap(), "true");
            assert_eq!(fs::canonicalize(found).unwrap(), fs::canonicalize("/usr/bin/true").unwrap());
            assert_eq!(resolve(Path::new("/usr/bin")), None, "no program");
        }
    }
}
