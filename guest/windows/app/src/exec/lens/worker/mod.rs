//! The Lens worker: this program again, as the command's user, for one question of the agent's. All that
//! opens an image, a PDB or a dump, or looks into a live process, is done here with that user's rights.
//!
//! It never waits for more than the agent's question. The agent ends it when it takes too long.

mod dbghelp;
mod dump;
mod dump_stack;
mod files;
mod stack;
mod threads;

use super::ask::{Ask, AskedModule, MAX_ASK_BYTES, Told, gather, pieces};
use super::symbols::ModuleMap;
use crate::broker::SYSTEM_SID;
use crate::exec::command::is_pipe_name;
use crate::exec::frames::{Frames, STREAM};
use crate::helper::windows::pipe::SessionPipe;
use dbghelp::{DbgHelp, Symbols, load_dbghelp};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{FrameType, Hello, encode_frame};

const USAGE_ERROR: i32 = 64;
const NOT_ANSWERED: i32 = 1;

/// Stands for the process the addresses are of, which may be over. It is no handle.
const PROCESS_OF_ADDRS: usize = 0x2468;
/// The most modules that are loaded for one question about addresses.
const MAX_LOADED: usize = 256;

/// Answers the agent's question on this pipe; the exit code.
pub fn run(words: &[String]) -> i32 {
    let [name] = words else { return USAGE_ERROR };
    if !is_pipe_name(name) {
        return USAGE_ERROR;
    }
    let pipe = SessionPipe::open(&format!(r"\\.\pipe\{name}"), SYSTEM_SID);
    pipe.and_then(|pipe| answer(&pipe)).map_or(NOT_ANSWERED, |()| 0)
}

fn answer(pipe: &SessionPipe) -> Option<()> {
    // Windows tells the agent who this is once it read something.
    pipe.write(&encode_hello(&Hello::new(0, 1))).then_some(())?;
    let mut frames = Frames::new();
    let asked = gather(MAX_ASK_BYTES, || frames.next(|buffer| pipe.read(buffer)).ok().flatten())?;
    let told = told(&Ask::decode(&asked)?).encode();
    let mut frames = pieces(&told).map(|piece| encode_frame(FrameType::Data, STREAM, piece));
    frames.all(|frame| frame.is_ok_and(|frame| pipe.write(&frame))).then_some(())
}

fn told(ask: &Ask) -> Told {
    let api = load_dbghelp();
    match ask {
        Ask::Names { addrs, modules, pdb_paths } => {
            let folders = pdb_folders(pdb_paths);
            if folders.is_empty() {
                return Told::NoFolder;
            }
            let named = api.and_then(|api| names_of(&api, addrs, modules, &folders));
            Told::Names(named.unwrap_or_else(|| vec![None; addrs.len()]))
        }
        Ask::Threads { pids, hold_until_ms, pdb_paths } => {
            let folders = pdb_folders(pdb_paths);
            let threads = api.map(|api| threads::threads_of(&api, pids, *hold_until_ms, &folders));
            Told::Threads(threads.unwrap_or_default())
        }
        Ask::Dump { pids, since_ms, pdb_paths } => {
            Told::Dump(dump::dump_of(api.as_ref(), pids, *since_ms, &pdb_folders(pdb_paths)))
        }
    }
}

fn pdb_folders(paths: &[String]) -> String {
    files::verified_local_pdb_search_path(paths)
}

/// `None` if Windows' `dbghelp.dll` can't be used.
fn names_of(
    api: &DbgHelp,
    addrs: &[u64],
    modules: &[AskedModule],
    search_path: &str,
) -> Option<Vec<Option<String>>> {
    let mut map = ModuleMap::default();
    for module in modules {
        map.insert(module.base, module.size, &module.path);
    }
    let process = std::ptr::without_provenance_mut(PROCESS_OF_ADDRS);
    let mut symbols = Symbols::open(api, process, search_path)?;
    for range in map.ranges_of(addrs).into_iter().take(MAX_LOADED) {
        symbols.load(range.base, range.size, &range.image_path);
    }
    symbols.load_pdbs(addrs, &map);
    Some(addrs.iter().map(|&addr| symbols.name_of(addr, &map)).collect())
}
