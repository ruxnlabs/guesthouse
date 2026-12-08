//! Publishes open app windows (`open_windows.json`) into the machine's run folder so the
//! Guesthouse library UI displays active guest programs and counts (zero GTK).

use super::identity;
use guesthouse_app_core::app_windows::open_windows::{OpenProgram, remove_from, write_to};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub struct Published {
    folder: PathBuf,
    windows: BTreeMap<u32, String>,
    written: Option<Vec<OpenProgram>>,
}

impl Published {
    pub fn new(folder: PathBuf) -> Self {
        Self { folder, windows: BTreeMap::new(), written: None }
    }

    pub fn set(&mut self, window_id: u32, app_id: String) {
        self.windows.insert(window_id, app_id);
        self.flush();
    }

    pub fn remove(&mut self, window_id: u32) {
        if self.windows.remove(&window_id).is_some() {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
        for id in self.windows.values() {
            *counts.entry(id.as_str()).or_default() += 1;
        }
        let mut programs: Vec<OpenProgram> = counts
            .into_iter()
            .filter_map(|(id, windows)| {
                identity::describe(id).map(|program| OpenProgram { windows, ..program })
            })
            .collect();
        programs.sort_by_key(|p| p.shown_name().to_lowercase());
        if self.written.as_ref() == Some(&programs) {
            return;
        }
        if write_to(&self.folder, &programs).is_err() {
            let _ = remove_from(&self.folder);
        }
        self.written = Some(programs);
    }

    pub fn clear(&self) {
        let _ = remove_from(&self.folder);
    }
}
