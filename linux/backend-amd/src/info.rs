//! What the card and its driver report, read through `DRM_AMDGPU_INFO`.
//!
//! An INFO call hands the kernel a pointer to a buffer and the number of bytes it may fill, plus a
//! query id. The buffers are the structures in the uAPI header; the fields this backend needs are
//! read out by offset. Nothing here touches the guest, and none of it comes from a table of cards.

use crate::ioctl::{self, call, get32, get64, put32, put64};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

// Query ids, from the header.
const DEV_INFO: u32 = 0x16;
const MEMORY: u32 = 0x19;
const HW_IP_INFO: u32 = 0x02;
const HW_IP_COUNT: u32 = 0x03;
const TIMESTAMP: u32 = 0x05;
const FW_VERSION: u32 = 0x0e;
const READ_MMR_REG: u32 = 0x15;

// Firmware kinds for FW_VERSION, from AMDGPU_INFO_FW_*.
const FW_GMC: u32 = 0x03;
const FW_GFX_ME: u32 = 0x04;
const FW_GFX_PFP: u32 = 0x05;
const FW_GFX_CE: u32 = 0x06;
const FW_GFX_RLC: u32 = 0x07;
const FW_GFX_MEC: u32 = 0x08;
const FW_SMC: u32 = 0x0a;
const FW_SDMA: u32 = 0x0b;
const FW_SOS: u32 = 0x0c;
const FW_MES: u32 = 0x1a;
const FW_VCN: u32 = 0x0e;

/// GB_ADDR_CONFIG, at the dword offset the kernel accepts for it on GFX9 and later, the same one
/// libdrm reads. It says how the card interleaves memory across pipes, which a tiled frame's
/// modifier has to carry.
const GB_ADDR_CONFIG_REGISTER: u32 = 0x263e;
/// Asks for the register as the whole card sees it, not one shader engine's copy.
const ALL_INSTANCES: u32 = 0xffff_ffff;

// Hardware IP types this backend cares about, from AMDGPU_HW_IP_*.
pub const HW_IP_GFX: u32 = 0;
pub const HW_IP_COMPUTE: u32 = 1;
pub const HW_IP_DMA: u32 = 2;
/// The video encode family. From VCN 4 its ring is the one that decodes as well.
pub const HW_IP_VCN_ENC: u32 = 7;

/// An APU carves its video memory out of system RAM, so its sizes and CPU reach differ from a card
/// with its own VRAM. AMDGPU_IDS_FLAGS_FUSION says which this is.
const IDS_FLAGS_FUSION: u64 = 0x01;

// Offsets into drm_amdgpu_info, the 32-byte request.
const INFO_RETURN_POINTER: usize = 0;
const INFO_RETURN_SIZE: usize = 8;
const INFO_QUERY: usize = 12;
const INFO_HW_IP_TYPE: usize = 16;
const INFO_HW_IP_INSTANCE: usize = 20;
const INFO_REQUEST_SIZE: usize = 32;
// The same request's union, for a firmware query and a register read.
const INFO_FW_TYPE: usize = 16;
const INFO_FW_INDEX: usize = 24;
const INFO_REGISTER_OFFSET: usize = 16;
const INFO_REGISTER_COUNT: usize = 20;
const INFO_REGISTER_INSTANCE: usize = 24;

