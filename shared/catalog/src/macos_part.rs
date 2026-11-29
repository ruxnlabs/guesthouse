//! The part a macOS guest needs on the Linux host (its QEMU, ROM and kexts), as an archive on
//! files.ruxn.com: its name, address, SHA-256 and size.

/// The part's folder among the fetched parts, and the top folder of its archive.
pub const PART_NAME: &str = "guesthouse-macos-part-3";
pub const ARCHIVE_URL: &str = "https://files.ruxn.com/p/guesthouse/guesthouse-macos-part-3-x86_64.tar.xz";
pub const ARCHIVE_SHA256: &str = "de9513e5e7651fd80dd00feb15fcae7b60e8ad648ce011adc2986a6639a81e09";
/// The archive's size, for how far a download is and for saying it beforehand.
pub const ARCHIVE_BYTES: u64 = 22_570_112;
