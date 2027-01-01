//! Private per-command `KOSM_LENS_DIR` creation without symlink traversal, with guaranteed cleanup.

use crate::sys::{self, Kind};
use std::ffi::{CStr, CString, OsStr};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const MOST_NAME_TRIES: usize = 32;
const CLEANUP_BATCH_ENTRIES: usize = 512;
const MAX_CLEANUP_DEPTH: usize = 1024;
const MAX_OPEN_DIR_FDS: usize = 64;
const MAX_CLEANUP_ENTRIES: usize = 65_536;
const MAX_CLEANUP_OPENS: usize = 131_072;
const STICKY_BIT: u32 = 0o1000;
const GROUP_OTHER_WRITE: u32 = 0o022;

/// An owned `0700` per-command Lens directory removed automatically on drop or [`cleanup`](Self::cleanup).
pub struct LensDir {
    stream_id: u32,
    path: PathBuf,
    parent: OwnedFd,
    name: CString,
    dir: OwnedFd,
    cleaned: bool,
    cleanup_finalized: bool,
}

impl LensDir {
    /// Creates a `0700` directory owned by `uid:gid` under:
    /// 1. `XDG_RUNTIME_DIR/kosmodrom/gh-lens-<stream>-<rand>` (when safe and user-owned)
    /// 2. `/dev/shm/gh-lens-<uid>-<stream>-<rand>`
    /// 3. `/tmp/gh-lens-<uid>-<stream>-<rand>`
    pub fn create(stream_id: u32, uid: u32, gid: u32, xdg_runtime_dir: Option<&OsStr>) -> io::Result<Self> {
        let mut last_err = None;
        if let Some(xdg) = xdg_runtime_dir {
            let xdg_path = Path::new(xdg);
            match open_or_create_xdg_parent(xdg_path, uid, gid) {
                Ok(parent) => {
                    let prefix = format!("gh-lens-{stream_id}");
                    let base = xdg_path.join("kosmodrom");
                    match create_child_dir(stream_id, parent, &base, &prefix, uid, gid) {
                        Ok(dir) => return Ok(dir),
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(err) => last_err = Some(err),
            }
        }

        for fallback in ["/dev/shm", "/tmp"] {
            let base = Path::new(fallback);
            match open_safe_sticky_dir(base, uid) {
                Ok(parent) => {
                    let prefix = format!("gh-lens-{uid}-{stream_id}");
                    match create_child_dir(stream_id, parent, base, &prefix, uid, gid) {
                        Ok(dir) => return Ok(dir),
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(err) => last_err = Some(err),
            }
        }

        Err(last_err.unwrap_or_else(|| io::Error::other("no safe directory available for KOSM_LENS_DIR")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }

    pub fn cleanup(mut self) {
        if let Err(err) = self.try_cleanup() {
            crate::log(format_args!(
                "lens dir for stream {} could not be removed: {:?}",
                self.stream_id,
                err.kind()
            ));
        }
        // Suppress an immediate duplicate walk when `self` drops at the end of this method;
        // `self.cleaned` remains false if removal did not succeed.
        self.cleanup_finalized = true;
    }

    pub fn try_cleanup(&mut self) -> io::Result<()> {
        if self.cleaned {
            return Ok(());
        }
        let _ = sys::chmod_fd(self.dir.as_fd(), 0o700);
        clear_dir_tree(self.dir.as_fd());
        match sys::remove_dir_at(self.parent.as_fd(), &self.name) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            Ok(()) | Err(_) => {
                self.cleaned = true;
                Ok(())
            }
        }
    }
}

impl Drop for LensDir {
    fn drop(&mut self) {
        if !self.cleaned
            && !self.cleanup_finalized
            && let Err(err) = self.try_cleanup()
        {
            crate::log(format_args!(
                "lens dir for stream {} could not be removed: {:?}",
                self.stream_id,
                err.kind()
            ));
        }
    }
}

fn open_or_create_xdg_parent(xdg_path: &Path, uid: u32, gid: u32) -> io::Result<OwnedFd> {
    let xdg_fd = open_dir_nofollow_abs(xdg_path)?;
    let xdg_meta = meta_of(xdg_fd.as_fd())?;
    if !xdg_meta.is_dir() || xdg_meta.uid() != uid || (xdg_meta.mode() & GROUP_OTHER_WRITE) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "XDG_RUNTIME_DIR is not safely user-owned",
        ));
    }

    let kosm_name = c"kosmodrom";
    let mut created = false;
    let kosm_fd = match sys::open_dir_at(xdg_fd.as_fd(), kosm_name) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            sys::mkdir_at(xdg_fd.as_fd(), kosm_name, 0o700)?;
            created = true;
            sys::open_dir_at(xdg_fd.as_fd(), kosm_name)?
        }
        Err(err) => return Err(err),
    };
    let meta = meta_of(kosm_fd.as_fd())?;
    if !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "kosmodrom is not a directory"));
    }
    if created {
        if meta.uid() != sys::effective_uid() && meta.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "created XDG_RUNTIME_DIR/kosmodrom changed owner",
            ));
        }
        ensure_owner_and_mode(kosm_fd.as_fd(), uid, gid, &meta)?;
    } else if meta.uid() != uid || (meta.mode() & GROUP_OTHER_WRITE) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "XDG_RUNTIME_DIR/kosmodrom is not safely user-owned",
        ));
    }
    Ok(kosm_fd)
}