// Offsets into drm_amdgpu_info_device, the 448-byte reply.
const DEV_INFO_SIZE: usize = 448;
const DEV_DEVICE_ID: usize = 0;
const DEV_PCI_REV: usize = 12;
const DEV_FAMILY: usize = 16;
const DEV_GPU_COUNTER_FREQ: usize = 28;
const DEV_CU_ACTIVE: usize = 48;
const DEV_IDS_FLAGS: usize = 136;
const DEV_VA_START: usize = 144;
const DEV_VA_MAX: usize = 152;
const DEV_VA_ALIGN: usize = 160;
const DEV_VRAM_TYPE: usize = 176;
const DEV_VRAM_BIT_WIDTH: usize = 180;
const DEV_EXTERNAL_REV: usize = 8;
const DEV_SHADER_ENGINES: usize = 20;
const DEV_ARRAYS_PER_ENGINE: usize = 24;
const DEV_MAX_ENGINE_CLOCK: usize = 32;
const DEV_MAX_MEMORY_CLOCK: usize = 40;
const DEV_CU_BITMAP: usize = 56;
const DEV_ENABLED_RB_MASK: usize = 120;
const DEV_RB_PIPES: usize = 124;
const DEV_CE_RAM_SIZE: usize = 172;
const DEV_WAVEFRONT_SIZE: usize = 240;
const DEV_VISIBLE_VGPRS: usize = 244;
const DEV_CU_PER_ARRAY: usize = 248;
const DEV_TCC_BLOCKS: usize = 252;
const DEV_GS_VGT_TABLE_DEPTH: usize = 256;
const DEV_GS_PRIM_BUFFER_DEPTH: usize = 260;
const DEV_MAX_GS_WAVES: usize = 264;
const DEV_CU_ALWAYS_ON_BITMAP: usize = 272;
const DEV_TILE_STEERING_OVERRIDE: usize = 352;
const DEV_SQC_DATA_CACHE_KB: usize = 392;
const DEV_SQC_INST_CACHE_KB: usize = 396;
const DEV_GL1C_CACHE_KB: usize = 400;
const DEV_MALL_SIZE: usize = 408;
const DEV_ENABLED_RB_MASK_HIGH: usize = 416;
/// cu_bitmap and cu_ao_bitmap are four shader engines by four arrays of 32-bit masks.
const BITMAP_SIDE: usize = 4;

// Offsets into drm_amdgpu_memory_info, the 96-byte reply. Each heap is a 32-byte block whose first
// field is its total size.
const MEMORY_INFO_SIZE: usize = 96;
const MEM_VRAM_TOTAL: usize = 0;
const MEM_VRAM_USABLE: usize = 8;
const MEM_VRAM_USED: usize = 16;
const MEM_VISIBLE_VRAM_TOTAL: usize = 32;
const MEM_GTT_TOTAL: usize = 64;

// Offsets into drm_amdgpu_info_hw_ip, the 40-byte reply.
const HW_IP_SIZE: usize = 40;
const HW_IP_VERSION_MAJOR: usize = 0;
const HW_IP_VERSION_MINOR: usize = 4;
const HW_IP_IB_START_ALIGNMENT: usize = 16;
const HW_IP_IB_SIZE_ALIGNMENT: usize = 20;
const HW_IP_AVAILABLE_RINGS: usize = 24;
/// The block's version from IP discovery: major in bits 23:16, minor in 15:8. The major and minor
/// above are the kernel's own driver for the block, which reads 10.0 on a GFX10.3 part, so this one
/// is preferred when the kernel fills it in.
const HW_IP_DISCOVERY_VERSION: usize = 28;

// drm_amdgpu_info_firmware, the 8-byte reply.
const FIRMWARE_REPLY_SIZE: usize = 8;
const FIRMWARE_VERSION: usize = 0;
const FIRMWARE_FEATURE: usize = 4;

/// struct drm_version: three ints, then three length and pointer pairs.
const DRM_VERSION_SIZE: usize = 64;

const SUBSYSTEM_VENDOR_FILE: &str = "subsystem_vendor";
const SUBSYSTEM_DEVICE_FILE: &str = "subsystem_device";

/// Everything this backend reads off the card at open time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_id: u16,
    pub pci_revision: u8,
    pub family: u32,
    pub active_compute_units: u32,
    pub is_apu: bool,
    pub vram_type: u32,
    pub vram_bit_width: u32,
    /// The card's total and CPU-reachable video memory, and its GART-mapped system memory.
    pub vram_total: u64,
    pub visible_vram_total: u64,
    pub gtt_total: u64,
    /// The usable GPU virtual address range, which reserves the bottom, a hole and the top.
    pub va_start: u64,
    pub va_end: u64,
    pub va_alignment: u64,
    /// The GPU timer's tick rate in kHz, for turning a timestamp into nanoseconds.
    pub counter_freq_khz: u32,
    /// Which engine families the guest is given a node for: the three that have a ring, and the
    /// video ring once it is offered.
    pub engines: EngineSet,
    /// Whether amdgpu has a ring ready for the video encode family, which is what
    /// [`crate::video`] needs to offer the guest video. Offering it is not decided here.
    pub video_ring: bool,
    /// How many video instances amdgpu says the card has, harvested ones included, or 0 if it
    /// wouldn't say. [`crate::video`] decides what it takes to offer video.
    pub video_instances: u32,
    /// The video engine's version as amdgpu discovered it, major and minor, such as (4, 0) for a
    /// Phoenix's VCN 4.0.2 and (5, 0) for an RDNA4 card's VCN 5.0.0. Zero if it wouldn't say.
    pub video_version: (u32, u32),
    /// How each engine family wants its command buffers aligned.
    pub ib_alignment: IbAlignments,
    /// amdgpu's own version, major and minor, which says what its calls take. Zero if it wouldn't say.
    pub driver_version: (u32, u32),
    /// The rest of what the card reports, which the guest's adapter block is built from.
    pub details: CardDetails,
}

