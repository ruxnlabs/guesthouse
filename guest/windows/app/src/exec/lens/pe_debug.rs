//! What a program's file says, read in pieces with every size checked.
//!
//! It says which PDB an image was built with, by the identity in its debug entry, and whether a PDB is in one
//! of the folders the caller named. It also reads an image's function table and the pages a dump left out, so
//! that a stack from a dump can be unwound to its end.

use super::symbols::{module_pdb_filename, stem_before};
use std::io::{ErrorKind, Read, Seek, SeekFrom};

const IMAGE_DOS_SIGNATURE: &[u8; 2] = b"MZ";
const IMAGE_NT_SIGNATURE: &[u8; 4] = b"PE\0\0";
pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
pub const IMAGE_FILE_MACHINE_ARM64: u16 = 0xAA64;
const PE32_MAGIC: u16 = 0x010B;
const PE32_PLUS_MAGIC: u16 = 0x020B;
const IMAGE_DIRECTORY_ENTRY_EXCEPTION: usize = 3;
const IMAGE_DIRECTORY_ENTRY_DEBUG: usize = 6;
const IMAGE_DEBUG_TYPE_CODEVIEW: u32 = 2;
const RSDS_SIGNATURE: &[u8; 4] = b"RSDS";
const RSDS_HEADER_LEN: usize = 4 + 16 + 4; // "RSDS" + 16-byte GUID + 4-byte Age

const MAX_PE_HEADER_OFFSET: u32 = 16 * 1024 * 1024;
const MIN_OPT_HEADER_BYTES: usize = 64;
const MAX_OPT_HEADER_BYTES: usize = 4096;
const MAX_SECTIONS: usize = 256;
const MAX_DEBUG_ENTRIES: usize = 64;
const MAX_CV_RECORD_BYTES: usize = 4096;
const MAX_PDB_LEAF_LEN: usize = 255;
const MAX_FUNCTION_TABLE_BYTES: u32 = 32 * 1024 * 1024;

/// One PE section mapping from virtual address space (`[virtual_address, +virtual_size)`)
/// to raw file bytes (`[pointer_to_raw_data, +size_of_raw_data)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeSection {
    pub virtual_size: u32,
    pub virtual_address: u32,
    pub size_of_raw_data: u32,
    pub pointer_to_raw_data: u32,
}

/// Which PDB was built with an image. One of another build has other names and lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdbOfImage {
    /// As the bytes of a Windows GUID are in memory.
    pub guid: [u8; 16],
    pub age: u32,
    /// The bare file name, if it is a safe one.
    pub name: Option<String>,
}

/// COFF machine type, header size, and section table parsed from a PE32 or PE32+ image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeImageInfo {
    pub machine: u16,
    pub size_of_headers: u32,
    pub sections: Vec<PeSection>,
}

struct ParsedPeHeaders {
    machine: u16,
    size_of_headers: u32,
    function_table: Option<(u32, u32)>,
    debug_dir: Option<(u32, u32)>,
    sections: Vec<PeSection>,
}

/// Returns `true` when `loaded_pdb` (from `IMAGEHLP_MODULEW64::LoadedPdbName`) is a safe `.pdb`
/// path residing strictly inside one of the `;`-separated directories in `search_path`.
pub fn is_loaded_pdb_authorized(loaded_pdb: &str, search_path: &str) -> bool {
    if loaded_pdb.is_empty() || search_path.is_empty() {
        return false;
    }
    if loaded_pdb.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let norm_pdb = loaded_pdb.replace('/', "\\").to_ascii_lowercase();
    if norm_pdb.contains("..") || !norm_pdb.ends_with(".pdb") {
        return false;
    }
    let leaf = norm_pdb.rsplit('\\').next().unwrap_or("");
    if leaf.len() <= 4 || leaf.contains(':') {
        return false;
    }
    for raw_dir in search_path.split(';') {
        if raw_dir.is_empty() || raw_dir.bytes().any(|b| b < 0x20 || b == 0x7f) {
            continue;
        }
        let norm_dir = raw_dir.replace('/', "\\").to_ascii_lowercase();
        if norm_dir.contains("..") {
            continue;
        }
        let trimmed = norm_dir.trim_end_matches('\\');
        if trimmed.is_empty() {
            continue;
        }
        let prefix = format!("{trimmed}\\");
        if let Some(rel) = norm_pdb.strip_prefix(&prefix)
            && !rel.is_empty()
            && !rel.starts_with('\\')
            && !rel.contains(':')
        {
            return true;
        }
    }
    false
}

