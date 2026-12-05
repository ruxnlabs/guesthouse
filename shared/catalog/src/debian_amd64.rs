//! Debian's network installer for amd64, as the Windows host installs Debian 13 from it: the
//! newest point release of 13 in the checksum list of cdimage.debian.org's `current` folder. The
//! list is signed by Debian's CD signing key (a detached, armored signature beside it), and the
//! disc is checked against the sum picked here.

/// The folder that always holds the newest point release, its checksum list and the signature.
pub const DEBIAN_RELEASE: &str = "https://cdimage.debian.org/debian-cd/current/amd64/iso-cd/";
pub const DEBIAN_SUMS: &str = "SHA256SUMS";
pub const DEBIAN_SUMS_SIGNATURE: &str = "SHA256SUMS.sign";
/// "Debian CD signing key", as its key packet, and the fingerprint it has to have.
pub const DEBIAN_SIGNING_KEY: &[u8] = include_bytes!("debian_cd_signing_key.bin");
pub const DEBIAN_SIGNING_FINGERPRINT: &str = "df9b9c49eaa9298432589d76da87e80d6294be9b";
/// The release the guest's scripts are made for.
pub const DEBIAN_MAJOR: u32 = 13;
const PREFIX: &str = "debian-";
const SUFFIX: &str = "-amd64-netinst.iso";

/// A netinst disc's version, `13.8.0` as (13, 8, 0), from its name. Any other name, Debian Edu's
/// or the Mac one's among them, isn't the plain netinst disc.
fn version(name: &str) -> Option<(u32, u32, u32)> {
    let middle = name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    let mut parts = middle.split('.');
    let mut number = || -> Option<u32> {
        let part = parts.next()?;
        (!part.is_empty() && part.len() <= 4 && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let found = (number()?, number()?, number()?);
    parts.next().is_none().then_some(found)
}

/// The newest netinst disc of [`DEBIAN_MAJOR`] in Debian's checksum list, and its SHA-256.
pub fn newest_netinst(sums: &str) -> Option<(String, String)> {
    sums.lines()
        .filter_map(|line| {
            let (sum, name) = line.split_once(' ')?;
            let name = name.trim().trim_start_matches('*');
            let found = version(name).filter(|(major, _, _)| *major == DEBIAN_MAJOR)?;
            (sum.len() == 64 && sum.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then(|| (found, name.to_owned(), sum.to_ascii_lowercase()))
        })
        .max_by_key(|(found, _, _)| *found)
        .map(|(_, name, sum)| (name, sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "3770c7a54890f7574a68a8b402e553806a81d6bccfb379554caad3a9a857931e";

    #[test]
    fn the_plain_netinst_disc_of_13_is_picked() {
        let sums = format!(
            "{SUM}  debian-13.8.0-amd64-netinst.iso\n{SUM}  debian-edu-13.8.0-amd64-netinst.iso\n\
             {SUM}  debian-mac-13.8.0-amd64-netinst.iso\n"
        );
        assert_eq!(newest_netinst(&sums), Some(("debian-13.8.0-amd64-netinst.iso".into(), SUM.into())));
        let later =
            format!("{SUM}  debian-13.9.0-amd64-netinst.iso\n{SUM}  debian-13.10.0-amd64-netinst.iso\n");
        assert_eq!(newest_netinst(&later).unwrap().0, "debian-13.10.0-amd64-netinst.iso");
        let next = format!("{SUM}  debian-14.0.0-amd64-netinst.iso\n");
        assert_eq!(newest_netinst(&next), None, "a release the scripts aren't made for");
    }

    #[test]
    fn a_name_or_sum_of_any_other_shape_is_no_disc() {
        for name in [
            "debian-13.8-amd64-netinst.iso",
            "debian-13.8.0.1-amd64-netinst.iso",
            "debian-13.8.0/../x-amd64-netinst.iso",
            "debian-13.8.0-arm64-netinst.iso",
            "debian-13..0-amd64-netinst.iso",
        ] {
            assert_eq!(newest_netinst(&format!("{SUM}  {name}\n")), None, "{name}");
        }
        assert_eq!(newest_netinst("abc  debian-13.8.0-amd64-netinst.iso\n"), None);
    }
}
