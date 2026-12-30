//! What a Windows minidump (`MDMP`) says, read in pieces with every size checked.
//!
//! Parses header, stream directory, `ExceptionStream`, `ModuleListStream`, and memory ranges
//! directly from an open `Read + Seek` handle without mapping the full dump into RAM. The
//! stack itself is unwound in the [worker](super::worker).

use super::symbols::{ModuleMap, module_basename, stem_before};
use std::io::{self, Read, Seek, SeekFrom};

const MDMP_SIGNATURE: u32 = 0x504D_444D; // "MDMP"
const STREAM_MODULE_LIST: u32 = 4;
const STREAM_MEMORY_LIST: u32 = 5;
const STREAM_EXCEPTION: u32 = 6;
const STREAM_MEMORY64_LIST: u32 = 9;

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

fn parse_module_list<R: Read + Seek>(reader: &mut R, rva: u64, out: &mut ParsedMinidump) -> io::Result<()> {
    reader.seek(SeekFrom::Start(rva))?;
    let mut count_buf = [0u8; 4];
    reader.read_exact(&mut count_buf)?;
    let count = (le_u32(&count_buf) as usize).min(MAX_MODULES);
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
