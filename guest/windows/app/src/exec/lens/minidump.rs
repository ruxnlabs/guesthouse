//! What a Windows minidump (`MDMP`) says, read in pieces with every size checked.
//!
//! Parses header, stream directory, `ExceptionStream`, `ModuleListStream`, and memory ranges
//! directly from an open `Read + Seek` handle without mapping the full dump into RAM. The
//! stack itself is unwound in the [worker](super::worker).

use super::pe_debug::{IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64};
use super::symbols::{ModuleMap, module_basename, stem_before};
use std::io::{self, Read, Seek, SeekFrom};

const MDMP_SIGNATURE: u32 = 0x504D_444D; // "MDMP"
const STREAM_MODULE_LIST: u32 = 4;
const STREAM_MEMORY_LIST: u32 = 5;
const STREAM_EXCEPTION: u32 = 6;
const STREAM_SYSTEM_INFO: u32 = 7;
const STREAM_MEMORY64_LIST: u32 = 9;

const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;
const PROCESSOR_ARCHITECTURE_ARM64: u16 = 12;

/// Sizes and field offsets of Windows 64-bit `CONTEXT` structures (verified against `windows-sys`
/// on each Windows target in `worker/stack.rs`).
pub const CONTEXT_AMD64_SIZE: usize = 1232;
pub const CONTEXT_ARM64_SIZE: usize = 912;

#[cfg(test)]
const CONTEXT_I386_FLAG: u32 = 0x0001_0000;
pub const CONTEXT_AMD64_FLAG: u32 = 0x0010_0000;
pub const CONTEXT_ARM64_FLAG: u32 = 0x0040_0000;
const CONTEXT_ARCH_MASK: u32 = 0x0071_0000;

pub const CONTEXT_AMD64_FLAGS_OFFSET: usize = 0x30;
pub const CONTEXT_AMD64_RSP_OFFSET: usize = 0x98;
pub const CONTEXT_AMD64_RBP_OFFSET: usize = 0xA0;
pub const CONTEXT_AMD64_RIP_OFFSET: usize = 0xF8;

pub const CONTEXT_ARM64_FLAGS_OFFSET: usize = 0x00;
pub const CONTEXT_ARM64_FP_OFFSET: usize = 0xF0;
pub const CONTEXT_ARM64_SP_OFFSET: usize = 0x100;
pub const CONTEXT_ARM64_PC_OFFSET: usize = 0x108;

/// Target architecture of a 64-bit Windows `CONTEXT` supported for stack unwinding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpArch {
    Amd64,
    Arm64,
}

impl DumpArch {
    pub const fn machine(self) -> u16 {
        match self {
            Self::Amd64 => IMAGE_FILE_MACHINE_AMD64,
            Self::Arm64 => IMAGE_FILE_MACHINE_ARM64,
        }
    }

    pub const fn context_size(self) -> usize {
        match self {
            Self::Amd64 => CONTEXT_AMD64_SIZE,
            Self::Arm64 => CONTEXT_ARM64_SIZE,
        }
    }

    pub const fn from_machine(machine: u16) -> Option<Self> {
        match machine {
            IMAGE_FILE_MACHINE_AMD64 => Some(Self::Amd64),
            IMAGE_FILE_MACHINE_ARM64 => Some(Self::Arm64),
            _ => None,
        }
    }

    pub const fn from_processor_arch(arch: u16) -> Option<Self> {
        match arch {
            PROCESSOR_ARCHITECTURE_AMD64 => Some(Self::Amd64),
            PROCESSOR_ARCHITECTURE_ARM64 => Some(Self::Arm64),
            _ => None,
        }
    }
}

/// Initial instruction, frame, and stack pointers extracted from a 64-bit `CONTEXT` buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialFrame {
    pub pc: u64,
    pub frame: u64,
    pub stack: u64,
}

