// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Screen mode persistence and `Settings.modes` validation for macOS machines.

use super::{MACHINE_FILE, read_settings};
use crate::launch::DEFAULT_MODES;
use serde::Deserialize;
use std::fs;
use std::io;
use std::path::Path;

/// The file in a machine's folder that keeps the last mode its screen window had, which the
/// graphics process took.
pub const SCREEN_MODE_FILE: &str = "screen-mode";

/// The modes of a machine whose file names none. Both Linux and Windows guests start at the
/// size their screen window last had (`standard_modes_at`). With no size kept, run.sh's largest
/// comes first (`1920x1080@60`), so the guest starts at a size worth showing before the window,
/// if any, gives its own.
pub(super) fn default_modes(folder: &Path) -> Vec<String> {
    let last = fs::read_to_string(folder.join(SCREEN_MODE_FILE)).unwrap_or_default();
    standard_modes_at(last.trim())
        .unwrap_or_else(|| DEFAULT_MODES.iter().rev().map(|mode| mode.to_string()).collect())
}

/// The mode kept by `remember_screen_mode`, if there is one.
pub(crate) fn last_screen_mode(folder: &Path) -> Option<String> {
    let mode = fs::read_to_string(folder.join(SCREEN_MODE_FILE)).ok()?.trim().to_string();
    mode_size(&mode).is_some().then_some(mode)
}

/// The mode `first` with the standard sizes no larger behind it: a guest's driver or compositor
/// may take the largest whatever the order, as pvg-host's own window knows. They have `first`'s
/// refresh rate, since the Windows driver holds a full-screen program to its mode's rate. `None`
/// when `first` is no mode.
fn standard_modes_at(first: &str) -> Option<Vec<String>> {
    use guesthouse_helper_mac::modes::parse;
    let (width, height, hz) = parse(first)?;
    let behind = DEFAULT_MODES
        .iter()
        .rev()
        .filter_map(|mode| parse(mode))
        .filter(|&(w, h, _)| w <= width && h <= height && (w, h) != (width, height))
        .map(|(w, h, _)| format!("{w}x{h}@{hz}"));
    Some(std::iter::once(first.to_string()).chain(behind).collect())
}

/// What the graphics process of the machine in `folder` is asked to offer when its screen window
/// wants `mode`: what a start at that size offers, whatever size the machine started at. For a
/// machine whose file names its modes, `mode` alone, which the graphics process puts before the
/// named ones no larger.
pub(crate) fn modes_for_window(folder: &Path, mode: &str) -> Vec<String> {
    let names_none = read_settings(&folder.join(MACHINE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|settings| settings["modes"].is_null());
    names_none.then(|| standard_modes_at(mode)).flatten().unwrap_or_else(|| vec![mode.to_string()])
}

/// The width and height of `text` when it is a mode a guest can be given.
pub(super) fn mode_size(text: &str) -> Option<(u32, u32)> {
    guesthouse_helper_mac::modes::parse(text).map(|(w, h, _)| (w.into(), h.into()))
}

/// Refuse excess entries as the list is decoded, before building the launch arguments.
pub(super) struct Modes(pub(super) Vec<String>);

impl<'de> Deserialize<'de> for Modes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use guesthouse_helper_mac::modes::MAX_MODES;
        use serde::de::{Error, SeqAccess, Visitor};
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Modes;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "1 to {MAX_MODES} display modes")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Modes, A::Error> {
                let mut modes = Vec::new();
                while let Some(mode) = seq.next_element::<String>()? {
                    if modes.len() == MAX_MODES || mode_size(&mode).is_none() {
                        return Err(Error::custom(format!(
                            "expected up to {MAX_MODES} modes from 320x200 to 5120x2880 at 1 to 240 Hz"
                        )));
                    }
                    modes.push(mode);
                }
                if modes.is_empty() {
                    return Err(Error::custom("modes cannot be empty"));
                }
                Ok(Modes(modes))
            }
        }
        deserializer.deserialize_seq(List)
    }
}

/// Keeps `mode`, which the graphics process of the machine in `folder` took for its screen
/// window, as the first mode of its next start. Nothing for a mode that is not one.
pub fn remember_screen_mode(folder: &Path, _kind: &str, mode: &str) -> io::Result<()> {
    if mode_size(mode).is_none() {
        return Ok(());
    }
    // Through a file beside it renamed over it, so an agent starting the machine meanwhile reads
    // the old mode or the new one, never half of one.
    let next = folder.join(format!("{SCREEN_MODE_FILE}.new"));
    fs::write(&next, format!("{mode}\n"))?;
    fs::rename(&next, folder.join(SCREEN_MODE_FILE))
}
