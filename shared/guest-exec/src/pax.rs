//! Uncompressed streaming POSIX.1-2001 PAX `tar` encoder and decoder for directory copies.
//!
//! Only regular files (`0`) and directories (`5`) are written or accepted; per-entry PAX extended
//! headers (`x`) carry paths longer than ustar's 100-byte name field, non-ASCII UTF-8 paths, and
//! file sizes past ustar's octal limit. Everything else — symlinks, hardlinks, devices, FIFOs,
//! global PAX headers (`g`), GNU extensions, absolute paths, `..`, Windows-unsafe names, duplicate
//! or conflicting entries, and oversized streams — is refused while streaming with `O(1)` buffers.

use crate::paths::{NameError, validate_untrusted_rel_path};
use std::collections::HashMap;
use std::fmt;
use std::io::Write;

/// Standard tar block size in bytes.
pub const TAR_BLOCK_SIZE: usize = 512;
/// Default cap on files plus directories in one directory copy.
pub const DEFAULT_CP_DIR_MAX_ENTRIES: u64 = 100_000;
/// Default cap on total unpacked regular-file bytes in one directory copy (4 GiB).
pub const DEFAULT_CP_DIR_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Entry-count cap for `mcp-agent` directory copies.
pub const MCP_CP_DIR_MAX_ENTRIES: u64 = 10_000;
/// Maximum bytes buffered for one per-entry PAX extended header (`x`).
pub const MAX_PAX_HEADER_BYTES: usize = 8 * 1024;
/// Maximum cumulative PAX extended header bytes accepted across one archive (16 MiB).
pub const MAX_TOTAL_PAX_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum length of a relative path in the archive, in UTF-8 bytes.
pub const MAX_REL_PATH_BYTES: usize = 4096;
/// Maximum length of one path component, in UTF-8 bytes (Linux `NAME_MAX`).
pub const MAX_COMPONENT_BYTES: usize = 255;
/// Maximum length of one path component, in UTF-16 code units (Windows NTFS).
pub const MAX_COMPONENT_UTF16_UNITS: usize = 255;
/// Maximum directory nesting depth in an archive.
pub const MAX_DIR_DEPTH: usize = 128;

/// Highest file size that fits in ustar's 11-digit octal size field (8 GiB - 1).
const MAX_USTAR_OCTAL_SIZE: u64 = 0o77_777_777_777;
/// Maximum trailing all-zero blocks accepted at end-of-archive (10 KiB).
const MAX_EOF_ZERO_BLOCKS: usize = 20;
/// Cap on cumulative bytes held in the duplicate-detection path table (32 MiB).
pub const MAX_SEEN_PATH_BYTES: usize = 32 * 1024 * 1024;
/// Permission bits allowed in tar headers (strips setuid, setgid, and sticky bits).
const MODE_BITS: u32 = 0o777;

const USTAR_MAGIC: &[u8; 6] = b"ustar\0";
const USTAR_VERSION: &[u8; 2] = b"00";

/// Caps and path rules enforced while packing or unpacking a directory archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaxLimits {
    pub max_entries: u64,
    pub max_bytes: u64,
    /// When `false`, any path component starting with `.` is refused with [`PaxError::HiddenPath`].
    pub allow_hidden: bool,
    /// When `true`, duplicate and conflict checks compare paths ASCII-case-insensitively as well
    /// as exact-match (matching Windows filesystems).
    pub case_insensitive: bool,
}

impl Default for PaxLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_CP_DIR_MAX_ENTRIES,
            max_bytes: DEFAULT_CP_DIR_MAX_BYTES,
            allow_hidden: true,
            case_insensitive: false,
        }
    }
}

impl PaxLimits {
    /// Limits for `guesthouse-vm mcp-agent` directory copies.
    pub fn for_mcp(max_bytes: u64, allow_hidden: bool) -> Self {
        Self { max_entries: MCP_CP_DIR_MAX_ENTRIES, max_bytes, allow_hidden, case_insensitive: false }
    }

    pub fn with_case_insensitive(mut self, case_insensitive: bool) -> Self {
        self.case_insensitive = case_insensitive;
        self
    }
}

/// Counts of extracted or packed filesystem entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaxStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
}

impl PaxStats {
    pub fn entries(self) -> u64 {
        self.files.saturating_add(self.dirs)
    }
}

/// Why packing or unpacking a PAX tar stream stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaxError {
    UnsafePath(String),
    HiddenPath(String),
    UnsupportedEntryType(u8),
    DuplicatePath(String),
    EntryLimitExceeded { max_entries: u64 },
    SizeLimitExceeded { max_bytes: u64 },
    PaxHeaderLimitExceeded { max_bytes: u64 },
    PathTableLimitExceeded { max_bytes: usize },
    Malformed(String),
    Truncated,
    Io(String),
}

