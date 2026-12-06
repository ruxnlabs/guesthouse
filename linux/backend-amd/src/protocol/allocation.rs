//! An allocation's private data: the header, a surface descriptor per surface, and an optional
//! second information block after them.
//!
//! The guest's user-mode driver computes all of it, and the kernel driver only checks it, so the
//! check here refuses what the kernel would refuse and the data goes back to the guest unchanged.
//! Nothing in a guest-built buffer is written back: the kernel fills in descriptors only for the
//! standard surfaces it makes itself, which the core answers on its own.

use super::bytes::{dword, index_xor_sum, qword};
use super::tiling::Layout;
use guesthouse_backend::{AllocationShape, MemoryKind, SurfaceShape};

/// The size of one surface descriptor, VCAM_SURFACE_DESC in AMD's open interop header.
pub const SURFACE_SIZE: usize = 0x120;
/// The size of the second information block.
pub const SECOND_BLOCK_SIZE: usize = 0x114;
/// The largest buffer the kernel takes, 128 KiB.
pub const MAX_SIZE: usize = 0x20000;

/// The RDNA1 and RDNA2 driver puts a wrapper of this size before the header. Its first dword is the
/// size of what follows, which the header gives again as its own [`CLAIMED_SIZE`]. Seen in the
/// private data driver 32.0.21045 sends; the RDNA3 driver's header starts the buffer.
const WRAPPER_SIZE: usize = 0x40;
const WRAPPED_SIZE: usize = 0x00;

// The header.
/// The guest's own count of the buffer's bytes.
const CLAIMED_SIZE: usize = 0x00;
const FLAGS: usize = 0x04;
/// Set: the size is the 64-bit [`SIZE_64`]. Clear: the 32-bit [`SIZE_32`].
const FLAG_64_BIT_SIZE: u32 = 1 << 0;
/// A buffer descriptor's own size field, which must be [`BUFFER_DESCRIPTOR_SIZE`].
const BUFFER_DESCRIPTOR: usize = 0x08;
const BUFFER_DESCRIPTOR_SIZE: u32 = 0x80;
/// A client handle, which a guest allocation must leave zero.
const CLIENT_HANDLE: usize = 0x0C;
const VM_FLAGS: usize = 0x10;
/// Three ways of asking for special placement, of which at most one may be set.
const VM_PLACEMENT_REQUESTS: u32 = 0b111 << 18;
const SIZE_32: usize = 0x14;
const ALIGNMENT: usize = 0x18;
const HINTS: usize = 0x1C;
/// The hints must be below this.
const HINTS_LIMIT: u32 = 0x40000;
/// The low bits of the hints count the heap type bytes that follow.
const HEAP_COUNT_MASK: u32 = 0b111;
const HEAP_TYPES: usize = 0x20;
// The kernel maps a heap type to a memory segment: type 1 to segment 0, or 5 when the host
// aperture stands in; 2 to 1; 3, 4, 5, 7 and 8 to 2; 9 to 4; 0 and 6 to none. Only segment 0 is
// named, the CPU-visible local video memory, so type 1 is the only one that says where memory
// goes. The other segments aren't named local, aperture or cacheable, and until they are, no heap
// type picks a memory domain here.
/// Each heap type is a number below this.
const HEAP_TYPE_LIMIT: u8 = 0xA;
/// The heap types the guest's driver asks for in turn, by what each holds. Their order is the one
/// of the GPU heaps in AMD's open PAL, one up, and fits what the driver asks for: [2, 1, 3] for a
/// surface, [3, 3] for an upload buffer, [4, 3] for a readback buffer (seen in GravityMark). The
/// first three the CPU reaches write-combined on a PC, through the BAR or uncached system memory;
/// only the cacheable system memory is read back by the CPU at its own speed.
const HEAP_LOCAL_VIDEO: u8 = 1;
const HEAP_INVISIBLE_VIDEO: u8 = 2;
const HEAP_WRITE_COMBINED_SYSTEM: u8 = 3;
const SIZE_64: usize = 0x68;
const SURFACE_COUNT: usize = 0x88;
/// The guest's [`index_xor_sum`] over the claimed size. Zero means the guest sent none.
const CHECKSUM: usize = 0x8C;
/// Where the second information block starts. Zero means there is none.
const SECOND_BLOCK_OFFSET: usize = 0xB0;
const FIRST_SURFACE: usize = 0xC4;

