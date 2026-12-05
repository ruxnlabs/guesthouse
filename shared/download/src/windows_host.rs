//! The Windows service's downloads: a Linux distribution's installer, fetched with the curl Windows
//! has when the app asks for a machine of that distribution and gives no image of its own.
//!
//! Each distribution's installer is kept in a folder of its own in the service's cache, under the
//! name its publisher gives it. It comes to a partial file beside it first, whose name replaces the
//! last extension with `part`, going on from what an earlier try left (curl's `--continue-at -`).
//! Once curl has ended, the partial file is read once: its SHA-256 is compared with the one the
//! distribution's signed list gives, as lower-case text and exactly, and Arch's ISO, which is signed
//! itself, has its signature checked in the same read. A file that fails either is deleted. One that
//! passes takes its name, and a mark beside it, whose name replaces the last extension with
//! `sha256`, holds the sum. A later machine trusts a file with its mark when the mark's text,
//! trimmed, is the sum the list gives then, without reading the file again.
//!
//! curl follows redirects, only to https, and gives up on a server that sends nothing for a minute.

use std::path::{Path, PathBuf};

/// The partial download beside where the file goes.
pub const PARTIAL: &str = "part";
/// The SHA-256 a finished file was checked against, beside it.
pub const CHECKED: &str = "sha256";
/// The most a small file, a checksum list, its signature or Fedora's list of releases, may be.
pub const SMALL_LIMIT: u64 = 4 << 20;

/// The words curl is given before anything else: fail on an error, follow redirects only to https,
/// say nothing but what went wrong, try again on a passing fault, and give up on a stalled server.
pub const CURL_WORDS: [&str; 16] = [
    "--fail",
    "--location",
    "--silent",
    "--show-error",
    "--globoff",
    "--proto",
    "=https",
    "--proto-redir",
    "=https",
    "--retry",
    "3",
    "--connect-timeout",
    "30",
    "--speed-limit",
    "1",
    "--speed-time",
];
/// How long a download may send nothing before curl gives up, after `--speed-time`.
pub const STALLED_SECONDS: &str = "60";

/// What curl is given to fetch a small file at `url` to its output: no more than [`SMALL_LIMIT`].
pub fn small_words(url: &str) -> Vec<String> {
    let mut words = base_words();
    words.extend(["--max-filesize".to_owned(), SMALL_LIMIT.to_string(), url.to_owned()]);
    words
}

/// What curl is given for the headers of `url` only, for its size.
pub fn head_words(url: &str) -> Vec<String> {
    let mut words = base_words();
    words.extend(["--head".to_owned(), url.to_owned()]);
    words
}

/// What curl is given to download `url` to `part`, going on from what's there.
pub fn download_words(url: &str, part: &Path) -> Vec<String> {
    let mut words = base_words();
    words.extend(["--continue-at", "-", "--output"].map(str::to_owned));
    words.push(part.display().to_string());
    words.push(url.to_owned());
    words
}

fn base_words() -> Vec<String> {
    CURL_WORDS.iter().chain([&STALLED_SECONDS]).map(|word| (*word).to_owned()).collect()
}

/// A file's size from the headers `curl --head` printed. After redirects, the last length given is
/// the file's.
pub fn content_length(headers: &[u8]) -> Option<u64> {
    let headers = String::from_utf8_lossy(headers);
    headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok()).flatten()
        })
        .next_back()
}

/// The partial file `file` is downloaded to: its last extension replaced, so
/// `debian-13.8.0-amd64-netinst.iso` comes as `debian-13.8.0-amd64-netinst.part`.
pub fn partial_file(file: &Path) -> PathBuf {
    file.with_extension(PARTIAL)
}

/// The mark beside `file` that says what it was checked against.
pub fn checked_marker(file: &Path) -> PathBuf {
    file.with_extension(CHECKED)
}

/// Whether a mark's text says its file was checked against `wanted`: trimmed, and the same exactly.
pub fn marker_says(marker: &str, wanted: &str) -> bool {
    marker.trim() == wanted
}

