//! An allocation's private data: gmmlib's `GmmResourceInfo` (OS-free subset).

use super::bytes::{dword, qword};
use crate::{REFRESH_NOT_SPECIFIED, Surface};

/// The resource object's size.
pub const OBJECT_SIZE: usize = 0x930;
/// Compact resource object size used by Intel driver 32.0.101.8724 (same field offsets).
pub const OBJECT_SIZE_COMPACT: usize = 0x8F0;
/// The trailer that follows it for a resource with a companion.
pub const TRAILER_SIZE: usize = 0x28;
/// The highest GMM_RESOURCE_TYPE taken.
pub const LAST_RESOURCE_TYPE: u32 = 0x22;
/// GMM_RESOURCE_TYPE's RESOURCE_2D.
pub const RESOURCE_2D: u32 = 2;
/// GMM_RESOURCE_TYPE's RESOURCE_BUFFER.
pub const RESOURCE_BUFFER: u32 = 6;
/// The largest size taken as meant: 1 TiB.
pub const LARGEST: u64 = 1u64 << 40;

/// Where the object's fields are.
pub mod at {
    pub const CLIENT_TYPE: usize = 0x008;
    pub const SURFACE: usize = 0x010;
    pub const FORMAT: usize = 0x014;
    pub const BITS_PER_PIXEL: usize = 0x018;
    pub const GPU_FLAGS: usize = 0x01C;
    pub const INFO_FLAGS: usize = 0x024;
    pub const WA_FLAGS: usize = 0x02C;
    pub const BASE_WIDTH: usize = 0x030;
    pub const BASE_HEIGHT: usize = 0x038;
    pub const ARRAY_SIZE: usize = 0x044;
    pub const USAGE: usize = 0x04C;
    pub const PITCH: usize = 0x108;
    pub const SIZE: usize = 0x118;
    pub const CC_SIZE: usize = 0x120;
    pub const UNPADDED_SIZE: usize = 0x128;
    pub const SIZE_REPORTED: usize = 0x130;
    pub const TILE_MODE: usize = 0x1C8;
    pub const CCS_MODE_ALIGN: usize = 0x1CC;
    pub const BUILD_STAMP: usize = 0x8B0;
}

mod trailer {
    pub const MARKER: usize = 0x00;
    pub const VERSION: usize = 0x04;
    pub const COMPANION_SIZE: usize = 0x08;
    pub const COMPANION_OFFSET: usize = 0x10;
    pub const FURTHER_OFFSET: usize = 0x18;
    pub const ALIGNMENT: usize = 0x20;
    pub const VALUE: usize = 0x24;
}

const MARKER: [u8; 4] = *b"LCTS";
const TRAILER_VERSION: u32 = 1;

/// Flags.Gpu bits.
pub mod gpu_flag {
    pub const CCS: u64 = 1 << 1;
    pub const DEPTH: u64 = 1 << 6;
    pub const HIZ: u64 = 1 << 10;
    pub const MCS: u64 = 1 << 15;
    pub const NO_RESTRICTION: u64 = 1 << 18;
    pub const RENDER_TARGET: u64 = 1 << 23;
    pub const UNIFIED_AUX_SURFACE: u64 = 1 << 37;
}

/// Flags.Info bits (gmmlib's `GMM_RESOURCE_FLAG.Info`).
pub mod info_flag {
    pub const CACHEABLE: u64 = 1 << 2;
    pub const EXISTING_SYS_MEM: u64 = 1 << 5;
    pub const GTT_MAP_TYPE_MASK: u64 = 0x1F << 8;
    pub const GTT_MAP_CACHED: u64 = 4 << 8;
    pub const LINEAR: u64 = 1 << 19;
    pub const MEDIA_COMPRESSED: u64 = 1 << 20;
    pub const NOT_LOCKABLE: u64 = 1 << 24;
    pub const RENDER_COMPRESSED: u64 = 1 << 30;
    pub const TILE_4: u64 = 1 << 35;
    pub const TILE_64: u64 = 1 << 36;
}

/// Some of gmmlib's tile modes.
pub mod tile_mode {
    pub const LEGACY_TILE_X: u32 = 1;
    pub const TILE4: u32 = 3 + 14 * 5;
    pub const TILE_64_2D_32BPE: u32 = TILE4 + 1 + 5 + 2;
}