/// What the card reports beyond what the backend itself needs, for the adapter block AMD's Windows
/// driver reads at start. Each field is the INFO field of the same meaning, unconverted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardDetails {
    pub external_revision: u32,
    pub shader_engines: u32,
    pub arrays_per_engine: u32,
    pub max_engine_clock_khz: u64,
    pub max_memory_clock_khz: u64,
    /// Active compute units, by shader engine and then array, one bit per unit.
    pub cu_bitmap: [[u32; BITMAP_SIDE]; BITMAP_SIDE],
    /// The units kept powered all the time, laid out the same way.
    pub always_on_cu_bitmap: [[u32; BITMAP_SIDE]; BITMAP_SIDE],
    pub enabled_rb_mask: u64,
    /// Render backends the card has room for, enabled or not.
    pub rb_pipes: u32,
    pub ce_ram_size: u32,
    pub wavefront_size: u32,
    pub visible_vgprs: u32,
    pub cus_per_array: u32,
    pub tcc_blocks: u32,
    pub gs_vgt_table_depth: u32,
    pub gs_prim_buffer_depth: u32,
    pub max_gs_waves_per_vgt: u32,
    pub tile_steering_override: u32,
    /// The scalar data cache of one SQC, in KiB. Zero on a kernel too old to say.
    pub sqc_data_cache_kb: u32,
    /// The instruction cache of one SQC, in KiB.
    pub sqc_inst_cache_kb: u32,
    /// The GL1 cache of one shader array, in KiB. Zero on parts without one, as Navi4x.
    pub gl1c_cache_kb: u32,
    /// The last-level cache (MALL, Infinity Cache), in bytes.
    pub mall_size: u64,
    /// The graphics block's version, major and minor.
    pub gfx_version: (u32, u32),
    pub compute_rings: u32,
    /// GB_ADDR_CONFIG, if the kernel let it be read.
    pub gb_addr_config: Option<u32>,
    pub firmware: Firmware,
    /// The PCI subsystem, vendor in the low half and device in the high half, as config space
    /// holds them. Read from sysfs, as INFO has no field for it.
    pub subsystem: u32,
}

/// Firmware versions, from FW_VERSION. Zero for firmware the card doesn't have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Firmware {
    pub me: u32,
    /// The ME firmware's feature version, a second number that some firmware limits go by.
    pub me_feature: u32,
    pub pfp: u32,
    pub ce: u32,
    pub rlc: u32,
    pub mec: u32,
    pub sdma0: u32,
    pub sdma1: u32,
    pub smc: u32,
    pub sos: u32,
    pub memory_controller: u32,
    pub mes: u32,
    /// The video engine's, which the guest is given only with video: see
    /// [`crate::protocol::adapter_video`].
    pub vcn: u32,
}

/// Which engine rings the card offers. A submission must name a family that has a ring, or the
/// kernel refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineSet {
    pub graphics: bool,
    pub compute: bool,
    pub dma: bool,
    /// The video ring. Never set by reading the card: a guest gets it only when the daemon was
    /// asked to offer it, see [`crate::video`].
    pub video: bool,
}

impl EngineSet {
    pub fn count(&self) -> u32 {
        u32::from(self.graphics) + u32::from(self.compute) + u32::from(self.dma) + u32::from(self.video)
    }
}

