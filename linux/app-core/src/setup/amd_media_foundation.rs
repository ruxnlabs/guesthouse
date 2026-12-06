//! Reads AMD's display INF for the Media Foundation transforms of one card, and prepares the
//! registry entries the guest needs so programs using Media Foundation find its hardware encoders.
//!
//! A guest never installs AMD's display INF, so its Media Foundation transforms and COM classes
//! aren't registered. Unlike NVIDIA's user-mode MFTs, AMD's INF also puts `MFT_CODEC_MERIT_Attribute`
//! in each transform's `Attributes` blob, which makes Windows query `IOPMVideoOutput` through the
//! display driver's protected-output escapes during activation. Stripping that merit attribute lets
//! Windows activate the hardware transform directly without touching content protection.

use super::amd_package::{display_inf, file_name};
use super::guest_driver::AMD_STORE_FOLDER;
use super::inf::latin1;
use crate::text::base64_encode;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

const GUEST_STORE_ROOT: &str = r"C:\Windows\System32\HostDriverStore\FileRepository";
const AMD_VENDOR: &str = "1002";
const SUBSYS_MARKER: &str = "&subsys_";
const AFMI_MAGIC: &[u8; 4] = b"AFMI";
/// `MFT_CODEC_MERIT_Attribute` (`88a7cb15-7b07-4a34-9128-e64c6703c4d3`), little-endian GUID bytes.
const MERIT_ATTR_GUID: [u8; 16] =
    [0x15, 0xCB, 0xA7, 0x88, 0x07, 0x7B, 0x34, 0x4A, 0x91, 0x28, 0xE6, 0x4C, 0x67, 0x03, 0xC4, 0xD3];
const VT_LPWSTR: u64 = 0x1F;
const VT_BLOB: u64 = 0x1011;
const AFMI_HEADER: usize = 8;
const AFMI_ENTRY: usize = 32;