/// The ranges [`Resource::parse`] reads, so a log line can list what else the object holds.
pub const DECODED: [(usize, usize); 11] = [
    (0, 8),
    (at::CLIENT_TYPE, at::CLIENT_TYPE + 4),
    (at::SURFACE, at::BASE_HEIGHT + 4),
    (at::ARRAY_SIZE, at::ARRAY_SIZE + 4),
    (at::USAGE, at::USAGE + 4),
    (at::PITCH, at::PITCH + 8),
    (at::SIZE, at::SIZE_REPORTED + 8),
    (at::TILE_MODE, at::CCS_MODE_ALIGN + 4),
    (at::BUILD_STAMP, at::BUILD_STAMP + 4),
    (0x7A8, at::BUILD_STAMP),
    (OBJECT_SIZE, OBJECT_SIZE + TRAILER_SIZE),
];

/// Why the data is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// The second resource in the same memory, from the trailer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Companion {
    pub marker: [u8; 4],
    pub size: u64,
    pub offset: u64,
    pub further_offset: u64,
    pub alignment: u32,
    pub value: u32,
}

/// What an allocation's data says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Resource {
    pub client_type: u32,
    pub resource_type: u32,
    pub format: u32,
    pub bits_per_pixel: u32,
    pub gpu_flags: u64,
    pub info_flags: u64,
    pub wa_flags: u32,
    pub width: u64,
    pub height: u32,
    pub array_size: u32,
    pub usage: u32,
    pub pitch: u64,
    pub size: u64,
    pub cc_size: u64,
    pub unpadded_size: u64,
    pub size_reported: u64,
    pub tile_mode: u32,
    pub ccs_mode_align: u32,
    pub build_stamp: u32,
    pub companion: Option<Companion>,
}

impl Resource {
    /// Reads and checks the data. Empty data is accepted as default.
    pub fn parse(data: &[u8]) -> Result<Self, Refused> {
        if data.is_empty() {
            return Ok(Self::default());
        }
        let base_size = match data.len() {
            OBJECT_SIZE => OBJECT_SIZE,
            n if n == OBJECT_SIZE + TRAILER_SIZE => OBJECT_SIZE,
            OBJECT_SIZE_COMPACT => OBJECT_SIZE_COMPACT,
            n if n == OBJECT_SIZE_COMPACT + TRAILER_SIZE => OBJECT_SIZE_COMPACT,
            _ => return Err(Refused("its size is neither the resource object's nor that and a trailer")),
        };
        let field = |at| dword(data, at).unwrap_or(0);
        let wide = |at| qword(data, at).unwrap_or(0);
        let resource = Self {
            client_type: field(at::CLIENT_TYPE),
            resource_type: field(at::SURFACE),
            format: field(at::FORMAT),
            bits_per_pixel: field(at::BITS_PER_PIXEL),
            gpu_flags: wide(at::GPU_FLAGS),
            info_flags: wide(at::INFO_FLAGS),
            wa_flags: field(at::WA_FLAGS),
            width: wide(at::BASE_WIDTH),
            height: field(at::BASE_HEIGHT),
            array_size: field(at::ARRAY_SIZE),
            usage: field(at::USAGE),
            pitch: wide(at::PITCH),
            size: wide(at::SIZE),
            cc_size: wide(at::CC_SIZE),
            unpadded_size: wide(at::UNPADDED_SIZE),
            size_reported: wide(at::SIZE_REPORTED),
            tile_mode: field(at::TILE_MODE),
            ccs_mode_align: field(at::CCS_MODE_ALIGN),
            build_stamp: if at::BUILD_STAMP + 4 <= base_size { field(at::BUILD_STAMP) } else { 0 },
            companion: None,
        };
        if resource.resource_type > LAST_RESOURCE_TYPE {
            return Err(Refused("its resource type is past the last taken"));
        }
        let tail = &data[base_size..];
        if tail.is_empty() {
            return Ok(resource);
        }
        let marker: [u8; 4] = tail[trailer::MARKER..trailer::MARKER + 4].try_into().expect("four bytes");
        let swapped = [MARKER[3], MARKER[2], MARKER[1], MARKER[0]];
        if (marker != MARKER && marker != swapped) || dword(tail, trailer::VERSION) != Some(TRAILER_VERSION) {
            return Err(Refused("its trailer has no marker or isn't the version known"));
        }
        let companion = Companion {
            marker,
            size: qword(tail, trailer::COMPANION_SIZE).unwrap_or(0),
            offset: qword(tail, trailer::COMPANION_OFFSET).unwrap_or(0),
            further_offset: qword(tail, trailer::FURTHER_OFFSET).unwrap_or(0),
            alignment: dword(tail, trailer::ALIGNMENT).unwrap_or(0),
            value: dword(tail, trailer::VALUE).unwrap_or(0),
        };
        Ok(Self { companion: Some(companion), ..resource })
    }