impl fmt::Display for PaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafePath(why) => write!(f, "unsafe path in archive: {why}"),
            Self::HiddenPath(why) => write!(f, "hidden path is not allowed: {why}"),
            Self::UnsupportedEntryType(kind) => write!(
                f,
                "unsupported archive entry type 0x{kind:02x}; only regular files and directories are allowed"
            ),
            Self::DuplicatePath(why) => write!(f, "duplicate or conflicting archive path: {why}"),
            Self::EntryLimitExceeded { max_entries } => write!(
                f,
                "directory copy exceeded the limit of {max_entries} entries (files and directories); split the copy into smaller subfolders"
            ),
            Self::SizeLimitExceeded { max_bytes } => write!(
                f,
                "directory copy exceeded the byte limit of {max_bytes} bytes; copy smaller subfolders or raise the size limit"
            ),
            Self::PaxHeaderLimitExceeded { max_bytes } => write!(
                f,
                "directory copy exceeded the PAX header metadata limit of {max_bytes} bytes (16 MiB) for long or non-ASCII paths; copy smaller subfolders or shorten long paths"
            ),
            Self::PathTableLimitExceeded { max_bytes } => write!(
                f,
                "directory copy exceeded the tracked path metadata limit of {max_bytes} bytes (32 MiB); copy smaller subfolders or flatten deep directory trees"
            ),
            Self::Malformed(why) => write!(f, "malformed PAX tar stream: {why}"),
            Self::Truncated => f.write_str("PAX tar stream ended before the end-of-archive marker"),
            Self::Io(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for PaxError {}

/// Validates one filename component for safe cross-platform (Linux + Windows) directory copies.
pub fn validate_pack_component(name: &str, allow_hidden: bool) -> Result<(), PaxError> {
    if name.contains('\\') {
        return Err(PaxError::UnsafePath("the name contains a backslash".into()));
    }
    if name.len() > MAX_COMPONENT_BYTES {
        return Err(PaxError::UnsafePath("a name in it is longer than 255 bytes".into()));
    }
    if name.encode_utf16().count() > MAX_COMPONENT_UTF16_UNITS {
        return Err(PaxError::UnsafePath("a name in it is longer than 255 UTF-16 code units".into()));
    }
    if name.chars().any(is_windows_forbidden_char) {
        return Err(PaxError::UnsafePath(
            "a name in it contains a character Windows does not allow (<, >, \", |, ?, *)".into(),
        ));
    }
    crate::paths::validate_file_name(name).map_err(name_error_to_pax)?;
    if !allow_hidden && name.starts_with('.') {
        return Err(PaxError::HiddenPath("a hidden file or directory is not allowed for this folder".into()));
    }
    Ok(())
}

/// Validates a relative path carried in a PAX tar entry and splits it into safe components.
pub fn validate_archive_rel_path(raw: &str, is_dir: bool, allow_hidden: bool) -> Result<Vec<&str>, PaxError> {
    if raw.is_empty() {
        return Err(PaxError::UnsafePath("the path is empty".into()));
    }
    if raw.len() > MAX_REL_PATH_BYTES {
        return Err(PaxError::UnsafePath("the path is too long".into()));
    }
    if raw.starts_with(['/', '\\']) {
        return Err(PaxError::UnsafePath("it starts at a root".into()));
    }
    let trimmed = if is_dir {
        raw.strip_suffix('/').unwrap_or(raw)
    } else if raw.ends_with(['/', '\\']) {
        return Err(PaxError::UnsafePath("a file path ends with a slash".into()));
    } else {
        raw
    };
    if trimmed.is_empty() {
        return Err(PaxError::UnsafePath("the path is empty".into()));
    }
    if trimmed.contains('\\') {
        return Err(PaxError::UnsafePath("the path contains a backslash".into()));
    }
    let parts = validate_untrusted_rel_path(trimmed).map_err(name_error_to_pax)?;
    if parts.len() > MAX_DIR_DEPTH {
        return Err(PaxError::UnsafePath(format!("the path is deeper than {MAX_DIR_DEPTH} directories")));
    }
    for part in &parts {
        validate_pack_component(part, allow_hidden)?;
    }
    Ok(parts)
}

fn is_windows_forbidden_char(ch: char) -> bool {
    matches!(ch, '<' | '>' | '"' | '|' | '?' | '*')
}

fn name_error_to_pax(error: NameError) -> PaxError {
    PaxError::UnsafePath(error.to_string())
}

/// Encodes one POSIX.1-2001 PAX extended header record (`"<len> <key>=<value>\n"`).
fn push_pax_record(out: &mut Vec<u8>, key: &str, value: &str) {
    let body_len = 1 + key.len() + 1 + value.len() + 1;
    let mut digits = 1usize;
    let total = loop {
        let candidate = digits + body_len;
        let needed = (candidate.ilog10() as usize) + 1;
        if needed == digits {
            break candidate;
        }
        digits = needed;
    };
    let len_text = total.to_string();
    out.extend_from_slice(len_text.as_bytes());
    out.push(b' ');
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value.as_bytes());
    out.push(b'\n');
}

