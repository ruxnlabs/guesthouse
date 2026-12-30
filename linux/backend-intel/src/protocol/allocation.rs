//! An allocation's private data: re-exports the OS-free `GmmResourceInfo` parser from
//! `guesthouse-surface-data-core` and adds the Linux backend's `AllocationShape` mapping.

use guesthouse_backend::{AllocationShape, MemoryKind, SurfaceShape};
pub use guesthouse_surface_data_core::intel::allocation::{
    Companion, DECODED, LARGEST, LAST_RESOURCE_TYPE, OBJECT_SIZE, OBJECT_SIZE_COMPACT, RESOURCE_2D,
    RESOURCE_BUFFER, Refused, Resource, TRAILER_SIZE, at, gpu_flag, info_flag, tile_mode,
};

/// Smallest buffer marked scanout-eligible, covering indirect display ring slots from 800x600 up
/// while leaving smaller staging and command buffers alone.
const MIN_SCANOUT_BUFFER_BYTES: u64 = 0x18_0000;
const SMALLEST: u64 = 0x1000;
const PAGE: u64 = 0x1000;
/// D3DDDIFMT_UNKNOWN.
const FORMAT_UNKNOWN: u32 = 0;

/// Bit set in [`MemoryKind`] when an allocation requests Xe2+ FlatCCS compression.
pub const COMPRESSED_KIND_BIT: u32 = 1 << 31;
/// Bit set in [`MemoryKind`] when a linear buffer is eligible for KMS display scanout.
pub const SCANOUT_KIND_BIT: u32 = 1 << 30;

/// Linux-backend mapping from a parsed [`Resource`] to [`AllocationShape`].
pub trait ResourceExt {
    fn shape(&self) -> AllocationShape;
    fn shape_on(&self, has_vram: bool) -> AllocationShape;
}

impl ResourceExt for Resource {
    fn shape(&self) -> AllocationShape {
        let exact = if self.size_is_sane() { self.bytes().max(SMALLEST) } else { SMALLEST };
        let cpu_cached_or_sysmem = self.info_flags & (info_flag::CACHEABLE | info_flag::EXISTING_SYS_MEM)
            != 0
            || (self.info_flags & info_flag::GTT_MAP_TYPE_MASK) == info_flag::GTT_MAP_CACHED;
        let render_or_depth =
            self.gpu_flags & (gpu_flag::RENDER_TARGET | gpu_flag::DEPTH | gpu_flag::HIZ | gpu_flag::MCS) != 0;
        let non_lockable = self.info_flags & info_flag::NOT_LOCKABLE != 0;
        let compressed_buffer = self.resource_type == RESOURCE_BUFFER
            && self.compressed()
            && non_lockable
            && !cpu_cached_or_sysmem;
        let compress =
            (!self.linear() && (self.compressed() || (non_lockable && render_or_depth))) || compressed_buffer;
        let scanout = !compress
            && self.linear()
            && !cpu_cached_or_sysmem
            && self.resource_type == RESOURCE_BUFFER
            && self.gpu_flags == gpu_flag::NO_RESTRICTION
            && non_lockable
            && self.size_is_sane()
            && self.bytes() >= MIN_SCANOUT_BUFFER_BYTES;
        let mut kind_bits = self.usage & !(COMPRESSED_KIND_BIT | SCANOUT_KIND_BIT);
        if compress {
            kind_bits |= COMPRESSED_KIND_BIT;
        } else if scanout {
            kind_bits |= SCANOUT_KIND_BIT;
        }
        let cpu_in_video = self.bytes() != 0 && self.size_is_sane() && !compress && !cpu_cached_or_sysmem;
        AllocationShape {
            size: exact.next_multiple_of(PAGE),
            exact_size: exact,
            surface: surface_of(self),
            gpu_cached: false,
            kind: MemoryKind(kind_bits),
            cpu_in_video,
        }
    }

    fn shape_on(&self, has_vram: bool) -> AllocationShape {
        let mut shape = self.shape();
        shape.cpu_in_video &= has_vram;
        shape
    }
}