// A surface descriptor, by offset from its start.
const SURFACE_OWN_SIZE: usize = 0x00;
const SURFACE_FLAGS: usize = 0x04;
/// The guest says this surface needs no check of its shape.
const SURFACE_SKIP_SHAPE_CHECK: u32 = 1 << 15;
/// The swizzle mode the guest laid the surface out with: the hardware's SW_MODE on GFX9 to GFX11,
/// Addr3SwizzleMode on GFX12. See [`super::tiling`].
const SURFACE_SWIZZLE_MODE: usize = 0x08;
/// 0 to 3. 1, 2 and 3 are 1D, 2D and 3D.
const SURFACE_DIMENSIONS: usize = 0x0C;
const MAX_DIMENSIONS: u32 = 3;
/// The guest's own format number. Nothing converts it to a byte size anywhere that was read, so
/// the host side takes it as an opaque number.
const SURFACE_FORMAT: usize = 0x10;
const SURFACE_WIDTH: usize = 0x14;
const SURFACE_HEIGHT: usize = 0x18;
/// The pitch's unit isn't known: the kernel fills it from the address library's own first output.
/// It must be nonzero unless the shape check is skipped.
const SURFACE_PITCH: usize = 0x1C;
/// The tile swizzle the guest's driver picked for a surface in an XOR mode. See
/// [`super::tiling::Layout`]. It fits a byte; anything larger is taken as none.
const SURFACE_TILE_SWIZZLE: usize = 0x3C;

/// The second block's own size field.
const SECOND_BLOCK_OWN_SIZE: usize = 0x00;

const PAGE: u64 = 0x1000;
const DEFAULT_SIZE: u64 = PAGE;

/// Why the kernel driver would refuse this private data, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// One surface, as its descriptor says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    pub flags: u32,
    pub swizzle_mode: u32,
    pub tile_swizzle: u8,
    pub dimensions: u32,
    /// The guest driver's own pixel format number.
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
}

/// What a valid buffer asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    pub size: u64,
    pub alignment: u32,
    pub heap_types: Vec<u8>,
    pub surfaces: Vec<Surface>,
    pub has_second_block: bool,
}

/// The least the buffer must hold for this many surfaces. With neither surfaces nor a second block
/// there is still room for one surface.
fn least_size(surfaces: usize, second_block: bool) -> Option<usize> {
    let room = if surfaces == 0 && !second_block { 1 } else { surfaces };
    let surfaces = room.checked_mul(SURFACE_SIZE)?;
    FIRST_SURFACE.checked_add(surfaces)?.checked_add(if second_block { SECOND_BLOCK_SIZE } else { 0 })
}

fn surface_at(data: &[u8], index: usize) -> Result<Surface, Refused> {
    let start = FIRST_SURFACE + index * SURFACE_SIZE;
    let field = |offset: usize| dword(data, start + offset).ok_or(Refused("a surface runs past the end"));
    let surface = Surface {
        flags: field(SURFACE_FLAGS)?,
        swizzle_mode: field(SURFACE_SWIZZLE_MODE)?,
        tile_swizzle: u8::try_from(field(SURFACE_TILE_SWIZZLE)?).unwrap_or(0),
        dimensions: field(SURFACE_DIMENSIONS)?,
        format: field(SURFACE_FORMAT)?,
        width: field(SURFACE_WIDTH)?,
        height: field(SURFACE_HEIGHT)?,
        pitch: field(SURFACE_PITCH)?,
    };
    if index == 0 && field(SURFACE_OWN_SIZE)? != SURFACE_SIZE as u32 {
        return Err(Refused("the first surface descriptor has the wrong size"));
    }
    if surface.flags & SURFACE_SKIP_SHAPE_CHECK == 0 {
        if surface.dimensions > MAX_DIMENSIONS {
            return Err(Refused("a surface has more than three dimensions"));
        }
        if surface.width == 0 || surface.height == 0 || surface.pitch == 0 {
            return Err(Refused("a surface has no width, height or pitch"));
        }
    }
    Ok(surface)
}