/// Sanitizes an untrusted CodeView PDB path down to a safe bare `.pdb` leaf filename.
///
/// Rejects empty strings, traversal (`..`), drive/ADS colons (`:`), path separators in the leaf,
/// Windows reserved filename characters, control characters, and non-`.pdb` filenames.
pub fn sanitize_pdb_basename(raw_path: &str) -> Option<String> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return None;
    }
    let leaf = raw_path.rsplit(['\\', '/']).next()?;
    if leaf.is_empty()
        || leaf.len() > MAX_PDB_LEAF_LEN
        || leaf == "."
        || leaf == ".."
        || leaf.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0'])
        || leaf.contains("..")
        || leaf.bytes().any(|b| b < 0x20)
        || leaf.starts_with(' ')
    {
        return None;
    }
    let stem = stem_before(leaf, ".pdb")?;
    if stem == "." || stem.trim().is_empty() {
        return None;
    }
    Some(leaf.to_owned())
}

/// Returns ordered, deduplicated `.pdb` leaf filenames to probe in verified local search
/// directories: the PE's sanitized RSDS basename first (when present), then `<exe_stem>.pdb`.
pub fn candidate_pdb_filenames(rsds_pdb_name: Option<&str>, image_path: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    if let Some(rsds) = rsds_pdb_name.and_then(sanitize_pdb_basename) {
        out.push(rsds);
    }
    if let Some(stem_pdb) = module_pdb_filename(image_path)
        && !out.iter().any(|existing| existing.eq_ignore_ascii_case(&stem_pdb))
    {
        out.push(stem_pdb);
    }
    out
}

fn parse_pe_headers<R: Read + Seek>(reader: &mut R) -> Option<ParsedPeHeaders> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut dos = [0u8; 64];
    reader.read_exact(&mut dos).ok()?;
    if &dos[0..2] != IMAGE_DOS_SIGNATURE {
        return None;
    }
    let e_lfanew = le_u32(&dos[60..64]);
    if !(0x40..=MAX_PE_HEADER_OFFSET).contains(&e_lfanew) {
        return None;
    }

    reader.seek(SeekFrom::Start(u64::from(e_lfanew))).ok()?;
    let mut pe_hdr = [0u8; 24];
    reader.read_exact(&mut pe_hdr).ok()?;
    if &pe_hdr[0..4] != IMAGE_NT_SIGNATURE {
        return None;
    }
    let machine = le_u16(&pe_hdr[4..6]);
    let num_sections = usize::from(le_u16(&pe_hdr[6..8]));
    let opt_size = usize::from(le_u16(&pe_hdr[20..22]));
    if num_sections > MAX_SECTIONS || !(MIN_OPT_HEADER_BYTES..=MAX_OPT_HEADER_BYTES).contains(&opt_size) {
        return None;
    }

    let mut opt = vec![0u8; opt_size];
    reader.read_exact(&mut opt).ok()?;
    let magic = le_u16(&opt[0..2]);
    let (num_rva_off, data_dir_off) = match magic {
        PE32_MAGIC => (92usize, 96usize),
        PE32_PLUS_MAGIC => (108usize, 112usize),
        _ => return None,
    };
    let size_of_headers = le_u32(&opt[60..64]);
    let directory = |index: usize, least: u32| {
        let at = data_dir_off + index * 8;
        let entry = opt.get(at..at + 8)?;
        let count = le_u32(opt.get(num_rva_off..num_rva_off + 4)?) as usize;
        let (rva, size) = (le_u32(&entry[..4]), le_u32(&entry[4..]));
        (count > index && rva != 0 && size >= least).then_some((rva, size))
    };
    let function_table = directory(IMAGE_DIRECTORY_ENTRY_EXCEPTION, 8);
    let debug_dir = directory(IMAGE_DIRECTORY_ENTRY_DEBUG, 28);

    let mut sections = Vec::with_capacity(num_sections);
    let mut sec_buf = [0u8; 40];
    for _ in 0..num_sections {
        reader.read_exact(&mut sec_buf).ok()?;
        sections.push(PeSection {
            virtual_size: le_u32(&sec_buf[8..12]),
            virtual_address: le_u32(&sec_buf[12..16]),
            size_of_raw_data: le_u32(&sec_buf[16..20]),
            pointer_to_raw_data: le_u32(&sec_buf[20..24]),
        });
    }
    Some(ParsedPeHeaders { machine, size_of_headers, function_table, debug_dir, sections })
}

