//! Windows' own `dbghelp.dll`, which the worker unwinds stacks and names addresses with.
//!
//! - It is loaded from System32 only.
//! - No symbol server, no cache and no path that an image names is ever used. A PDB counts only if it is in
//!   one of the caller's own folders and was built with the image, and is let go of otherwise.
//! - It keeps to one thread, which is all the worker has.

use super::super::pe_debug::{PdbOfImage, candidate_pdb_filenames, is_loaded_pdb_authorized, pdb_of_image};
use super::super::symbols::{ModuleMap, is_in_symbol, module_basename};
use super::files::{fixed_dos_devices, open_image, open_local_file};
use crate::broker::windows::sys::{narrow, wide};
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::File;
use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, FALSE, GetLastError, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    IMAGEHLP_LINEW64, IMAGEHLP_MODULEW64, INLINE_FRAME_CONTEXT_INIT, MODLOAD_DATA,
    PFUNCTION_TABLE_ACCESS_ROUTINE64, PGET_MODULE_BASE_ROUTINE64, PREAD_PROCESS_MEMORY_ROUTINE64,
    PTRANSLATE_ADDRESS_ROUTINE64, STACKFRAME64, SYM_LOAD_FLAGS, SYMBOL_INFOW,
    SYMOPT_DISABLE_SYMSRV_AUTODETECT, SYMOPT_EXACT_SYMBOLS, SYMOPT_IGNORE_CVREC, SYMOPT_IGNORE_NT_SYMPATH,
    SYMOPT_LOAD_LINES, SYMOPT_NO_IMAGE_SEARCH, SYMOPT_NO_PROMPTS, SYMOPT_UNDNAME, SymPdb,
};
use windows_sys::Win32::System::Environment::SetEnvironmentVariableW;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::BOOL;

type FnSymSetOptions = unsafe extern "system" fn(u32) -> u32;
type FnSymInitializeW = unsafe extern "system" fn(HANDLE, *const u16, BOOL) -> BOOL;
type FnSymCleanup = unsafe extern "system" fn(HANDLE) -> BOOL;
type FnSymFromAddrW = unsafe extern "system" fn(HANDLE, u64, *mut u64, *mut SYMBOL_INFOW) -> BOOL;
type FnSymGetLineFromAddrW64 =
    unsafe extern "system" fn(HANDLE, u64, *mut u32, *mut IMAGEHLP_LINEW64) -> BOOL;
type FnSymAddrIncludeInlineTrace = unsafe extern "system" fn(HANDLE, u64) -> u32;
type FnSymQueryInlineTrace =
    unsafe extern "system" fn(HANDLE, u64, u32, u64, u64, *mut u32, *mut u32) -> BOOL;
type FnSymFromInlineContextW =
    unsafe extern "system" fn(HANDLE, u64, u32, *mut u64, *mut SYMBOL_INFOW) -> BOOL;
type FnSymGetLineFromInlineContextW =
    unsafe extern "system" fn(HANDLE, u64, u32, u64, *mut u32, *mut IMAGEHLP_LINEW64) -> BOOL;
type FnSymFunctionTableAccess64 = unsafe extern "system" fn(HANDLE, u64) -> *mut c_void;
type FnSymGetModuleBase64 = unsafe extern "system" fn(HANDLE, u64) -> u64;
type FnSymLoadModuleExW = unsafe extern "system" fn(
    HANDLE,
    HANDLE,
    *const u16,
    *const u16,
    u64,
    u32,
    *const MODLOAD_DATA,
    SYM_LOAD_FLAGS,
) -> u64;
type FnSymGetModuleInfoW64 = unsafe extern "system" fn(HANDLE, u64, *mut IMAGEHLP_MODULEW64) -> BOOL;
type FnSymUnloadModule64 = unsafe extern "system" fn(HANDLE, u64) -> BOOL;
type FnStackWalk64 = unsafe extern "system" fn(
    u32,
    HANDLE,
    HANDLE,
    *mut STACKFRAME64,
    *mut c_void,
    PREAD_PROCESS_MEMORY_ROUTINE64,
    PFUNCTION_TABLE_ACCESS_ROUTINE64,
    PGET_MODULE_BASE_ROUTINE64,
    PTRANSLATE_ADDRESS_ROUTINE64,
) -> BOOL;