    pub fn compressed(&self) -> bool {
        self.info_flags & (info_flag::RENDER_COMPRESSED | info_flag::MEDIA_COMPRESSED) != 0
            || self.gpu_flags & (gpu_flag::CCS | gpu_flag::UNIFIED_AUX_SURFACE) != 0
    }

    pub fn linear(&self) -> bool {
        self.info_flags & info_flag::LINEAR != 0
    }

    pub fn bytes(&self) -> u64 {
        let own = if self.size != 0 { self.size } else { self.size_reported };
        let companion = self.companion.map_or(0, |companion| companion.offset.saturating_add(companion.size));
        own.max(companion)
    }

    pub fn size_is_sane(&self) -> bool {
        self.bytes() <= LARGEST
    }
}

/// Returns a [`Surface`] if `private` parses as a valid non-empty Intel `RESOURCE_2D`.
pub fn described(private: &[u8]) -> Option<Surface> {
    let resource = Resource::parse(private).ok()?;
    if resource.resource_type != RESOURCE_2D {
        return None;
    }
    let width = u32::try_from(resource.width).ok()?;
    let _pitch = u32::try_from(resource.pitch).ok()?;
    if width == 0 || resource.height == 0 || _pitch == 0 {
        return None;
    }
    let format = match resource.format {
        0x17 | 0x2B | 0x2D => 21,
        0x18 | 0x2C | 0x2E => 22,
        _ => 0,
    };
    Some(Surface {
        width,
        height: resource.height,
        format,
        samples: (1, 0),
        refresh: (REFRESH_NOT_SPECIFIED, REFRESH_NOT_SPECIFIED),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel::bytes::{put_dword, put_qword};

    fn render_target() -> Vec<u8> {
        let mut data = vec![0u8; OBJECT_SIZE];
        put_qword(&mut data, 0, 0x7FF8_1234_5678);
        put_dword(&mut data, at::SURFACE, RESOURCE_2D);
        put_dword(&mut data, at::FORMAT, 0x2B);
        put_dword(&mut data, at::BITS_PER_PIXEL, 32);
        put_qword(&mut data, at::GPU_FLAGS, gpu_flag::RENDER_TARGET);
        put_qword(&mut data, at::INFO_FLAGS, info_flag::LINEAR);
        put_qword(&mut data, at::BASE_WIDTH, 256);
        put_dword(&mut data, at::BASE_HEIGHT, 64);
        put_dword(&mut data, at::USAGE, 0x55);
        put_qword(&mut data, at::PITCH, 1024);
        put_qword(&mut data, at::SIZE, 0x1_0000);
        put_dword(&mut data, at::BUILD_STAMP, 0x000F_0001);
        data
    }

    #[test]
    fn a_render_target_is_read_and_described() {
        let data = render_target();
        let resource = Resource::parse(&data).unwrap();
        assert_eq!((resource.resource_type, resource.format, resource.bits_per_pixel), (2, 0x2B, 32));
        assert_eq!((resource.width, resource.height, resource.pitch), (256, 64, 1024));
        assert_eq!(resource.bytes(), 0x1_0000);
        assert!(resource.linear() && !resource.compressed() && resource.size_is_sane());
        let surface = described(&data).unwrap();
        assert_eq!((surface.width, surface.height, surface.format), (256, 64, 21));
        assert_eq!(surface.refresh, (REFRESH_NOT_SPECIFIED, REFRESH_NOT_SPECIFIED));
        let mut xrgb = data;
        put_dword(&mut xrgb, at::FORMAT, 0x2C);
        assert_eq!(described(&xrgb).unwrap().format, 22);
    }

    #[test]
    fn empty_buffer_and_bad_sizes_behave_safely() {
        assert_eq!(Resource::parse(&[]), Ok(Resource::default()));
        assert_eq!(described(&[]), None);
        assert!(Resource::parse(&[0; 16]).is_err());
        let mut buf = render_target();
        put_dword(&mut buf, at::SURFACE, RESOURCE_BUFFER);
        assert_eq!(described(&buf), None);
        let mut bad_type = render_target();
        put_dword(&mut bad_type, at::SURFACE, LAST_RESOURCE_TYPE + 1);
        assert!(Resource::parse(&bad_type).is_err());
    }

    #[test]
    fn compact_object_size_is_parsed_and_described() {
        let mut data = render_target();
        data.truncate(OBJECT_SIZE_COMPACT);
        let resource = Resource::parse(&data).unwrap();
        assert_eq!((resource.width, resource.height, resource.pitch), (256, 64, 1024));
        assert_eq!(resource.bytes(), 0x1_0000);
        let surface = described(&data).unwrap();
        assert_eq!((surface.width, surface.height), (256, 64));
    }
}
