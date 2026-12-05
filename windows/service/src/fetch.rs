//! A Linux distribution's installer, fetched by the service when the app asks for a machine of that
//! distribution and gives no image: the newest release is picked from the distribution's own list,
//! the list's signature is checked with the key the catalog pins, and the installer is downloaded
//! into the service's cache and checked against the signed sum (Arch's ISO against its own
//! signature) before it's used. A checked copy stays in the cache, so the next machine of that
//! release downloads nothing. The file names, curl's words and the sentences are
//! `guesthouse_download_core::windows_host`'s; the network is behind [`Net`], so all of it is tested
//! without one.

mod lists;

use guesthouse_control::Distro;
use guesthouse_download_core::windows_host as rules;
use guesthouse_host_windows::events::Sink;
use guesthouse_update_check::openpgp::Verifier;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use lists::{Lookup, Signed, Wanted, wanted};

/// How the service reaches a distribution's servers. The Windows service's is curl's, in
/// `windows::curl`.
pub trait Net: Send + Sync {
    /// A small file's bytes, at most [`rules::SMALL_LIMIT`], or what went wrong in curl's words.
    fn small(&self, url: &str) -> Result<Vec<u8>, String>;
    /// The size the server gives for the file at `url`, if it gives one.
    fn size(&self, url: &str) -> Option<u64>;
    /// Downloads `url` to `part`, going on from what's in it, and calls `seen` every moment while it
    /// comes. What went wrong comes back in curl's words.
    fn download(&self, url: &str, part: &Path, seen: &mut dyn FnMut()) -> Result<(), String>;
}

/// The least that's left free on the cache's drive beside a download.
const SPARE: u64 = 1 << 30;
/// The least time between two notes of a download's progress.
const SAY_EVERY: Duration = Duration::from_secs(1);
/// How much of a file is read at a time while it's checked.
const PIECE: usize = 1 << 20;

/// The folder in the cache that keeps `distro`'s installer.
pub fn folder_of(distro: Distro) -> &'static str {
    match distro {
        Distro::Ubuntu => "ubuntu",
        Distro::Fedora => "fedora",
        Distro::Debian => "debian",
        Distro::Arch => "arch",
    }
}

/// `distro`'s newest installer, checked, in its folder in `cache`: the copy there when it's the
/// newest and was checked, or else downloaded now. `free` says how many bytes are free on a folder's
/// drive. What's said as it goes is told to `sink`.
pub fn fetch(
    distro: Distro,
    cache: &Path,
    net: &dyn Net,
    sink: &dyn Sink,
    free: &dyn Fn(&Path) -> Result<u64, String>,
) -> Result<PathBuf, String> {
    let folder = cache.join(folder_of(distro));
    sink.note(format!("Looking up {}'s newest release.", distro.name()));
    let wanted = match wanted(distro, net) {
        Ok(wanted) => wanted,
        Err(Lookup::Unreached(why)) => {
            let Some(file) = checked_here(&folder) else { return Err(why) };
            let name = file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            sink.note(rules::reused_offline(&rules::label(&name), &why));
            return Ok(file);
        }
        Err(Lookup::Refused(why)) => return Err(why),
    };
    fetch_wanted(&wanted, &folder, net, sink, free)
}

/// `wanted`, checked, in `folder`: the copy there if it was checked, or else downloaded now.
pub fn fetch_wanted(
    wanted: &Wanted,
    folder: &Path,
    net: &dyn Net,
    sink: &dyn Sink,
    free: &dyn Fn(&Path) -> Result<u64, String>,
) -> Result<PathBuf, String> {
    let label = rules::label(&wanted.name);
    let file = folder.join(&wanted.name);
    if already_checked(&file, &wanted.sha256) {
        sink.note(rules::reused(&label));
        return Ok(file);
    }
    fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    let part = rules::partial_file(&file);
    let total = net.size(&wanted.url);
    let mut have = fs::metadata(&part).map_or(0, |found| found.len());
    if total.is_some_and(|total| have > total) {
        // Longer than the file: not a piece of it, so it starts again.
        fs::remove_file(&part).map_err(|error| format!("{}: {error}", part.display()))?;
        have = 0;
    }
    if total.is_none_or(|total| have < total) {
        if let Some(total) = total {
            let needed = total - have;
            let free = free(folder)?;
            if free < needed.saturating_add(SPARE) {
                return Err(rules::no_room(&label, needed.saturating_add(SPARE), free, folder));
            }
        }
        sink.note(rules::starting(&label, total));
        let mut said = (rules::step(have, total), Instant::now());
        let mut seen = || {
            let now = fs::metadata(&part).map_or(0, |found| found.len());
            let step = rules::step(now, total);
            if step != said.0 && said.1.elapsed() >= SAY_EVERY {
                sink.note(rules::progress(&label, now, total));
                said = (step, Instant::now());
            }
        };
        net.download(&wanted.url, &part, &mut seen).map_err(|said| rules::stopped(&label, &said))?;
    }
    sink.note(rules::checking(&label));
    if let Err(reason) = check(&part, wanted, &label) {
        let _ = fs::remove_file(&part);
        return Err(reason);
    }
    fs::rename(&part, &file).map_err(|error| format!("{}: {error}", file.display()))?;
    fs::write(rules::checked_marker(&file), &wanted.sha256)
        .map_err(|error| format!("{}: {error}", file.display()))?;
    sink.note(rules::checked(&label));
    prune(folder, &file);
    Ok(file)
}

/// Whether `file` is there and was checked against `sha256`.
fn already_checked(file: &Path, sha256: &str) -> bool {
    file.is_file()
        && fs::read_to_string(rules::checked_marker(file)).is_ok_and(|mark| rules::marker_says(&mark, sha256))
}

/// The newest installer in `folder` that was checked when it came, for when the list can't be had.
fn checked_here(folder: &Path) -> Option<PathBuf> {
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")))
        .filter(|path| path.is_file() && rules::checked_marker(path).is_file())
        .filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path)))
        .collect();
    found.sort();
    found.pop().map(|(_, path)| path)
}

/// Reads `part` once: its SHA-256 is to be `wanted`'s, and, for an installer that's signed itself,
/// its signature is to be the pinned key's.
fn check(part: &Path, wanted: &Wanted, label: &str) -> Result<(), String> {
    let mut verifier = match &wanted.signed {
        Some(signed) => Some(
            Verifier::new(signed.key, signed.fingerprint, &signed.signature)
                .map_err(|_| rules::wrong_file(label))?,
        ),
        None => None,
    };
    let mut file = File::open(part).map_err(|error| format!("{}: {error}", part.display()))?;
    let mut sum = Sha256::new();
    let mut piece = vec![0; PIECE];
    loop {
        let read = file.read(&mut piece).map_err(|error| format!("{}: {error}", part.display()))?;
        if read == 0 {
            break;
        }
        sum.update(&piece[..read]);
        if let Some(verifier) = &mut verifier {
            verifier.update(&piece[..read]);
        }
    }
    let found: String = sum.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    let signed = verifier.map_or(Ok(()), Verifier::finish);
    (found == wanted.sha256 && signed.is_ok()).then_some(()).ok_or_else(|| rules::wrong_file(label))
}

/// Deletes what else is in `folder` once `kept` is checked there: older releases, their marks, and
/// pieces of downloads that were never finished.
fn prune(folder: &Path, kept: &Path) {
    let mark = rules::checked_marker(kept);
    let Ok(entries) = fs::read_dir(folder) else { return };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path != kept && path != mark && path.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests;