/// Builds a 512-byte ustar header block with checksum computed.
fn build_ustar_header(
    name: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
) -> Result<[u8; TAR_BLOCK_SIZE], PaxError> {
    if name.len() > 100 {
        return Err(PaxError::Malformed("ustar name field overflow".into()));
    }
    if size > MAX_USTAR_OCTAL_SIZE {
        return Err(PaxError::Malformed("ustar size field overflow".into()));
    }
    let mut block = [0u8; TAR_BLOCK_SIZE];
    block[..name.len()].copy_from_slice(name);
    write_octal(&mut block[100..108], u64::from(mode & MODE_BITS));
    write_octal(&mut block[108..116], 0); // uid
    write_octal(&mut block[116..124], 0); // gid
    write_octal(&mut block[124..136], size);
    write_octal(&mut block[136..148], 0); // mtime (deterministic)
    block[148..156].fill(b' ');
    block[156] = typeflag;
    block[257..263].copy_from_slice(USTAR_MAGIC);
    block[263..265].copy_from_slice(USTAR_VERSION);

    let checksum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
    let text = format!("{checksum:06o}\0 ");
    block[148..156].copy_from_slice(text.as_bytes());
    Ok(block)
}

fn write_octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

fn padding_for(len: u64) -> usize {
    let rem = (len % TAR_BLOCK_SIZE as u64) as usize;
    if rem == 0 { 0 } else { TAR_BLOCK_SIZE - rem }
}

fn check_total_pax_bytes(current: u64, added: u64) -> Result<u64, PaxError> {
    let next = current.saturating_add(added);
    if next > MAX_TOTAL_PAX_BYTES {
        return Err(PaxError::PaxHeaderLimitExceeded { max_bytes: MAX_TOTAL_PAX_BYTES });
    }
    Ok(next)
}

/// Encodes the PAX (when needed) and ustar header blocks for one directory or regular file entry.
pub fn encode_entry_headers(
    rel_path: &str,
    is_dir: bool,
    size: u64,
    mode: u32,
    allow_hidden: bool,
) -> Result<Vec<u8>, PaxError> {
    encode_entry_headers_with_pax_len(rel_path, is_dir, size, mode, allow_hidden).map(|(out, _)| out)
}

fn encode_entry_headers_with_pax_len(
    rel_path: &str,
    is_dir: bool,
    size: u64,
    mode: u32,
    allow_hidden: bool,
) -> Result<(Vec<u8>, u64), PaxError> {
    if is_dir && size != 0 {
        return Err(PaxError::Malformed("directory entry must have size 0".into()));
    }
    let parts = validate_archive_rel_path(rel_path, is_dir, allow_hidden)?;
    encode_validated_headers(&parts, is_dir, size, mode)
}

