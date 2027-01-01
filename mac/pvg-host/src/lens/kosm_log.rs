// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Parsers for `libkosm_host` log lines mapped onto L0 host Lens events.

pub(super) fn parse_ctx_id(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("ctx ")?;
    let digits_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    if rest.as_bytes().get(digits_end).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return None;
    }
    rest[..digits_end].parse().ok()
}

/// The kind of the pipeline and Metal's reason, in `mesh pipeline refused: Fragment input(s) ...`. A library is
/// what its pipelines are made of, so it is one of the kinds: `library 7 (9 bytes, kind 1) refused: ...`.
pub(super) fn parse_refused_pipeline(line: &str) -> Option<(&str, &str)> {
    const KINDS: &[&str] = &["render", "mesh", "compute", "logic render", "logic mesh"];
    let (before, detail) = line.split_once(" refused: ")?;
    let what = match before.strip_suffix(" pipeline") {
        Some(what) => *KINDS.iter().find(|&&kind| kind == what)?,
        None if before.starts_with("library ") && before.ends_with(')') => "library",
        None => return None,
    };
    Some((what, detail.trim()))
}

pub(super) fn parse_refused_error_code(line: &str) -> Option<i64> {
    let (_, after) = line.split_once("): refused, error ")?;
    let digits_end = after.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    after[..digits_end].parse::<u32>().ok().map(i64::from)
}

pub(super) fn parse_paren_code(line: &str, marker: &str) -> Option<i64> {
    let (_, after) = line.split_once(marker)?;
    let (inside, _) = after.split_once(')')?;
    inside.parse::<i64>().ok()
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

pub(super) fn is_kosm_host_fault_error(line: &str) -> bool {
    if contains_ignore_ascii_case(line, "dump:")
        || contains_ignore_ascii_case(line, "archive")
        || contains_ignore_ascii_case(line, "not offered")
    {
        return false;
    }
    const FAULT_PATTERNS: &[&str] =
        &["cannot map or allocate", "command buffer", "command queue", "device lost", "metal", "failed"];
    FAULT_PATTERNS.iter().any(|pat| contains_ignore_ascii_case(line, pat))
}