/// Parses a PE32 or PE32+ image's COFF machine, `SizeOfHeaders`, and section table from `reader`.
pub fn parse_pe_image_info<R: Read + Seek>(reader: &mut R) -> Option<PeImageInfo> {
    let hdrs = parse_pe_headers(reader)?;
    Some(PeImageInfo {
        machine: hdrs.machine,
        size_of_headers: hdrs.size_of_headers,
        sections: hdrs.sections,
    })
}

/// The image's table of its functions, which a stack is unwound with. Empty if it has none or if the
/// exception directory extends past its containing PE section or raw file data.
pub fn read_function_table<R: Read + Seek>(reader: &mut R) -> Vec<u8> {
    let read = |reader: &mut R| {
        let headers = parse_pe_headers(reader)?;
        let (rva, size) = headers.function_table.filter(|&(_, size)| size <= MAX_FUNCTION_TABLE_BYTES)?;
        let offset = rva_range_to_file_offset(rva, size, &headers.sections, headers.size_of_headers)?;
        reader.seek(SeekFrom::Start(offset)).ok()?;
        let mut table = vec![0u8; size as usize];
        reader.read_exact(&mut table).ok()?;
        Some(table)
    };
    read(reader).unwrap_or_default()
}

/// The entry of the function that `rva` is in. The table is in the order of its functions, and an entry of `N`
/// bytes starts with where its function does. One of 12 bytes (x64) says where it ends too, and one of 8
/// (ARM64) encodes its length in packed bits or an `.xdata` record (validated by [`arm64_function_entry`]).
pub fn function_entry<const N: usize>(table: &[u8], rva: u32) -> Option<[u8; N]> {
    let entries = table.as_chunks::<N>().0;
    let after = entries.partition_point(|entry| le_u32(&entry[..4]) <= rva);
    let entry = entries[after.checked_sub(1)?];
    (N < 12 || rva < le_u32(&entry[4..8])).then_some(entry)
}

/// Computes an ARM64 `.pdata` entry's function length in bytes:
/// - Unpacked (`flag == 0`): `unwind_data` is the `.xdata` RVA whose leading 32-bit header word
///   holds the 18-bit length (`header & 0x3_FFFF`) in 4-byte words.
/// - Packed (`flag == 1` or `2`): bits `2..=12` hold the 11-bit length in 4-byte words.
/// - Linked `.pdata` entry (`flag == 3`): references a parent `.pdata` entry per the ARM64
///   exception handling specification rather than encoding a packed function length; conservatively
///   returns `None`.
pub fn arm64_function_length(
    unwind_data: u32,
    mut read_xdata: impl FnMut(u32) -> Option<u32>,
) -> Option<u32> {
    let words = match unwind_data & 0x3 {
        0 => {
            if unwind_data == 0 {
                return None;
            }
            read_xdata(unwind_data)? & 0x3_FFFF
        }
        1 | 2 => (unwind_data >> 2) & 0x7FF,
        _ => return None,
    };
    words.checked_mul(4)
}

