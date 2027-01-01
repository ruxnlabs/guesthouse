//! A command's processes, held together by a cgroup of their own.
//!
//! A process can leave its session and its process group, and its parent can die, but it stays in its
//! cgroup, as do all it starts. So `cgroup.kill` ends the whole tree at once, and `cgroup.events` says
//! when nothing of it is left. Without such a cgroup no command is started: there is no second best.

use crate::sys;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MOUNT: &str = "/sys/fs/cgroup";
const OWN_CGROUP: &str = "/proc/self/cgroup";
/// How long a killed tree has to be gone before that is told. Only a process that hangs in the kernel
/// takes this long.
pub const KILL_FOR: Duration = Duration::from_secs(5);
/// How many times more that is tried before a tree counts as one that can't be ended.
const MORE_TRIES: u32 = 2;
/// How long a process that has ended may still count as one of its cgroup's.
const DYING_FOR: Duration = Duration::from_secs(1);
const REMOVE_FOR: Duration = Duration::from_secs(1);
const FIRST_PAUSE: Duration = Duration::from_millis(1);
const LONGEST_PAUSE: Duration = Duration::from_millis(20);
/// The most read of a file whose text is short.
const MOST_SHORT_FILE_BYTES: u64 = 8192;
/// Maximum PIDs collected from a cgroup tree during Lens polling and hang sampling.
const MAX_CGROUP_PIDS: usize = 1024;
/// Names left over from an agent that was killed. More than this can't be in the way.
const MOST_NAMES_TRIED: usize = 10_000;

static NEXT_NUMBER: AtomicU64 = AtomicU64::new(1);

/// The folder that every command's cgroup is made in.
#[derive(Debug, Clone)]
pub struct Root(PathBuf);

impl Root {
    /// The folder given, or else the agent's own cgroup, once it can hold others.
    pub fn find(given: Option<&Path>) -> Result<Self, String> {
        let folder = match given {
            Some(folder) => folder.to_owned(),
            None => {
                let text = read_short(Path::new(OWN_CGROUP))
                    .map_err(|error| format!("{OWN_CGROUP} can't be read: {error}"))?;
                own_folder(&text).ok_or("the agent isn't in a cgroup v2 of its own")?
            }
        };
        let unusable = |why: &str| format!("the cgroup folder {} can't be used: {why}", folder.display());
        match sys::is_cgroup2(&folder) {
            Ok(true) => {}
            Ok(false) => return Err(unusable("it isn't in a cgroup v2 file system")),
            Err(error) => return Err(unusable(&error.to_string())),
        }
        for file in ["cgroup.kill", "cgroup.events", "cgroup.procs"] {
            if !folder.join(file).exists() {
                return Err(unusable(&format!("it has no {file}")));
            }
        }
        // In any other kind, a new cgroup starts out unable to hold a process.
        match read_short(&folder.join("cgroup.type")) {
            Ok(kind) if kind.trim_end() == "domain" => Ok(Self(folder)),
            Ok(kind) => Err(unusable(&format!("its type is {}", kind.trim_end()))),
            Err(error) => Err(unusable(&error.to_string())),
        }
    }