/// Extracts `(pc, frame, stack)` from raw `CONTEXT` bytes for `arch`.
pub fn extract_initial_registers(arch: DumpArch, bytes: &[u8]) -> Option<InitialFrame> {
    if bytes.len() < arch.context_size() {
        return None;
    }
    Some(match arch {
        DumpArch::Amd64 => InitialFrame {
            pc: le_u64(&bytes[CONTEXT_AMD64_RIP_OFFSET..CONTEXT_AMD64_RIP_OFFSET + 8]),
            frame: le_u64(&bytes[CONTEXT_AMD64_RBP_OFFSET..CONTEXT_AMD64_RBP_OFFSET + 8]),
            stack: le_u64(&bytes[CONTEXT_AMD64_RSP_OFFSET..CONTEXT_AMD64_RSP_OFFSET + 8]),
        },
        DumpArch::Arm64 => InitialFrame {
            pc: le_u64(&bytes[CONTEXT_ARM64_PC_OFFSET..CONTEXT_ARM64_PC_OFFSET + 8]),
            frame: le_u64(&bytes[CONTEXT_ARM64_FP_OFFSET..CONTEXT_ARM64_FP_OFFSET + 8]),
            stack: le_u64(&bytes[CONTEXT_ARM64_SP_OFFSET..CONTEXT_ARM64_SP_OFFSET + 8]),
        },
    })
}

/// Dynamically determines whether a minidump's exception `CONTEXT` is AMD64 or ARM64.
///
/// Inspects `ContextFlags` at each architecture's offset first, then disambiguates using
/// `exception_address`, the faulting module's PE COFF `Machine`, exact `CONTEXT` size, and
/// `MINIDUMP_SYSTEM_INFO.ProcessorArchitecture`. Returns `None` for too-short, truncated,
/// unsupported (e.g. padded 32-bit x86), or contradictory context buffers so callers fall back
/// safely to `exception_address`.
pub fn detect_dump_arch(
    context_bytes: &[u8],
    exception_address: u64,
    faulting_module_machine: Option<u16>,
    system_arch: Option<u16>,
) -> Option<DumpArch> {
    if context_bytes.len() < CONTEXT_ARM64_SIZE {
        return None;
    }

    // Reject explicitly unsupported faulting module or OS architectures (e.g. 32-bit x86 I386).
    let pe_arch = match faulting_module_machine {
        Some(machine) => Some(DumpArch::from_machine(machine)?),
        None => None,
    };
    let sys_arch = match system_arch {
        Some(arch) => Some(DumpArch::from_processor_arch(arch)?),
        None => None,
    };

    // An ARM64 module cannot run on an AMD64 OS; the only valid cross-architecture pairing is
    // an AMD64 module executing under Prism emulation on an ARM64 OS.
    if pe_arch == Some(DumpArch::Arm64) && sys_arch == Some(DumpArch::Amd64) {
        return None;
    }

    // Both flags offsets (0x00, 0x30) and PC/RIP offsets (0xF8, 0x108) fit within 912 bytes, so
    // inspect them regardless of full AMD64 length to catch truncated AMD64 and padded x86 buffers.
    let flags_at_0 = le_u32(&context_bytes[CONTEXT_ARM64_FLAGS_OFFSET..CONTEXT_ARM64_FLAGS_OFFSET + 4])
        & CONTEXT_ARCH_MASK;
    let flags_at_30 = le_u32(&context_bytes[CONTEXT_AMD64_FLAGS_OFFSET..CONTEXT_AMD64_FLAGS_OFFSET + 4])
        & CONTEXT_ARCH_MASK;
    let amd64_flag = flags_at_30 == CONTEXT_AMD64_FLAG;
    let arm64_flag = flags_at_0 == CONTEXT_ARM64_FLAG;
    let unsupported_flag_at_0 = flags_at_0 != 0 && !arm64_flag;

    let amd64_pc_match = exception_address != 0
        && le_u64(&context_bytes[CONTEXT_AMD64_RIP_OFFSET..CONTEXT_AMD64_RIP_OFFSET + 8])
            == exception_address;
    let arm64_pc_match = exception_address != 0
        && le_u64(&context_bytes[CONTEXT_ARM64_PC_OFFSET..CONTEXT_ARM64_PC_OFFSET + 8]) == exception_address;

    let arch = match (amd64_flag, arm64_flag) {
        (true, false) => {
            // An x64-emulated process on ARM64 Windows may fault inside an ARM64X system DLL
            // (pe_arch == Arm64, sys_arch == Arm64) with an AMD64 context; reject if PC itself
            // contradicts AMD64 in favor of ARM64, or if offset 0 carries unsupported flags (such as
            // CONTEXT_i386) without corroborating AMD64 RIP or AMD64 PE evidence.
            if arm64_pc_match && !amd64_pc_match {
                return None;
            }
            if unsupported_flag_at_0 && !(amd64_pc_match || pe_arch == Some(DumpArch::Amd64)) {
                return None;
            }
            DumpArch::Amd64
        }
        (false, true) => {
            if (amd64_pc_match && !arm64_pc_match)
                || pe_arch == Some(DumpArch::Amd64)
                || sys_arch == Some(DumpArch::Amd64)
            {
                return None;
            }
            DumpArch::Arm64
        }
        (true, true) => match (amd64_pc_match, arm64_pc_match) {
            (true, false) => DumpArch::Amd64,
            (false, true) => {
                if pe_arch == Some(DumpArch::Amd64) || sys_arch == Some(DumpArch::Amd64) {
                    return None;
                }
                DumpArch::Arm64
            }
            // Both architecture flags are set without a unique PC match: accept AMD64 only when
            // the faulting PE explicitly confirms AMD64 (size check below still rejects truncated
            // 912 B AMD64 buffers), and never guess ARM64.
            _ => match pe_arch {
                Some(DumpArch::Amd64) => DumpArch::Amd64,
                _ => return None,
            },
        },
        (false, false) => {
            // Padded x86/ARM32 contexts (e.g. CONTEXT_i386 at offset 0 padded to 1232 B) must never
            // be misclassified as AMD64 by size heuristics.
            if unsupported_flag_at_0 {
                return None;
            }
            match (amd64_pc_match, arm64_pc_match) {
                (true, false) => DumpArch::Amd64,
                (false, true) => {
                    if pe_arch == Some(DumpArch::Amd64) || sys_arch == Some(DumpArch::Amd64) {
                        return None;
                    }
                    DumpArch::Arm64
                }
                _ => {
                    if let Some(arch) = pe_arch {
                        arch
                    } else if context_bytes.len() == CONTEXT_AMD64_SIZE {
                        DumpArch::Amd64
                    } else if context_bytes.len() == CONTEXT_ARM64_SIZE {
                        if sys_arch == Some(DumpArch::Amd64) {
                            return None;
                        }
                        DumpArch::Arm64
                    } else {
                        sys_arch?
                    }
                }
            }
        }
    };

    if arch == DumpArch::Arm64 && (pe_arch == Some(DumpArch::Amd64) || sys_arch == Some(DumpArch::Amd64)) {
        return None;
    }

    // Enforce the full context size for the resolved architecture so a truncated AMD64 context
    // never falls back to ARM64.
    (context_bytes.len() >= arch.context_size()).then_some(arch)
}