/// Dynamically loaded `System32\dbghelp.dll` function table.
pub struct DbgHelp {
    _module: HMODULE,
    pub sym_set_options: FnSymSetOptions,
    pub sym_initialize_w: FnSymInitializeW,
    pub sym_cleanup: FnSymCleanup,
    pub sym_from_addr_w: FnSymFromAddrW,
    pub sym_get_line_from_addr_w64: FnSymGetLineFromAddrW64,
    pub sym_addr_include_inline_trace: Option<FnSymAddrIncludeInlineTrace>,
    pub sym_query_inline_trace: Option<FnSymQueryInlineTrace>,
    pub sym_from_inline_context_w: Option<FnSymFromInlineContextW>,
    pub sym_get_line_from_inline_context_w: Option<FnSymGetLineFromInlineContextW>,
    pub sym_function_table_access64: FnSymFunctionTableAccess64,
    pub sym_get_module_base64: FnSymGetModuleBase64,
    pub sym_load_module_ex_w: Option<FnSymLoadModuleExW>,
    pub sym_get_module_info_w64: Option<FnSymGetModuleInfoW64>,
    pub sym_unload_module64: Option<FnSymUnloadModule64>,
    pub stack_walk64: FnStackWalk64,
}

pub fn load_dbghelp() -> Option<DbgHelp> {
    let name = wide("dbghelp.dll");
    // SAFETY: loads strictly from `%SystemRoot%\System32`, immune to DLL hijacking.
    let module = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return None;
    }
    unsafe fn proc<T>(module: HMODULE, name: &[u8]) -> Option<T> {
        // SAFETY: `name` is NUL-terminated ASCII and `module` is a live loaded HMODULE.
        let ptr = unsafe { GetProcAddress(module, name.as_ptr()) }?;
        // SAFETY: caller matches the exact Windows `dbghelp.dll` ABI signature.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
    // SAFETY: every symbol name matches the exact `dbghelp.dll` exported function signature.
    unsafe {
        Some(DbgHelp {
            _module: module,
            sym_set_options: proc(module, b"SymSetOptions\0")?,
            sym_initialize_w: proc(module, b"SymInitializeW\0")?,
            sym_cleanup: proc(module, b"SymCleanup\0")?,
            sym_from_addr_w: proc(module, b"SymFromAddrW\0")?,
            sym_get_line_from_addr_w64: proc(module, b"SymGetLineFromAddrW64\0")?,
            sym_addr_include_inline_trace: proc(module, b"SymAddrIncludeInlineTrace\0"),
            sym_query_inline_trace: proc(module, b"SymQueryInlineTrace\0"),
            sym_from_inline_context_w: proc(module, b"SymFromInlineContextW\0"),
            sym_get_line_from_inline_context_w: proc(module, b"SymGetLineFromInlineContextW\0"),
            sym_function_table_access64: proc(module, b"SymFunctionTableAccess64\0")?,
            sym_get_module_base64: proc(module, b"SymGetModuleBase64\0")?,
            sym_load_module_ex_w: proc(module, b"SymLoadModuleExW\0"),
            sym_get_module_info_w64: proc(module, b"SymGetModuleInfoW64\0"),
            sym_unload_module64: proc(module, b"SymUnloadModule64\0"),
            stack_walk64: proc(module, b"StackWalk64\0")?,
        })
    }
}

/// Clears `_NT_SYMBOL_PATH`, `_NT_ALT_SYMBOL_PATH`, and `_NT_SYMCACHE_PATH` so `dbghelp`
/// never touches symbol servers or ambient symbol caches.
fn clear_nt_symbol_env() {
    for var in ["_NT_SYMBOL_PATH", "_NT_ALT_SYMBOL_PATH", "_NT_SYMCACHE_PATH"] {
        let name = wide(var);
        // SAFETY: passing null clears the environment variable for this process.
        unsafe {
            SetEnvironmentVariableW(name.as_ptr(), std::ptr::null());
        }
    }
}

/// An image that is loaded in a session, and the PDB for it that was found.
struct Loaded {
    base: u64,
    size: u32,
    /// Whether Windows took the image itself.
    has_image: bool,
    /// The PDB that was built with it, and the files that may be that.
    built_with: Option<PdbOfImage>,
    pdbs: Vec<String>,
}

