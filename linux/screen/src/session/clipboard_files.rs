//! Shared clipboard file helpers for Linux hosts: size/count limits, `x-special/gnome-copied-files`
//! conversion, and single-flight lazy downloading from a Windows guest.

use super::files_worker::{parse_uri_list, paths_to_uri_list};
use guesthouse_app_core::guest_files::{DroppedFile, Entry, Helper, fetch_clip};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Maximum total bytes transferred in one clipboard file copy either way.
pub const MOST_CLIPBOARD_FILES_BYTES: u64 = 256 << 20;
/// Maximum number of entries (files and folders) in one clipboard file copy either way.
pub const MOST_CLIPBOARD_FILES_COUNT: usize = 1_000;
/// Cache folder (under XDG state dir) where copied guest files are staged for pasting.
pub const COPIED_FOLDER: &str = "guesthouse/copied";
/// Interval between guest clipboard sequence polls.
pub const CLIP_POLL_INTERVAL: Duration = Duration::from_secs(1);

enum FetchState {
    Pending,
    Fetching,
    Done(Result<Vec<PathBuf>, String>),
}

/// Lazy single-flight handle for files copied in the Windows guest clipboard.
pub struct ClipboardFileOffer {
    pub seq: u32,
    entries: Vec<Entry>,
    helper: Helper,
    folder: PathBuf,
    state: Mutex<FetchState>,
    ready: Condvar,
}

impl ClipboardFileOffer {
    pub fn new(seq: u32, entries: Vec<Entry>, helper: Helper, folder: PathBuf) -> Self {
        Self { seq, entries, helper, folder, state: Mutex::new(FetchState::Pending), ready: Condvar::new() }
    }

    /// Downloads the offered files once and caches the result so multiple MIME requests
    /// (`x-special/gnome-copied-files` and `text/uri-list`) share a single transfer.
    pub fn fetch_once(&self) -> Result<Vec<PathBuf>, String> {
        {
            let mut guard = self.state.lock().map_err(|_| "lock poisoned".to_owned())?;
            loop {
                match &*guard {
                    FetchState::Pending => {
                        *guard = FetchState::Fetching;
                        break;
                    }
                    FetchState::Fetching => {
                        guard = self.ready.wait(guard).map_err(|_| "lock poisoned".to_owned())?;
                    }
                    FetchState::Done(res) => return res.clone(),
                }
            }
        }
        let outcome = fetch_clip(&self.helper, &self.entries, &self.folder, &AtomicBool::new(false))
            .map_err(|e| e.to_string());
        if outcome.is_err() {
            let _ = fs::remove_dir_all(&self.folder);
        }
        if let Ok(mut guard) = self.state.lock() {
            *guard = FetchState::Done(outcome.clone());
            self.ready.notify_all();
        }
        outcome
    }
}

/// Formats local paths as `x-special/gnome-copied-files` (`copy\nfile://...`).
pub fn paths_to_gnome_copied_files(paths: &[PathBuf]) -> String {
    let uri_list = paths_to_uri_list(paths);
    let mut out = String::from("copy");
    for line in uri_list.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            out.push('\n');
            out.push_str(trimmed);
        }
    }
    out
}

/// Parses `x-special/gnome-copied-files` into local paths. Always treats `"cut"` as a copy so
/// host files are never deleted.
pub fn parse_gnome_copied_files(text: &str) -> Vec<PathBuf> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty()).peekable();
    if let Some(&first) = lines.peek()
        && matches!(first, "copy" | "cut")
    {
        lines.next();
    }
    let rest: String = lines.collect::<Vec<_>>().join("\n");
    parse_uri_list(&rest)
}

/// Enforces entry count and total byte limits on a guest clipboard file listing.
pub fn check_entries_limits(entries: &[Entry]) -> Result<(), String> {
    if entries.len() > MOST_CLIPBOARD_FILES_COUNT {
        return Err(format!("Too many copied files ({} > {MOST_CLIPBOARD_FILES_COUNT})", entries.len()));
    }
    let total: u64 = entries.iter().filter(|e| !e.is_folder).fold(0u64, |acc, e| acc.saturating_add(e.size));
    if total > MOST_CLIPBOARD_FILES_BYTES {
        return Err(format!(
            "Copied files are too large ({} MiB > {} MiB)",
            total >> 20,
            MOST_CLIPBOARD_FILES_BYTES >> 20
        ));
    }
    Ok(())
}

/// Enforces entry count and total byte limits on host files before uploading to the guest clipboard.
pub fn check_dropped_limits(files: &[DroppedFile]) -> Result<(), String> {
    if files.len() > MOST_CLIPBOARD_FILES_COUNT {
        return Err(format!("Too many copied files ({} > {MOST_CLIPBOARD_FILES_COUNT})", files.len()));
    }
    let mut total = 0u64;
    for file in files {
        if !file.is_folder {
            let len = fs::metadata(&file.path).map(|m| m.len()).unwrap_or(0);
            total = total.saturating_add(len);
            if total > MOST_CLIPBOARD_FILES_BYTES {
                return Err(format!(
                    "Copied files are too large ({} MiB > {} MiB)",
                    total >> 20,
                    MOST_CLIPBOARD_FILES_BYTES >> 20
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_copied_files_round_trips_and_ignores_cut_verb() {
        let paths = vec![PathBuf::from("/tmp/my doc.txt"), PathBuf::from("/home/u/100%.bin")];
        let encoded = paths_to_gnome_copied_files(&paths);
        assert!(encoded.starts_with("copy\nfile://"));
        assert!(!encoded.contains('\r'));
        assert_eq!(parse_gnome_copied_files(&encoded), paths);
        let cut = encoded.replacen("copy\n", "cut\n", 1);
        assert_eq!(parse_gnome_copied_files(&cut), paths);
    }

    #[test]
    fn entries_limits_reject_count_and_size_overflow() {
        let small = vec![Entry { name: "a.txt".into(), is_folder: false, size: 12 }];
        assert!(check_entries_limits(&small).is_ok());

        let too_big =
            vec![Entry { name: "big.bin".into(), is_folder: false, size: MOST_CLIPBOARD_FILES_BYTES + 1 }];
        assert!(check_entries_limits(&too_big).is_err());

        let too_many: Vec<Entry> = (0..=MOST_CLIPBOARD_FILES_COUNT)
            .map(|i| Entry { name: format!("f{i}"), is_folder: false, size: 1 })
            .collect();
        assert!(check_entries_limits(&too_many).is_err());
    }
}