const MAX_STREAMS: u32 = 256;
const MAX_MODULES: usize = 2048;
const MAX_MEM_RANGES: usize = 4096;
const MAX_CONTEXT_BYTES: usize = 4096;
const MAX_STRING_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpModule {
    pub base: u64,
    pub size: u32,
    pub image_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpMemRange {
    pub start_va: u64,
    pub file_offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedMinidump {
    #[allow(dead_code)]
    pub thread_id: Option<u32>,
    pub exception_code: Option<u32>,
    pub exception_address: u64,
    pub system_arch: Option<u16>,
    pub context_bytes: Vec<u8>,
    pub modules: Vec<DumpModule>,
    pub mem_ranges: Vec<DumpMemRange>,
}

impl ParsedMinidump {
    /// Builds a [`ModuleMap`] from all modules recorded in `ModuleListStream`.
    pub fn module_map(&self) -> ModuleMap {
        let mut map = ModuleMap::default();
        for m in &self.modules {
            map.insert(m.base, u64::from(m.size), &m.image_name);
        }
        map
    }

    /// Formats the faulting instruction address using the dump's module table when no fuller stack
    /// could be unwound.
    pub fn fallback_frames(&self) -> Vec<String> {
        if self.exception_address == 0 {
            return Vec::new();
        }
        let map = self.module_map();
        vec![map.format_offset(self.exception_address)]
    }

    /// Best-effort executable name from the first `.exe` module in the dump.
    pub fn primary_proc_name(&self) -> Option<String> {
        self.modules
            .iter()
            .map(|m| module_basename(&m.image_name))
            .find(|name| stem_before(name, ".exe").is_some())
            .or_else(|| self.modules.first().map(|m| module_basename(&m.image_name)))
    }
}

/// Parses key streams from a Windows `.dmp` file using bounded reads.
pub fn parse_minidump<R: Read + Seek>(reader: &mut R) -> io::Result<ParsedMinidump> {
    reader.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 32];
    reader.read_exact(&mut header)?;
    let sig = le_u32(&header[0..4]);
    if sig != MDMP_SIGNATURE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a Windows MDMP minidump"));
    }
    let num_streams = le_u32(&header[8..12]).min(MAX_STREAMS);
    let dir_rva = u64::from(le_u32(&header[12..16]));

    reader.seek(SeekFrom::Start(dir_rva))?;
    let mut dirs = Vec::with_capacity(num_streams as usize);
    let mut entry = [0u8; 12];
    for _ in 0..num_streams {
        reader.read_exact(&mut entry)?;
        dirs.push((le_u32(&entry[0..4]), le_u32(&entry[4..8]), u64::from(le_u32(&entry[8..12]))));
    }

    let mut parsed = ParsedMinidump::default();
    for (stream_type, data_size, rva) in dirs {
        match stream_type {
            STREAM_EXCEPTION if data_size >= 168 => {
                let _ = parse_exception_stream(reader, rva, &mut parsed);
            }
            STREAM_SYSTEM_INFO if data_size >= 2 => {
                let _ = parse_system_info_stream(reader, rva, &mut parsed);
            }
            STREAM_MODULE_LIST if data_size >= 4 => {
                let _ = parse_module_list(reader, rva, &mut parsed);
            }
            STREAM_MEMORY_LIST if data_size >= 4 => {
                let _ = parse_memory_list(reader, rva, &mut parsed.mem_ranges);
            }
            STREAM_MEMORY64_LIST if data_size >= 16 => {
                let _ = parse_memory64_list(reader, rva, &mut parsed.mem_ranges);
            }
            _ => {}
        }
    }
    parsed.mem_ranges.sort_unstable_by_key(|r| r.start_va);
    Ok(parsed)
}

