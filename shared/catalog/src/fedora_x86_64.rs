//! Fedora's Server DVD for x86_64, as the Windows host installs Fedora from it with its kickstart:
//! the DVD of [`FEDORA_RELEASE`] as `fedoraproject.org/releases.json` links it, then the checksum
//! file beside it, which is clearsigned by that release's key. The list of releases only says
//! which compose to fetch; the sum the disc is checked against comes from the signed file.

/// The release the kickstart and the guest's scripts are made for. Each release has its own key.
pub const FEDORA_RELEASE: u32 = 45;
pub const FEDORA_RELEASES: &str = "https://fedoraproject.org/releases.json";
/// Fedora 45's signing key, as its key packet, and the fingerprint it has to have.
pub const FEDORA_SIGNING_KEY: &[u8] = include_bytes!("fedora_45_signing_key.bin");
pub const FEDORA_SIGNING_FINGERPRINT: &str = "4f50a6114cd5c6976a7f1179655a4b02f577861e";
const FOLDER: &str = "https://download.fedoraproject.org/pub/fedora/linux/releases/";

/// The Server DVD of [`FEDORA_RELEASE`] that the list of releases links: its folder and name.
pub fn server_dvd(releases: &str) -> Option<(String, String)> {
    let folder = format!("{FOLDER}{FEDORA_RELEASE}/Server/x86_64/iso/");
    let prefix = format!("Fedora-Server-dvd-x86_64-{FEDORA_RELEASE}-");
    releases.split('"').filter_map(|text| text.strip_prefix(folder.as_str())).find_map(|name| {
        let compose = name.strip_prefix(prefix.as_str())?.strip_suffix(".iso")?;
        compose_shape(compose).then(|| (folder.clone(), name.to_owned()))
    })
}

/// A compose number, such as `1.4`.
fn compose_shape(compose: &str) -> bool {
    let mut parts = compose.split('.');
    let digits = |part: Option<&str>| {
        part.is_some_and(|part| {
            !part.is_empty() && part.len() <= 4 && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    digits(parts.next()) && digits(parts.next()) && parts.next().is_none()
}

/// The checksum file beside a DVD: `Fedora-Server-dvd-x86_64-45-1.4.iso` has
/// `Fedora-Server-45-1.4-x86_64-CHECKSUM`.
pub fn checksum_file(dvd: &str) -> Option<String> {
    let compose =
        dvd.strip_prefix(&format!("Fedora-Server-dvd-x86_64-{FEDORA_RELEASE}-"))?.strip_suffix(".iso")?;
    compose_shape(compose).then(|| format!("Fedora-Server-{FEDORA_RELEASE}-{compose}-x86_64-CHECKSUM"))
}

/// The DVD's SHA-256 in the checksum file's verified text: `SHA256 (NAME) = SUM`.
pub fn sum_of(text: &str, dvd: &str) -> Option<String> {
    let wanted = format!("SHA256 ({dvd}) = ");
    text.lines().find_map(|line| {
        let sum = line.trim().strip_prefix(wanted.as_str())?.trim();
        (sum.len() == 64 && sum.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| sum.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASES: &str = r#"[{"version": "45 Beta", "link": "https://download.fedoraproject.org/pub/fedora/linux/releases/test/45_Beta/Server/x86_64/iso/Fedora-Server-dvd-x86_64-45-1.4.iso"},
        {"version": "45", "link": "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Server/x86_64/iso/Fedora-Server-netinst-x86_64-45-1.4.iso"},
        {"version": "45", "link": "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Server/x86_64/iso/Fedora-Server-dvd-x86_64-45-1.4.iso"},
        {"version": "44", "link": "https://download.fedoraproject.org/pub/fedora/linux/releases/44/Server/x86_64/iso/Fedora-Server-dvd-x86_64-44-1.7.iso"}]"#;

    #[test]
    fn the_released_server_dvd_and_its_checksum_file_are_found() {
        let (folder, dvd) = server_dvd(RELEASES).unwrap();
        assert_eq!(
            folder,
            "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Server/x86_64/iso/"
        );
        assert_eq!(dvd, "Fedora-Server-dvd-x86_64-45-1.4.iso");
        assert_eq!(checksum_file(&dvd).unwrap(), "Fedora-Server-45-1.4-x86_64-CHECKSUM");
        assert_eq!(server_dvd(&RELEASES.replace("/releases/45/", "/releases/x/")), None);
    }

    #[test]
    fn the_sum_is_read_from_the_checksum_files_text() {
        let text = "# Fedora-Server-dvd-x86_64-45-1.4.iso: 4100390912 bytes\n\
            SHA256 (Fedora-Server-dvd-x86_64-45-1.4.iso) = fcc0f623708ddbd7656df152510ba018bad618bfc99879e73809255fb11a48ff\n";
        let sum = sum_of(text, "Fedora-Server-dvd-x86_64-45-1.4.iso").unwrap();
        assert_eq!(sum, "fcc0f623708ddbd7656df152510ba018bad618bfc99879e73809255fb11a48ff");
        assert_eq!(sum_of(text, "Fedora-Server-netinst-x86_64-45-1.4.iso"), None);
        for compose in ["1", "1.4.2", "1.x", "../1.4"] {
            assert_eq!(
                checksum_file(&format!("Fedora-Server-dvd-x86_64-45-{compose}.iso")),
                None,
                "{compose}"
            );
        }
    }
}