/// What a distribution's installer is called while it's fetched, from its file's name: the
/// distribution and the release a person knows it by.
pub fn label(file: &str) -> String {
    let between = |prefix: &str, suffix: &str| file.strip_prefix(prefix)?.strip_suffix(suffix);
    if let Some(version) = between("ubuntu-", "-live-server-amd64.iso") {
        format!("Ubuntu {version}")
    } else if let Some(version) = between("debian-", "-amd64-netinst.iso") {
        format!("Debian {version}")
    } else if let Some(compose) = between("Fedora-Server-dvd-x86_64-", ".iso") {
        // `45-1.4`: the release, then the compose, which says nothing to a person.
        format!("Fedora Server {}", compose.split('-').next().unwrap_or(compose))
    } else if let Some(date) = between("archlinux-", "-x86_64.iso") {
        format!("Arch Linux {date}")
    } else {
        file.to_owned()
    }
}

/// Whole megabytes, as a download's progress says them.
fn megabytes(bytes: u64) -> u64 {
    bytes >> 20
}

/// How far the download of `label` is: "Downloading Debian 13.8.0: 312 of 794 MB", or with what has
/// come alone when the size isn't known.
pub fn progress(label: &str, have: u64, total: Option<u64>) -> String {
    match total {
        Some(total) => format!("Downloading {label}: {} of {} MB", megabytes(have), megabytes(total)),
        None => format!("Downloading {label}: {} MB", megabytes(have)),
    }
}

/// The whole percent `have` is of `total`, never more than 100, or the megabytes when the total
/// isn't known: a download's progress is said when this changes, and not more often.
pub fn step(have: u64, total: Option<u64>) -> u64 {
    match total {
        Some(total) => (have.saturating_mul(100) / total.max(1)).min(100),
        None => megabytes(have) / 16,
    }
}

/// What is said as a download begins.
pub fn starting(label: &str, total: Option<u64>) -> String {
    match total {
        Some(total) => format!("Downloading {label} ({} MB) from its publisher.", megabytes(total)),
        None => format!("Downloading {label} from its publisher."),
    }
}

/// What is said when a checked copy is here already.
pub fn reused(label: &str) -> String {
    format!("{label} was downloaded and checked before, so the copy here is used.")
}

/// What is said when the publisher can't be reached and a checked copy is here.
pub fn reused_offline(label: &str, why: &str) -> String {
    format!(
        "The newest release couldn't be looked up ({why}), so {label}, downloaded and checked before, is used."
    )
}

/// What is said while a finished download is checked.
pub fn checking(label: &str) -> String {
    format!("Checking {label} against its publisher's signed checksums.")
}

/// What is said once it's checked.
pub fn checked(label: &str) -> String {
    format!("{label} is the file its publisher signed.")
}

/// What is said when curl couldn't be started.
pub fn not_started(error: impl std::fmt::Display) -> String {
    format!("curl, which downloads the installer, could not be started: {error}")
}

/// What is said when a small file at `url` couldn't be read, with curl's words.
pub fn unreadable(url: &str, said: &str) -> String {
    format!("{url} could not be read: {said}")
}

/// What is said when the download of `label` stopped, with curl's words.
pub fn stopped(label: &str, said: &str) -> String {
    format!("Downloading {label} stopped: {said}. Try again; it goes on from where it stopped.")
}

/// What is said when the distribution's list isn't signed by its key.
pub fn not_signed(distribution: &str, list: &str) -> String {
    format!(
        "{distribution}'s {list} isn't signed by {distribution}'s key, so nothing is downloaded from it. \
         Try again later; if it keeps happening, the download may be tampered with."
    )
}

/// What is said when the signature beside an installer that's signed itself isn't one the
/// distribution's key could have made.
pub fn bad_signature(distribution: &str) -> String {
    format!(
        "The signature beside {distribution}'s ISO isn't one by {distribution}'s release key, so the ISO \
         isn't downloaded. Try again later; if it keeps happening, the download may be tampered with."
    )
}

/// What is said when the distribution's list has no installer the service takes.
pub fn not_listed(distribution: &str, what: &str) -> String {
    format!("{distribution}'s list has no {what}, so there is nothing to download.")
}

/// What is said when the download isn't the file the publisher signed, which has been deleted.
pub fn wrong_file(label: &str) -> String {
    format!(
        "The download of {label} isn't the file its publisher signed, so it was deleted. Try again; \
         if it keeps happening, the download may be tampered with."
    )
}

/// What is said when the drive the cache is on hasn't room for the download.
pub fn no_room(label: &str, needed: u64, free: u64, folder: &Path) -> String {
    format!(
        "{label} needs {} MB more on the drive of {}, which has {} MB free.",
        megabytes(needed),
        folder.display(),
        megabytes(free)
    )
}

#[cfg(test)]
mod tests;