/// Reads bytes from virtual address `va` using sorted `ranges` backed by `reader`.
pub fn read_virtual_memory<R: Read + Seek>(
    reader: &mut R,
    ranges: &[DumpMemRange],
    va: u64,
    dst: &mut [u8],
) -> usize {
    if dst.is_empty() || ranges.is_empty() {
        return 0;
    }
    let idx = ranges.partition_point(|r| r.start_va <= va);
    let Some(start_idx) = idx.checked_sub(1) else {
        return 0;
    };
    let range = ranges[start_idx];
    let offset_in_range = va.saturating_sub(range.start_va);
    if offset_in_range >= range.size {
        return 0;
    }
    let avail = (range.size - offset_in_range).min(dst.len() as u64) as usize;
    let Some(file_off) = range.file_offset.checked_add(offset_in_range) else {
        return 0;
    };
    if reader.seek(SeekFrom::Start(file_off)).is_err() {
        return 0;
    }
    if reader.read_exact(&mut dst[..avail]).is_err() {
        return 0;
    }
    avail
}

fn parse_exception_stream<R: Read + Seek>(
    reader: &mut R,
    rva: u64,
    out: &mut ParsedMinidump,
) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut buf = [0u8; 168];
    reader.read_exact(&mut buf)?;
    out.thread_id = Some(le_u32(&buf[0..4]));
    out.exception_code = Some(le_u32(&buf[8..12]));
    out.exception_address = le_u64(&buf[24..32]);
    let ctx_size = (le_u32(&buf[160..164]) as usize).min(MAX_CONTEXT_BYTES);
    let ctx_rva = u64::from(le_u32(&buf[164..168]));
    if ctx_size > 0 && ctx_rva > 0 {
        reader.seek(SeekFrom::Start(ctx_rva))?;
        let mut ctx = vec![0u8; ctx_size];
        if reader.read_exact(&mut ctx).is_ok() {
            out.context_bytes = ctx;
        }
    }
    Ok(())
}

fn parse_system_info_stream<R: Read + Seek>(
    reader: &mut R,
    rva: u64,
    out: &mut ParsedMinidump,
) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut arch_buf = [0u8; 2];
    reader.read_exact(&mut arch_buf)?;
    out.system_arch = Some(u16::from_le_bytes(arch_buf));
    Ok(())
}

