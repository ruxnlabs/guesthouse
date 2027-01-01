//! Paths of images and PDBs as text, and which module an address is in.
//!
//! What opens a file or names an address is the [worker](super::worker)'s. The rules for which paths it may
//! open at all are here, so that they are tested on any system:
//!
//! - Only a file on a fixed drive counts, with no link in place of it or of a folder on the way. No network
//!   path, no device and no stream beside a file is one.
//! - A PDB is only looked for in the folders the caller named. Without one an address stays module and offset.

use guesthouse_lens_capture::{MAX_PDB_PATHS, validate_pdb_path, validate_pdb_paths};
use std::collections::BTreeMap;

/// Filesystem node classification used by local PDB search-path verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAttrKind {
    Missing,
    Reparse,
    Directory,
    RegularFile,
}

/// The part of a file's name before `ending`, in any case, or `None` if the name has another ending or nothing
/// before it. A name can have any characters, so it is not cut at a place that was only counted.
pub fn stem_before<'a>(name: &'a str, ending: &str) -> Option<&'a str> {
    let (stem, its_ending) = name.split_at_checked(name.len().checked_sub(ending.len())?)?;
    (!stem.is_empty() && its_ending.eq_ignore_ascii_case(ending)).then_some(stem)
}

/// Returns `true` when `leaf` is a regular `.pdb` filename with a non-empty stem.
pub fn is_pdb_file_name(leaf: &str) -> bool {
    stem_before(leaf, ".pdb").is_some()
}

/// Those of the caller's PDB paths that may be looked in at all, and whether that is all of them.
pub fn usable_pdb_paths(paths: &[String]) -> (Vec<String>, bool) {
    let good = paths.iter().filter_map(|path| validate_pdb_path(path).ok());
    let good: Vec<String> = good.take(MAX_PDB_PATHS).collect();
    let is_all = good.len() == paths.len();
    (good, is_all)
}

fn split_local_file_path(path: &str, collapse_interior_dot: bool) -> Option<(&str, Vec<&str>)> {
    let bytes = path.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'\\'
        || path.ends_with('\\')
    {
        return None;
    }
    let raw: Vec<&str> = path[3..].split('\\').collect();
    if raw.is_empty() || raw.last() == Some(&".") {
        return None;
    }
    let mut parts = Vec::with_capacity(raw.len());
    for part in raw {
        if part.is_empty()
            || part == ".."
            || (!collapse_interior_dot && part == ".")
            || part.contains(['/', ':', '*', '?', '"', '<', '>', '|', '\0'])
            || part.bytes().any(|b| b < 0x20)
        {
            return None;
        }
        if part != "." {
            parts.push(part);
        }
    }
    (!parts.is_empty()).then_some((&path[..3], parts))
}

/// Validates a strict local Windows file path (`X:\dir\...\file.ext`), rejecting UNC, device,
/// forward-slash, traversal (`.`/`..`), wildcard, ADS (`:`), and control characters.
/// Returns `(drive_root, components)` where `drive_root` is `"X:\\"`.
pub fn split_verified_local_file_path(path: &str) -> Option<(&str, Vec<&str>)> {
    split_local_file_path(path, false)
}

/// Validates and normalizes a local Windows PE path (`X:\dir\...\file.ext`), collapsing benign
/// interior `\.` current-directory segments (emitted by Windows PEB `Ldr` / Toolhelp for
/// `.\build\app.exe` launches) while rejecting UNC, device, `..`, trailing `.`/`\`, and ADS.
pub fn normalize_local_pe_path(path: &str) -> Option<String> {
    let (root, parts) = split_local_file_path(path, true)?;
    Some(format!("{root}{}", parts.join("\\")))
}

/// Extracts a safe `<stem>.pdb` filename from a module image path, rejecting traversal or
/// drive/ADS characters.
pub fn module_pdb_filename(image_path: &str) -> Option<String> {
    let leaf = super::minidump::sanitize_dump_module_name(image_path)?;
    if leaf.contains(['*', '?', '"', '<', '>', '|']) || leaf.bytes().any(|b| b < 0x20) {
        return None;
    }
    let stem = leaf.rsplit_once('.').map_or(leaf, |(s, _)| s);
    if stem.is_empty() || stem == "." || stem == ".." {
        return None;
    }
    Some(format!("{stem}.pdb"))
}

/// Translates an NT device path (e.g. `\Device\HarddiskVolume3\bench\app.exe`) into a Win32
/// drive path (`C:\bench\app.exe`) using a precomputed `(device_prefix, drive_root)` map.
pub fn translate_nt_device_path(path: &str, dos_devices: &[(String, String)]) -> String {
    let lower = path.to_ascii_lowercase();
    for (dev_prefix, drive_root) in dos_devices {
        let dev_lower = dev_prefix.to_ascii_lowercase();
        if lower.starts_with(&dev_lower)
            && let Some(rest) = path[dev_prefix.len()..].strip_prefix('\\')
        {
            return format!("{drive_root}{rest}");
        }
    }
    path.to_owned()
}

