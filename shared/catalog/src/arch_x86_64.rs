//! Arch Linux's monthly ISO for x86_64, as the Windows host installs Arch from it: the dated ISO in
//! the checksum list of the mirror's `latest` folder. That list isn't signed: the ISO itself is, by
//! the release engineer's key (a detached, binary signature beside it, `.sig`), checked as the ISO
//! is read. The sum picked here only marks a finished download.

/// The folder of the newest ISO on Arch's own mirror, its checksum list, and the signature's suffix.
pub const ARCH_RELEASE: &str = "https://geo.mirror.pkgbuild.com/iso/latest/";
pub const ARCH_SUMS: &str = "sha256sums.txt";
pub const ARCH_SIGNATURE_SUFFIX: &str = ".sig";
/// Pierre Schmitz's release signing key (pierre@archlinux.org), as its key packet, and its fingerprint.
pub const ARCH_SIGNING_KEY: &[u8] = include_bytes!("arch_release_signing_key.bin");
pub const ARCH_SIGNING_FINGERPRINT: &str = "3e80ca1a8b89f69cba57d98a76a5ef9054449a5c";
const PREFIX: &str = "archlinux-";
const SUFFIX: &str = "-x86_64.iso";

/// An ISO's date, `2026.12.01` as (2026, 12, 1), from its name. The undated copy's name is left
/// out, so the file kept says which month it is.
fn date(name: &str) -> Option<(u32, u32, u32)> {
    let middle = name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    let mut parts = middle.split('.');
    let mut number = |width: usize| -> Option<u32> {
        let part = parts.next()?;
        (part.len() == width && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let found = (number(4)?, number(2)?, number(2)?);
    parts.next().is_none().then_some(found)
}

/// The newest dated ISO in Arch's checksum list, and its SHA-256.
pub fn newest_iso(sums: &str) -> Option<(String, String)> {
    sums.lines()
        .filter_map(|line| {
            let (sum, name) = line.split_once(' ')?;
            let name = name.trim().trim_start_matches('*');
            let found = date(name)?;
            (sum.len() == 64 && sum.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then(|| (found, name.to_owned(), sum.to_ascii_lowercase()))
        })
        .max_by_key(|(found, _, _)| *found)
        .map(|(_, name, sum)| (name, sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "f8afaefe7db7f33017f6b510526f565867b4482977c68e8b2d3b6471f274f468";

    #[test]
    fn the_dated_iso_is_picked() {
        let sums = format!(
            "{SUM}  archlinux-2026.12.01-x86_64.iso\n{SUM}  archlinux-x86_64.iso\n\
             {SUM}  archlinux-bootstrap-2026.12.01-x86_64.tar.zst\n"
        );
        assert_eq!(newest_iso(&sums), Some(("archlinux-2026.12.01-x86_64.iso".into(), SUM.into())));
        for name in [
            "archlinux-2026.12.1-x86_64.iso",
            "archlinux-2026.12.01.1-x86_64.iso",
            "archlinux-2026/../x-x86_64.iso",
        ] {
            assert_eq!(newest_iso(&format!("{SUM}  {name}\n")), None, "{name}");
        }
    }
}