pub(crate) fn query(file: &impl AsRawFd, query: u32, reply: &mut [u8]) -> io::Result<()> {
    let mut request = [0u8; INFO_REQUEST_SIZE];
    put64(&mut request, INFO_RETURN_POINTER, reply.as_mut_ptr() as u64);
    put32(&mut request, INFO_RETURN_SIZE, reply.len() as u32);
    put32(&mut request, INFO_QUERY, query);
    ioctl::drm_ioctl(file, call::info(), &mut request)
}

/// Where a command buffer may start and how its size must round, both in bytes, as the kernel
/// checks them for one engine family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IbAlignment {
    pub start: u32,
    pub size: u32,
}

/// [`IbAlignment`] for each engine family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IbAlignments {
    pub graphics: IbAlignment,
    pub compute: IbAlignment,
    pub dma: IbAlignment,
    pub video: IbAlignment,
}

impl IbAlignments {
    /// The alignment for an `HW_IP_*` engine family. Nothing is known of any other.
    pub fn of(&self, ip_type: u32) -> IbAlignment {
        match ip_type {
            HW_IP_GFX => self.graphics,
            HW_IP_COMPUTE => self.compute,
            HW_IP_DMA => self.dma,
            HW_IP_VCN_ENC => self.video,
            _ => IbAlignment::default(),
        }
    }
}

/// One engine family's reply: its version, a mask of the rings it offers, and how its command
/// buffers must be aligned.
#[derive(Debug, Clone, Copy, Default)]
struct HwIp {
    version: (u32, u32),
    rings: u32,
    ib_alignment: IbAlignment,
}

fn query_hw_ip(file: &impl AsRawFd, ip_type: u32) -> io::Result<HwIp> {
    let mut request = [0u8; INFO_REQUEST_SIZE];
    let mut reply = [0u8; HW_IP_SIZE];
    put64(&mut request, INFO_RETURN_POINTER, reply.as_mut_ptr() as u64);
    put32(&mut request, INFO_RETURN_SIZE, reply.len() as u32);
    put32(&mut request, INFO_QUERY, HW_IP_INFO);
    put32(&mut request, INFO_HW_IP_TYPE, ip_type);
    put32(&mut request, INFO_HW_IP_INSTANCE, 0);
    ioctl::drm_ioctl(file, call::info(), &mut request)?;
    let discovered = get32(&reply, HW_IP_DISCOVERY_VERSION);
    let version = if discovered != 0 {
        (discovered >> 16 & 0xff, discovered >> 8 & 0xff)
    } else {
        (get32(&reply, HW_IP_VERSION_MAJOR), get32(&reply, HW_IP_VERSION_MINOR))
    };
    let ib_alignment = IbAlignment {
        start: get32(&reply, HW_IP_IB_START_ALIGNMENT),
        size: get32(&reply, HW_IP_IB_SIZE_ALIGNMENT),
    };
    Ok(HwIp { version, rings: get32(&reply, HW_IP_AVAILABLE_RINGS), ib_alignment })
}

/// How many instances of an engine family the card has. For the video families amdgpu answers
/// with every instance the chip has, one it has turned off included.
fn query_hw_ip_count(file: &impl AsRawFd, ip_type: u32) -> io::Result<u32> {
    let mut request = [0u8; INFO_REQUEST_SIZE];
    let mut reply = [0u8; 4];
    put64(&mut request, INFO_RETURN_POINTER, reply.as_mut_ptr() as u64);
    put32(&mut request, INFO_RETURN_SIZE, reply.len() as u32);
    put32(&mut request, INFO_QUERY, HW_IP_COUNT);
    put32(&mut request, INFO_HW_IP_TYPE, ip_type);
    ioctl::drm_ioctl(file, call::info(), &mut request)?;
    Ok(u32::from_le_bytes(reply))
}

/// A firmware's version and feature version, or zeros if the card has none of that kind.
fn query_firmware_both(file: &impl AsRawFd, kind: u32, index: u32) -> (u32, u32) {
    let mut request = [0u8; INFO_REQUEST_SIZE];
    let mut reply = [0u8; FIRMWARE_REPLY_SIZE];
    put64(&mut request, INFO_RETURN_POINTER, reply.as_mut_ptr() as u64);
    put32(&mut request, INFO_RETURN_SIZE, reply.len() as u32);
    put32(&mut request, INFO_QUERY, FW_VERSION);
    put32(&mut request, INFO_FW_TYPE, kind);
    put32(&mut request, INFO_FW_INDEX, index);
    match ioctl::drm_ioctl(file, call::info(), &mut request) {
        Ok(()) => (get32(&reply, FIRMWARE_VERSION), get32(&reply, FIRMWARE_FEATURE)),
        Err(_) => (0, 0),
    }
}