/// Expands a module image path into verified local fixed-drive path candidates (`X:\...`).
/// Collapses benign interior `\.` segments from PEB/Toolhelp paths; single-leading-backslash
/// drive-less NT paths (`\dir\file.exe`, never `\\` UNC or `\Device\...`) are combined with each
/// unique fixed-drive root from `dos_devices` and validated via [`normalize_local_pe_path`].
pub fn resolve_local_pe_candidates(path: &str, dos_devices: &[(String, String)]) -> Vec<String> {
    let translated = translate_nt_device_path(path, dos_devices);
    if let Some(norm) = normalize_local_pe_path(&translated) {
        return vec![norm];
    }
    let Some(rel) = translated.strip_prefix('\\') else { return Vec::new() };
    if rel.is_empty() || rel.starts_with('\\') {
        return Vec::new();
    }
    let first_seg = rel.split('\\').next().unwrap_or("");
    if first_seg.eq_ignore_ascii_case("Device") || first_seg == "??" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for (_, root) in dos_devices {
        if seen.iter().any(|r| r.eq_ignore_ascii_case(root)) {
            continue;
        }
        if let Some(norm) = normalize_local_pe_path(&format!("{root}{rel}")) {
            seen.push(root.as_str());
            out.push(norm);
        }
    }
    out
}

/// Resolves validated user PDB paths (directories or `.pdb` files) to unique verified `DRIVE_FIXED`
/// non-reparse directories suitable for `dbghelp.dll` search paths.
pub fn resolve_local_pdb_search_dirs(
    paths: &[String],
    is_fixed_drive: impl Fn(&str) -> bool,
    inspect: impl Fn(&str) -> PathAttrKind,
) -> Vec<String> {
    let Ok(validated) = validate_pdb_paths(paths) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for path in validated {
        let Some(dir) = resolve_single_pdb_dir(&path, &is_fixed_drive, &inspect) else {
            continue;
        };
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&dir)) {
            out.push(dir);
        }
    }
    out
}

fn resolve_single_pdb_dir(
    path: &str,
    is_fixed_drive: &impl Fn(&str) -> bool,
    inspect: &impl Fn(&str) -> PathAttrKind,
) -> Option<String> {
    let root = path.get(..3)?;
    if !is_fixed_drive(root) {
        return None;
    }
    let parts: Vec<&str> = path[3..].split('\\').collect();
    if parts.is_empty() {
        return None;
    }
    let mut current = root.to_owned();
    let mut parent_dir = String::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            parent_dir.clone_from(&current);
            current.push('\\');
        }
        current.push_str(part);
        let kind = inspect(&current);
        let is_last = idx + 1 == parts.len();
        if !is_last {
            if kind != PathAttrKind::Directory {
                return None;
            }
        } else {
            return match kind {
                PathAttrKind::Directory => Some(current),
                PathAttrKind::RegularFile if parts.len() >= 2 && is_pdb_file_name(part) => Some(parent_dir),
                _ => None,
            };
        }
    }
    None
}

/// Loaded module address range (`[base, base + size)`) for fail-closed `module+0xOFFSET` fallback
/// and offline PE/PDB loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRange {
    pub base: u64,
    pub size: u64,
    pub name: String,
    pub image_path: String,
}

/// Ordered module table enabling O(log N) address -> `module+0xOFFSET` formatting.
#[derive(Debug, Default, Clone)]
pub struct ModuleMap {
    by_base: BTreeMap<u64, ModuleRange>,
}

impl ModuleMap {
    pub fn insert(&mut self, base: u64, size: u64, image_path: &str) {
        if base == 0 || size == 0 {
            return;
        }
        let name = module_basename(image_path);
        let incoming = normalize_local_pe_path(image_path);
        // Prefer retaining a richer full path (e.g. `C:\...`) if the same base is re-inserted
        // with only a bare filename or NT path.
        let keep_existing_path = self.by_base.get(&base).is_some_and(|existing| {
            normalize_local_pe_path(&existing.image_path).is_some() && incoming.is_none()
        });
        let stored_path = if keep_existing_path {
            self.by_base.get(&base).map(|r| r.image_path.clone()).unwrap_or_default()
        } else {
            incoming.unwrap_or_else(|| image_path.to_owned())
        };
        self.by_base.insert(base, ModuleRange { base, size, name, image_path: stored_path });
    }

    /// Returns the loaded [`ModuleRange`] containing `addr`, if mapped.
    pub fn range_of(&self, addr: u64) -> Option<&ModuleRange> {
        self.by_base
            .range(..=addr)
            .next_back()
            .filter(|(_, range)| addr < range.base.saturating_add(range.size))
            .map(|(_, range)| range)
    }

    /// Formats `addr` as `module+0xOFFSET` if it falls inside a known module, else `0xADDR`.
    pub fn format_offset(&self, addr: u64) -> String {
        if let Some(range) = self.range_of(addr) {
            return format!("{}+0x{:X}", range.name, addr - range.base);
        }
        format!("0x{addr:X}")
    }

    /// The modules that any of these addresses is in, each one once.
    pub fn ranges_of(&self, addrs: &[u64]) -> Vec<&ModuleRange> {
        let hit: BTreeMap<u64, &ModuleRange> =
            addrs.iter().filter_map(|&addr| self.range_of(addr)).map(|range| (range.base, range)).collect();
        hit.into_values().collect()
    }

    /// Returns the base address of the module containing `addr`, if mapped.
    pub fn base_of(&self, addr: u64) -> Option<u64> {
        self.range_of(addr).map(|range| range.base)
    }
}

/// Extracts a clean module filename from a Windows or NT device path.
pub fn module_basename(path: &str) -> String {
    let leaf = path.rsplit(['\\', '/']).next().unwrap_or(path).trim();
    if leaf.is_empty() { "<unknown>".to_owned() } else { leaf.to_owned() }
}

/// Whether an address `offset` bytes after a symbol's start is in it. Windows names the last symbol before an
/// address, however far that is, so code that the PDB says nothing of would go by the name of other code. A
/// `size` of 0 is one that isn't known.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_in_symbol(size: u32, offset: u64) -> bool {
    size == 0 || offset < u64::from(size)
}

#[cfg(test)]
#[path = "symbols_tests.rs"]
mod tests;