/// One session of `dbghelp.dll`, for a process that runs or for one that is over.
///
/// Images are all loaded first, as they are what a stack is unwound with, and nothing is loaded while a
/// thread is held. PDBs come after that, and only for modules that an address is in.
pub struct Symbols<'a> {
    pub api: &'a DbgHelp,
    pub process: HANDLE,
    /// The folders a PDB may be in, with a `;` between them. Without any, no address gets a name.
    search_path: String,
    dos_devices: Vec<(String, String)>,
    loaded: Vec<Loaded>,
}

impl<'a> Symbols<'a> {
    /// `process` is a process's handle, or any number for one that is over.
    pub fn open(api: &'a DbgHelp, process: HANDLE, search_path: &str) -> Option<Self> {
        if process.is_null() || process == INVALID_HANDLE_VALUE {
            return None;
        }
        clear_nt_symbol_env();
        // Not deferred, so that whatever is loaded is so at once.
        let options = SYMOPT_IGNORE_CVREC
            | SYMOPT_NO_IMAGE_SEARCH
            | SYMOPT_IGNORE_NT_SYMPATH
            | SYMOPT_DISABLE_SYMSRV_AUTODETECT
            | SYMOPT_NO_PROMPTS
            | SYMOPT_UNDNAME
            | SYMOPT_LOAD_LINES
            | SYMOPT_EXACT_SYMBOLS;
        let path = wide(search_path);
        // SAFETY: the path ends with a nul and outlives the call. The process's own list of modules isn't
        // asked for.
        let is_open = unsafe {
            (api.sym_set_options)(options);
            (api.sym_initialize_w)(process, path.as_ptr(), FALSE) != FALSE
        };
        is_open.then(|| Self {
            api,
            process,
            search_path: search_path.to_owned(),
            dos_devices: fixed_dos_devices(),
            loaded: Vec::new(),
        })
    }

    /// Loads the image a module is of, and looks for its PDB. The image's file comes back open.
    pub fn load(&mut self, base: u64, size: u64, image_path: &str) -> Option<File> {
        let size = u32::try_from(size).unwrap_or(u32::MAX);
        if base == 0 || size == 0 {
            return None;
        }
        let (mut file, path) = open_image(image_path, &self.dos_devices)?;
        let built_with = if self.search_path.is_empty() { None } else { pdb_of_image(&mut file) };
        let has_image = self.load_file(&path, base, size);
        let pdbs =
            built_with.as_ref().map_or_else(Vec::new, |pdb| self.find_pdbs(pdb.name.as_deref(), image_path));
        if has_image || !pdbs.is_empty() {
            self.loaded.push(Loaded { base, size, has_image, built_with, pdbs });
        }
        Some(file)
    }

    fn load_file(&self, path: &str, base: u64, size: u32) -> bool {
        let Some(load) = self.api.sym_load_module_ex_w else { return false };
        let path = wide(path);
        // SAFETY: the path ends with a nul and outlives the call, and no handle of the file is given.
        let loaded = unsafe {
            load(
                self.process,
                std::ptr::null_mut(),
                path.as_ptr(),
                std::ptr::null(),
                base,
                size,
                std::ptr::null(),
                0,
            )
        };
        // SAFETY: this reads the calling thread's own last error, right after the call.
        loaded != 0 || unsafe { GetLastError() } == ERROR_SUCCESS
    }

    fn unload(&self, base: u64) {
        if let Some(unload) = self.api.sym_unload_module64 {
            // SAFETY: the session is open, and an unknown base only makes the call fail.
            unsafe { unload(self.process, base) };
        }
    }

    fn find_pdbs(&self, named: Option<&str>, image_path: &str) -> Vec<String> {
        let names = candidate_pdb_filenames(named, image_path);
        let folders = || self.search_path.split(';').filter(|folder| !folder.is_empty());
        let files = names.iter().flat_map(|name| folders().map(move |folder| format!("{folder}\\{name}")));
        files.filter(|file| open_local_file(file).is_some()).collect()
    }