fn encode_validated_headers(
    parts: &[&str],
    is_dir: bool,
    size: u64,
    mode: u32,
) -> Result<(Vec<u8>, u64), PaxError> {
    let normalized = parts.join("/");
    let wire_path = if is_dir { format!("{normalized}/") } else { normalized };
    if wire_path.len() > MAX_REL_PATH_BYTES {
        return Err(PaxError::UnsafePath("the path is too long".into()));
    }

    let needs_pax_path = wire_path.len() > 100 || !wire_path.is_ascii();
    let needs_pax_size = !is_dir && size > MAX_USTAR_OCTAL_SIZE;

    let mut out = Vec::new();
    let mut pax_len = 0u64;
    if needs_pax_path || needs_pax_size {
        let mut pax = Vec::new();
        if needs_pax_path {
            push_pax_record(&mut pax, "path", &wire_path);
        }
        if needs_pax_size {
            let size_text = size.to_string();
            push_pax_record(&mut pax, "size", &size_text);
        }
        if pax.len() > MAX_PAX_HEADER_BYTES {
            return Err(PaxError::Malformed("PAX extended header exceeds size limit".into()));
        }
        pax_len = pax.len() as u64;
        let pax_hdr = build_ustar_header(b"PaxHeaders.0/entry", 0o644, pax_len, b'x')?;
        out.extend_from_slice(&pax_hdr);
        out.extend_from_slice(&pax);
        out.resize(out.len() + padding_for(pax_len), 0);
    }

    let ustar_name: &[u8] =
        if needs_pax_path { if is_dir { b"pax-dir/" } else { b"pax-file" } } else { wire_path.as_bytes() };
    let ustar_size = if needs_pax_size { 0 } else { size };
    let typeflag = if is_dir { b'5' } else { b'0' };
    let hdr = build_ustar_header(ustar_name, mode, ustar_size, typeflag)?;
    out.extend_from_slice(&hdr);
    Ok((out, pax_len))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeenKind {
    File,
    ExplicitDir,
    ImplicitDir,
}

/// Shared archive path tracker enforcing uniqueness, implicit parent counting against `max_entries`,
/// and the cumulative `MAX_SEEN_PATH_BYTES` (32 MiB) cap on both writer and unpacker sides.
struct PathTracker {
    seen: HashMap<String, SeenKind>,
    seen_bytes: usize,
    case_insensitive: bool,
    max_entries: u64,
}

impl PathTracker {
    fn new(limits: PaxLimits) -> Self {
        Self {
            seen: HashMap::new(),
            seen_bytes: 0,
            case_insensitive: limits.case_insensitive,
            max_entries: limits.max_entries,
        }
    }

    fn record(&mut self, parts: &[&str], is_dir: bool) -> Result<(), PaxError> {
        let mut prefix = String::new();
        let mut new_parents = Vec::new();
        let mut added_bytes = 0usize;
        let mut insert_leaf = false;
        for (idx, part) in parts.iter().enumerate() {
            if idx > 0 {
                prefix.push('/');
            }
            if self.case_insensitive {
                prefix.push_str(&part.to_ascii_lowercase());
            } else {
                prefix.push_str(part);
            }
            let is_last = idx + 1 == parts.len();
            if !is_last {
                match self.seen.get(&prefix) {
                    Some(SeenKind::File) => {
                        return Err(PaxError::DuplicatePath(
                            "a file conflicts with a parent directory".into(),
                        ));
                    }
                    Some(SeenKind::ExplicitDir | SeenKind::ImplicitDir) => {}
                    None => {
                        added_bytes = added_bytes.saturating_add(prefix.len());
                        new_parents.push(prefix.clone());
                    }
                }
            } else {
                match self.seen.get(&prefix) {
                    Some(SeenKind::File) => {
                        return Err(PaxError::DuplicatePath("duplicate file path in archive".into()));
                    }
                    Some(SeenKind::ExplicitDir) => {
                        return Err(PaxError::DuplicatePath("duplicate directory path in archive".into()));
                    }
                    Some(SeenKind::ImplicitDir) if !is_dir => {
                        return Err(PaxError::DuplicatePath("file path conflicts with a directory".into()));
                    }
                    Some(SeenKind::ImplicitDir) => {}
                    None => {
                        added_bytes = added_bytes.saturating_add(prefix.len());
                        insert_leaf = true;
                    }
                }
            }
        }
        let added_entries = new_parents.len() + usize::from(insert_leaf);
        let next_entries = (self.seen.len() as u64).saturating_add(added_entries as u64);
        if next_entries > self.max_entries {
            return Err(PaxError::EntryLimitExceeded { max_entries: self.max_entries });
        }
        let next_bytes = self.seen_bytes.saturating_add(added_bytes);
        if next_bytes > MAX_SEEN_PATH_BYTES {
            return Err(PaxError::PathTableLimitExceeded { max_bytes: MAX_SEEN_PATH_BYTES });
        }
        self.seen_bytes = next_bytes;
        for parent in new_parents {
            self.seen.insert(parent, SeenKind::ImplicitDir);
        }
        let leaf_kind = if is_dir { SeenKind::ExplicitDir } else { SeenKind::File };
        self.seen.insert(prefix, leaf_kind);
        Ok(())
    }
}

/// Stateful header encoder enforcing cumulative PAX metadata (`MAX_TOTAL_PAX_BYTES`), tracked path
/// bytes (`MAX_SEEN_PATH_BYTES`), implicit-parent entry limits, and duplicate/conflicting paths
/// before bytes are written to the stream.
pub struct PaxHeaderEncoder {
    limits: PaxLimits,
    tracker: PathTracker,
    total_pax_bytes: u64,
}

impl PaxHeaderEncoder {
    pub fn new(limits: PaxLimits) -> Self {
        Self { limits, tracker: PathTracker::new(limits), total_pax_bytes: 0 }
    }

    pub fn encode_entry(
        &mut self,
        rel_path: &str,
        is_dir: bool,
        size: u64,
        mode: u32,
    ) -> Result<Vec<u8>, PaxError> {
        if is_dir && size != 0 {
            return Err(PaxError::Malformed("directory entry must have size 0".into()));
        }
        let parts = validate_archive_rel_path(rel_path, is_dir, self.limits.allow_hidden)?;
        let (headers, pax_len) = encode_validated_headers(&parts, is_dir, size, mode)?;
        let next_pax = check_total_pax_bytes(self.total_pax_bytes, pax_len)?;
        self.tracker.record(&parts, is_dir)?;
        self.total_pax_bytes = next_pax;
        Ok(headers)
    }
}

/// Streaming uncompressed PAX tar writer enforcing entry-count, byte, metadata, and path rules.
pub struct PaxWriter<W: Write> {
    out: W,
    limits: PaxLimits,
    encoder: PaxHeaderEncoder,
    stats: PaxStats,
    file_remaining: Option<u64>,
    file_size: u64,
    finished: bool,
}

impl<W: Write> PaxWriter<W> {
    pub fn new(out: W, limits: PaxLimits) -> Self {
        Self {
            out,
            limits,
            encoder: PaxHeaderEncoder::new(limits),
            stats: PaxStats::default(),
            file_remaining: None,
            file_size: 0,
            finished: false,
        }
    }

    pub fn stats(&self) -> PaxStats {
        self.stats
    }

    pub fn write_dir(&mut self, rel_path: &str, mode: u32) -> Result<(), PaxError> {
        self.ensure_between_entries()?;
        let headers = self.encoder.encode_entry(rel_path, true, 0, mode)?;
        self.write_raw(&headers)?;
        self.stats.dirs += 1;
        Ok(())
    }

    pub fn begin_file(&mut self, rel_path: &str, size: u64, mode: u32) -> Result<(), PaxError> {
        self.ensure_between_entries()?;
        if self.stats.bytes.checked_add(size).is_none_or(|total| total > self.limits.max_bytes) {
            return Err(PaxError::SizeLimitExceeded { max_bytes: self.limits.max_bytes });
        }
        let headers = self.encoder.encode_entry(rel_path, false, size, mode)?;
        self.write_raw(&headers)?;
        self.file_remaining = Some(size);
        self.file_size = size;
        Ok(())
    }

    pub fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let Some(remaining) = self.file_remaining else {
            return Err(PaxError::Malformed("write_file_chunk called with no open file entry".into()));
        };
        let len = bytes.len() as u64;
        if len > remaining {
            return Err(PaxError::Malformed("file chunk exceeds declared entry size".into()));
        }
        self.write_raw(bytes)?;
        self.file_remaining = Some(remaining - len);
        self.stats.bytes += len;
        Ok(())
    }

    pub fn end_file(&mut self) -> Result<(), PaxError> {
        let Some(remaining) = self.file_remaining.take() else {
            return Err(PaxError::Malformed("end_file called with no open file entry".into()));
        };
        if remaining != 0 {
            return Err(PaxError::Malformed(
                "file entry ended before all declared bytes were written".into(),
            ));
        }
        let pad = padding_for(self.file_size);
        if pad > 0 {
            let zeros = [0u8; TAR_BLOCK_SIZE];
            self.write_raw(&zeros[..pad])?;
        }
        self.stats.files += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<(W, PaxStats), PaxError> {
        self.ensure_between_entries()?;
        let eof = [0u8; TAR_BLOCK_SIZE * 2];
        self.write_raw(&eof)?;
        self.out.flush().map_err(|error| PaxError::Io(error.to_string()))?;
        self.finished = true;
        Ok((self.out, self.stats))
    }

    fn ensure_between_entries(&self) -> Result<(), PaxError> {
        if self.finished {
            return Err(PaxError::Malformed("archive is already finished".into()));
        }
        if self.file_remaining.is_some() {
            return Err(PaxError::Malformed("previous file entry was not finished".into()));
        }
        Ok(())
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        self.out.write_all(bytes).map_err(|error| PaxError::Io(error.to_string()))
    }
}

/// Sink callbacks invoked by [`PaxUnpacker`] as validated entries stream in.
pub trait PaxEntryHandler {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError>;
    fn begin_file(&mut self, components: &[&str], size: u64, mode: u32) -> Result<(), PaxError>;
    fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError>;
    fn end_file(&mut self) -> Result<(), PaxError>;
}

#[derive(Debug, Default)]
struct PendingPax {
    path: Option<String>,
    size: Option<u64>,
}

#[derive(Debug)]
enum UnpackState {
    Header { buf: [u8; TAR_BLOCK_SIZE], pos: usize },
    PaxData { remaining: usize, padding: usize, buf: Vec<u8> },
    FileData { remaining: u64, padding: usize },
    Padding { remaining: usize },
    EofBlocks { zero_blocks: usize, buf: [u8; TAR_BLOCK_SIZE], pos: usize },
    Failed,
}

/// Push-based streaming uncompressed PAX tar unpacker with bounded memory and strict validation.
pub struct PaxUnpacker<H: PaxEntryHandler> {
    handler: H,
    limits: PaxLimits,
    stats: PaxStats,
    state: UnpackState,
    pending_pax: Option<PendingPax>,
    total_pax_bytes: u64,
    tracker: PathTracker,
}

impl<H: PaxEntryHandler> PaxUnpacker<H> {
    pub fn new(handler: H, limits: PaxLimits) -> Self {
        Self {
            handler,
            limits,
            stats: PaxStats::default(),
            state: UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 },
            pending_pax: None,
            total_pax_bytes: 0,
            tracker: PathTracker::new(limits),
        }
    }

    pub fn stats(&self) -> PaxStats {
        self.stats
    }

    pub fn handler(&self) -> &H {
        &self.handler
    }

    pub fn handler_mut(&mut self) -> &mut H {
        &mut self.handler
    }

    pub fn into_handler(self) -> H {
        self.handler
    }

    /// Feeds the next chunk of archive bytes into the streaming decoder.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let result = self.feed_inner(bytes);
        if result.is_err() {
            self.state = UnpackState::Failed;
        }
        result
    }

    /// Verifies that the archive ended cleanly at the two-zero-block EOF marker.
    pub fn finish(mut self) -> Result<(H, PaxStats), PaxError> {
        match self.state {
            UnpackState::EofBlocks { zero_blocks, pos: 0, .. } if zero_blocks >= 2 => {
                if self.pending_pax.is_some() {
                    return Err(PaxError::Malformed("dangling PAX header before end of archive".into()));
                }
                Ok((self.handler, self.stats))
            }
            UnpackState::Failed => Err(PaxError::Malformed("archive already failed".into())),
            _ => {
                self.state = UnpackState::Failed;
                Err(PaxError::Truncated)
            }
        }
    }

    fn feed_inner(&mut self, mut input: &[u8]) -> Result<(), PaxError> {
        while !input.is_empty() {
            match &mut self.state {
                UnpackState::Failed => {
                    return Err(PaxError::Malformed("archive already failed".into()));
                }
                UnpackState::Header { buf, pos } => {
                    let take = (TAR_BLOCK_SIZE - *pos).min(input.len());
                    buf[*pos..*pos + take].copy_from_slice(&input[..take]);
                    *pos += take;
                    input = &input[take..];
                    if *pos == TAR_BLOCK_SIZE {
                        let block = *buf;
                        self.handle_header_block(&block)?;
                    }
                }
                UnpackState::PaxData { remaining, padding, buf } => {
                    let take = (*remaining).min(input.len());
                    buf.extend_from_slice(&input[..take]);
                    *remaining -= take;
                    input = &input[take..];
                    if *remaining == 0 {
                        let pad = *padding;
                        let data = std::mem::take(buf);
                        self.pending_pax = Some(parse_pax_records(&data)?);
                        self.state = if pad > 0 {
                            UnpackState::Padding { remaining: pad }
                        } else {
                            UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 }
                        };
                    }
                }
                UnpackState::FileData { remaining, padding } => {
                    let take = usize::try_from((*remaining).min(input.len() as u64)).unwrap_or(input.len());
                    let chunk = &input[..take];
                    *remaining -= take as u64;
                    input = &input[take..];
                    let pad = *padding;
                    let done = *remaining == 0;
                    self.handler.write_file_chunk(chunk)?;
                    self.stats.bytes += take as u64;
                    if done {
                        self.handler.end_file()?;
                        self.stats.files += 1;
                        self.state = if pad > 0 {
                            UnpackState::Padding { remaining: pad }
                        } else {
                            UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 }
                        };
                    }
                }
                UnpackState::Padding { remaining } => {
                    let take = (*remaining).min(input.len());
                    if input[..take].iter().any(|&byte| byte != 0) {
                        return Err(PaxError::Malformed("non-zero byte in tar block padding".into()));
                    }
                    *remaining -= take;
                    input = &input[take..];
                    if *remaining == 0 {
                        self.state = UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 };
                    }
                }
                UnpackState::EofBlocks { zero_blocks, buf, pos } => {
                    let take = (TAR_BLOCK_SIZE - *pos).min(input.len());
                    buf[*pos..*pos + take].copy_from_slice(&input[..take]);
                    *pos += take;
                    input = &input[take..];
                    if *pos == TAR_BLOCK_SIZE {
                        if !is_all_zero(buf) {
                            return Err(PaxError::Malformed(
                                "unexpected non-zero data after end-of-archive marker".into(),
                            ));
                        }
                        *zero_blocks += 1;
                        *pos = 0;
                        if *zero_blocks > MAX_EOF_ZERO_BLOCKS {
                            return Err(PaxError::Malformed("excessive trailing zero blocks".into()));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_header_block(&mut self, block: &[u8; TAR_BLOCK_SIZE]) -> Result<(), PaxError> {
        if is_all_zero(block) {
            if self.pending_pax.is_some() {
                return Err(PaxError::Malformed("dangling PAX header before end of archive".into()));
            }
            self.state = UnpackState::EofBlocks { zero_blocks: 1, buf: [0; TAR_BLOCK_SIZE], pos: 0 };
            return Ok(());
        }
        verify_ustar_header(block)?;
        let typeflag = block[156];
        let ustar_size = parse_octal(&block[124..136])?;
        let mode = u32::try_from(parse_octal(&block[100..108])?).unwrap_or(0) & MODE_BITS;

        if typeflag == b'x' {
            if block[157..257].iter().any(|&byte| byte != 0) {
                return Err(PaxError::Malformed(
                    "linkname field must be empty on PAX extended header".into(),
                ));
            }
            if self.pending_pax.is_some() {
                return Err(PaxError::Malformed("consecutive PAX headers without an entry".into()));
            }
            if ustar_size == 0 || ustar_size > MAX_PAX_HEADER_BYTES as u64 {
                return Err(PaxError::Malformed("PAX header size is empty or exceeds limit".into()));
            }
            self.total_pax_bytes = check_total_pax_bytes(self.total_pax_bytes, ustar_size)?;
            let size = ustar_size as usize;
            let padding = padding_for(ustar_size);
            self.state = UnpackState::PaxData { remaining: size, padding, buf: Vec::with_capacity(size) };
            return Ok(());
        }

        // Only regular files (`0` or NUL) and directories (`5`) are permitted.
        let is_dir = match typeflag {
            b'0' | 0 => false,
            b'5' => true,
            other => return Err(PaxError::UnsupportedEntryType(other)),
        };
        if block[157..257].iter().any(|&byte| byte != 0) {
            return Err(PaxError::Malformed(
                "linkname field must be empty for regular files and dirs".into(),
            ));
        }

        let pax = self.pending_pax.take();
        let size = pax.as_ref().and_then(|p| p.size).unwrap_or(ustar_size);
        let raw_path = match pax.and_then(|p| p.path) {
            Some(path) => path,
            None => decode_ustar_path(block)?,
        };

        if is_dir && size != 0 {
            return Err(PaxError::Malformed("directory entry has non-zero size".into()));
        }
        if !is_dir && self.stats.bytes.checked_add(size).is_none_or(|total| total > self.limits.max_bytes) {
            return Err(PaxError::SizeLimitExceeded { max_bytes: self.limits.max_bytes });
        }

        let parts = validate_archive_rel_path(&raw_path, is_dir, self.limits.allow_hidden)?;
        self.tracker.record(&parts, is_dir)?;

        if is_dir {
            self.handler.on_dir(&parts, mode)?;
            self.stats.dirs += 1;
            self.state = UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 };
        } else if size == 0 {
            self.handler.begin_file(&parts, 0, mode)?;
            self.handler.end_file()?;
            self.stats.files += 1;
            self.state = UnpackState::Header { buf: [0; TAR_BLOCK_SIZE], pos: 0 };
        } else {
            self.handler.begin_file(&parts, size, mode)?;
            self.state = UnpackState::FileData { remaining: size, padding: padding_for(size) };
        }
        Ok(())
    }
}

fn is_all_zero(block: &[u8]) -> bool {
    block.iter().all(|&byte| byte == 0)
}

fn verify_ustar_header(block: &[u8; TAR_BLOCK_SIZE]) -> Result<(), PaxError> {
    if &block[257..263] != USTAR_MAGIC || &block[263..265] != USTAR_VERSION {
        return Err(PaxError::Malformed("header is not POSIX ustar/PAX".into()));
    }
    let expected = parse_octal(&block[148..156])?;
    let mut sum: u64 = 0;
    for (idx, &byte) in block.iter().enumerate() {
        sum += if (148..156).contains(&idx) { u64::from(b' ') } else { u64::from(byte) };
    }
    if sum != expected {
        return Err(PaxError::Malformed("tar header checksum mismatch".into()));
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64, PaxError> {
    let trimmed = match field.iter().position(|&b| b == 0) {
        Some(pos) => &field[..pos],
        None => field,
    };
    let text = std::str::from_utf8(trimmed)
        .map_err(|_| PaxError::Malformed("non-UTF-8 octal field".into()))?
        .trim_matches(' ');
    if text.is_empty() || !text.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return Err(PaxError::Malformed("invalid octal number in tar header".into()));
    }
    u64::from_str_radix(text, 8).map_err(|_| PaxError::Malformed("octal field overflow".into()))
}

fn decode_ustar_path(block: &[u8; TAR_BLOCK_SIZE]) -> Result<String, PaxError> {
    let name = c_str_field(&block[0..100], "name")?;
    let prefix = c_str_field(&block[345..500], "prefix")?;
    if prefix.is_empty() { Ok(name.to_owned()) } else { Ok(format!("{prefix}/{name}")) }
}

fn c_str_field<'a>(field: &'a [u8], label: &str) -> Result<&'a str, PaxError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    if field[end..].iter().any(|&b| b != 0) {
        return Err(PaxError::Malformed(format!("non-zero bytes after NUL in tar {label} field")));
    }
    std::str::from_utf8(&field[..end])
        .map_err(|_| PaxError::UnsafePath(format!("tar {label} is not valid UTF-8")))
}