/// A firmware's version, or zero if the card has none of that kind.
fn query_firmware(file: &impl AsRawFd, kind: u32, index: u32) -> u32 {
    query_firmware_both(file, kind, index).0
}

/// The kernel driver's version, major and minor, from DRM's VERSION call asked for no strings.
fn read_driver_version(file: &impl AsRawFd) -> (u32, u32) {
    let mut request = [0u8; DRM_VERSION_SIZE];
    match ioctl::drm_ioctl(file, call::version(), &mut request) {
        Ok(()) => (get32(&request, 0), get32(&request, 4)),
        Err(_) => (0, 0),
    }
}

/// One register from the kernel's list of those anyone may read.
fn read_register(file: &impl AsRawFd, register: u32) -> Option<u32> {
    let mut request = [0u8; INFO_REQUEST_SIZE];
    let mut reply = [0u8; 4];
    put64(&mut request, INFO_RETURN_POINTER, reply.as_mut_ptr() as u64);
    put32(&mut request, INFO_RETURN_SIZE, reply.len() as u32);
    put32(&mut request, INFO_QUERY, READ_MMR_REG);
    put32(&mut request, INFO_REGISTER_OFFSET, register);
    put32(&mut request, INFO_REGISTER_COUNT, 1);
    put32(&mut request, INFO_REGISTER_INSTANCE, ALL_INSTANCES);
    ioctl::drm_ioctl(file, call::info(), &mut request).ok()?;
    Some(u32::from_le_bytes(reply))
}

fn read_firmware(file: &impl AsRawFd) -> Firmware {
    Firmware {
        me: query_firmware(file, FW_GFX_ME, 0),
        me_feature: query_firmware_both(file, FW_GFX_ME, 0).1,
        pfp: query_firmware(file, FW_GFX_PFP, 0),
        ce: query_firmware(file, FW_GFX_CE, 0),
        rlc: query_firmware(file, FW_GFX_RLC, 0),
        mec: query_firmware(file, FW_GFX_MEC, 0),
        sdma0: query_firmware(file, FW_SDMA, 0),
        sdma1: query_firmware(file, FW_SDMA, 1),
        smc: query_firmware(file, FW_SMC, 0),
        sos: query_firmware(file, FW_SOS, 0),
        memory_controller: query_firmware(file, FW_GMC, 0),
        mes: query_firmware(file, FW_MES, 0),
        vcn: query_firmware(file, FW_VCN, 0),
    }
}

fn bitmap(dev: &[u8], at: usize) -> [[u32; BITMAP_SIDE]; BITMAP_SIDE] {
    let mut out = [[0; BITMAP_SIDE]; BITMAP_SIDE];
    for (engine, row) in out.iter_mut().enumerate() {
        for (array, mask) in row.iter_mut().enumerate() {
            *mask = get32(dev, at + (engine * BITMAP_SIDE + array) * 4);
        }
    }
    out
}

/// The PCI subsystem from sysfs, packed as config space packs it. Zero if it can't be read.
fn read_subsystem(device_folder: Option<&Path>) -> u32 {
    let Some(folder) = device_folder else { return 0 };
    let read = |name: &str| {
        let text = fs::read_to_string(folder.join(name)).ok()?;
        u16::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
    };
    match (read(SUBSYSTEM_VENDOR_FILE), read(SUBSYSTEM_DEVICE_FILE)) {
        (Some(vendor), Some(device)) => u32::from(device) << 16 | u32::from(vendor),
        _ => 0,
    }
}

