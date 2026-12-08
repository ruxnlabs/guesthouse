// SPDX-License-Identifier: GPL-2.0-or-later
//! Live VM screen thumbnail snapshots polled from `guesthouse-frame-snap` or agent screenshots.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::thread;

use guesthouse_core::tools;
use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
use guesthouse_ui::{UiImage, png_image};

use crate::app::message::AppMsg;

const RMFS_MAGIC: u32 = 0x5346_4D52;

/// Spawns one non-blocking thumbnail refresh pass for all running machines.
pub fn fetch_async(running_ids: Vec<String>, support_dir: PathBuf, tx: Sender<AppMsg>) {
    if running_ids.is_empty() {
        return;
    }
    thread::Builder::new()
        .name("thumb-snap".into())
        .spawn(move || {
            let mut out = Vec::new();
            let snap_bin = locate_frame_snap();
            for id in running_ids {
                if let Some(bytes) = capture_one(&id, &support_dir, snap_bin.as_deref()) {
                    out.push((id, bytes));
                }
            }
            if !out.is_empty() {
                let _ = tx.send(AppMsg::Thumbnails(out));
            }
        })
        .ok();
}

fn locate_frame_snap() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(helpers) = tools::helpers_beside(&exe) {
            let helper = helpers.join("guesthouse-frame-snap");
            if helper.is_file() {
                return Some(helper);
            }
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("guesthouse-frame-snap");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let bundled = PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers/guesthouse-frame-snap");
    bundled.is_file().then_some(bundled)
}

fn capture_one(id: &str, support_dir: &Path, snap_bin: Option<&Path>) -> Option<Vec<u8>> {
    if let Some(bin) = snap_bin {
        let tmp = std::env::temp_dir().join(format!("gh-thumb-{id}-{}.raw", std::process::id()));
        let service = format!("guesthouse.{id}");
        let status = Command::new(bin)
            .args([service.as_str(), &tmp.to_string_lossy(), "1500"])
            .env("GUESTHOUSE_SUPPORT_DIR", support_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok();
        let raw = std::fs::read(&tmp);
        let _ = std::fs::remove_file(&tmp);
        if status.is_some_and(|s| s.success())
            && let Ok(bytes) = raw
            && let Ok(png) = decode_rmfs_to_png(&bytes)
        {
            return Some(png);
        }
    }
    let fallback = support_dir.join("Machines").join(id).join("thumbnail.png");
    std::fs::read(fallback).ok().filter(|b| !b.is_empty())
}

/// Decodes a `guesthouse-frame-snap` `RMFS` buffer into a PNG thumbnail (max width 960 px).
pub(crate) fn decode_rmfs_to_png(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() < 20 {
        return Err("truncated rmframes snapshot".into());
    }
    let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
    if u32_at(0) != RMFS_MAGIC {
        return Err("invalid rmframes snapshot magic".into());
    }
    let width = u32_at(4);
    let height = u32_at(8);
    let stride = u32_at(12) as usize;
    let format = match u32_at(16) {
        0 => PixelFormat::Bgra8,
        1 => PixelFormat::Rgba16F,
        other => return Err(format!("unsupported rmframes snapshot format {other}")),
    };
    let need = stride.checked_mul(height as usize).ok_or("snapshot size overflow")?;
    if raw.len() - 20 < need {
        return Err("truncated rmframes pixel body".into());
    }
    let opts = EncodeOptions { format: "png", quality: 85, max_width: Some(960) };
    let encoded =
        encode_screenshot(FrameView { pixels: &raw[20..20 + need], width, height, stride, format }, opts)?;
    Ok(encoded.bytes)
}

pub fn apply_batch(
    cache: &mut HashMap<String, (Vec<u8>, Arc<UiImage>)>,
    batch: Vec<(String, Vec<u8>)>,
) -> bool {
    let mut changed = false;
    for (id, bytes) in batch {
        if cache.get(&id).is_none_or(|(prev, _)| prev != &bytes) {
            let image = png_image(bytes.clone());
            cache.insert(id, (bytes, image));
            changed = true;
        }
    }
    changed
}