fn open_safe_sticky_dir(path: &Path, child_uid: u32) -> io::Result<OwnedFd> {
    let fd = open_dir_nofollow_abs(path)?;
    let meta = meta_of(fd.as_fd())?;
    let owner_ok = meta.uid() == 0 || meta.uid() == child_uid;
    let mode = meta.mode();
    let write_ok = (mode & GROUP_OTHER_WRITE) == 0 || (mode & STICKY_BIT) != 0;
    if !meta.is_dir() || !owner_ok || !write_ok {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "fallback directory is not safe"));
    }
    Ok(fd)
}

fn open_dir_nofollow_abs(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is not absolute"));
    }
    let mut current = sys::open_start_dir(Path::new("/"))?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains parent traversal"));
            }
            Component::Prefix(_) => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "unexpected path prefix"));
            }
            Component::Normal(part) => {
                let name = CString::new(part.as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul byte in path"))?;
                current = sys::open_dir_at(current.as_fd(), &name)?;
            }
        }
    }
    Ok(current)
}

fn create_child_dir(
    stream_id: u32,
    parent: OwnedFd,
    base: &Path,
    prefix: &str,
    uid: u32,
    gid: u32,
) -> io::Result<LensDir> {
    for _ in 0..MOST_NAME_TRIES {
        let leaf = format!("{prefix}-{:016x}{:016x}", rand_u64(), rand_u64());
        let name = CString::new(leaf.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul byte in directory name"))?;
        match sys::mkdir_at(parent.as_fd(), &name, 0o700) {
            Ok(()) => {
                let dir = match sys::open_dir_at(parent.as_fd(), &name) {
                    Ok(dir) => dir,
                    Err(err) => {
                        let _ = sys::remove_dir_at(parent.as_fd(), &name);
                        return Err(err);
                    }
                };
                let setup = meta_of(dir.as_fd()).and_then(|meta| {
                    let euid = sys::effective_uid();
                    if !meta.is_dir() || (meta.uid() != euid && meta.uid() != uid) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "created Lens directory changed owner",
                        ));
                    }
                    ensure_owner_and_mode(dir.as_fd(), uid, gid, &meta)
                });
                if let Err(err) = setup {
                    let _ = sys::remove_dir_at(parent.as_fd(), &name);
                    return Err(err);
                }
                let path = base.join(&leaf);
                return Ok(LensDir {
                    stream_id,
                    path,
                    parent,
                    name,
                    dir,
                    cleaned: false,
                    cleanup_finalized: false,
                });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

fn ensure_owner_and_mode(fd: BorrowedFd<'_>, uid: u32, gid: u32, meta: &std::fs::Metadata) -> io::Result<()> {
    if sys::effective_uid() == 0 && (meta.uid() != uid || meta.gid() != gid) {
        sys::chown_fd(fd, uid, gid)?;
    }
    sys::chmod_fd(fd, 0o700)
}

fn meta_of(fd: BorrowedFd<'_>) -> io::Result<std::fs::Metadata> {
    let dup = fd.try_clone_to_owned()?;
    let file = std::fs::File::from(dup);
    file.metadata()
}

struct DirFrame {
    name: Option<CString>,
    fd: Option<OwnedFd>,
    pending: Vec<CString>,
    scanned_once: bool,
    might_have_more: bool,
    progress_since_scan: bool,
}

enum DirRef<'a> {
    Borrowed(BorrowedFd<'a>),
    Owned(OwnedFd),
}

impl DirRef<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Borrowed(fd) => *fd,
            Self::Owned(fd) => fd.as_fd(),
        }
    }
}