fn read_details(
    file: &impl AsRawFd,
    dev: &[u8],
    gfx: HwIp,
    compute: HwIp,
    device_folder: Option<&Path>,
) -> CardDetails {
    CardDetails {
        external_revision: get32(dev, DEV_EXTERNAL_REV),
        shader_engines: get32(dev, DEV_SHADER_ENGINES),
        arrays_per_engine: get32(dev, DEV_ARRAYS_PER_ENGINE),
        max_engine_clock_khz: get64(dev, DEV_MAX_ENGINE_CLOCK),
        max_memory_clock_khz: get64(dev, DEV_MAX_MEMORY_CLOCK),
        cu_bitmap: bitmap(dev, DEV_CU_BITMAP),
        always_on_cu_bitmap: bitmap(dev, DEV_CU_ALWAYS_ON_BITMAP),
        enabled_rb_mask: u64::from(get32(dev, DEV_ENABLED_RB_MASK_HIGH)) << 32
            | u64::from(get32(dev, DEV_ENABLED_RB_MASK)),
        rb_pipes: get32(dev, DEV_RB_PIPES),
        ce_ram_size: get32(dev, DEV_CE_RAM_SIZE),
        wavefront_size: get32(dev, DEV_WAVEFRONT_SIZE),
        visible_vgprs: get32(dev, DEV_VISIBLE_VGPRS),
        cus_per_array: get32(dev, DEV_CU_PER_ARRAY),
        tcc_blocks: get32(dev, DEV_TCC_BLOCKS),
        gs_vgt_table_depth: get32(dev, DEV_GS_VGT_TABLE_DEPTH),
        gs_prim_buffer_depth: get32(dev, DEV_GS_PRIM_BUFFER_DEPTH),
        max_gs_waves_per_vgt: get32(dev, DEV_MAX_GS_WAVES),
        tile_steering_override: get32(dev, DEV_TILE_STEERING_OVERRIDE),
        sqc_data_cache_kb: get32(dev, DEV_SQC_DATA_CACHE_KB),
        sqc_inst_cache_kb: get32(dev, DEV_SQC_INST_CACHE_KB),
        gl1c_cache_kb: get32(dev, DEV_GL1C_CACHE_KB),
        mall_size: get64(dev, DEV_MALL_SIZE),
        gfx_version: gfx.version,
        compute_rings: compute.rings.count_ones(),
        gb_addr_config: read_register(file, GB_ADDR_CONFIG_REGISTER),
        firmware: read_firmware(file),
        subsystem: read_subsystem(device_folder),
    }
}

/// How much of the card's own video memory is free now: what amdgpu can use of it, less what is in
/// use by every program on the host. amdgpu moves what doesn't fit to system memory by itself, so a
/// full card slows down and refuses nothing, and this is how anyone learns it is filling.
pub fn read_vram_free(file: &impl AsRawFd) -> io::Result<u64> {
    let mut mem = [0u8; MEMORY_INFO_SIZE];
    query(file, MEMORY, &mut mem)?;
    Ok(vram_free(&mem))
}

fn vram_free(mem: &[u8]) -> u64 {
    get64(mem, MEM_VRAM_USABLE).saturating_sub(get64(mem, MEM_VRAM_USED))
}

/// Reads everything the backend needs about the card. One INFO call per structure. The PCI device's
/// sysfs folder, if given, supplies the little INFO doesn't.
pub fn read_device_info(file: &impl AsRawFd, device_folder: Option<&Path>) -> io::Result<DeviceInfo> {
    let mut dev = vec![0u8; DEV_INFO_SIZE];
    query(file, DEV_INFO, &mut dev)?;
    let mut mem = vec![0u8; MEMORY_INFO_SIZE];
    query(file, MEMORY, &mut mem)?;

    let gfx = query_hw_ip(file, HW_IP_GFX).unwrap_or_default();
    let compute = query_hw_ip(file, HW_IP_COMPUTE).unwrap_or_default();
    let dma = query_hw_ip(file, HW_IP_DMA).unwrap_or_default();
    let video = query_hw_ip(file, HW_IP_VCN_ENC).unwrap_or_default();
    let engines = EngineSet {
        graphics: gfx.rings != 0,
        compute: compute.rings != 0,
        dma: dma.rings != 0,
        video: false,
    };

    Ok(DeviceInfo {
        device_id: get32(&dev, DEV_DEVICE_ID) as u16,
        pci_revision: get32(&dev, DEV_PCI_REV) as u8,
        family: get32(&dev, DEV_FAMILY),
        driver_version: read_driver_version(file),
        active_compute_units: get32(&dev, DEV_CU_ACTIVE),
        is_apu: get64(&dev, DEV_IDS_FLAGS) & IDS_FLAGS_FUSION != 0,
        vram_type: get32(&dev, DEV_VRAM_TYPE),
        vram_bit_width: get32(&dev, DEV_VRAM_BIT_WIDTH),
        vram_total: get64(&mem, MEM_VRAM_TOTAL),
        visible_vram_total: get64(&mem, MEM_VISIBLE_VRAM_TOTAL),
        gtt_total: get64(&mem, MEM_GTT_TOTAL),
        va_start: get64(&dev, DEV_VA_START),
        va_end: get64(&dev, DEV_VA_MAX),
        va_alignment: u64::from(get32(&dev, DEV_VA_ALIGN)),
        counter_freq_khz: get32(&dev, DEV_GPU_COUNTER_FREQ),
        engines,
        video_ring: video.rings != 0,
        video_instances: query_hw_ip_count(file, HW_IP_VCN_ENC).unwrap_or(0),
        video_version: video.version,
        ib_alignment: IbAlignments {
            graphics: gfx.ib_alignment,
            compute: compute.ib_alignment,
            dma: dma.ib_alignment,
            video: video.ib_alignment,
        },
        details: read_details(file, &dev, gfx, compute, device_folder),
    })
}

