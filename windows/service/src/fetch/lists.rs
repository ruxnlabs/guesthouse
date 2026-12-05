//! Which installer each distribution's own list names now, and the sum it's to have: the list is
//! fetched, its signature checked with the key `guesthouse_catalog_core` pins, and the installer
//! picked by the catalog's rule for that distribution. Arch's list isn't signed, so its ISO's own
//! signature is fetched here, to be checked as the ISO is read.

use super::Net;
use guesthouse_catalog_core::arch_x86_64::{
    ARCH_RELEASE, ARCH_SIGNATURE_SUFFIX, ARCH_SIGNING_FINGERPRINT, ARCH_SIGNING_KEY, ARCH_SUMS, newest_iso,
};
use guesthouse_catalog_core::debian_amd64::{
    DEBIAN_MAJOR, DEBIAN_RELEASE, DEBIAN_SIGNING_FINGERPRINT, DEBIAN_SIGNING_KEY, DEBIAN_SUMS,
    DEBIAN_SUMS_SIGNATURE, newest_netinst,
};
use guesthouse_catalog_core::fedora_x86_64::{
    FEDORA_RELEASE, FEDORA_RELEASES, FEDORA_SIGNING_FINGERPRINT, FEDORA_SIGNING_KEY, checksum_file,
    server_dvd, sum_of,
};
use guesthouse_catalog_core::ubuntu_amd64::{
    UBUNTU_RELEASE, UBUNTU_SIGNING_FINGERPRINT, UBUNTU_SIGNING_KEY, UBUNTU_SUMS, UBUNTU_SUMS_SIGNATURE,
    newest_server_disc,
};
use guesthouse_control::Distro;
use guesthouse_download_core::windows_host as rules;
use guesthouse_update_check::openpgp::{self, Verifier};

/// The installer to fetch: its file's name, where it is, and the SHA-256 it's to have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub name: String,
    pub url: String,
    pub sha256: String,
    /// The installer's own signature, for one that's signed itself, as Arch's is.
    pub signed: Option<Signed>,
}

/// A detached signature over the installer itself, and the key it's to be by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub key: &'static [u8],
    pub fingerprint: &'static str,
    pub signature: Vec<u8>,
}

/// Why no installer was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// A list couldn't be fetched. A copy checked before may do instead.
    Unreached(String),
    /// A list came but isn't signed by the distribution's key, or names no installer the service
    /// takes. Nothing is fetched from it.
    Refused(String),
}

/// The installer `distro`'s list names now.
pub fn wanted(distro: Distro, net: &dyn Net) -> Result<Wanted, Lookup> {
    match distro {
        Distro::Ubuntu => ubuntu(net),
        Distro::Debian => debian(net),
        Distro::Fedora => fedora(net),
        Distro::Arch => arch(net),
    }
}

fn small(net: &dyn Net, url: &str) -> Result<Vec<u8>, Lookup> {
    net.small(url).map_err(|said| Lookup::Unreached(rules::unreadable(url, &said)))
}

/// A sum as the catalog's rule took it, if it's a SHA-256: lower case, for the check.
fn sha256(sum: &str) -> Option<String> {
    (sum.len() == 64 && sum.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| sum.to_ascii_lowercase())
}

fn ubuntu(net: &dyn Net) -> Result<Wanted, Lookup> {
    let sums = small(net, &format!("{UBUNTU_RELEASE}{UBUNTU_SUMS}"))?;
    let signature = small(net, &format!("{UBUNTU_RELEASE}{UBUNTU_SUMS_SIGNATURE}"))?;
    openpgp::verify(UBUNTU_SIGNING_KEY, UBUNTU_SIGNING_FINGERPRINT, &sums, &signature)
        .map_err(|_| Lookup::Refused(rules::not_signed("Ubuntu", "checksum list")))?;
    let not_listed = || Lookup::Refused(rules::not_listed("Ubuntu", "server disc for 26.04"));
    let (name, sum) = newest_server_disc(&String::from_utf8_lossy(&sums)).ok_or_else(not_listed)?;
    let sha256 = sha256(&sum).ok_or_else(not_listed)?;
    Ok(Wanted { url: format!("{UBUNTU_RELEASE}{name}"), name, sha256, signed: None })
}

fn debian(net: &dyn Net) -> Result<Wanted, Lookup> {
    let sums = small(net, &format!("{DEBIAN_RELEASE}{DEBIAN_SUMS}"))?;
    let signature = small(net, &format!("{DEBIAN_RELEASE}{DEBIAN_SUMS_SIGNATURE}"))?;
    openpgp::verify_detached(DEBIAN_SIGNING_KEY, DEBIAN_SIGNING_FINGERPRINT, &sums, &signature)
        .map_err(|_| Lookup::Refused(rules::not_signed("Debian", "checksum list")))?;
    let (name, sha256) = newest_netinst(&String::from_utf8_lossy(&sums)).ok_or_else(|| {
        Lookup::Refused(rules::not_listed("Debian", &format!("network installer for Debian {DEBIAN_MAJOR}")))
    })?;
    Ok(Wanted { url: format!("{DEBIAN_RELEASE}{name}"), name, sha256, signed: None })
}

fn fedora(net: &dyn Net) -> Result<Wanted, Lookup> {
    let not_listed =
        || Lookup::Refused(rules::not_listed("Fedora", &format!("Server DVD for Fedora {FEDORA_RELEASE}")));
    let releases = small(net, FEDORA_RELEASES)?;
    let (folder, name) = server_dvd(&String::from_utf8_lossy(&releases)).ok_or_else(not_listed)?;
    let checksums = checksum_file(&name).ok_or_else(not_listed)?;
    let message = small(net, &format!("{folder}{checksums}"))?;
    let text = openpgp::verify_clearsigned(FEDORA_SIGNING_KEY, FEDORA_SIGNING_FINGERPRINT, &message)
        .map_err(|_| Lookup::Refused(rules::not_signed("Fedora", "checksum file")))?;
    let sha256 = sum_of(&text, &name).ok_or_else(not_listed)?;
    Ok(Wanted { url: format!("{folder}{name}"), name, sha256, signed: None })
}

fn arch(net: &dyn Net) -> Result<Wanted, Lookup> {
    let sums = small(net, &format!("{ARCH_RELEASE}{ARCH_SUMS}"))?;
    let (name, sha256) = newest_iso(&String::from_utf8_lossy(&sums))
        .ok_or_else(|| Lookup::Refused(rules::not_listed("Arch Linux", "dated ISO")))?;
    let url = format!("{ARCH_RELEASE}{name}");
    let signature = small(net, &format!("{url}{ARCH_SIGNATURE_SUFFIX}"))?;
    // A signature that isn't one by the pinned key, or can't be read, is refused before 1.4 GB come.
    Verifier::new(ARCH_SIGNING_KEY, ARCH_SIGNING_FINGERPRINT, &signature)
        .map_err(|_| Lookup::Refused(rules::bad_signature("Arch Linux")))?;
    let signed = Signed { key: ARCH_SIGNING_KEY, fingerprint: ARCH_SIGNING_FINGERPRINT, signature };
    Ok(Wanted { name, url, sha256, signed: Some(signed) })
}