fn open_dir_recovering(parent: BorrowedFd<'_>, name: &CStr, dir_opens: &mut usize) -> io::Result<OwnedFd> {
    if *dir_opens >= MAX_CLEANUP_OPENS {
        return Err(io::Error::other("cleanup open budget exceeded"));
    }
    *dir_opens += 1;
    let fd = match sys::open_dir_at(parent, name) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            sys::chmod_dir_at_owner_rwx(parent, name)?;
            sys::open_dir_at(parent, name)?
        }
        Err(err) => return Err(err),
    };
    let _ = sys::chmod_fd(fd.as_fd(), 0o700);
    Ok(fd)
}

fn resolve_dir<'a>(
    root: BorrowedFd<'a>,
    stack: &'a [DirFrame],
    target_idx: usize,
    dir_opens: &mut usize,
) -> Option<DirRef<'a>> {
    if target_idx == 0 {
        return Some(DirRef::Borrowed(root));
    }
    if let Some(fd) = &stack[target_idx].fd {
        return Some(DirRef::Borrowed(fd.as_fd()));
    }
    let mut base_idx = target_idx;
    while base_idx > 0 && stack[base_idx].fd.is_none() {
        base_idx -= 1;
    }
    let mut cur = if base_idx == 0 {
        DirRef::Borrowed(root)
    } else {
        DirRef::Borrowed(stack[base_idx].fd.as_ref()?.as_fd())
    };
    for frame in &stack[base_idx + 1..=target_idx] {
        let name = frame.name.as_deref()?;
        let next = open_dir_recovering(cur.as_fd(), name, dir_opens).ok()?;
        cur = DirRef::Owned(next);
    }
    Some(cur)
}

fn remove_file_ok(dir_fd: BorrowedFd<'_>, name: &CStr) -> bool {
    match sys::remove_at(dir_fd, name) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            let _ = sys::chmod_fd(dir_fd, 0o700);
            match sys::remove_at(dir_fd, name) {
                Ok(()) => true,
                Err(retry) => retry.kind() == io::ErrorKind::NotFound,
            }
        }
        Err(_) => false,
    }
}

fn remove_dir_ok(dir_fd: BorrowedFd<'_>, name: &CStr) -> bool {
    match sys::remove_dir_at(dir_fd, name) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            let _ = sys::chmod_fd(dir_fd, 0o700);
            match sys::remove_dir_at(dir_fd, name) {
                Ok(()) => true,
                Err(retry) => retry.kind() == io::ErrorKind::NotFound,
            }
        }
        Err(_) => false,
    }
}