/// The GPU's clock in nanoseconds, from the timestamp counter and the tick rate read at open time.
pub fn read_gpu_clock(file: &impl AsRawFd, counter_freq_khz: u32) -> io::Result<u64> {
    Ok(ticks_to_nanoseconds(read_gpu_ticks(file)?, counter_freq_khz))
}

/// The GPU's timestamp counter as it is, in the ticks the GPU also writes into timestamp queries
/// (100 MHz on the R9700, seen 2026-12-06 against the CPU clock in a guest).
pub fn read_gpu_ticks(file: &impl AsRawFd) -> io::Result<u64> {
    let mut reply = [0u8; 8];
    query(file, TIMESTAMP, &mut reply)?;
    Ok(u64::from_le_bytes(reply))
}

/// The counter's rate in hertz. A card that reported no rate is taken as 1 kHz, never zero.
pub fn counter_hertz(counter_freq_khz: u32) -> u64 {
    u64::from(counter_freq_khz).max(1) * 1000
}

fn ticks_to_nanoseconds(ticks: u64, counter_freq_khz: u32) -> u64 {
    (ticks as u128 * 1_000_000_000 / u128::from(counter_hertz(counter_freq_khz))) as u64
}

#[cfg(test)]
mod tests {
    use super::{
        MEM_VRAM_TOTAL, MEM_VRAM_USABLE, MEM_VRAM_USED, MEMORY_INFO_SIZE, counter_hertz,
        ticks_to_nanoseconds, vram_free,
    };

    #[test]
    fn free_video_memory_is_what_is_usable_less_what_is_used() {
        let mut mem = [0u8; MEMORY_INFO_SIZE];
        mem[MEM_VRAM_TOTAL..MEM_VRAM_TOTAL + 8].copy_from_slice(&(16u64 << 30).to_le_bytes());
        mem[MEM_VRAM_USABLE..MEM_VRAM_USABLE + 8].copy_from_slice(&(15u64 << 30).to_le_bytes());
        mem[MEM_VRAM_USED..MEM_VRAM_USED + 8].copy_from_slice(&(9u64 << 30).to_le_bytes());
        assert_eq!(vram_free(&mem), 6 << 30);
        // A reading taken while memory moves can say more is used than is usable.
        mem[MEM_VRAM_USED..MEM_VRAM_USED + 8].copy_from_slice(&(17u64 << 30).to_le_bytes());
        assert_eq!(vram_free(&mem), 0);
    }

    #[test]
    fn the_counter_rate_is_in_hertz_and_never_zero() {
        assert_eq!(counter_hertz(100_000), 100_000_000);
        assert_eq!(counter_hertz(0), 1000);
    }

    #[test]
    fn a_100_megahertz_counter_gives_ten_nanoseconds_a_tick() {
        assert_eq!(ticks_to_nanoseconds(544_403_373_957, 100_000), 5_444_033_739_570);
        assert_eq!(
            ticks_to_nanoseconds(u64::MAX / 20, 100_000),
            u64::MAX / 20 * 10,
            "no overflow on the way"
        );
    }
}
