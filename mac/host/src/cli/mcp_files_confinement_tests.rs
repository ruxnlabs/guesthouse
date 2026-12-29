// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What an MCP client may name inside its folder, and which folders may be one at all.

use super::*;
use crate::cli::mcp_agent::Code;
use crate::store::McpFolderMode;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

struct Env {
    tmp: tempfile::TempDir,
    machines: PathBuf,
}

impl Env {
    /// A machines folder, and beside it `work`, which holds a bit of everything.
    fn new() -> Self {
        let tmp = tempfile::Builder::new().prefix("ghmf").tempdir_in("/tmp").unwrap();
        let machines = tmp.path().join("Support/Machines");
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(tmp.path().join("Support/Run/vm")).unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(work.join("dir/sub")).unwrap();
        fs::create_dir_all(work.join(".git/refs")).unwrap();
        fs::write(work.join("dir/file"), b"data").unwrap();
        fs::write(work.join(".env"), b"k=v").unwrap();
        fs::write(work.join("dir/.env"), b"k=v").unwrap();
        fs::write(tmp.path().join("outside"), b"secret").unwrap();
        symlink("dir", work.join("dirlink")).unwrap();
        symlink("../outside", work.join("filelink")).unwrap();
        symlink("nowhere", work.join("dangling")).unwrap();
        Self { tmp, machines }
    }

    fn real(&self, name: &str) -> String {
        self.tmp.path().canonicalize().unwrap().join(name).to_str().unwrap().to_owned()
    }

    fn folder_at(path: String, hidden: bool) -> McpFolder {
        McpFolder { name: "work".into(), path, mode: McpFolderMode::ReadWrite, hidden }
    }

    /// How each of the four ways to open `path` ends: file in, file out, folder in, folder out.
    fn ask(&self, folder: &McpFolder, path: &str) -> [Result<(), Code>; 4] {
        let code = |refusal: Refusal| refusal.code;
        [
            open_source(&self.machines, folder, path).map(drop).map_err(code),
            open_target(&self.machines, folder, path).map(drop).map_err(code),
            open_source_dir(&self.machines, folder, path).map(drop).map_err(code),
            open_target_dir(&self.machines, folder, path).map(drop).map_err(code),
        ]
    }
}

const INVALID: Result<(), Code> = Err(Code::InvalidArgument);
const DENIED: Result<(), Code> = Err(Code::PermissionDenied);
const MISSING: Result<(), Code> = Err(Code::NotFound);

#[test]
fn only_a_folder_that_goes_in_may_be_the_dot() {
    let env = Env::new();
    for hidden in [false, true] {
        let folder = Env::folder_at(env.real("work"), hidden);
        assert_eq!(env.ask(&folder, "."), [INVALID, INVALID, Ok(()), INVALID]);
        let opened = open_source_dir(&env.machines, &folder, ".").unwrap_or_else(|_| panic!("it is there"));
        assert_eq!(opened.basename, None);
        assert_eq!(opened.dir.real_path().unwrap(), Path::new(&folder.path));
        for near in ["./", "./.", "./dir", "dir/.", "dir/", "", "dir//file", "dir\\file", "a\0b"] {
            assert_eq!(env.ask(&folder, near), [INVALID; 4], "{near:?}");
        }
        for out in ["..", "../outside", "dir/../..", "/etc", "C:x", "..\\x"] {
            assert_eq!(env.ask(&folder, out), [DENIED; 4], "{out:?}");
        }
    }
}

#[test]
fn hidden_names_need_a_folder_that_allows_them() {
    let env = Env::new();
    let plain = Env::folder_at(env.real("work"), false);
    for path in [".env", ".git", ".git/refs", "dir/.env", ".new", "dir/.new/x"] {
        assert_eq!(env.ask(&plain, path), [DENIED; 4], "{path}");
    }
    let hidden = Env::folder_at(env.real("work"), true);
    assert_eq!(env.ask(&hidden, ".env"), [Ok(()), Ok(()), INVALID, INVALID]);
    assert_eq!(env.ask(&hidden, "dir/.env"), [Ok(()), Ok(()), INVALID, INVALID]);
    assert_eq!(env.ask(&hidden, ".git/refs"), [INVALID, INVALID, Ok(()), INVALID]);
    assert_eq!(env.ask(&hidden, ".new"), [MISSING, Ok(()), MISSING, Ok(())]);
}

#[test]
fn links_are_never_followed_and_nothing_is_there_to_overwrite() {
    let env = Env::new();
    let folder = Env::folder_at(env.real("work"), true);
    for link in ["dirlink", "filelink", "dangling", "dirlink/file", "dirlink/sub", "dirlink/new"] {
        assert_eq!(env.ask(&folder, link), [DENIED; 4], "{link}");
    }
    assert_eq!(env.ask(&folder, "dir"), [INVALID, INVALID, Ok(()), INVALID]);
    assert_eq!(env.ask(&folder, "dir/file"), [Ok(()), Ok(()), INVALID, INVALID]);
    assert_eq!(env.ask(&folder, "dir/new"), [MISSING, Ok(()), MISSING, Ok(())]);
    assert_eq!(env.ask(&folder, "none/new"), [MISSING; 4]);

    // The folder itself was changed for a link since it was added.
    fs::rename(env.real("work"), env.real("moved")).unwrap();
    symlink("moved", env.real("work")).unwrap();
    for path in [".", "dir", "dir/file", "dir/new"] {
        assert!(
            open_source_dir(&env.machines, &folder, path).is_err_and(|r| r.code == Code::PermissionDenied)
        );
    }
    fs::remove_file(env.real("work")).unwrap();
    assert_eq!(env.ask(&folder, "dir/new"), [MISSING; 4]);
}

#[test]
fn no_spelling_of_a_path_makes_guesthouses_own_folders_one() {
    let env = Env::new();
    let refused = |path: &str| {
        assert!(open_folder(&env.machines, path).is_err(), "{path} can't be a folder");
        // Neither if the settings were edited by hand.
        let folder = Env::folder_at(path.to_owned(), true);
        assert!(open_source_dir(&env.machines, &folder, ".").is_err(), "{path}");
        assert!(open_target_dir(&env.machines, &folder, "new").is_err(), "{path}");
    };
    // The same folder by its firmlink: `/private` is one into the Data volume.
    let alias = |path: &str| format!("/System/Volumes/Data{path}");
    assert!(fs::metadata(alias(&env.real("work"))).is_ok(), "the alias leads there");
    for ours in ["", "Support", "Support/Machines", "Support/Run", "Support/Run/vm"] {
        let path = env.real(ours);
        let path = path.trim_end_matches('/');
        refused(path);
        refused(&alias(path));
        // Upper and lower case are one on most Macs; where not, there is no such folder.
        refused(&path.replace("Support", "sUPPORT").replace("/private", "/PRIVATE"));
    }
    for system in ["/", "/System", "/System/Volumes", "/System/Volumes/Data", "/Users", &alias("/Users")] {
        refused(system);
    }
    for unclear in ["work", "", "/tmp/../tmp", "/./tmp"] {
        refused(unclear);
    }

    // By its alias a harmless folder is kept under its one real path, and used under no other.
    let work = env.real("work");
    let (_, real) = open_folder(&env.machines, &alias(&work)).unwrap_or_else(|_| panic!("it is harmless"));
    let by_alias = Env::folder_at(alias(&work), true);
    let through_alias = env.ask(&by_alias, "dir/new");
    if real == Path::new(&work) {
        assert_eq!(through_alias, [DENIED; 4]);
    } else {
        assert_eq!(real, Path::new(&by_alias.path));
    }
}