fn parse_pax_records(data: &[u8]) -> Result<PendingPax, PaxError> {
    let mut pax = PendingPax::default();
    let mut offset = 0usize;
    while offset < data.len() {
        let rest = &data[offset..];
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            return Err(PaxError::Malformed("PAX record missing length separator".into()));
        };
        let len_bytes = &rest[..space];
        if len_bytes.is_empty()
            || !len_bytes.iter().all(|b| b.is_ascii_digit())
            || (len_bytes.len() > 1 && len_bytes[0] == b'0')
        {
            return Err(PaxError::Malformed("PAX record has invalid length".into()));
        }
        let record_len: usize = std::str::from_utf8(len_bytes)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| PaxError::Malformed("PAX record length overflow".into()))?;
        if record_len < space + 3 || record_len > rest.len() {
            return Err(PaxError::Malformed("PAX record length out of bounds".into()));
        }
        let record = &rest[..record_len];
        if record[record_len - 1] != b'\n' {
            return Err(PaxError::Malformed("PAX record missing trailing newline".into()));
        }
        let body = &record[space + 1..record_len - 1];
        let Some(eq) = body.iter().position(|&b| b == b'=') else {
            return Err(PaxError::Malformed("PAX record missing '='".into()));
        };
        let key = std::str::from_utf8(&body[..eq])
            .map_err(|_| PaxError::Malformed("PAX keyword is not valid UTF-8".into()))?;
        if key.is_empty() {
            return Err(PaxError::Malformed("PAX keyword is empty".into()));
        }
        let val_bytes = &body[eq + 1..];
        if key.contains('\0') || val_bytes.contains(&0) {
            return Err(PaxError::Malformed("PAX record contains a NUL byte".into()));
        }
        match key {
            "path" => {
                if pax.path.is_some() {
                    return Err(PaxError::Malformed("duplicate PAX path keyword".into()));
                }
                let path = std::str::from_utf8(val_bytes)
                    .map_err(|_| PaxError::UnsafePath("PAX path is not valid UTF-8".into()))?;
                pax.path = Some(path.to_owned());
            }
            "size" => {
                if pax.size.is_some() {
                    return Err(PaxError::Malformed("duplicate PAX size keyword".into()));
                }
                if val_bytes.is_empty()
                    || !val_bytes.iter().all(|b| b.is_ascii_digit())
                    || (val_bytes.len() > 1 && val_bytes[0] == b'0')
                {
                    return Err(PaxError::Malformed("invalid PAX size value".into()));
                }
                let size = std::str::from_utf8(val_bytes)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| PaxError::Malformed("PAX size overflow".into()))?;
                pax.size = Some(size);
            }
            "linkpath" => {
                return Err(PaxError::UnsupportedEntryType(b'2'));
            }
            k if k.starts_with("GNU.sparse") => {
                return Err(PaxError::Malformed("sparse PAX entries are not supported".into()));
            }
            _ => {
                // Unknown benign metadata keywords (e.g., mtime/uid/gid) are ignored safely.
            }
        }
        offset += record_len;
    }
    Ok(pax)
}

#[cfg(test)]
#[path = "pax_tests.rs"]
mod tests;
