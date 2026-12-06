//! What a GRUB image (`grubx64.efi`) carries, read from its bytes: the prefix built into it, where it
//! looks for its grub.cfg, and the modules built into it. A distribution's signed image (Ubuntu's,
//! Debian's, Fedora's) has every module it needs inside and a prefix on its own partition
//! (`/EFI/ubuntu`), so a copy of it starts from Guesthouse's disk and reads a grub.cfg there. One
//! grub-install made for the PC loads most modules from the system's partition, which a copy can't
//! reach.
//!
//! The image's modules follow a `grub_module_info64` header (magic "mimg", then the offset and size
//! of what follows): objects of a type and a size each, the type 0 an ELF module (its name in its
//! `.modname` section) and 3 the prefix.

const MAGIC: &[u8; 4] = b"mimg";
const MODULE: u32 = 0;
const PREFIX: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrubImage {
    pub prefix: Option<String>,
    pub modules: Vec<String>,
}

impl GrubImage {
    /// The modules of these that it hasn't built in.
    pub fn missing<'a>(&self, needed: &[&'a str]) -> Vec<&'a str> {
        needed.iter().filter(|name| !self.modules.iter().any(|module| module == *name)).copied().collect()
    }

    /// Whether its prefix is a folder on the partition it starts from, with no device named, so a
    /// copy of it on another partition looks there.
    pub fn prefix_on_its_partition(&self) -> bool {
        self.prefix.as_deref().is_some_and(|prefix| prefix.starts_with('/'))
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// A NUL-ended string at the start of `bytes`.
fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// What the GRUB image in `bytes` carries, or none if it has no module list.
pub fn read(bytes: &[u8]) -> Option<GrubImage> {
    let mut at = 0;
    while let Some(found) = bytes[at..].windows(4).position(|window| window == MAGIC) {
        let start = at + found;
        if let Some(image) = objects(bytes, start) {
            return Some(image);
        }
        at = start + 4;
    }
    None
}

fn objects(bytes: &[u8], start: usize) -> Option<GrubImage> {
    let offset = usize::try_from(u64_at(bytes, start + 8)?).ok()?;
    let size = usize::try_from(u64_at(bytes, start + 16)?).ok()?;
    let end = start.checked_add(size)?;
    if offset < 24 || offset > size || end > bytes.len() {
        return None;
    }
    let mut image = GrubImage::default();
    let mut at = start + offset;
    while at + 8 <= end {
        let kind = u32_at(bytes, at)?;
        let length = u32_at(bytes, at + 4)? as usize;
        if length < 8 || at + length > end {
            return None;
        }
        let data = &bytes[at + 8..at + length];
        match kind {
            MODULE => image.modules.extend(module_name(data)),
            PREFIX => image.prefix = Some(c_string(data)),
            _ => {}
        }
        at += length;
    }
    Some(image)
}

/// An ELF module's name, from its `.modname` section.
fn module_name(elf: &[u8]) -> Option<String> {
    if elf.get(..4)? != b"\x7fELF" {
        return None;
    }
    let table = usize::try_from(u64_at(elf, 0x28)?).ok()?;
    let entry = u16_at(elf, 0x3A)? as usize;
    let count = u16_at(elf, 0x3C)? as usize;
    let names = u16_at(elf, 0x3E)? as usize;
    let section = |index: usize| -> Option<(u32, usize, usize)> {
        let header = table.checked_add(index.checked_mul(entry)?)?;
        let name = u32_at(elf, header)?;
        let offset = usize::try_from(u64_at(elf, header + 0x18)?).ok()?;
        let size = usize::try_from(u64_at(elf, header + 0x20)?).ok()?;
        Some((name, offset, size))
    };
    let (_, names_at, names_size) = section(names)?;
    let strings = elf.get(names_at..names_at.checked_add(names_size)?)?;
    (0..count).find_map(|index| {
        let (name, offset, size) = section(index)?;
        if c_string(strings.get(name as usize..)?) != ".modname" {
            return None;
        }
        Some(c_string(elf.get(offset..offset.checked_add(size)?)?))
    })
}

/// A made-up image with these modules and prefix, laid out as grub-mkimage lays one out, for tests.
#[cfg(test)]
pub fn made_up(modules: &[&str], prefix: Option<&str>) -> Vec<u8> {
    fn elf(name: &str) -> Vec<u8> {
        // An ELF header, then the section names, the module's name, and three section headers:
        // none, the names (.shstrtab), the module's name (.modname).
        let strings = b"\0.shstrtab\0.modname\0".to_vec();
        let mut modname = name.as_bytes().to_vec();
        modname.push(0);
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        let strings_at = bytes.len();
        bytes.extend(&strings);
        let modname_at = bytes.len();
        bytes.extend(&modname);
        let table = bytes.len();
        bytes[0x28..0x30].copy_from_slice(&(table as u64).to_le_bytes());
        bytes[0x3A..0x3C].copy_from_slice(&64u16.to_le_bytes());
        bytes[0x3C..0x3E].copy_from_slice(&3u16.to_le_bytes());
        bytes[0x3E..0x40].copy_from_slice(&1u16.to_le_bytes());
        for (name, offset, size) in
            [(0u32, 0usize, 0usize), (1, strings_at, strings.len()), (11, modname_at, modname.len())]
        {
            let mut header = vec![0u8; 64];
            header[..4].copy_from_slice(&name.to_le_bytes());
            header[0x18..0x20].copy_from_slice(&(offset as u64).to_le_bytes());
            header[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
            bytes.extend(header);
        }
        bytes
    }
    let mut objects = Vec::new();
    let mut object = |kind: u32, data: Vec<u8>| {
        objects.extend(kind.to_le_bytes());
        objects.extend(((data.len() + 8) as u32).to_le_bytes());
        objects.extend(data);
    };
    for module in modules {
        object(MODULE, elf(module));
    }
    if let Some(prefix) = prefix {
        let mut text = prefix.as_bytes().to_vec();
        text.push(0);
        object(PREFIX, text);
    }
    // Some of the image's code before the list, with a stray "mimg" in it.
    let mut bytes = b"MZ...mimg...code".to_vec();
    bytes.extend(MAGIC);
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(24u64.to_le_bytes());
    bytes.extend(((24 + objects.len()) as u64).to_le_bytes());
    bytes.extend(objects);
    bytes
}