/// The header and what follows it, past the wrapper if the buffer has one.
fn unwrapped(data: &[u8]) -> &[u8] {
    let wrapped = dword(data, WRAPPED_SIZE).map(|size| size as usize);
    let inner = data.get(WRAPPER_SIZE..).unwrap_or_default();
    let header_size = dword(inner, CLAIMED_SIZE).map(|size| size as usize);
    match wrapped {
        Some(size) if size == inner.len() && header_size == Some(size) => inner,
        _ => data,
    }
}

/// Checks the buffer as the kernel driver would, and reads what it asks for.
pub fn parse(data: &[u8]) -> Result<Allocation, Refused> {
    let data = unwrapped(data);
    let field = |at: usize| dword(data, at).ok_or(Refused("the header runs past the end"));
    let claimed = field(CLAIMED_SIZE)? as usize;
    if claimed > MAX_SIZE || claimed > data.len() {
        return Err(Refused("the claimed size is more than was sent"));
    }
    let data = &data[..claimed];
    let surface_count = field(SURFACE_COUNT)? as usize;
    let second_offset = field(SECOND_BLOCK_OFFSET)? as usize;
    let has_second_block = second_offset != 0;
    if least_size(surface_count, has_second_block).is_none_or(|least| claimed < least) {
        return Err(Refused("the buffer is too small for its surfaces"));
    }

    let flags = field(FLAGS)?;
    let size = if flags & FLAG_64_BIT_SIZE != 0 {
        qword(data, SIZE_64).ok_or(Refused("the header runs past the end"))?
    } else {
        u64::from(field(SIZE_32)?)
    };
    if size == 0 {
        return Err(Refused("no size"));
    }
    if field(BUFFER_DESCRIPTOR)? != BUFFER_DESCRIPTOR_SIZE {
        return Err(Refused("the buffer descriptor has the wrong size"));
    }
    if field(CLIENT_HANDLE)? != 0 {
        return Err(Refused("a client handle is set"));
    }
    if (field(VM_FLAGS)? & VM_PLACEMENT_REQUESTS).count_ones() > 1 {
        return Err(Refused("more than one placement is asked for"));
    }
    let alignment = field(ALIGNMENT)?;
    if alignment == 0 {
        return Err(Refused("no alignment"));
    }
    let hints = field(HINTS)?;
    if hints >= HINTS_LIMIT {
        return Err(Refused("the hints are out of range"));
    }
    let heap_count = (hints & HEAP_COUNT_MASK) as usize;
    let heap_types = data[HEAP_TYPES..HEAP_TYPES + heap_count].to_vec();
    if heap_types.iter().any(|&heap| heap >= HEAP_TYPE_LIMIT) {
        return Err(Refused("a heap type is out of range"));
    }

    if has_second_block {
        let end = second_offset.checked_add(SECOND_BLOCK_SIZE);
        if second_offset < FIRST_SURFACE || end.is_none_or(|end| end > claimed) {
            return Err(Refused("the second block is out of place"));
        }
        if field(second_offset + SECOND_BLOCK_OWN_SIZE)? != SECOND_BLOCK_SIZE as u32 {
            return Err(Refused("the second block has the wrong size"));
        }
    }
    let surfaces = (0..surface_count).map(|index| surface_at(data, index)).collect::<Result<_, _>>()?;

    let stored = field(CHECKSUM)?;
    if stored != 0 && index_xor_sum(data, claimed / 4, CHECKSUM) != stored {
        return Err(Refused("the checksum doesn't match"));
    }
    Ok(Allocation { size, alignment, heap_types, surfaces, has_second_block })
}