fn surface_of(res: &Resource) -> Option<SurfaceShape> {
    if res.resource_type != RESOURCE_2D {
        return None;
    }
    let (width, pitch) = (u32::try_from(res.width).ok()?, u32::try_from(res.pitch).ok()?);
    if width == 0 || res.height == 0 || pitch == 0 {
        return None;
    }
    Some(SurfaceShape {
        width,
        height: res.height,
        format: FORMAT_UNKNOWN,
        pitch,
        tiling: (!res.linear()).then_some(res.tile_mode),
        refresh: (0, 0),
        samples: (1, 0),
        colour: res.format,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::bytes::{put_dword, put_qword};

    pub fn render_target() -> Vec<u8> {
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

    pub fn render_target_with_info(info_flags: u64) -> Vec<u8> {
        let mut data = render_target();
        put_qword(&mut data, at::INFO_FLAGS, info_flags);
        data
    }

    #[test]
    fn its_shape_is_its_size_and_rows() {
        let shape = Resource::parse(&render_target()).unwrap().shape();
        assert_eq!((shape.size, shape.exact_size, shape.kind), (0x1_0000, 0x1_0000, MemoryKind(0x55)));
        let surface = shape.surface.unwrap();
        assert_eq!((surface.width, surface.height, surface.pitch, surface.tiling), (256, 64, 1024, None));
        assert_eq!((surface.format, surface.colour), (FORMAT_UNKNOWN, 0x2B));
    }

    #[test]
    fn a_tiled_surface_keeps_its_tile_mode() {
        let mut data = render_target();
        put_qword(&mut data, at::INFO_FLAGS, info_flag::TILE_4);
        put_dword(&mut data, at::TILE_MODE, 9);
        let surface = Resource::parse(&data).unwrap().shape().surface.unwrap();
        assert_eq!(surface.tiling, Some(9));
    }

    #[test]
    fn non_lockable_tiled_render_or_depth_marks_compressed_kind_bit() {
        let mut data = render_target();
        put_qword(&mut data, at::INFO_FLAGS, info_flag::NOT_LOCKABLE | info_flag::TILE_4);
        put_qword(&mut data, at::GPU_FLAGS, gpu_flag::RENDER_TARGET);
        let shape = Resource::parse(&data).unwrap().shape();
        assert_ne!(shape.kind.0 & COMPRESSED_KIND_BIT, 0);
        assert!(!shape.cpu_in_video);
    }

    #[test]
    fn cacheable_and_existing_sysmem_move_to_guest_pages_and_igpu_never_stays_in_vram() {
        const GTT_MAP_WC: u64 = 1 << 8;
        let resource = Resource::parse(&render_target_with_info(info_flag::LINEAR | GTT_MAP_WC)).unwrap();
        assert!(resource.shape().cpu_in_video);
        assert!(!resource.shape_on(false).cpu_in_video);
        let cached =
            Resource::parse(&render_target_with_info(info_flag::LINEAR | info_flag::CACHEABLE)).unwrap();
        assert!(!cached.shape().cpu_in_video);
    }

    #[test]
    fn large_non_lockable_linear_buffers_mark_scanout_kind_bit() {
        let mut data = vec![0u8; OBJECT_SIZE];
        put_dword(&mut data, at::SURFACE, RESOURCE_BUFFER);
        put_qword(&mut data, at::GPU_FLAGS, gpu_flag::NO_RESTRICTION);
        put_qword(&mut data, at::INFO_FLAGS, info_flag::LINEAR | info_flag::NOT_LOCKABLE | (1 << 8));
        put_qword(&mut data, at::SIZE, 0x7E_9000);
        put_dword(&mut data, at::USAGE, 0x4E);
        let kind = Resource::parse(&data).unwrap().shape().kind.0;
        assert_ne!(kind & SCANOUT_KIND_BIT, 0);
        assert_eq!(kind & COMPRESSED_KIND_BIT, 0);
    }
}
