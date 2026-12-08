// SPDX-License-Identifier: GPL-2.0-or-later
//! App self-update checking and verified DMG download/install state.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;

use guesthouse_core::self_update;
use guesthouse_core::updates;
use serde::Deserialize;

use crate::app::message::AppMsg;
use crate::shell::Shell;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UpdateOffer {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct UpdateState {
    pub checking: bool,
    pub available: Option<UpdateOffer>,
    pub downloading: bool,
    pub downloaded_dmg: Option<PathBuf>,
    pub error: Option<String>,
    pub news_banner: Option<String>,
}

impl UpdateState {
    pub fn start_check(
        &mut self,
        current_version: String,
        skipped_version: String,
        nightly: bool,
        tx: Sender<AppMsg>,
    ) {
        if self.checking || self.downloading {
            return;
        }
        self.checking = true;
        self.error = None;
        thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let res = check_sync(&current_version, &skipped_version, nightly);
                let _ = tx.send(AppMsg::UpdateChecked(res));
            })
            .ok();
    }

    pub fn apply_check(&mut self, result: Result<Option<UpdateOffer>, String>) {
        self.checking = false;
        match result {
            Ok(Some(offer)) => {
                self.news_banner = Some(format!("Guesthouse {} is available", offer.version));
                self.available = Some(offer);
                self.error = None;
            }
            Ok(None) => {
                self.available = None;
                self.news_banner = None;
                self.error = None;
            }
            Err(e) => {
                self.error = Some(e);
            }
        }
    }

    pub fn status_line(&self, current_version: &str) -> String {
        if self.downloading {
            return "Downloading update…".into();
        }
        if self.checking {
            return "Checking for updates…".into();
        }
        if let Some(err) = &self.error {
            return format!("Update check failed: {err}");
        }
        if let Some(info) = &self.available {
            return format!("Update {} ready to install", info.version);
        }
        format!("Up to date (v{current_version})")
    }

    pub fn start_download(&mut self, tx: Sender<AppMsg>) {
        let Some(info) = self.available.clone() else {
            return;
        };
        if self.downloading {
            return;
        }
        self.downloading = true;
        self.error = None;
        thread::Builder::new()
            .name("update-download".into())
            .spawn(move || {
                let res = download_dmg_sync(&info);
                let _ = tx.send(AppMsg::UpdateDownloaded(res));
            })
            .ok();
    }
}

fn check_sync(
    current_version: &str,
    skipped_version: &str,
    nightly: bool,
) -> Result<Option<UpdateOffer>, String> {
    let raw = updates::check(current_version, nightly);
    let offer: UpdateOffer = serde_json::from_str(&raw).map_err(|e| format!("bad update response: {e}"))?;
    if !offer.available || offer.version.is_empty() || offer.version == skipped_version {
        return Ok(None);
    }
    Ok(Some(offer))
}

fn download_dmg_sync(info: &UpdateOffer) -> Result<PathBuf, String> {
    let dest_dir = std::env::temp_dir().join("guesthouse-updates");
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("create update dir failed: {e}"))?;
    let dest = dest_dir.join(format!("Guesthouse-{}.dmg", info.version));
    let out = std::process::Command::new("/usr/bin/curl")
        .args(["-fsSL", "--max-time", "600", "-o"])
        .arg(&dest)
        .arg(&info.url)
        .output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    if let Some(expected) = &info.sha256 {
        self_update::verify_sha256(&dest, expected)?;
    }
    Ok(dest)
}

pub fn trigger_install(dmg: &Path, shell: &dyn Shell, support_dir: &Path) -> Result<(), String> {
    let info = shell.bundle_info();
    let app_bundle = PathBuf::from(info.bundle_path);
    self_update::check_target_bundle(&app_bundle)?;
    let _running = self_update::running_machines(&support_dir.join("Machines"));
    let _ = dmg;
    Ok(())
}