/// The WDK's D3DKMDT_FREQUENCY_NOTSPECIFIED. AMD's private data carries no refresh rate, and the
/// guest's kernel compares a primary's rate with the display mode's: any rate that isn't the mode's
/// fails setting the mode, over and over. Not specified matches any mode, and is what the kernel
/// gives its own primaries.
const REFRESH_NOT_SPECIFIED: u32 = 0xFFFF_FFFE;

/// The shape the core makes the allocation in. Data the kernel would refuse gets a page, and
/// [`parse`] then refuses the call before anything is made.
pub fn shape(data: &[u8]) -> AllocationShape {
    let Ok(allocation) = parse(data) else {
        return AllocationShape {
            size: DEFAULT_SIZE,
            exact_size: DEFAULT_SIZE,
            surface: None,
            gpu_cached: false,
            kind: MemoryKind::PLAIN,
            cpu_in_video: false,
        };
    };
    let grain = u64::from(allocation.alignment).max(PAGE);
    let size = allocation.size.div_ceil(grain).saturating_mul(grain);
    let first = allocation.surfaces.first();
    AllocationShape {
        size,
        exact_size: allocation.size,
        surface: first.map(|surface| SurfaceShape {
            width: surface.width,
            height: surface.height,
            format: surface.format,
            pitch: surface.pitch,
            tiling: Layout { swizzle_mode: surface.swizzle_mode, tile_swizzle: surface.tile_swizzle }
                .tiling(),
            refresh: (REFRESH_NOT_SPECIFIED, REFRESH_NOT_SPECIFIED),
            samples: (1, 0),
            colour: surface.format,
        }),
        // The guest's driver keeps the card's caches right itself, as it does on a Windows host,
        // and counts on them: depth and stencil mapped uncached come back wrong in whole tiles.
        gpu_cached: true,
        // The swizzle mode, so the allocation path can tile the host buffer to match.
        kind: first.map_or(MemoryKind::PLAIN, |surface| MemoryKind(surface.swizzle_mode)),
        // The guest's CPU writes it write-combined and doesn't read it back at speed, as on a PC,
        // so a CPU lock can leave it in video memory, which the card reads quicker than guest
        // pages. Cacheable system memory, and any heap not known here, moves to guest pages.
        cpu_in_video: matches!(
            allocation.heap_types.first(),
            Some(&(HEAP_LOCAL_VIDEO | HEAP_INVISIBLE_VIDEO | HEAP_WRITE_COMBINED_SYSTEM))
        ),
    }
}