    /// Whether the PDB that is loaded for the module is one of the caller's and was built with the image, or
    /// `None` without one. Any other is let go of.
    fn has_own_pdb(&self, base: u64) -> Option<bool> {
        let get_info = self.api.sym_get_module_info_w64?;
        let mut info = IMAGEHLP_MODULEW64 {
            SizeOfStruct: size_of::<IMAGEHLP_MODULEW64>() as u32,
            ..IMAGEHLP_MODULEW64::default()
        };
        // SAFETY: the session is open, and the structure says its own size.
        if unsafe { get_info(self.process, base, &mut info) } == FALSE || info.SymType != SymPdb {
            return None;
        }
        let is_own = self.is_built_with(base, &info)
            && is_loaded_pdb_authorized(&narrow(&info.LoadedPdbName), &self.search_path);
        if !is_own {
            self.unload(base);
        }
        Some(is_own)
    }

    fn is_built_with(&self, base: u64, info: &IMAGEHLP_MODULEW64) -> bool {
        let module = self.loaded.iter().find(|module| module.base == base);
        let id = &info.PdbSig70;
        let mut guid = [0; 16];
        guid[..4].copy_from_slice(&id.data1.to_ne_bytes());
        guid[4..6].copy_from_slice(&id.data2.to_ne_bytes());
        guid[6..8].copy_from_slice(&id.data3.to_ne_bytes());
        guid[8..].copy_from_slice(&id.data4);
        module
            .and_then(|module| module.built_with.as_ref())
            .is_some_and(|pdb| pdb.guid == guid && pdb.age == info.PdbAge)
    }

    /// Makes sure that the modules these addresses are in have their PDB, if there is one. An image that did
    /// not find it by itself gives way to it, so no stack can be unwound after this.
    pub fn load_pdbs(&self, addrs: &[u64], modules: &ModuleMap) {
        if self.search_path.is_empty() {
            return;
        }
        let hit: HashSet<u64> = addrs.iter().filter_map(|&addr| modules.base_of(addr)).collect();
        for module in self.loaded.iter().filter(|module| hit.contains(&module.base)) {
            if module.has_image && self.has_own_pdb(module.base) == Some(true) {
                continue;
            }
            if module.has_image && !module.pdbs.is_empty() {
                self.unload(module.base);
            }
            for pdb in &module.pdbs {
                if !self.load_file(pdb, module.base, module.size) {
                    continue;
                }
                match self.has_own_pdb(module.base) {
                    Some(true) => break,
                    // It is let go of already.
                    Some(false) => {}
                    None => self.unload(module.base),
                }
            }
        }
    }