fn clear_dir_tree(root: BorrowedFd<'_>) {
    let mut stack = vec![DirFrame {
        name: None,
        fd: None,
        pending: Vec::new(),
        scanned_once: false,
        might_have_more: false,
        progress_since_scan: false,
    }];
    let mut entries_visited = 0usize;
    let mut dir_opens = 0usize;

    while let Some(top_idx) = stack.len().checked_sub(1) {
        if let Some(entry_name) = stack[top_idx].pending.pop() {
            if entries_visited >= MAX_CLEANUP_ENTRIES {
                break;
            }
            entries_visited += 1;
            let Some(dir_ref) = resolve_dir(root, &stack, top_idx, &mut dir_opens) else {
                stack.pop();
                continue;
            };
            let dir_fd = dir_ref.as_fd();
            match sys::look_at(dir_fd, &entry_name) {
                Ok(Kind::Folder) => {
                    if stack.len() <= MAX_CLEANUP_DEPTH && dir_opens < MAX_CLEANUP_OPENS {
                        match open_dir_recovering(dir_fd, &entry_name, &mut dir_opens) {
                            Ok(sub_fd) => {
                                let cached = (stack.len() < MAX_OPEN_DIR_FDS).then_some(sub_fd);
                                drop(dir_ref);
                                stack.push(DirFrame {
                                    name: Some(entry_name),
                                    fd: cached,
                                    pending: Vec::new(),
                                    scanned_once: false,
                                    might_have_more: false,
                                    progress_since_scan: false,
                                });
                            }
                            Err(_) => {
                                let progressed = remove_dir_ok(dir_fd, &entry_name);
                                drop(dir_ref);
                                if progressed {
                                    stack[top_idx].progress_since_scan = true;
                                }
                            }
                        }
                    } else {
                        let progressed = remove_dir_ok(dir_fd, &entry_name);
                        drop(dir_ref);
                        if progressed {
                            stack[top_idx].progress_since_scan = true;
                        }
                    }
                }
                Ok(_) => {
                    let progressed = remove_file_ok(dir_fd, &entry_name);
                    drop(dir_ref);
                    if progressed {
                        stack[top_idx].progress_since_scan = true;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    drop(dir_ref);
                    stack[top_idx].progress_since_scan = true;
                }
                Err(_) => {}
            }
            continue;
        }

        let need_scan = {
            let frame = &stack[top_idx];
            !frame.scanned_once || (frame.might_have_more && frame.progress_since_scan)
        };
        if need_scan && entries_visited < MAX_CLEANUP_ENTRIES {
            let batch_res = resolve_dir(root, &stack, top_idx, &mut dir_opens).map(|dir_ref| {
                let dir_fd = dir_ref.as_fd();
                let res = match sys::read_dir_names_capped(dir_fd, CLEANUP_BATCH_ENTRIES) {
                    Ok(names) => Ok(names),
                    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                        let _ = sys::chmod_fd(dir_fd, 0o700);
                        sys::read_dir_names_capped(dir_fd, CLEANUP_BATCH_ENTRIES)
                    }
                    Err(err) => Err(err),
                };
                drop(dir_ref);
                res
            });
            let frame = &mut stack[top_idx];
            frame.scanned_once = true;
            frame.progress_since_scan = false;
            match batch_res {
                Some(Ok(names)) if !names.is_empty() => {
                    frame.might_have_more = names.len() == CLEANUP_BATCH_ENTRIES;
                    frame.pending = names;
                    continue;
                }
                _ => {
                    frame.might_have_more = false;
                }
            }
        }

        let finished = stack.pop().expect("non-empty stack");
        drop(finished.fd);
        if let Some(child_name) = finished.name
            && let Some(parent_idx) = stack.len().checked_sub(1)
        {
            let progressed = resolve_dir(root, &stack, parent_idx, &mut dir_opens)
                .is_some_and(|parent_ref| remove_dir_ok(parent_ref.as_fd(), &child_name));
            if progressed {
                stack[parent_idx].progress_since_scan = true;
            }
        }
    }
}

fn rand_u64() -> u64 {
    RandomState::new().build_hasher().finish()
}
