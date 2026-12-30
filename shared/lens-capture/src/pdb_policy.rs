//! Strict local-only Windows PDB path validator.
//!
//! Only canonical local drive paths (`C:\...`, directories or `.pdb` files) with no traversal,
//! wildcards, schemes, UNC prefixes, alternate data streams, semicolons, env expansions, or
//! control characters are permitted so offline `dbghelp.dll` symbol loading can never trigger
//! network lookups or escape local fixed volumes.

use std::fmt;

/// Maximum length of a single PDB search path in bytes (aligned with `ruxn-mcp`).
pub const MAX_PDB_PATH_LEN: usize = 512;
/// Maximum number of `--lens-pdb-path` entries accepted per `exec` (aligned with `ruxn-mcp`).
pub const MAX_PDB_PATHS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdbPolicyError {
    TooManyPaths { max: usize },
    Empty,
    TooLong { max: usize },
    ControlChar,
    ForbiddenChar(char),
    NotLocalDrivePath,
    PathTraversal,
    EmptyComponent,
}

impl fmt::Display for PdbPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyPaths { max } => write!(f, "at most {max} --lens-pdb-path entries are allowed"),
            Self::Empty => f.write_str("PDB path cannot be empty"),
            Self::TooLong { max } => write!(f, "PDB path exceeds {max} bytes"),
            Self::ControlChar => f.write_str("PDB path cannot contain NUL or control characters"),
            Self::ForbiddenChar(ch) => write!(f, "PDB path cannot contain '{ch}'"),
            Self::NotLocalDrivePath => {
                f.write_str("PDB path must be a local Windows drive path (for example C:\\game\\pdb)")
            }
            Self::PathTraversal => f.write_str("PDB path cannot contain '.' or '..' components"),
            Self::EmptyComponent => f.write_str("PDB path cannot contain empty path separators"),
        }
    }
}

impl std::error::Error for PdbPolicyError {}

/// Validates and normalizes a single local Windows PDB path (`C:\...`, directory or `.pdb` file).
///
/// Rejects `srv*`, `symsrv`, URLs, UNC (`\\...`), device paths (`\\?\`, `\\.\`), forward slashes,
/// `..` or `.` segments, `;`, `*`, `?`, `"`, `<`, `>`, `|`, `%`, `[`, `]`, extra `:`, NUL, and
/// control characters.
pub fn validate_pdb_path(raw: &str) -> Result<String, PdbPolicyError> {
    if raw.is_empty() {
        return Err(PdbPolicyError::Empty);
    }
    if raw.len() > MAX_PDB_PATH_LEN {
        return Err(PdbPolicyError::TooLong { max: MAX_PDB_PATH_LEN });
    }
    for ch in raw.chars() {
        if ch.is_control() {
            return Err(PdbPolicyError::ControlChar);
        }
        if matches!(ch, ';' | '*' | '?' | '"' | '<' | '>' | '|' | '%' | '[' | ']') {
            return Err(PdbPolicyError::ForbiddenChar(ch));
        }
    }
    let bytes = raw.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(PdbPolicyError::NotLocalDrivePath);
    }
    let rest = &raw[3..];
    if rest.contains(':') || rest.contains('/') {
        return Err(PdbPolicyError::NotLocalDrivePath);
    }
    // Allow at most one trailing backslash, normalized away.
    let trimmed = rest.strip_suffix('\\').unwrap_or(rest);
    if trimmed.is_empty() {
        return Err(PdbPolicyError::NotLocalDrivePath);
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('\\') {
        if segment.is_empty() {
            return Err(PdbPolicyError::EmptyComponent);
        }
        if segment == "." || segment == ".." {
            return Err(PdbPolicyError::PathTraversal);
        }
        // Windows forbids trailing dot/space tricks that can alias directory traversal or device names.
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(PdbPolicyError::NotLocalDrivePath);
        }
        parts.push(segment);
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    Ok(format!("{drive}:\\{}", parts.join("\\")))
}

/// Validates and normalizes a list of local Windows PDB paths.
pub fn validate_pdb_paths(paths: &[String]) -> Result<Vec<String>, PdbPolicyError> {
    if paths.len() > MAX_PDB_PATHS {
        return Err(PdbPolicyError::TooManyPaths { max: MAX_PDB_PATHS });
    }
    paths.iter().map(|path| validate_pdb_path(path)).collect()
}

#[cfg(test)]
#[path = "pdb_policy_tests.rs"]
mod tests;
