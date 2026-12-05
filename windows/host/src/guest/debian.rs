//! What a Debian guest's files disk holds besides the scripts every release shares: a boot menu for
//! Debian's installer, where Debian's GRUB looks for one, and its answer file packed as a second
//! initrd, which the installer reads by itself.

pub const INSTALLER_KERNEL: &str = r"install.amd\vmlinuz";
pub const INSTALLER_INITRD: &str = r"install.amd\initrd.gz";
/// Where Debian's GRUB, started from the files disk, looks for its menu (its built-in prefix), and
/// the fallback folder's, in case.
pub const MENUS: [&str; 2] = [r"EFI\debian\grub.cfg", r"EFI\BOOT\grub.cfg"];
pub const MENU: &str = include_str!("../../guest/debian/grub.cfg");
/// The answer file, packed by [`initrd_with`] into the initrd the menu adds.
pub const PRESEED: &str = include_str!("../../guest/debian/preseed.cfg");
pub const PRESEED_INITRD: &str = "preseed.cpio";
/// The step the answer file's late command runs, among the guest's scripts.
pub const LATE: (&str, &str) = (r"guesthouse\debian-late.sh", include_str!("../../guest/debian/late.sh"));
/// The ISO's own words for itself, which say its release.
pub const DISC_INFO: &str = r".disk\info";

/// An initrd holding one file at its root, as the kernel unpacks it: a cpio archive in the "newc"
/// form, uncompressed, ended by its trailer.
pub fn initrd_with(name: &str, contents: &[u8]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut entry = |name: &str, mode: u32, contents: &[u8]| {
        let name_size = name.len() + 1;
        let header = format!(
            "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            1,
            mode,
            0,
            0,
            1,
            0,
            contents.len(),
            0,
            0,
            0,
            0,
            name_size,
            0
        );
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(name.as_bytes());
        archive.push(0);
        // The name, after the 110 bytes of header, and the contents are each padded to four bytes.
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend_from_slice(contents);
        archive.resize(archive.len().next_multiple_of(4), 0);
    };
    entry(name, 0o100644, contents);
    entry("TRAILER!!!", 0, &[]);
    archive
}

/// The release from the ISO's words, `Debian GNU/Linux 13.8.0 "Trixie" - Official amd64 NETINST
/// with firmware 20261115-10:22`: "13".
pub fn release(info: &str) -> Option<String> {
    let version = info.split_whitespace().find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let major = version.split('.').next()?;
    (!major.is_empty() && major.chars().all(|c| c.is_ascii_digit())).then(|| major.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_file_is_one_file_at_the_initrds_root() {
        let archive = initrd_with("preseed.cfg", b"d-i x string y\n");
        assert!(archive.starts_with(b"070701"));
        assert_eq!(archive.len() % 4, 0);
        let text = String::from_utf8_lossy(&archive);
        assert!(text.contains("preseed.cfg\0"));
        assert!(text.contains("d-i x string y\n"));
        assert!(text.contains("TRAILER!!!\0"));
        // The file's size in its header: the seventh field.
        assert_eq!(&archive[6 + 6 * 8..6 + 7 * 8], format!("{:08x}", 15).as_bytes());
    }

    #[test]
    fn the_release_is_the_major_version() {
        let info = "Debian GNU/Linux 13.8.0 \"Trixie\" - Official amd64 NETINST with firmware 20261115-10:22";
        assert_eq!(release(info).as_deref(), Some("13"));
        assert_eq!(release("Debian GNU/Linux"), None);
    }

    #[test]
    fn the_menu_and_answer_file_agree_with_the_host() {
        assert!(MENU.contains("/install.amd/vmlinuz") && MENU.contains(&format!("/{PRESEED_INITRD}")));
        assert!(
            PRESEED.contains("guesthouse/debian-late.sh") && PRESEED.contains("guesthouse-install-finished")
        );
    }
}
