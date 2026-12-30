//! What is in a folder, as Windows lists it. The reading of that is here, so it is tested on any system, and
//! [`place_dir`](super::place_dir) asks Windows for it.

use std::io;

/// What a name in a folder stands for, a link being one whatever is behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    /// A symbolic link, a junction, a mount point, or anything else that Windows reads on elsewhere.
    Link,
    /// Nothing that is on a disk.
    Special,
}

/// A name in a folder. What it stands for can be another thing by the time it is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// `None` if it is no Unicode, which Windows doesn't mind.
    pub name: Option<String>,
    pub kind: Kind,
}

/// Where each part of a `FILE_FULL_DIR_INFO` is.
pub mod part {
    pub const NEXT: usize = 0;
    pub const ATTRIBUTES: usize = 56;
    pub const NAME_LENGTH: usize = 60;
    pub const NAME: usize = 68;
}

/// The two of Windows' attributes that say what something is.
pub const IS_FOLDER: u32 = 0x10;
pub const IS_LINK: u32 = 0x400;

/// Adds what a piece of a listing holds to `found`, without the folder itself and the one above it, until
/// `most` are there.
pub fn read_listing(piece: &[u8], most: usize, found: &mut Vec<Listed>) -> io::Result<()> {
    let broken = || io::Error::other("Windows gave a list that can't be read");
    let mut rest = piece;
    while found.len() < most {
        let number = |at: usize| {
            let bytes = rest.get(at..at + size_of::<u32>())?;
            Some(u32::from_ne_bytes(bytes.try_into().ok()?))
        };
        let next = number(part::NEXT).ok_or_else(broken)? as usize;
        let attributes = number(part::ATTRIBUTES).ok_or_else(broken)?;
        let length = number(part::NAME_LENGTH).ok_or_else(broken)? as usize;
        if !length.is_multiple_of(2) {
            return Err(broken());
        }
        let record_end = part::NAME.checked_add(length).ok_or_else(broken)?;
        let name = rest.get(part::NAME..record_end).ok_or_else(broken)?;
        let (pairs, trailing) = name.as_chunks::<2>();
        if !trailing.is_empty() {
            return Err(broken());
        }
        let units: Vec<u16> = pairs.iter().copied().map(u16::from_ne_bytes).collect();
        let name = String::from_utf16(&units).ok();
        if !matches!(name.as_deref(), Some("." | "..")) {
            let kind = match attributes {
                link if link & IS_LINK != 0 => Kind::Link,
                folder if folder & IS_FOLDER != 0 => Kind::Folder,
                _ => Kind::File,
            };
            found.push(Listed { name, kind });
        }
        if next == 0 {
            break;
        }
        if next < record_end || !next.is_multiple_of(8) {
            return Err(broken());
        }
        rest = rest.get(next..).ok_or_else(broken)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Windows writes it, each entry at a multiple of eight bytes.
    fn piece(entries: &[(&[u16], u32)]) -> Vec<u8> {
        let mut piece = Vec::new();
        for (number, (name, attributes)) in entries.iter().enumerate() {
            let mut entry = vec![0; part::NAME];
            entry.extend(name.iter().flat_map(|unit| unit.to_ne_bytes()));
            let length = (name.len() * 2) as u32;
            if number + 1 < entries.len() {
                entry.resize(entry.len().next_multiple_of(8), 0);
                let next = entry.len() as u32;
                entry[part::NEXT..][..4].copy_from_slice(&next.to_ne_bytes());
            }
            entry[part::ATTRIBUTES..][..4].copy_from_slice(&attributes.to_ne_bytes());
            entry[part::NAME_LENGTH..][..4].copy_from_slice(&length.to_ne_bytes());
            piece.extend(entry);
        }
        piece
    }

    fn units(name: &str) -> Vec<u16> {
        name.encode_utf16().collect()
    }

    #[test]
    fn a_listing_is_read_with_what_each_name_stands_for() {
        let names = [".", "..", "é b.txt", "folder", "junction", "x"].map(units);
        let attributes = [IS_FOLDER, IS_FOLDER, 0x20, IS_FOLDER | 1, IS_FOLDER | IS_LINK, 0x20 | IS_LINK];
        let mut entries: Vec<_> = names.iter().map(|name| &name[..]).zip(attributes).collect();
        // Half of a pair.
        entries.push((&[0xD800], 0x80));
        let piece = piece(&entries);
        let mut found = Vec::new();
        read_listing(&piece, usize::MAX, &mut found).unwrap();
        let named = |name: &str, kind| Listed { name: Some(name.to_owned()), kind };
        let whole = [
            named("é b.txt", Kind::File),
            named("folder", Kind::Folder),
            named("junction", Kind::Link),
            named("x", Kind::Link),
            Listed { name: None, kind: Kind::File },
        ];
        assert_eq!(found, whole);
        let mut some = Vec::new();
        read_listing(&piece, 2, &mut some).unwrap();
        assert_eq!(some, whole[..2]);
    }

    #[test]
    fn a_listing_that_leads_out_of_its_piece_is_an_error() {
        let whole = piece(&[(&units("a"), 0), (&units("b"), 0)]);
        assert!(read_listing(&whole, 9, &mut Vec::new()).is_ok());
        assert!(read_listing(&whole[..whole.len() - 1], 9, &mut Vec::new()).is_err());
        for (at, number) in [(part::NEXT, u32::MAX), (part::NAME_LENGTH, u32::MAX)] {
            let mut broken = whole.clone();
            broken[at..][..4].copy_from_slice(&number.to_ne_bytes());
            assert!(read_listing(&broken, 9, &mut Vec::new()).is_err());
        }
        assert!(read_listing(&[], 9, &mut Vec::new()).is_err());

        // Odd UTF-16 byte length is rejected rather than silently truncated.
        let mut odd = piece(&[(&units("ab"), 0)]);
        odd[part::NAME_LENGTH..][..4].copy_from_slice(&3u32.to_ne_bytes());
        assert!(read_listing(&odd, 9, &mut Vec::new()).is_err());

        // NextEntryOffset smaller than the current record's end (overlapping records) is rejected.
        let mut overlap = piece(&[(&units("longname"), 0), (&units("b"), 0)]);
        overlap[part::NEXT..][..4].copy_from_slice(&((part::NAME + 4) as u32).to_ne_bytes());
        assert!(read_listing(&overlap, 9, &mut Vec::new()).is_err());

        // Unaligned NextEntryOffset (not a multiple of 8) is rejected.
        let mut unaligned = piece(&[(&units("a"), 0), (&units("b"), 0)]);
        unaligned[part::NEXT..][..4].copy_from_slice(&((part::NAME + 6) as u32).to_ne_bytes());
        assert!(read_listing(&unaligned, 9, &mut Vec::new()).is_err());
    }
}
