//! What the agent asks its Lens worker for, and what it takes for an answer.
//!
//! Symbols, images, PDBs, dumps and the stacks of live threads are only looked at in the worker, which has
//! the command's user's rights and no more. That user can stop or change it. So its answer is only text
//! about their own program, and is held against what was asked for before the agent uses any of it.
//!
//! Both go over the private pipe as one JSON object, in as many DATA frames as it takes with an empty one at
//! the end.

use super::hang::CapturedThread;
use guesthouse_guest_exec::{Frame, FrameType, MAX_PAYLOAD_LEN};
use serde_json::{Value, json};
use std::collections::HashSet;

/// The most bytes of a question and of an answer.
pub const MAX_ASK_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOLD_BYTES: usize = 8 * 1024 * 1024;
/// The most addresses one question has, and modules they can be in.
pub const MAX_ADDRS: usize = 16_384;
pub const MAX_MODULES: usize = 2_048;
/// The most of one snapshot that is taken.
pub const MAX_PROCESSES: usize = 8;
pub const MAX_THREADS: usize = MAX_PROCESSES * MAX_THREADS_PER_PROCESS;
pub const MAX_THREADS_PER_PROCESS: usize = 32;
pub const MAX_FRAMES: usize = 32;
/// The most processes of a command that are kept, for a dump to be of.
pub const MAX_SEEN: usize = 4_096;
/// The longest name of a frame or a program, and the longest path, in bytes.
pub const MAX_NAME_BYTES: usize = 400;
const MAX_PATH_BYTES: usize = 1_024;

/// Where a module was in a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedModule {
    pub base: u64,
    pub size: u64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// The names of these addresses.
    Names { addrs: Vec<u64>, modules: Vec<AskedModule>, pdb_paths: Vec<String> },
    /// The stacks of all threads of these live processes. No thread is held after `hold_until_ms` of Unix
    /// time, as one that is held when the worker is ended would never go on.
    Threads { pids: Vec<u32>, hold_until_ms: u64, pdb_paths: Vec<String> },
    /// The newest dump Windows wrote of one of these processes since then, in milliseconds of Unix time.
    Dump { pids: Vec<u32>, since_ms: u64, pdb_paths: Vec<String> },
}

/// What a dump says of a process that crashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpTold {
    pub path: String,
    pub pid: u32,
    pub proc_name: String,
    pub exception_code: Option<u32>,
    pub frames: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    /// One for each address, in the order they were asked in. `None` is one without a symbol.
    Names(Vec<Option<String>>),
    Threads(Vec<CapturedThread>),
    /// `None` if there is no such dump.
    Dump(Option<DumpTold>),
    /// Instead of names: none of the PDB paths is a folder or a file on a local drive that the user can read.
    NoFolder,
}

impl Ask {
    pub fn encode(&self) -> Vec<u8> {
        let value = match self {
            Self::Names { addrs, modules, pdb_paths } => {
                let modules: Vec<_> = modules.iter().map(|m| json!([m.base, m.size, m.path])).collect();
                json!({ "ask": "names", "addrs": addrs, "modules": modules, "pdb_paths": pdb_paths })
            }
            Self::Threads { pids, hold_until_ms, pdb_paths } => json!({
                "ask": "threads",
                "pids": pids,
                "hold_until_ms": hold_until_ms,
                "pdb_paths": pdb_paths,
            }),
            Self::Dump { pids, since_ms, pdb_paths } => {
                json!({ "ask": "dump", "pids": pids, "since_ms": since_ms, "pdb_paths": pdb_paths })
            }
        };
        value.to_string().into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let pdb_paths = list(&value["pdb_paths"], usize::MAX, |path| path.as_str().map(str::to_owned))?;
        let pids = || list(&value["pids"], MAX_SEEN, pid_of);
        match value["ask"].as_str()? {
            "names" => {
                let modules = list(&value["modules"], MAX_MODULES, |module| {
                    let path = module[2].as_str()?.to_owned();
                    Some(AskedModule { base: module[0].as_u64()?, size: module[1].as_u64()?, path })
                })?;
                Some(Self::Names {
                    addrs: list(&value["addrs"], MAX_ADDRS, Value::as_u64)?,
                    modules,
                    pdb_paths,
                })
            }
            "threads" => {
                let hold_until_ms = value["hold_until_ms"].as_u64()?;
                Some(Self::Threads { pids: pids()?, hold_until_ms, pdb_paths })
            }
            "dump" => Some(Self::Dump { pids: pids()?, since_ms: value["since_ms"].as_u64()?, pdb_paths }),
            _ => None,
        }
    }