/// [`shape`] for a card: an APU's video memory is system RAM with no BAR to lay into the window.
pub fn shape_on(data: &[u8], is_apu: bool) -> AllocationShape {
    let mut shape = shape(data);
    shape.cpu_in_video &= !is_apu;
    shape
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::bytes::{put_dword, put_qword};

    /// Builds a buffer the way the guest's driver lays one out.
    struct Builder {
        surfaces: Vec<Surface>,
        second_block: bool,
        size: u64,
        wide_size: bool,
        checksum: bool,
        heap_types: Vec<u8>,
    }

    impl Default for Builder {
        fn default() -> Self {
            Self {
                surfaces: Vec::new(),
                second_block: false,
                size: 0x10000,
                wide_size: false,
                checksum: false,
                heap_types: vec![1],
            }
        }
    }

    fn surface(width: u32, height: u32, swizzle_mode: u32) -> Surface {
        Surface {
            flags: 0,
            swizzle_mode,
            tile_swizzle: 0,
            dimensions: 2,
            format: 1,
            width,
            height,
            pitch: width,
        }
    }

    impl Builder {
        fn build(&self) -> Vec<u8> {
            let length = if self.second_block {
                FIRST_SURFACE + self.surfaces.len() * SURFACE_SIZE + SECOND_BLOCK_SIZE
            } else {
                FIRST_SURFACE + self.surfaces.len().max(1) * SURFACE_SIZE
            };
            let mut data = vec![0u8; length];
            put_dword(&mut data, CLAIMED_SIZE, length as u32);
            put_dword(&mut data, BUFFER_DESCRIPTOR, BUFFER_DESCRIPTOR_SIZE);
            put_dword(&mut data, ALIGNMENT, 0x1000);
            put_dword(&mut data, HINTS, self.heap_types.len() as u32);
            data[HEAP_TYPES..HEAP_TYPES + self.heap_types.len()].copy_from_slice(&self.heap_types);
            if self.wide_size {
                put_dword(&mut data, FLAGS, FLAG_64_BIT_SIZE);
                put_qword(&mut data, SIZE_64, self.size);
            } else {
                put_dword(&mut data, SIZE_32, self.size as u32);
            }
            put_dword(&mut data, SURFACE_COUNT, self.surfaces.len() as u32);
            for (index, surface) in self.surfaces.iter().enumerate() {
                let start = FIRST_SURFACE + index * SURFACE_SIZE;
                put_dword(&mut data, start + SURFACE_OWN_SIZE, SURFACE_SIZE as u32);
                put_dword(&mut data, start + SURFACE_FLAGS, surface.flags);
                put_dword(&mut data, start + SURFACE_SWIZZLE_MODE, surface.swizzle_mode);
                put_dword(&mut data, start + SURFACE_TILE_SWIZZLE, u32::from(surface.tile_swizzle));
                put_dword(&mut data, start + SURFACE_DIMENSIONS, surface.dimensions);
                put_dword(&mut data, start + SURFACE_FORMAT, surface.format);
                put_dword(&mut data, start + SURFACE_WIDTH, surface.width);
                put_dword(&mut data, start + SURFACE_HEIGHT, surface.height);
                put_dword(&mut data, start + SURFACE_PITCH, surface.pitch);
            }
            if self.second_block {
                let at = FIRST_SURFACE + self.surfaces.len() * SURFACE_SIZE;
                put_dword(&mut data, SECOND_BLOCK_OFFSET, at as u32);
                put_dword(&mut data, at + SECOND_BLOCK_OWN_SIZE, SECOND_BLOCK_SIZE as u32);
            }
            if self.checksum {
                let sum = index_xor_sum(&data, length / 4, CHECKSUM);
                put_dword(&mut data, CHECKSUM, sum);
            }
            data
        }
    }

    fn refused(data: &[u8]) -> &'static str {
        parse(data).unwrap_err().0
    }

    /// The buffer as the RDNA1 and RDNA2 driver sends it, behind its wrapper.
    fn wrapped(header: &[u8]) -> Vec<u8> {
        let mut data = vec![0u8; WRAPPER_SIZE];
        put_dword(&mut data, WRAPPED_SIZE, header.len() as u32);
        data.extend_from_slice(header);
        data
    }

    #[test]
    fn a_wrapped_buffer_is_read_past_its_wrapper() {
        let header = Builder { size: 0x1234, second_block: true, ..Builder::default() }.build();
        assert_eq!(parse(&wrapped(&header)), parse(&header));
        assert_eq!(parse(&header).unwrap().size, 0x1234);
    }

    #[test]
    fn a_wrapper_whose_size_does_not_match_the_header_is_not_taken_for_one() {
        let header = Builder::default().build();
        let mut data = wrapped(&header);
        put_dword(&mut data, WRAPPER_SIZE + CLAIMED_SIZE, header.len() as u32 - 4);
        assert!(parse(&data).is_err());
    }

    #[test]
    fn a_plain_buffer_is_taken_and_sized_to_its_alignment() {
        let data = Builder { size: 0x1234, ..Builder::default() }.build();
        let allocation = parse(&data).unwrap();
        assert_eq!(allocation.size, 0x1234);
        assert!(allocation.surfaces.is_empty());
        let shape = shape(&data);
        assert_eq!(shape.size, 0x2000);
        assert_eq!(shape.exact_size, 0x1234);
        assert_eq!(shape.surface, None);
        assert_eq!(shape.kind, MemoryKind::PLAIN);
    }

    #[test]
    fn the_wide_size_is_used_when_the_flag_says() {
        let data = Builder { size: 0x2_0000_0000, wide_size: true, ..Builder::default() }.build();
        assert_eq!(parse(&data).unwrap().size, 0x2_0000_0000);
    }

    #[test]
    fn what_the_cpu_writes_combined_stays_in_video_for_it_but_not_on_an_apu() {
        let with = |heap_types: Vec<u8>| Builder { heap_types, ..Builder::default() }.build();
        for heaps in [vec![1, 1, 3, 3, 0], vec![2, 1, 3, 0, 0], vec![3, 3, 0, 0, 0]] {
            assert!(shape(&with(heaps.clone())).cpu_in_video, "{heaps:?}");
            assert!(shape_on(&with(heaps.clone()), false).cpu_in_video);
            assert!(!shape_on(&with(heaps), true).cpu_in_video);
        }
        assert!(!shape(&with(vec![4, 3, 0, 0, 0])).cpu_in_video, "a readback buffer");
        assert!(!shape(&with(vec![9])).cpu_in_video, "a heap not known here");
        assert!(!shape(&with(vec![])).cpu_in_video);
        assert!(!shape(&[0; 4]).cpu_in_video, "data the kernel would refuse");
    }

    #[test]
    fn surfaces_and_the_second_block_are_read() {
        let surfaces = vec![surface(1920, 1080, 27), surface(960, 540, 27)];
        let data = Builder { surfaces, second_block: true, checksum: true, ..Builder::default() }.build();
        let allocation = parse(&data).unwrap();
        assert!(allocation.has_second_block);
        assert_eq!(allocation.surfaces.len(), 2);
        let shape = shape(&data);
        let surface = shape.surface.unwrap();
        assert_eq!((surface.width, surface.height, surface.tiling), (1920, 1080, Some(27)));
        assert_eq!(surface.refresh, (0xFFFF_FFFE, 0xFFFF_FFFE));
        assert_eq!(shape.kind, MemoryKind(27));
    }

    #[test]
    fn the_guests_memory_may_sit_in_the_cards_caches() {
        let surfaces = vec![surface(1920, 1080, 27)];
        assert!(shape(&Builder { surfaces, ..Builder::default() }.build()).gpu_cached);
        assert!(shape(&Builder::default().build()).gpu_cached);
    }

    #[test]
    fn a_surface_keeps_its_tile_swizzle() {
        let swizzled = Surface { tile_swizzle: 0x80, ..surface(800, 600, 27) };
        let data = Builder { surfaces: vec![swizzled], ..Builder::default() }.build();
        let tiling = shape(&data).surface.unwrap().tiling.unwrap();
        assert_eq!(Layout::of(tiling), Layout { swizzle_mode: 27, tile_swizzle: 0x80 });

        let mut data = Builder { surfaces: vec![surface(800, 600, 27)], ..Builder::default() }.build();
        data[FIRST_SURFACE + SURFACE_TILE_SWIZZLE + 1] = 1;
        assert_eq!(parse(&data).unwrap().surfaces[0].tile_swizzle, 0);
    }

    #[test]
    fn a_second_block_with_no_surfaces_fits_in_less_room() {
        let data = Builder { second_block: true, ..Builder::default() }.build();
        assert_eq!(data.len(), FIRST_SURFACE + SECOND_BLOCK_SIZE);
        assert!(parse(&data).is_ok());
    }

    #[test]
    fn a_good_checksum_passes_and_a_bad_one_does_not() {
        let mut data =
            Builder { surfaces: vec![surface(64, 64, 0)], checksum: true, ..Builder::default() }.build();
        assert!(parse(&data).is_ok());
        data[FIRST_SURFACE + SURFACE_FORMAT] ^= 1;
        assert_eq!(refused(&data), "the checksum doesn't match");
    }

    #[test]
    fn a_claimed_size_past_what_was_sent_is_refused() {
        let mut data = Builder::default().build();
        let past_the_end = data.len() as u32 + 4;
        put_dword(&mut data, CLAIMED_SIZE, past_the_end);
        assert_eq!(refused(&data), "the claimed size is more than was sent");
        let mut huge = vec![0u8; MAX_SIZE + 4];
        put_dword(&mut huge, CLAIMED_SIZE, (MAX_SIZE + 4) as u32);
        assert_eq!(refused(&huge), "the claimed size is more than was sent");
    }

    #[test]
    fn too_many_surfaces_for_the_room_is_refused() {
        let mut data = Builder { surfaces: vec![surface(8, 8, 0)], ..Builder::default() }.build();
        put_dword(&mut data, SURFACE_COUNT, 2);
        assert_eq!(refused(&data), "the buffer is too small for its surfaces");
        put_dword(&mut data, SURFACE_COUNT, u32::MAX);
        assert_eq!(refused(&data), "the buffer is too small for its surfaces");
    }

    #[test]
    fn header_rules_are_kept() {
        let good = Builder::default().build();
        let with = |at: usize, value: u32| {
            let mut data = good.clone();
            put_dword(&mut data, at, value);
            parse(&data).map(|_| ()).map_err(|refused| refused.0)
        };
        assert_eq!(with(SIZE_32, 0), Err("no size"));
        assert_eq!(with(BUFFER_DESCRIPTOR, 0x40), Err("the buffer descriptor has the wrong size"));
        assert_eq!(with(CLIENT_HANDLE, 1), Err("a client handle is set"));
        assert_eq!(with(VM_FLAGS, 0b11 << 18), Err("more than one placement is asked for"));
        assert_eq!(with(VM_FLAGS, 1 << 19), Ok(()));
        assert_eq!(with(ALIGNMENT, 0), Err("no alignment"));
        assert_eq!(with(HINTS, HINTS_LIMIT), Err("the hints are out of range"));
    }

    #[test]
    fn a_heap_type_out_of_range_is_refused() {
        let data = Builder { heap_types: vec![2, HEAP_TYPE_LIMIT], ..Builder::default() }.build();
        assert_eq!(refused(&data), "a heap type is out of range");
    }

    #[test]
    fn surface_rules_are_kept_unless_the_guest_skips_them() {
        let mut flat = surface(64, 0, 0);
        let data = Builder { surfaces: vec![flat], ..Builder::default() }.build();
        assert_eq!(refused(&data), "a surface has no width, height or pitch");
        flat.flags = SURFACE_SKIP_SHAPE_CHECK;
        assert!(parse(&Builder { surfaces: vec![flat], ..Builder::default() }.build()).is_ok());
        let mut deep = surface(8, 8, 0);
        deep.dimensions = 4;
        let data = Builder { surfaces: vec![deep], ..Builder::default() }.build();
        assert_eq!(refused(&data), "a surface has more than three dimensions");
    }

    #[test]
    fn the_first_descriptor_must_give_its_size() {
        let mut data = Builder { surfaces: vec![surface(8, 8, 0)], ..Builder::default() }.build();
        put_dword(&mut data, FIRST_SURFACE + SURFACE_OWN_SIZE, 0x100);
        assert_eq!(refused(&data), "the first surface descriptor has the wrong size");
    }

    #[test]
    fn the_second_block_must_be_in_place_and_sized() {
        let good = Builder { second_block: true, ..Builder::default() }.build();
        let mut early = good.clone();
        put_dword(&mut early, SECOND_BLOCK_OFFSET, 0x40);
        assert_eq!(refused(&early), "the second block is out of place");
        let mut late = good.clone();
        put_dword(&mut late, SECOND_BLOCK_OFFSET, u32::MAX);
        assert_eq!(refused(&late), "the second block is out of place");
        let mut wrong = good;
        put_dword(&mut wrong, FIRST_SURFACE + SECOND_BLOCK_OWN_SIZE, 0x100);
        assert_eq!(refused(&wrong), "the second block has the wrong size");
    }

    #[test]
    fn short_or_empty_data_is_refused_and_gets_a_page() {
        for data in [&[][..], &[0u8; 3][..], &[0u8; 0x40][..]] {
            assert!(parse(data).is_err());
            assert_eq!(shape(data).size, DEFAULT_SIZE);
        }
    }
}