/// Looks up an ARM64 8-byte `.pdata` entry covering `rva`, returning `None` when `rva` falls in a
/// gap after the function's packed or `.xdata` length, or when `.xdata` cannot be read.
pub fn arm64_function_entry(
    table: &[u8],
    rva: u32,
    read_xdata: impl FnMut(u32) -> Option<u32>,
) -> Option<[u8; 8]> {
    let entry = function_entry::<8>(table, rva)?;
    let begin = le_u32(&entry[..4]);
    let unwind_data = le_u32(&entry[4..8]);
    let length = arm64_function_length(unwind_data, read_xdata)?;
    (u64::from(rva) < u64::from(begin) + u64::from(length)).then_some(entry)
}

/// Looks up the `.pdata` entry for `rva` using the entry width of `machine` (`12` bytes for AMD64,
/// `8` bytes for ARM64 with full packed/`.xdata` length verification), returning the entry bytes
/// left-aligned in a 12-byte buffer and their length.
pub fn function_entry_for_machine(
    machine: u16,
    table: &[u8],
    rva: u32,
    read_xdata: impl FnMut(u32) -> Option<u32>,
) -> Option<([u8; 12], usize)> {
    match machine {
        IMAGE_FILE_MACHINE_AMD64 => function_entry::<12>(table, rva).map(|entry| (entry, 12)),
        IMAGE_FILE_MACHINE_ARM64 => arm64_function_entry(table, rva, read_xdata).map(|entry| {
            let mut buf = [0u8; 12];
            buf[..8].copy_from_slice(&entry);
            (buf, 8)
        }),
        _ => None,
    }
}

/// Reads virtual-memory bytes at `rva` from an on-disk PE image backed by `reader`.
///
/// Serves raw PE headers when `rva < size_of_headers`, or maps a matching section RVA to its
/// initialized raw file bytes and zero-fills any `.bss` tail within `virtual_size`. Returns the
/// number of bytes written to `dst` (`0` when `rva` is unmapped or unreadable).
pub fn read_pe_virtual_memory<R: Read + Seek>(
    reader: &mut R,
    size_of_headers: u32,
    sections: &[PeSection],
    rva: u64,
    dst: &mut [u8],
) -> usize {
    if dst.is_empty() {
        return 0;
    }
    let headers_len = u64::from(size_of_headers);
    if rva < headers_len {
        let avail = (headers_len - rva).min(dst.len() as u64) as usize;
        if reader.seek(SeekFrom::Start(rva)).is_err() {
            return 0;
        }
        return read_up_to(reader, &mut dst[..avail]);
    }
    for sec in sections {
        let va = u64::from(sec.virtual_address);
        let vsize = u64::from(sec.virtual_size);
        let raw_size = u64::from(sec.size_of_raw_data);
        let raw_ptr = u64::from(sec.pointer_to_raw_data);
        let span = if vsize > 0 { vsize } else { raw_size };
        if span == 0 || rva < va {
            continue;
        }
        let rel = rva - va;
        if rel >= span {
            continue;
        }
        let total = (span - rel).min(dst.len() as u64) as usize;
        let file_backed = if raw_ptr > 0 { raw_size.min(span) } else { 0 };
        if rel < file_backed {
            let file_len = (file_backed - rel).min(total as u64) as usize;
            let Some(file_off) = raw_ptr.checked_add(rel) else {
                return 0;
            };
            if reader.seek(SeekFrom::Start(file_off)).is_err() {
                return 0;
            }
            let got = read_up_to(reader, &mut dst[..file_len]);
            if got < file_len {
                return got;
            }
            if total > file_len {
                dst[file_len..total].fill(0);
            }
            return total;
        }
        dst[..total].fill(0);
        return total;
    }
    0
}