    /// The function and line an address is in, a function that was inlined there before the one around it.
    /// `None` if no PDB of the caller's knows.
    pub fn name_of(&self, addr: u64, modules: &ModuleMap) -> Option<String> {
        if self.search_path.is_empty() {
            return None;
        }
        const MAX_NAME: usize = 256;
        let buf_bytes = size_of::<SYMBOL_INFOW>() + MAX_NAME * size_of::<u16>();
        let buf_words = buf_bytes.div_ceil(size_of::<u64>());
        let mut buf = vec![0u64; buf_words];
        let info = buf.as_mut_ptr().cast::<SYMBOL_INFOW>();
        // SAFETY: `buf` is 8-byte aligned and sized for `SYMBOL_INFOW` plus `MAX_NAME` UTF-16 code units.
        unsafe {
            (*info).SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
            (*info).MaxNameLen = MAX_NAME as u32;
            let mut disp: u64 = 0;
            // Calling `SymFromAddrW` first faults in any deferred PDB for `addr`'s module and
            // captures the outer function symbol as fallback if no inline frame is present.
            let outer_hit = if (self.api.sym_from_addr_w)(self.process, addr, &mut disp, info) != FALSE
                && (*info).NameLen > 0
                && is_in_symbol((*info).Size, disp)
            {
                let name_len = ((*info).NameLen as usize).min(MAX_NAME);
                let name_slice = std::slice::from_raw_parts((*info).Name.as_ptr(), name_len);
                Some((String::from_utf16_lossy(name_slice), (*info).ModBase, disp))
            } else {
                None
            };
            let check_base = outer_hit
                .as_ref()
                .map(|(_, base, _)| *base)
                .filter(|&base| base != 0)
                .or_else(|| modules.base_of(addr));
            if let Some(base) = check_base
                && self.has_own_pdb(base) == Some(false)
            {
                return None;
            }

            if let (Some(has_inline), Some(query_inline), Some(from_inline), Some(line_inline)) = (
                self.api.sym_addr_include_inline_trace,
                self.api.sym_query_inline_trace,
                self.api.sym_from_inline_context_w,
                self.api.sym_get_line_from_inline_context_w,
            ) {
                let inline_count = has_inline(self.process, addr);
                if inline_count > 0 {
                    let mut inline_ctx: u32 = 0;
                    let mut inline_idx: u32 = 0;
                    if query_inline(
                        self.process,
                        addr,
                        INLINE_FRAME_CONTEXT_INIT,
                        addr,
                        addr,
                        &mut inline_ctx,
                        &mut inline_idx,
                    ) != FALSE
                    {
                        (*info).SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
                        (*info).MaxNameLen = MAX_NAME as u32;
                        (*info).NameLen = 0;
                        let mut inl_disp: u64 = 0;
                        if from_inline(self.process, addr, inline_ctx, &mut inl_disp, info) != FALSE
                            && (*info).NameLen > 0
                        {
                            let name_len = ((*info).NameLen as usize).min(MAX_NAME);
                            let name_slice = std::slice::from_raw_parts((*info).Name.as_ptr(), name_len);
                            let sym_name = String::from_utf16_lossy(name_slice);
                            let mod_base = if (*info).ModBase != 0 {
                                (*info).ModBase
                            } else {
                                outer_hit.as_ref().map_or(0, |(_, base, _)| *base)
                            };
                            let mod_prefix = format_mod_prefix(modules, mod_base, addr);
                            let mut line = empty_line();
                            let mut line_disp: u32 = 0;
                            let has_line = line_inline(
                                self.process,
                                addr,
                                inline_ctx,
                                mod_base,
                                &mut line_disp,
                                &mut line,
                            ) != FALSE;
                            return Some(format_symbol_with_line(
                                &mod_prefix,
                                &sym_name,
                                inl_disp,
                                has_line,
                                &line,
                            ));
                        }
                    }
                }
            }

            if let Some((sym_name, mod_base, outer_disp)) = outer_hit {
                let mod_prefix = format_mod_prefix(modules, mod_base, addr);
                let mut line = empty_line();
                let mut line_disp: u32 = 0;
                let has_line =
                    (self.api.sym_get_line_from_addr_w64)(self.process, addr, &mut line_disp, &mut line)
                        != FALSE;
                return Some(format_symbol_with_line(&mod_prefix, &sym_name, outer_disp, has_line, &line));
            }
        }
        None
    }
}

impl Drop for Symbols<'_> {
    fn drop(&mut self) {
        // SAFETY: the session was opened with this process and is closed once.
        unsafe { (self.api.sym_cleanup)(self.process) };
    }
}

fn empty_line() -> IMAGEHLP_LINEW64 {
    IMAGEHLP_LINEW64 { SizeOfStruct: size_of::<IMAGEHLP_LINEW64>() as u32, ..IMAGEHLP_LINEW64::default() }
}

fn format_symbol_with_line(
    mod_prefix: &str,
    sym_name: &str,
    disp: u64,
    has_line: bool,
    line: &IMAGEHLP_LINEW64,
) -> String {
    if has_line && !line.FileName.is_null() {
        let file_name = read_wide_cstr(line.FileName, 260);
        let leaf = module_basename(&file_name);
        return format!("{mod_prefix}!{sym_name} ({leaf}:{})", line.LineNumber);
    }
    format!("{mod_prefix}!{sym_name}+0x{disp:X}")
}

fn format_mod_prefix(modules: &ModuleMap, mod_base: u64, addr: u64) -> String {
    if mod_base != 0
        && let Some(range) = modules.range_of(mod_base)
    {
        return range.name.clone();
    }
    if let Some(range) = modules.range_of(addr) {
        return range.name.clone();
    }
    "<mod>".to_owned()
}

fn read_wide_cstr(ptr: *const u16, max: usize) -> String {
    let mut out = Vec::new();
    for i in 0..max {
        // SAFETY: reads until NUL terminator within bounded `max` code units.
        let ch = unsafe { *ptr.add(i) };
        if ch == 0 {
            break;
        }
        out.push(ch);
    }
    String::from_utf16_lossy(&out)
}