fn parse_module_list<R: Read + Seek>(reader: &mut R, rva: u64, out: &mut ParsedMinidump) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut count_buf = [0u8; 4];
    reader.read_exact(&mut count_buf)?;
    let count = (le_u32(&count_buf) as usize).min(MAX_MODULES.saturating_sub(out.modules.len()));
    let mut raw_mods = Vec::with_capacity(count);
    let mut rec = [0u8; 108];
    for _ in 0..count {
        reader.read_exact(&mut rec)?;
        let base = le_u64(&rec[0..8]);
        let size = le_u32(&rec[8..12]);
        let name_rva = u64::from(le_u32(&rec[20..24]));
        raw_mods.push((base, size, name_rva));
    }
    for (base, size, name_rva) in raw_mods {
        let image_name = read_minidump_string(reader, name_rva).unwrap_or_default();
        if base != 0 && size != 0 {
            out.modules.push(DumpModule { base, size, image_name });
        }
    }
    Ok(())
}

fn read_minidump_string<R: Read + Seek>(reader: &mut R, rva: u64) -> io::Result<String> {
    if rva == 0 {
        return Ok(String::new());
    }
    reader.seek(SeekFrom::Start(rva))?;
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let byte_len = (le_u32(&len_buf) as usize).min(MAX_STRING_BYTES);
    let even_len = byte_len & !1;
    let mut raw = vec![0u8; even_len];
    reader.read_exact(&mut raw)?;
    let u16s: Vec<u16> = raw.as_chunks().0.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
    Ok(String::from_utf16_lossy(&u16s))
}

fn parse_memory_list<R: Read + Seek>(
    reader: &mut R,
    rva: u64,
    ranges: &mut Vec<DumpMemRange>,
) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut count_buf = [0u8; 4];
    reader.read_exact(&mut count_buf)?;
    let count = (le_u32(&count_buf) as usize).min(MAX_MEM_RANGES.saturating_sub(ranges.len()));
    let mut rec = [0u8; 16];
    for _ in 0..count {
        reader.read_exact(&mut rec)?;
        let start_va = le_u64(&rec[0..8]);
        let size = u64::from(le_u32(&rec[8..12]));
        let file_offset = u64::from(le_u32(&rec[12..16]));
        if size > 0 {
            ranges.push(DumpMemRange { start_va, file_offset, size });
        }
    }
    Ok(())
}

fn parse_memory64_list<R: Read + Seek>(
    reader: &mut R,
    rva: u64,
    ranges: &mut Vec<DumpMemRange>,
) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut hdr = [0u8; 16];
    reader.read_exact(&mut hdr)?;
    let count = usize::try_from(le_u64(&hdr[0..8]))
        .unwrap_or(MAX_MEM_RANGES)
        .min(MAX_MEM_RANGES.saturating_sub(ranges.len()));
    let mut file_offset = le_u64(&hdr[8..16]);
    let mut rec = [0u8; 16];
    for _ in 0..count {
        reader.read_exact(&mut rec)?;
        let start_va = le_u64(&rec[0..8]);
        let size = le_u64(&rec[8..16]);
        if size > 0 {
            ranges.push(DumpMemRange { start_va, file_offset, size });
            file_offset = file_offset.saturating_add(size);
        }
    }
    Ok(())
}

fn le_u32(slice: &[u8]) -> u32 {
    u32::from_le_bytes(slice.try_into().unwrap())
}

fn le_u64(slice: &[u8]) -> u64 {
    u64::from_le_bytes(slice.try_into().unwrap())
}

/// Extracts a safe bare module filename from an untrusted minidump module path so `dbghelp.dll`
/// searches strictly inside the verified local `search_path` and never opens UNC, drive,
/// relative-traversal, or reparse paths embedded in a dump.
pub fn sanitize_dump_module_name(image_name: &str) -> Option<&str> {
    let trimmed = image_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leaf = trimmed.rsplit(['\\', '/']).next()?.trim();
    if leaf.is_empty()
        || leaf == "."
        || leaf == ".."
        || leaf.contains('/')
        || leaf.contains('\\')
        || leaf.contains(':')
        || leaf.contains("..")
        || leaf.contains('\0')
    {
        return None;
    }
    Some(leaf)
}

#[cfg(test)]
#[path = "minidump_tests.rs"]
mod tests;
