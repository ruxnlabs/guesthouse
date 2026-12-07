//! Caches per-machine overwriting JPEG preview thumbnails from `%LOCALAPPDATA%\Guesthouse\previews`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use guesthouse_ui::UiImage;

struct CachedEntry {
    modified: Option<SystemTime>,
    len: u64,
    image: Arc<UiImage>,
}

/// In-memory cache and capture cooldown tracker for VM Overview thumbnails.
#[derive(Default)]
pub struct PreviewCache {
    cached: HashMap<String, CachedEntry>,
    last_ask: HashMap<String, Instant>,
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

fn preview_path(name: &str) -> Option<PathBuf> {
    Some(
        crate::preferences::folder()?
            .join("previews")
            .join(format!("{}.jpg", safe_name(name))),
    )
}

fn format_age(modified: Option<SystemTime>) -> Option<String> {
    let elapsed = modified?.elapsed().ok()?;
    let secs = elapsed.as_secs();
    if secs < 5 {
        Some("Preview just updated".into())
    } else if secs < 60 {
        Some(format!("Preview {secs}s ago"))
    } else if secs < 3600 {
        Some(format!("Preview {}m ago", secs / 60))
    } else {
        Some("Preview >1h ago".into())
    }
}

/// Returns true if a live `GuesthouseGuestScreen` window for `name` is currently open.
pub fn live_viewer_window_open(name: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;

    let class: Vec<u16> = "GuesthouseGuestScreen\0".encode_utf16().collect();
    let title: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: both strings are NUL-terminated UTF-16 slices.
    let hwnd = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
    !hwnd.is_null()
}

impl PreviewCache {
    /// Refreshes the cached image for `name` if the file on disk has changed.
    pub fn refresh_from_disk(&mut self, name: &str) {
        let Some(path) = preview_path(name) else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            self.cached.remove(name);
            return;
        };
        let modified = meta.modified().ok();
        let len = meta.len();
        if len == 0 {
            return;
        }
        if self
            .cached
            .get(name)
            .is_some_and(|e| e.modified == modified && e.len == len)
        {
            return;
        }
        if let Ok(bytes) = std::fs::read(&path)
            && !bytes.is_empty()
        {
            let image = guesthouse_ui::jpeg_image(bytes);
            self.cached.insert(
                name.to_owned(),
                CachedEntry {
                    modified,
                    len,
                    image,
                },
            );
        }
    }

    /// Returns the cached thumbnail image and friendly age string without touching disk.
    pub fn cached(&self, name: &str) -> (Option<Arc<UiImage>>, Option<String>) {
        match self.cached.get(name) {
            Some(entry) => (Some(Arc::clone(&entry.image)), format_age(entry.modified)),
            None => (None, None),
        }
    }

    /// Returns true if we should ask the service for a background preview snapshot now.
    pub fn needs_capture(&self, name: &str, refresh_every: Duration) -> bool {
        if self
            .last_ask
            .get(name)
            .is_some_and(|t| t.elapsed() < refresh_every)
        {
            return false;
        }
        match self.cached.get(name).and_then(|e| e.modified) {
            Some(modified) => modified.elapsed().is_ok_and(|age| age >= refresh_every),
            None => true,
        }
    }

    /// Records that a background preview snapshot was just requested for `name`.
    pub fn mark_asked(&mut self, name: &str) {
        self.last_ask.insert(name.to_owned(), Instant::now());
    }

    /// Deletes cached memory entry and preview file on disk when a machine is removed.
    pub fn remove(&mut self, name: &str) {
        self.cached.remove(name);
        self.last_ask.remove(name);
        if let Some(path) = preview_path(name) {
            let _ = std::fs::remove_file(path);
        }
    }
}