    /// An empty cgroup. It can fail if the folder isn't the agent's to write in.
    pub fn create(&self, stream_id: u32) -> Result<Group, String> {
        let failed = |error: io::Error| format!("no cgroup can be made in {}: {error}", self.0.display());
        for _ in 0..MOST_NAMES_TRIED {
            let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
            let folder = self.0.join(format!("gh-exec-{stream_id}-{number}"));
            match fs::create_dir(&folder) {
                Ok(()) => {
                    return Group::open(&folder).map_err(|error| {
                        remove(&folder);
                        failed(error)
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(failed(error)),
            }
        }
        Err(failed(io::ErrorKind::AlreadyExists.into()))
    }
}

/// The folder of the cgroup that `/proc/self/cgroup` names in its line for version 2.
fn own_folder(text: &str) -> Option<PathBuf> {
    let path = text.split('\n').find_map(|line| line.strip_prefix("0::/"))?;
    // It is outside of what this process can see, or was removed.
    if path.split('/').any(|part| part == "..") || path.ends_with(" (deleted)") {
        return None;
    }
    Some(Path::new(MOUNT).join(path))
}

/// One command's cgroup. Dropped, it is removed, with whatever still runs in it, so it is never gone
/// before the command's processes are. If they can't be ended, that takes for ever.
pub struct Group {
    folder: PathBuf,
    procs: File,
    kill: File,
    events: File,
}

impl Group {
    fn open(folder: &Path) -> io::Result<Self> {
        let write = |name: &str| OpenOptions::new().write(true).open(folder.join(name));
        Ok(Self {
            folder: folder.to_owned(),
            procs: write("cgroup.procs")?,
            kill: write("cgroup.kill")?,
            events: File::open(folder.join("cgroup.events"))?,
        })
    }

    /// A process that writes [`JOIN`] to it is in the cgroup from then on. The rights to do so were
    /// checked when it was opened, and it closes when a program starts.
    pub fn door(&self) -> io::Result<File> {
        self.procs.try_clone()
    }

    /// Whether any process is in it. If the kernel doesn't say, there may be one.
    pub fn is_populated(&self) -> bool {
        let mut text = [0; 256];
        let read = match self.events.read_at(&mut text, 0) {
            Ok(read) => read,
            // The cgroup was removed, which the kernel only does with an empty one.
            Err(error) if error.raw_os_error() == Some(libc::ENODEV) => return false,
            Err(_) => return true,
        };
        !text[..read].split(|byte| *byte == b'\n').any(|line| line == b"populated 0")
    }

    /// Whether anything but the command's own first process is in it.
    pub fn holds_others(&self, first: Option<u32>) -> bool {
        holds_others(&self.folder, first)
    }

    /// All visible PIDs in this cgroup and its sub-cgroups, sorted and deduplicated.
    pub fn pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        collect_pids(&self.folder, &mut pids);
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Cumulative CPU usage (`usage_usec`) from `cpu.stat`, if available.
    pub fn cpu_usage_usec(&self) -> Option<u64> {
        let text = read_short(&self.folder.join("cpu.stat")).ok()?;
        parse_cpu_usage_usec(&text)
    }

    /// Whether the command left anything running when its first process ended. A process that has just
    /// ended can count as one of the cgroup's for a moment more, and isn't taken for one that runs.
    pub fn has_leftovers(&self, first: Option<u32>) -> bool {
        let until = Instant::now() + DYING_FOR;
        while self.is_populated() {
            if self.holds_others(first) || Instant::now() >= until {
                return true;
            }
            thread::sleep(FIRST_PAUSE);
        }
        false
    }

    /// Kills all that is in it until nothing is left, and says whether it came to that in [`KILL_FOR`].
    /// While `starting` says that a process may still join, an empty cgroup isn't the end.
    pub fn end_all(&self, starting: impl Fn() -> bool) -> bool {
        let until = Instant::now() + KILL_FOR;
        let mut pause = FIRST_PAUSE;
        loop {
            let killed = (&self.kill).write_all(b"1");
            if !starting() && !self.is_populated() {
                return true;
            }
            if Instant::now() >= until {
                let why = killed.err().map(|error| format!(": {error}")).unwrap_or_default();
                crate::log(format_args!("{} still has processes after a kill{why}", self.folder.display()));
                return false;
            }
            thread::sleep(pause);
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// The same for a tree that [`end_all`](Self::end_all) didn't end, with more patience. Only true once
    /// the kernel says that nothing is left. After a false, whoever has the cgroup goes on trying.
    pub fn end_all_for_good(&self, starting: impl Fn() -> bool) -> bool {
        (0..MORE_TRIES).any(|_| self.end_all(&starting))
    }
}

/// What a process writes to a cgroup's [`door`](Group::door) to join it: 0 stands for the writer.
pub const JOIN: &[u8] = b"0";

impl Drop for Group {
    fn drop(&mut self) {
        while self.is_populated() && !self.end_all_for_good(|| false) {}
        remove(&self.folder);
    }
}

/// A command with admin rights can make cgroups below its own, so they are looked through too.
fn holds_others(folder: &Path, first: Option<u32>) -> bool {
    let mut text = String::new();
    let listed = File::open(folder.join("cgroup.procs")).and_then(|mut file| file.read_to_string(&mut text));
    if listed.is_err() {
        // A threaded cgroup doesn't list its processes, and only what the command started makes one.
        return folder.exists();
    }
    let others = text.split_ascii_whitespace().filter_map(|pid| pid.parse().ok());
    // 0 is a process that can't be seen from here, or is gone by now.
    others.into_iter().any(|pid: u32| pid != 0 && Some(pid) != first)
        || folders_in(folder).any(|folder| holds_others(&folder, first))
}

fn collect_pids(folder: &Path, out: &mut Vec<u32>) {
    if out.len() >= MAX_CGROUP_PIDS {
        return;
    }
    read_cgroup_pids(&folder.join("cgroup.procs"), out);
    if out.len() >= MAX_CGROUP_PIDS {
        return;
    }
    for inner in folders_in(folder) {
        if out.len() >= MAX_CGROUP_PIDS {
            break;
        }
        collect_pids(&inner, out);
    }
}

fn read_cgroup_pids(path: &Path, out: &mut Vec<u32>) {
    if out.len() >= MAX_CGROUP_PIDS {
        return;
    }
    let Ok(file) = File::open(path) else {
        return;
    };
    let mut buf = Vec::new();
    // Read one byte past the cap to detect truncation and avoid parsing a partial trailing PID.
    let limit = MOST_SHORT_FILE_BYTES.saturating_add(1);
    if file.take(limit).read_to_end(&mut buf).is_err() {
        return;
    }
    let truncated = buf.len() as u64 > MOST_SHORT_FILE_BYTES;
    if truncated {
        buf.truncate(MOST_SHORT_FILE_BYTES as usize);
    }
    parse_cgroup_pids_bytes(&buf, truncated, MAX_CGROUP_PIDS, out);
}

fn parse_cgroup_pids_bytes(bytes: &[u8], truncated: bool, max_pids: usize, out: &mut Vec<u32>) {
    if out.len() >= max_pids {
        return;
    }
    let slice = if truncated {
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(pos) => &bytes[..=pos],
            None => return,
        }
    } else {
        bytes
    };
    for line in slice.split(|&b| b == b'\n') {
        if out.len() >= max_pids {
            break;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(pid) = trimmed.parse::<u32>()
            && pid != 0
        {
            out.push(pid);
        }
    }
}

fn parse_cpu_usage_usec(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(char::is_whitespace)?;
        (key == "usage_usec").then(|| value.trim().parse().ok()).flatten()
    })
}

fn folders_in(folder: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| entry.path())
}

/// Removes an empty cgroup and those in it. The kernel can call one busy for a moment after its last
/// process ended.
fn remove(folder: &Path) {
    let until = Instant::now() + REMOVE_FOR;
    loop {
        folders_in(folder).for_each(|inner| remove(&inner));
        match fs::remove_dir(folder) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) if error.kind() != io::ErrorKind::ResourceBusy || Instant::now() >= until => {
                return crate::log(format_args!("{} can't be removed: {error}", folder.display()));
            }
            Err(_) => thread::sleep(FIRST_PAUSE),
        }
    }
}

fn read_short(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?.take(MOST_SHORT_FILE_BYTES).read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
#[path = "cgroup_tests.rs"]
pub mod tests;