const FLAG_SZ: u32 = 0x0;
const FLAG_BINARY: u32 = 0x1;
const FLAG_KEYONLY: u32 = 0x10;
const FLAG_DWORD: u32 = 0x10001;
const FLAG_EXPAND_SZ: u32 = 0x20000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value")]
pub enum RegValue {
    KeyOnly,
    String(String),
    ExpandString(String),
    DWord(i32),
    Binary(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegEntry {
    pub key: String,
    pub name: String,
    #[serde(flatten)]
    pub value: RegValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Registrations {
    pub transforms: usize,
    pub entries: Vec<RegEntry>,
}

/// Joins INF line continuations (`\` at the end of a line).
fn join_continued(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        let trimmed_end = line.trim_end();
        if let Some(prefix) = trimmed_end.strip_suffix('\\') {
            cur.push_str(prefix);
        } else if cur.is_empty() {
            out.push(line.to_owned());
        } else {
            cur.push_str(line);
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Splits an INF line into comma-separated fields, respecting quotes and stopping at `;` comments.
fn split_fields(line: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        let val = if chars.peek() == Some(&'"') {
            chars.next();
            let mut s = String::new();
            loop {
                match chars.next() {
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        s.push('"');
                    }
                    Some('"') => break,
                    Some(c) => s.push(c),
                    None => return None,
                }
            }
            while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                chars.next();
            }
            s
        } else {
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c == ',' || c == ';' {
                    break;
                }
                s.push(c);
                chars.next();
            }
            s.trim().to_owned()
        };
        fields.push(val);
        match chars.peek() {
            Some(',') => {
                chars.next();
            }
            Some(';') | None => return Some(fields),
            _ => return None,
        }
    }
}

fn expand_tokens(text: &str, strings: &HashMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('%')?;
        let token = &after[..end];
        if token.is_empty() {
            out.push('%');
        } else {
            out.push_str(strings.get(&token.to_ascii_lowercase())?);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn parse_number(text: &str) -> Option<i32> {
    let s = text.trim();
    if s.is_empty() {
        return Some(0);
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).ok().map(|v| v as i32);
    }
    s.parse::<u32>().ok().map(|v| v as i32)
}

/// Removes `MFT_CODEC_MERIT_Attribute` from a serialized `IMFAttributes` (`AFMI`) registry blob
/// and shifts trailing string/blob pool offsets to keep every remaining entry valid.
pub fn strip_merit_afmi(raw: &[u8]) -> Vec<u8> {
    if raw.len() < AFMI_HEADER || &raw[..4] != AFMI_MAGIC {
        return raw.to_vec();
    }
    let count = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
    let entries_end = AFMI_HEADER + count.saturating_mul(AFMI_ENTRY);
    if raw.len() < entries_end {
        return raw.to_vec();
    }
    let mut kept = Vec::with_capacity(count);
    let mut removed = 0usize;
    for i in 0..count {
        let off = AFMI_HEADER + i * AFMI_ENTRY;
        let entry = &raw[off..off + AFMI_ENTRY];
        if entry[..16] == MERIT_ATTR_GUID {
            removed += 1;
        } else {
            kept.push(entry.to_vec());
        }
    }
    if removed == 0 {
        return raw.to_vec();
    }
    let delta = (removed * AFMI_ENTRY) as u32;
    for entry in &mut kept {
        let vt = u64::from_le_bytes(entry[16..24].try_into().unwrap());
        if vt == VT_LPWSTR || vt == VT_BLOB {
            let hi = u32::from_le_bytes(entry[28..32].try_into().unwrap());
            if hi < entries_end as u32 {
                return raw.to_vec();
            }
            entry[28..32].copy_from_slice(&(hi - delta).to_le_bytes());
        }
    }
    let mut out = Vec::with_capacity(raw.len() - removed * AFMI_ENTRY);
    out.extend_from_slice(AFMI_MAGIC);
    out.extend_from_slice(&((count - removed) as u32).to_le_bytes());
    for entry in kept {
        out.extend_from_slice(&entry);
    }
    out.extend_from_slice(&raw[entries_end..]);
    out
}

fn rewrite_package_path(raw: &str, files_folder: &str) -> String {
    let store = format!(r"{GUEST_STORE_ROOT}\{AMD_STORE_FOLDER}");
    let with_folder = format!(r"%13%\{files_folder}");
    let lower = raw.to_ascii_lowercase();
    let needle = with_folder.to_ascii_lowercase();
    if let Some(pos) = lower.find(&needle) {
        let mut out = String::with_capacity(raw.len() + store.len());
        out.push_str(&raw[..pos]);
        out.push_str(&store);
        out.push_str(&raw[pos + needle.len()..]);
        return out.replace("%13%", &store);
    }
    raw.replace("%13%", &store)
}

fn is_guid_segment(seg: &str) -> Option<String> {
    let s = seg.trim_start_matches('{').trim_end_matches('}');
    let parts: Vec<&str> = s.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    if parts.len() == 5
        && parts.iter().zip(lens).all(|(p, l)| p.len() == l && p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_transform_guid(normalized_key: &str) -> Option<String> {
    let lower = normalized_key.to_ascii_lowercase();
    let rest = lower.strip_prefix(r"software\classes\")?;
    let rest = rest.strip_prefix(r"wow6432node\").unwrap_or(rest);
    let after = rest.strip_prefix(r"mediafoundation\transforms\")?;
    let first = after.split('\\').next()?;
    is_guid_segment(first)
}

fn is_wanted_key(normalized_key: &str, transforms: &HashSet<String>) -> bool {
    let lower = normalized_key.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix(r"software\classes\") {
        let rest = rest.strip_prefix(r"wow6432node\").unwrap_or(rest);
        if rest == r"mediafoundation\transforms" || rest.starts_with(r"mediafoundation\transforms\") {
            return true;
        }
        if let Some(clsid_rest) = rest.strip_prefix(r"clsid\") {
            let seg = clsid_rest.split('\\').next().unwrap_or("");
            if let Some(g) = is_guid_segment(seg) {
                return transforms.contains(&g);
            }
        }
    }
    if let Some(rest) = lower.strip_prefix(r"software\") {
        let rest = rest.strip_prefix(r"wow6432node\").unwrap_or(rest);
        return rest == r"microsoft\windows media foundation\hardwaremft";
    }
    false
}

fn matches_device(id: &str, wanted_prefix: &str) -> Option<bool> {
    let lower = id.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix(wanted_prefix)?;
    if rest.is_empty() || rest.starts_with('&') { Some(lower.contains(SUBSYS_MARKER)) } else { None }
}

struct ParsedAddRegLine {
    key: String,
    name: String,
    flags: u32,
    data: Vec<String>,
}

fn parse_addreg_line(line: &str, strings: &HashMap<String, String>) -> Option<ParsedAddRegLine> {
    let fields = split_fields(line)?;
    if fields.len() < 4 {
        return None;
    }
    let root = fields[0].trim();
    let prefix = if root.eq_ignore_ascii_case("hkcr") {
        r"SOFTWARE\Classes\"
    } else if root.eq_ignore_ascii_case("hklm") {
        ""
    } else {
        return None;
    };
    let subkey = expand_tokens(&fields[1], strings)?;
    let subkey = subkey.trim_matches('\\');
    let key = format!("{prefix}{subkey}");
    let name = expand_tokens(&fields[2], strings)?;
    let flags_str = expand_tokens(&fields[3], strings)?;
    let flags = parse_number(&flags_str)? as u32;
    Some(ParsedAddRegLine { key, name, flags, data: fields[4..].to_vec() })
}

fn build_value(
    parsed: &ParsedAddRegLine,
    strings: &HashMap<String, String>,
    files_folder: &str,
) -> Option<RegValue> {
    match parsed.flags {
        FLAG_KEYONLY => Some(RegValue::KeyOnly),
        FLAG_SZ => {
            if parsed.data.len() > 1 {
                return None;
            }
            let raw = parsed.data.first().map(String::as_str).unwrap_or("");
            Some(RegValue::String(expand_tokens(raw, strings)?))
        }
        FLAG_EXPAND_SZ => {
            if parsed.data.len() > 1 {
                return None;
            }
            let raw = parsed.data.first().map(String::as_str).unwrap_or("");
            Some(RegValue::ExpandString(rewrite_package_path(raw, files_folder)))
        }
        FLAG_DWORD => {
            if parsed.data.len() != 1 {
                return None;
            }
            Some(RegValue::DWord(parse_number(&parsed.data[0])?))
        }
        FLAG_BINARY => {
            let mut bytes = Vec::new();
            for item in &parsed.data {
                let t = item.trim();
                if t.is_empty() {
                    continue;
                }
                bytes.push(u8::from_str_radix(t, 16).ok()?);
            }
            if parsed.name.eq_ignore_ascii_case("Attributes") {
                bytes = strip_merit_afmi(&bytes);
            }
            Some(RegValue::Binary(base64_encode(&bytes)))
        }
        _ => None,
    }
}

/// Parses all Media Foundation transform & COM class registrations for `card_device` from an INF.
pub fn parse_registrations(text: &str, files_folder: &str, card_device: u32) -> Registrations {
    let mut strings: HashMap<String, String> = HashMap::new();
    let mut sections: HashMap<String, Vec<String>> = HashMap::new();
    let mut addregs: HashMap<String, Vec<String>> = HashMap::new();
    let mut own_installs = Vec::new();
    let mut subsys_installs = Vec::new();
    let wanted = format!("pci\\ven_{}&dev_{:04x}", AMD_VENDOR.to_ascii_lowercase(), card_device);

    let mut cur_section = String::new();
    for line in join_continued(text) {
        let trimmed = line.split(';').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(sec) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            cur_section = sec.trim().to_ascii_lowercase();
            sections.entry(cur_section.clone()).or_default();
            continue;
        }
        if cur_section == "strings" {
            if let Some((k, rhs)) = line.split_once('=')
                && let Some(vals) = split_fields(rhs)
                && let Some(v) = vals.into_iter().next()
            {
                strings.insert(k.trim().to_ascii_lowercase(), v);
            }
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.split_once('=') {
            if lhs.trim().eq_ignore_ascii_case("addreg") {
                let target = addregs.entry(cur_section.clone()).or_default();
                for name in rhs.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
                    if !target.contains(&name) {
                        target.push(name);
                    }
                }
            } else if rhs.to_ascii_lowercase().contains(&wanted)
                && let Some(vals) = split_fields(rhs)
                && let Some(install_sec) = vals.first().filter(|s| !s.is_empty())
            {
                for id in vals.iter().skip(1) {
                    if let Some(is_subsys) = matches_device(id, &wanted) {
                        let list = if is_subsys { &mut subsys_installs } else { &mut own_installs };
                        let sec = install_sec.to_ascii_lowercase();
                        if !list.contains(&sec) {
                            list.push(sec);
                        }
                    }
                }
            }
        }
        if !cur_section.is_empty()
            && let Some(list) = sections.get_mut(&cur_section)
        {
            list.push(line);
        }
    }

    let installs = if !own_installs.is_empty() { own_installs } else { subsys_installs };
    if installs.is_empty() {
        return Registrations { transforms: 0, entries: Vec::new() };
    }

    let mut reg_sections = Vec::new();
    for inst in installs {
        if let Some(names) = addregs.get(&inst) {
            for name in names {
                if !reg_sections.contains(name) {
                    reg_sections.push(name.clone());
                }
            }
        }
    }

    let mut parsed_lines = Vec::new();
    for sec in reg_sections {
        let Some(lines) = sections.get(&sec) else { continue };
        for line in lines {
            if let Some(parsed) = parse_addreg_line(line, &strings) {
                parsed_lines.push(parsed);
            }
        }
    }

    let mut transforms = HashSet::new();
    for line in &parsed_lines {
        if let Some(g) = extract_transform_guid(&line.key) {
            transforms.insert(g);
        }
    }
    if transforms.is_empty() {
        return Registrations { transforms: 0, entries: Vec::new() };
    }

    let mut entries: Vec<RegEntry> = Vec::new();
    let mut index_by_key: HashMap<(String, String), usize> = HashMap::new();
    for line in &parsed_lines {
        if !is_wanted_key(&line.key, &transforms) {
            continue;
        }
        let Some(value) = build_value(line, &strings, files_folder) else { continue };
        let dedup = (line.key.to_ascii_lowercase(), line.name.to_ascii_lowercase());
        if let Some(&idx) = index_by_key.get(&dedup) {
            entries[idx].value = value;
        } else {
            index_by_key.insert(dedup, entries.len());
            entries.push(RegEntry { key: line.key.clone(), name: line.name.clone(), value });
        }
    }

    Registrations { transforms: transforms.len(), entries }
}

/// Returns base64-ready JSON of the INF's Media Foundation registrations for `card_device`, or
/// `Ok(None)` when the INF registers no transforms for that card.
pub fn transforms_json(user_driver: &Path, card_device: u32) -> Result<Option<String>, String> {
    let inf = display_inf(user_driver).ok_or("AMD's driver was unpacked without its INF")?;
    let text =
        fs::read(&inf).map(|data| latin1(&data)).map_err(|why| format!("its INF can't be read: {why}"))?;
    let regs = parse_registrations(&text, &file_name(user_driver), card_device);
    if regs.entries.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(&regs).map(Some).map_err(|why| format!("could not encode transforms: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::amd_guest_folder::stand_in::lay_out_driver;
    use crate::setup::amd_package::stand_in::{INF_NAME, lay_out_package};
    use crate::testing::Scratch;

    fn sample_afmi(with_merit: bool) -> Vec<u8> {
        // Two entries without merit (or three with merit): a DWORD, MERIT (optional), and an LPWSTR.
        let count: u32 = if with_merit { 3 } else { 2 };
        let str_bytes: Vec<u8> = "TestEnc\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let pool_off = (AFMI_HEADER + count as usize * AFMI_ENTRY) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(AFMI_MAGIC);
        out.extend_from_slice(&count.to_le_bytes());

        let mut e0 = [0u8; AFMI_ENTRY];
        e0[..16].copy_from_slice(&[1; 16]);
        e0[16..24].copy_from_slice(&0x13u64.to_le_bytes());
        e0[24..28].copy_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&e0);

        if with_merit {
            let mut em = [0u8; AFMI_ENTRY];
            em[..16].copy_from_slice(&MERIT_ATTR_GUID);
            em[16..24].copy_from_slice(&0x13u64.to_le_bytes());
            em[24..28].copy_from_slice(&8u32.to_le_bytes());
            out.extend_from_slice(&em);
        }

        let mut e1 = [0u8; AFMI_ENTRY];
        e1[..16].copy_from_slice(&[2; 16]);
        e1[16..24].copy_from_slice(&VT_LPWSTR.to_le_bytes());
        e1[24..28].copy_from_slice(&(str_bytes.len() as u32).to_le_bytes());
        e1[28..32].copy_from_slice(&pool_off.to_le_bytes());
        out.extend_from_slice(&e1);

        out.extend_from_slice(&str_bytes);
        out
    }

    #[test]
    fn strip_merit_removes_only_merit_and_shifts_pool_offsets() {
        let stripped = strip_merit_afmi(&sample_afmi(true));
        assert_eq!(stripped, sample_afmi(false));
        assert_eq!(strip_merit_afmi(&sample_afmi(false)), sample_afmi(false));
    }

    fn hex_bytes(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(",")
    }

    #[test]
    fn parses_card_transforms_without_hkr_and_rewrites_store_and_merit() {
        let attrs = hex_bytes(&sample_afmi(true));
        let inf = format!(
            "[Strings]\n\
             REG_SZ = 0x00000000\n\
             REG_BINARY = 0x00000001\n\
             REG_DWORD = 0x00010001\n\
             REG_EXPAND_SZ = 0x00020000\n\
             FLG_ADDREG_KEYONLY = 0x00000010\n\
             [ATI.Mfg]\n\
             \"Card\" = Install_A, PCI\\VEN_1002&DEV_7551&REV_C0\n\
             \"Other\" = Install_B, PCI\\VEN_1002&DEV_747E&REV_C1\n\
             [Install_A]\n\
             AddReg = MFT_Sec, Unrelated_Sec\n\
             [Install_B]\n\
             AddReg = Other_Sec\n\
             [MFT_Sec]\n\
             HKCR,\"MediaFoundation\\Transforms\\11111111-2222-3333-4444-555555555555\",,,Enc64\n\
             HKCR,\"MediaFoundation\\Transforms\\11111111-2222-3333-4444-555555555555\",Attributes,%REG_BINARY%,{attrs}\n\
             HKCR,\"MediaFoundation\\Transforms\\11111111-2222-3333-4444-555555555555\",MFTFlags,%REG_DWORD%,0x00000004\n\
             HKCR,\"MediaFoundation\\Transforms\\Categories\\f79eac7d-e545-4387-bdee-d647d7bde42a\\11111111-2222-3333-4444-555555555555\",,%FLG_ADDREG_KEYONLY%\n\
             HKLM,\"Software\\Classes\\CLSID\\{{11111111-2222-3333-4444-555555555555}}\\InProcServer32\",,%REG_EXPAND_SZ%,%13%\\B026716\\enc64.dll\n\
             HKR,\"MediaFoundation\\Transforms\\11111111-2222-3333-4444-555555555555\",MFTFlags,%REG_DWORD%,0x00000004\n\
             HKLM,\"Software\\Microsoft\\Windows Media Foundation\\HardwareMFT\",EnableDecoders,%REG_DWORD%,0x00000001\n\
             [Unrelated_Sec]\n\
             HKLM,\"Software\\AMD\\KeepOut\",Val,%REG_DWORD%,1\n\
             [Other_Sec]\n\
             HKCR,\"MediaFoundation\\Transforms\\aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\",,,Other\n"
        );
        let regs = parse_registrations(&inf, "B026716", 0x7551);
        assert_eq!(regs.transforms, 1);
        assert!(!regs.entries.iter().any(|e| e.key.contains("KeepOut")));
        assert!(!regs.entries.iter().any(|e| e.key.contains("aaaaaaaa")));
        assert_eq!(regs.entries.len(), 6, "{:?}", regs.entries);

        let attr_entry = regs.entries.iter().find(|e| e.name == "Attributes").unwrap();
        assert_eq!(attr_entry.value, RegValue::Binary(base64_encode(&sample_afmi(false))));

        let dll_entry = regs.entries.iter().find(|e| e.key.contains("InProcServer32")).unwrap();
        assert_eq!(
            dll_entry.value,
            RegValue::ExpandString(
                r"C:\Windows\System32\HostDriverStore\FileRepository\amdxc.inf_amd64_gpupv\enc64.dll"
                    .to_owned()
            )
        );
        assert!(regs.entries.iter().any(|e| matches!(e.value, RegValue::KeyOnly)));
    }

    #[test]
    fn transforms_json_returns_none_when_card_has_no_transforms() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, "Display/WT6A_INF", "B026716", false);
        lay_out_package(&scratch, "Display/WT6A_INF", "B026716");
        let folder = scratch.path("Display/WT6A_INF/B026716");
        assert_eq!(transforms_json(&folder, 0x747E).unwrap(), None);
        let inf = folder.parent().unwrap().join(INF_NAME);
        fs::remove_file(inf).unwrap();
        assert!(transforms_json(&folder, 0x747E).unwrap_err().contains("without its INF"));
    }
}
