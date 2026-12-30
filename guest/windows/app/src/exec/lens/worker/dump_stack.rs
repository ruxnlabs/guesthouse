//! The stack of the thread that crashed, from a dump. The dump is read in pieces as the stack is unwound, and
//! what it left out of an image comes from the image's own file.

use super::super::minidump::{DumpMemRange, ParsedMinidump, parse_minidump, read_virtual_memory};
use super::super::pe_debug::{
    PeSection, function_entry, parse_pe_sections, read_function_table, read_pe_virtual_memory,
};
use super::super::symbols::ModuleMap;
use super::dbghelp::{DbgHelp, Symbols};
use super::stack::{ProcessOver, Registers, walk};
use std::cell::RefCell;
use std::ffi::c_void;
use std::fs::File;
use windows_sys::Win32::Foundation::{FALSE, HANDLE, TRUE};
use windows_sys::core::BOOL;

/// Stands for the process that is over. It is no handle, and nothing asks Windows for it.
const PROCESS_OF_DUMP: usize = 0x1337;

/// How long an entry of an image's table of functions is.
#[cfg(target_arch = "x86_64")]
const FUNCTION_ENTRY: usize = 12;
#[cfg(target_arch = "aarch64")]
const FUNCTION_ENTRY: usize = 8;

/// One entry, as Windows wants to be pointed to it.
#[repr(align(8))]
struct FunctionEntry([u8; FUNCTION_ENTRY]);

pub struct DumpStack {
    pub exception_code: Option<u32>,
    pub proc_name: Option<String>,
    pub frames: Vec<String>,
}

struct MappedPeImage {
    base: u64,
    size: u64,
    size_of_headers: u32,
    sections: Vec<PeSection>,
    file: File,
    /// Read when a stack first gets to the image.
    functions: Option<Vec<u8>>,
}

struct DumpReadContext {
    file: File,
    ranges: Vec<DumpMemRange>,
    modules: ModuleMap,
    mapped_pes: Vec<MappedPeImage>,
    /// The last one asked for.
    entry: FunctionEntry,
}

thread_local! {
    static ACTIVE_DUMP: RefCell<Option<DumpReadContext>> = const { RefCell::new(None) };
}

struct ClearActiveDump;

impl Drop for ClearActiveDump {
    fn drop(&mut self) {
        ACTIVE_DUMP.set(None);
    }
}

/// Names only what the PDBs know, and says module and offset of the rest. `None` if it is no dump.
pub fn stack_in(api: &DbgHelp, mut file: File, search_path: &str) -> Option<DumpStack> {
    let parsed = parse_minidump(&mut file).ok()?;
    let modules = parsed.module_map();
    let (exception_code, proc_name) = (parsed.exception_code, parsed.primary_proc_name());
    let process = std::ptr::without_provenance_mut(PROCESS_OF_DUMP);
    let Some(mut symbols) = Symbols::open(api, process, search_path) else {
        return Some(DumpStack { exception_code, proc_name, frames: parsed.fallback_frames() });
    };
    let mut mapped_pes = Vec::new();
    for module in &parsed.modules {
        let size = u64::from(module.size);
        let Some(mut file) = symbols.load(module.base, size, &module.image_name) else { continue };
        if let Some((size_of_headers, sections)) = parse_pe_sections(&mut file) {
            mapped_pes.push(MappedPeImage {
                base: module.base,
                size,
                size_of_headers,
                sections,
                file,
                functions: None,
            });
        }
    }
    let addrs = unwound(&symbols, &parsed, file, &modules, mapped_pes);
    symbols.load_pdbs(&addrs, &modules);
    let name = |addr| symbols.name_of(addr, &modules).unwrap_or_else(|| modules.format_offset(addr));
    Some(DumpStack { exception_code, proc_name, frames: addrs.into_iter().map(name).collect() })
}

/// At least the address of the exception, if there is one.
fn unwound(
    symbols: &Symbols<'_>,
    parsed: &ParsedMinidump,
    file: File,
    modules: &ModuleMap,
    mapped_pes: Vec<MappedPeImage>,
) -> Vec<u64> {
    let mut addrs = Vec::new();
    if let Some(registers) = Registers::from_bytes(&parsed.context_bytes) {
        let (ranges, modules) = (parsed.mem_ranges.clone(), modules.clone());
        let entry = FunctionEntry([0; FUNCTION_ENTRY]);
        ACTIVE_DUMP.set(Some(DumpReadContext { file, ranges, modules, mapped_pes, entry }));
        let _clear = ClearActiveDump;
        let no_thread = std::ptr::null_mut();
        let over = ProcessOver {
            read: Some(read_dump_memory_cb),
            function: Some(dump_function_cb),
            module_base: Some(dump_module_base_cb),
        };
        addrs = walk(symbols, no_thread, registers, Some(over));
    }
    if addrs.is_empty() && parsed.exception_address != 0 {
        addrs.push(parsed.exception_address);
    }
    addrs
}

unsafe extern "system" fn read_dump_memory_cb(
    _process: HANDLE,
    base_address: u64,
    buffer: *mut c_void,
    size: u32,
    bytes_read: *mut u32,
) -> BOOL {
    if buffer.is_null() || size == 0 {
        if !bytes_read.is_null() {
            // SAFETY: caller passed a valid out-pointer.
            unsafe { *bytes_read = 0 };
        }
        return FALSE;
    }
    // SAFETY: `StackWalk64` provides a writable `buffer` of `size` bytes.
    let dst = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), size as usize) };
    let read = ACTIVE_DUMP.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return 0;
        };
        let from_dump = read_virtual_memory(&mut ctx.file, &ctx.ranges, base_address, dst);
        if from_dump > 0 {
            return from_dump;
        }
        for img in &mut ctx.mapped_pes {
            if base_address >= img.base && base_address < img.base.saturating_add(img.size) {
                return read_pe_virtual_memory(
                    &mut img.file,
                    img.size_of_headers,
                    &img.sections,
                    base_address - img.base,
                    dst,
                );
            }
        }
        0
    });
    if !bytes_read.is_null() {
        // SAFETY: caller passed a valid out-pointer.
        unsafe { *bytes_read = read as u32 };
    }
    if read > 0 { TRUE } else { FALSE }
}

/// Windows' own function for this knows only processes that run, and a stack goes wrong without the entry.
unsafe extern "system" fn dump_function_cb(_process: HANDLE, address: u64) -> *mut c_void {
    ACTIVE_DUMP.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(ctx) = guard.as_mut() else { return std::ptr::null_mut() };
        let holds = |img: &&mut MappedPeImage| address.checked_sub(img.base).is_some_and(|at| at < img.size);
        let Some(img) = ctx.mapped_pes.iter_mut().find(holds) else { return std::ptr::null_mut() };
        let table = img.functions.get_or_insert_with(|| read_function_table(&mut img.file));
        let entry = u32::try_from(address - img.base).ok().and_then(|rva| function_entry(table, rva));
        let Some(entry) = entry else { return std::ptr::null_mut() };
        // It stays there until the next question, as the dump does until the whole stack is unwound.
        ctx.entry = FunctionEntry(entry);
        ctx.entry.0.as_mut_ptr().cast()
    })
}

unsafe extern "system" fn dump_module_base_cb(_process: HANDLE, address: u64) -> u64 {
    ACTIVE_DUMP.with(|cell| cell.borrow().as_ref().and_then(|ctx| ctx.modules.base_of(address)).unwrap_or(0))
}