    /// Reads the answer to this. `None` if any of it is not what was asked for.
    pub fn answer(&self, bytes: &[u8]) -> Option<Told> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        match self {
            Self::Names { .. } if value["no_folder"] == true => Some(Told::NoFolder),
            Self::Names { addrs, .. } => {
                let names = list(&value["names"], MAX_ADDRS, |name| match name {
                    Value::Null => Some(None),
                    name => plain(name, MAX_NAME_BYTES).map(Some),
                })?;
                (names.len() == addrs.len()).then_some(Told::Names(names))
            }
            Self::Threads { pids, .. } => {
                let pids: HashSet<u32> = pids.iter().copied().collect();
                let threads = list(&value["threads"], MAX_THREADS, |thread| {
                    Some(CapturedThread {
                        pid: pid_of(&thread["pid"]).filter(|pid| pids.contains(pid))?,
                        proc_name: plain(&thread["proc"], MAX_NAME_BYTES)?,
                        tid: pid_of(&thread["tid"])?,
                        frames: frames_of(&thread["frames"])?,
                    })
                })?;
                Some(Told::Threads(threads))
            }
            Self::Dump { pids, .. } => {
                let dump = &value["dump"];
                if dump.is_null() {
                    return value.get("dump").map(|_| Told::Dump(None));
                }
                Some(Told::Dump(Some(DumpTold {
                    path: plain(&dump["path"], MAX_PATH_BYTES)?,
                    pid: pid_of(&dump["pid"]).filter(|pid| pids.contains(pid))?,
                    proc_name: plain(&dump["proc"], MAX_NAME_BYTES)?,
                    exception_code: match &dump["exception_code"] {
                        Value::Null => None,
                        code => Some(u32::try_from(code.as_u64()?).ok()?),
                    },
                    frames: frames_of(&dump["frames"])?,
                })))
            }
        }
    }
}

impl Told {
    pub fn encode(&self) -> Vec<u8> {
        let short = |frames: &[String]| -> Vec<String> { frames.iter().map(|f| shortened(f)).collect() };
        let value = match self {
            Self::Names(names) => {
                let names: Vec<_> = names.iter().map(|name| name.as_deref().map(shortened)).collect();
                json!({ "names": names })
            }
            Self::NoFolder => json!({ "no_folder": true }),
            Self::Threads(threads) => {
                let threads = threads.iter().map(|thread| {
                    json!({
                        "pid": thread.pid,
                        "proc": shortened(&thread.proc_name),
                        "tid": thread.tid,
                        "frames": short(&thread.frames),
                    })
                });
                json!({ "threads": threads.collect::<Vec<_>>() })
            }
            Self::Dump(dump) => json!({ "dump": dump.as_ref().map(|dump| json!({
                "path": dump.path,
                "pid": dump.pid,
                "proc": shortened(&dump.proc_name),
                "exception_code": dump.exception_code,
                "frames": short(&dump.frames),
            })) }),
        };
        value.to_string().into_bytes()
    }
}

/// The payloads of the DATA frames that say it.
pub fn pieces(said: &[u8]) -> impl Iterator<Item = &[u8]> {
    said.chunks(MAX_PAYLOAD_LEN).chain([&[][..]])
}

/// Puts what `next` brings back together. `None` if the other end is gone before its end, or says something
/// else or more than `most` bytes.
pub fn gather(most: usize, mut next: impl FnMut() -> Option<Frame>) -> Option<Vec<u8>> {
    let mut said = Vec::new();
    loop {
        let frame = next().filter(|frame| frame.kind == FrameType::Data)?;
        if frame.payload.is_empty() {
            return Some(said);
        }
        if said.len() + frame.payload.len() > most {
            return None;
        }
        said.extend_from_slice(&frame.payload);
    }
}

/// Every one of a list has to be good, and there may be no more than `most`.
fn list<T>(value: &Value, most: usize, read: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    value.as_array().filter(|items| items.len() <= most)?.iter().map(read).collect()
}

/// The number of a process or a thread, which is never 0.
fn pid_of(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|&pid| pid != 0)
}

fn frames_of(value: &Value) -> Option<Vec<String>> {
    list(value, MAX_FRAMES, |frame| plain(frame, MAX_NAME_BYTES))
}

/// A text with nothing in it but what can be shown on one line.
fn plain(value: &Value, most: usize) -> Option<String> {
    let text = value.as_str()?;
    (text.len() <= most && !text.chars().any(char::is_control)).then(|| text.to_owned())
}

/// What of a name the agent takes.
fn shortened(name: &str) -> String {
    let name: String = name.chars().filter(|letter| !letter.is_control()).collect();
    name[..name.floor_char_boundary(MAX_NAME_BYTES)].to_owned()
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