/// Parses a PE32 or PE32+ image's `IMAGE_DEBUG_TYPE_CODEVIEW` (`RSDS`) entry from `reader` and
/// returns the PDB's identity with only its sanitized leaf filename (never any directory, drive, or UNC prefix).
pub fn pdb_of_image<R: Read + Seek>(reader: &mut R) -> Option<PdbOfImage> {
    let hdrs = parse_pe_headers(reader)?;
    let (debug_rva, debug_size) = hdrs.debug_dir?;

    let debug_file_off = rva_to_file_offset(debug_rva, &hdrs.sections, hdrs.size_of_headers)?;
    let entry_count = ((debug_size as usize) / 28).min(MAX_DEBUG_ENTRIES);
    reader.seek(SeekFrom::Start(debug_file_off)).ok()?;
    let mut dir_bytes = vec![0u8; entry_count * 28];
    reader.read_exact(&mut dir_bytes).ok()?;

    for entry in dir_bytes.as_chunks::<28>().0 {
        let entry_type = le_u32(&entry[12..16]);
        if entry_type != IMAGE_DEBUG_TYPE_CODEVIEW {
            continue;
        }
        let size_of_data = le_u32(&entry[16..20]) as usize;
        if !(RSDS_HEADER_LEN + 1..=MAX_CV_RECORD_BYTES).contains(&size_of_data) {
            continue;
        }
        let addr_of_raw = le_u32(&entry[20..24]);
        let ptr_to_raw = le_u32(&entry[24..28]);
        let cv_off = if ptr_to_raw != 0 {
            u64::from(ptr_to_raw)
        } else if addr_of_raw != 0 {
            let Some(off) = rva_to_file_offset(addr_of_raw, &hdrs.sections, hdrs.size_of_headers) else {
                continue;
            };
            off
        } else {
            continue;
        };

        if reader.seek(SeekFrom::Start(cv_off)).is_err() {
            continue;
        }
        let mut cv = vec![0u8; size_of_data];
        if reader.read_exact(&mut cv).is_err() {
            continue;
        }
        if &cv[0..4] != RSDS_SIGNATURE {
            continue;
        }
        let tail = &cv[RSDS_HEADER_LEN..];
        let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        return Some(PdbOfImage {
            guid: cv[4..20].try_into().unwrap(),
            age: le_u32(&cv[20..24]),
            name: std::str::from_utf8(&tail[..nul_pos]).ok().and_then(sanitize_pdb_basename),
        });
    }
    None
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        match reader.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    done
}

fn rva_range_to_file_offset(
    rva: u32,
    size: u32,
    sections: &[PeSection],
    size_of_headers: u32,
) -> Option<u64> {
    if size == 0 {
        return None;
    }
    let end_rva = u64::from(rva).checked_add(u64::from(size))?;
    for sec in sections {
        let sec_va = u64::from(sec.virtual_address);
        if u64::from(rva) >= sec_va {
            let rel = u64::from(rva) - sec_va;
            let span = if sec.virtual_size > 0 {
                u64::from(sec.virtual_size)
            } else {
                u64::from(sec.size_of_raw_data)
            };
            let rel_end = rel.checked_add(u64::from(size))?;
            if sec.pointer_to_raw_data > 0 && rel_end <= span && rel_end <= u64::from(sec.size_of_raw_data) {
                let file_start = u64::from(sec.pointer_to_raw_data).checked_add(rel)?;
                file_start.checked_add(u64::from(size))?;
                return Some(file_start);
            }
        }
    }
    if size_of_headers > 0 && end_rva <= u64::from(size_of_headers) {
        return Some(u64::from(rva));
    }
    None
}

fn rva_to_file_offset(rva: u32, sections: &[PeSection], size_of_headers: u32) -> Option<u64> {
    for sec in sections {
        if rva >= sec.virtual_address {
            let rel = rva - sec.virtual_address;
            let span = sec.virtual_size.max(sec.size_of_raw_data);
            if rel < span && rel < sec.size_of_raw_data {
                return u64::from(sec.pointer_to_raw_data).checked_add(u64::from(rel));
            }
        }
    }
    if size_of_headers > 0 && rva < size_of_headers {
        return Some(u64::from(rva));
    }
    None
}

fn le_u16(slice: &[u8]) -> u16 {
    u16::from_le_bytes(slice.try_into().unwrap())
}

fn le_u32(slice: &[u8]) -> u32 {
    u32::from_le_bytes(slice.try_into().unwrap())
}

#[cfg(test)]
#[path = "pe_debug_tests.rs"]
mod tests;
