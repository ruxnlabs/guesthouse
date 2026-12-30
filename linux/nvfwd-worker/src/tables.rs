// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NVIDIA Linux driver ABI as used by the guest, with the supplementary
//! embedded pointers and the 620 branch layout changes.

pub const RM_ALLOC_SHORT_BYTES: usize = 32;
pub const RM_ALLOC_LONG_BYTES: usize = 48;
pub const RM_ALLOC_ROOT: usize = 0;
pub const RM_ALLOC_PARENT: usize = 4;
pub const RM_ALLOC_OBJECT: usize = 8;
pub const RM_ALLOC_CLASS: usize = 12;
pub const RM_ALLOC_PARAMS: usize = 16;
pub const RM_ALLOC_RIGHTS: usize = 24;
pub const RM_ALLOC_SHORT_PARAMS_SIZE: usize = 24;
pub const RM_ALLOC_LONG_PARAMS_SIZE: usize = 32;
pub const RM_ALLOC_SHORT_STATUS: usize = 28;
pub const RM_ALLOC_LONG_STATUS: usize = 40;
pub const RM_CONTROL_BYTES: usize = 32;
pub const RM_CONTROL_CLIENT: usize = 0;
pub const RM_CONTROL_OBJECT: usize = 4;
pub const RM_CONTROL_CMD: usize = 8;
pub const RM_CONTROL_PARAMS: usize = 16;
pub const RM_CONTROL_PARAMS_SIZE: usize = 24;
pub const RM_CONTROL_STATUS: usize = 28;
pub const RM_MEMORY_BYTES: usize = 56;
pub const RM_MEMORY_ROOT: usize = 0;
pub const RM_MEMORY_PARENT: usize = 4;
pub const RM_MEMORY_OBJECT: usize = 8;
pub const RM_MEMORY_CLASS: usize = 12;
pub const RM_MEMORY_POINTER: usize = 24;
pub const RM_MEMORY_LIMIT: usize = 32;
pub const RM_MEMORY_STATUS: usize = 40;
pub const RM_MEMORY_FD: usize = 48;
pub const RM_MAP_BYTES: usize = 56;
pub const RM_MAP_CLIENT: usize = 0;
pub const RM_MAP_HMEMORY: usize = 8;
pub const RM_MAP_LINEAR: usize = 32;
pub const RM_MAP_STATUS: usize = 40;
pub const RM_MAP_FLAGS: usize = 44;
pub const RM_MAP_FD: usize = 48;
pub const RM_IDLE_COUNT: usize = 12;
pub const RM_IDLE_CLIENTS: usize = 16;
pub const RM_IDLE_DEVICES: usize = 24;
pub const RM_IDLE_CHANNELS: usize = 32;
pub const RM_OS_EVENT_FD: usize = 8;
pub const RM_EVENT_KIND: usize = 8;
pub const RM_EVENT_DATA: usize = 16;
pub const RM_XFER_BYTES: usize = 16;
pub const RM_XFER_CMD: usize = 0;
pub const RM_XFER_SIZE: usize = 4;
pub const RM_XFER_POINTER: usize = 8;
pub const ESC_RM_ALLOC_MEMORY: u32 = 0x27;
pub const ESC_RM_FREE: u32 = 0x29;
pub const ESC_RM_CONTROL: u32 = 0x2a;
pub const ESC_RM_ALLOC: u32 = 0x2b;
pub const ESC_RM_DUP_OBJECT: u32 = 0x34;
pub const ESC_RM_SHARE: u32 = 0x35;
pub const ESC_RM_IDLE_CHANNELS: u32 = 0x41;
pub const ESC_RM_VID_HEAP_CONTROL: u32 = 0x4a;
pub const ESC_RM_MAP_MEMORY: u32 = 0x4e;
pub const ESC_RM_UNMAP_MEMORY: u32 = 0x4f;
pub const ESC_RM_ALLOC_CONTEXT_DMA2: u32 = 0x54;
pub const ESC_REGISTER_FD: u32 = 201;
pub const ESC_ALLOC_OS_EVENT: u32 = 206;
pub const ESC_FREE_OS_EVENT: u32 = 207;
pub const ESC_XFER: u32 = 211;
pub const ESC_SYS_PARAMS: u32 = 214;
pub const CLASS_MEMORY_SYSTEM: u32 = 0x3e;
pub const CLASS_MEMORY_LOCAL: u32 = 0x40;
pub const CLASS_OS_DESCRIPTOR: u32 = 0x71;
pub const CLASS_OS_EVENT: u32 = 0x79;
pub const CLASS_EVENT: u32 = 0x5;
pub const RM_VID_HEAP_BYTES: usize = 184;
pub const RM_VID_HEAP_ROOT: usize = 0;
pub const RM_VID_HEAP_PARENT: usize = 4;
pub const RM_VID_HEAP_FUNCTION: usize = 8;
pub const RM_VID_HEAP_STATUS: usize = 20;
pub const RM_VID_HEAP_MEMORY: usize = 44;
pub const RM_VID_HEAP_FLAGS: usize = 52;
pub const RM_VID_HEAP_ATTR: usize = 56;
pub const RM_VID_HEAP_SIZE: usize = 88;
pub const RM_FREE_BYTES: usize = 16;
pub const RM_FREE_ROOT: usize = 0;
pub const RM_FREE_OBJECT: usize = 8;
pub const RM_FREE_STATUS: usize = 12;
pub const RM_DUP_BYTES: usize = 28;
pub const RM_DUP_CLIENT: usize = 0;
pub const RM_DUP_PARENT: usize = 4;
pub const RM_DUP_OBJECT: usize = 8;
pub const RM_DUP_SOURCE_CLIENT: usize = 12;
pub const RM_DUP_SOURCE_OBJECT: usize = 16;
pub const RM_DUP_STATUS: usize = 24;
pub const RM_DMA_BYTES: usize = 56;
pub const RM_DMA_ROOT: usize = 0;
pub const RM_DMA_PARENT: usize = 0;
pub const RM_DMA_OBJECT: usize = 8;
pub const RM_DMA_STATUS: usize = 48;
pub const RM_MEMORY_PARAMS_SIZE: usize = 64;
pub const VID_HEAP_ALLOC_SIZE: u32 = 2;
pub const ALLOC_FLAGS_VIRTUAL: u32 = 0x00080000;
pub const ATTR_LOCATION_SHIFT: u32 = 25;
pub const ATTR_LOCATION_MASK: u32 = 3;
pub const ATTR_LOCATION_VIDMEM: u32 = 0;
pub const STATUS_OK: u32 = 0;
pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0x1a;
pub const STATUS_INVALID_ARGUMENT: u32 = 0x1f;
pub const STATUS_INVALID_PARAM_STRUCT: u32 = 0x3a;
pub const STATUS_INVALID_CLASS: u32 = 0x22;
pub const STATUS_NO_MEMORY: u32 = 0x51;
pub const STATUS_NOT_SUPPORTED: u32 = 0x56;
pub const STATUS_DUPLICATE_HANDLE: u32 = 0x19;
pub const STATUS_INVALID_CLIENT: u32 = 0x23;

pub const CLASS_DISPLAY_COMMON: u32 = 0x73;
pub const CLASS_DISP_SW: u32 = 0x9072;
pub const CLASS_MEMORY_REGISTERS: u32 = 0x3f;
pub const CLASS_SENSOR_PAGE: u32 = 0xde;
pub const CTRL_SENSOR_POLL: u32 = 0xde0001;
pub const CLASS_ROOT_CLIENT: u32 = 0x41;
pub const CLASS_DEVICE: u32 = 0x80;
pub const ESC_RM_MAP_MEMORY_DMA: u32 = 0x57;
pub const UVM_INITIALIZE: u32 = 0x30000001;
pub const UVM_INIT_DISABLE_PAGEABLE_ACCESS: u64 = 4;
pub const UVM_INIT_MULTI_PROCESS_SHARING: u64 = 2;

// Control, pointer offset, count offset, count width, element width.
pub const EMBEDDED: &[(u32, usize, usize, usize, u64)] = &[
    (0x2080016e, 8, 0, 4, 32), // NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_INFO.sessionInfoTbl
    (0x20800123, 8, 0, 4, 4),  // NV2080_CTRL_CMD_GPU_GET_ENGINES.engineList
    (0x20802a01, 8, 4, 4, 1),  // NV2080_CTRL_CMD_CE_GET_CAPS.capsTbl
    (0x0080170d, 8, 0, 4, 4),  // NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST.pChannelHandleList
    (0x0080170d, 16, 0, 4, 4), // NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST.pChannelList
    (0x00000130, 8, 16, 2, 1), // NV0000_CTRL_CMD_SYSTEM_EXECUTE_ACPI_METHOD.inData
    (0x00000130, 24, 32, 2, 1), // NV0000_CTRL_CMD_SYSTEM_EXECUTE_ACPI_METHOD.outData
    (0x00730120, 8, 16, 2, 1), // NV0073_CTRL_CMD_SYSTEM_EXECUTE_ACPI_METHOD.inData
    (0x00730120, 24, 32, 2, 1), // NV0073_CTRL_CMD_SYSTEM_EXECUTE_ACPI_METHOD.outData
    (0x00801401, 8, 0, 4, 1),  // NV0080_CTRL_CMD_HOST_GET_CAPS.capsTbl
    (0x20800802, 8, 0, 4, 8),  // NV2080_CTRL_CMD_BIOS_GET_INFO.biosInfoList
    (0x20800803, 1048, 1056, 4, 1), // NV2080_CTRL_CMD_BIOS_GET_NBSI.retBuf
    (0x20800806, 16, 24, 4, 1), // NV2080_CTRL_CMD_BIOS_GET_NBSI_OBJ.retBuf
    (0x00801104, 8, 0, 4, 8),  // NV0080_CTRL_CMD_GR_GET_INFO.grInfoList
    (0x00801701, 8, 0, 4, 1),  // NV0080_CTRL_CMD_FIFO_GET_CAPS.capsTbl
    (0xa0bc0101, 24, 16, 4, 16), // NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO.timestampBuffer
    (0x83de0315, 16, 4, 4, 1), // NV83DE_CTRL_CMD_DEBUG_READ_MEMORY.buffer
    (0x83de0316, 16, 4, 4, 1), // NV83DE_CTRL_CMD_DEBUG_WRITE_MEMORY.buffer
    (0x83de0326, 0, 8, 4, 1),  // NV83DE_CTRL_CMD_DEBUG_READ_BATCH_MEMORY.pData
    (0x83de0327, 0, 8, 4, 1),  // NV83DE_CTRL_CMD_DEBUG_WRITE_BATCH_MEMORY.pData
    (0x402c0102, 24, 16, 4, 1), // NV402C_CTRL_CMD_I2C_INDEXED.pMessage
    (0x20800122, 24, 20, 4, 32), // NV2080_CTRL_CMD_GPU_EXEC_REG_OPS.regOps
    (0x20802402, 0, 12, 4, 1), // NV2080_CTRL_CMD_NVD_GET_DUMP.pBuffer
    (0x00000602, 0, 12, 4, 1), // NV0000_CTRL_CMD_NVD_GET_DUMP.pBuffer
    (0x00410110, 8, 0, 4, 8),  // NV0041_CTRL_CMD_GET_SURFACE_INFO.surfaceInfoList
    (0xa0830103, 0, 8, 4, 1),  // NVA083_CTRL_CMD_VIRTUAL_DISPLAY_GET_DEFAULT_EDID.pEdidBuffer
    (0x00801301, 8, 0, 4, 1),  // NV0080_CTRL_CMD_FB_GET_CAPS.capsTbl
    (0x00800201, 8, 0, 4, 4),  // NV0080_CTRL_CMD_GPU_GET_CLASSLIST.classList
    (0x20800124, 8, 4, 4, 4),  // NV2080_CTRL_CMD_GPU_GET_ENGINE_CLASSLIST.classList
    (0x00801102, 8, 0, 4, 1),  // NV0080_CTRL_CMD_GR_GET_CAPS.capsTbl
    (0x20800610, 16, 28, 4, 1), // NV2080_CTRL_CMD_I2C_ACCESS.data
    (0x20801201, 8, 0, 4, 8),  // NV2080_CTRL_CMD_GR_GET_INFO.grInfoList
    (0xb06f010d, 8, 4, 4, 1),  // NVB06F_CTRL_CMD_MIGRATE_ENGINE_CTX_DATA.pEngineCtxBuff
    (0xb06f010c, 8, 4, 4, 1),  // NVB06F_CTRL_CMD_GET_ENGINE_CTX_DATA.pEngineCtxBuff
    (0x20802204, 16, 24, 4, 1), // NV2080_CTRL_CMD_RC_READ_VIRTUAL_MEM.bufferPtr
    (0x208001e8, 24, 4, 4, 4), // NV2080_CTRL_CMD_GPU_RPC_GSP_TEST.data
    (0x208001f2, 8, 4, 4, 1),  // NV2080_CTRL_CMD_GSP_CRYPTO_CONTROL.inputMessage
    (0x208001f2, 24, 16, 4, 1), // NV2080_CTRL_CMD_GSP_CRYPTO_CONTROL.outputMessage
    (0x208001f2, 64, 56, 4, 1), // NV2080_CTRL_CMD_GSP_CRYPTO_CONTROL.key
    (0x208001f2, 40, 32, 4, 1), // NV2080_CTRL_CMD_GSP_CRYPTO_CONTROL.modulus
    (0x20801301, 8, 0, 4, 8),  // NV2080_CTRL_CMD_FB_GET_INFO.fbInfoList
    (0x20801802, 8, 0, 4, 8),  // NV2080_CTRL_CMD_BUS_GET_INFO.busInfoList
    (0x20800101, 8, 0, 4, 8),  // NV2080_CTRL_CMD_GPU_GET_INFO.gpuInfoList
    (0x00000101, 8, 0, 4, 1),  // NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pDriverVersionBuffer
    (0x00000101, 16, 0, 4, 1), // NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pVersionBuffer
    (0x00000101, 24, 0, 4, 1), // NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pTitleBuffer
    (0x00801b01, 8, 0, 4, 1),  // NV0080_CTRL_CMD_NVENC_GET_CAPS.capsTbl
];

pub const FD_CONTROLS: &[(u32, usize)] = &[
    (0x3d05, 16), // NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD
    (0x3d06, 0),  // NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECT_FROM_FD
    (0x3d08, 0),  // NV0000_CTRL_CMD_OS_UNIX_GET_EXPORT_OBJECT_INFO
];

// Command, payload bytes, optional signed descriptor offset.
pub const UVM_CALLS: &[(u32, usize, i32)] = &[
    (1, 24, -1),          // UVM_RESERVE_VA
    (2, 24, -1),          // UVM_RELEASE_VA
    (3, 48, -1),          // UVM_REGION_COMMIT
    (4, 24, -1),          // UVM_REGION_DECOMMIT
    (5, 48, -1),          // UVM_REGION_SET_STREAM
    (6, 16, -1),          // UVM_SET_STREAM_RUNNING
    (7, 272, -1),         // UVM_SET_STREAM_STOPPED
    (10, 8, -1),          // UVM_ADD_SESSION
    (12, 904, -1),        // UVM_ENABLE_COUNTERS
    (13, 40, -1),         // UVM_MAP_COUNTER
    (14, 40, -1),         // UVM_CREATE_EVENT_QUEUE
    (15, 8, -1),          // UVM_REMOVE_EVENT_QUEUE
    (16, 56, -1),         // UVM_MAP_EVENT_QUEUE
    (17, 16, -1),         // UVM_EVENT_CTRL
    (20, 520, -1),        // UVM_GET_GPU_UUID_TABLE
    (25, 32, 16),         // UVM_REGISTER_GPU_VASPACE
    (26, 20, -1),         // UVM_UNREGISTER_GPU_VASPACE
    (27, 56, 16),         // UVM_REGISTER_CHANNEL
    (28, 12, -1),         // UVM_UNREGISTER_CHANNEL
    (29, 36, -1),         // UVM_ENABLE_PEER_ACCESS
    (30, 36, -1),         // UVM_DISABLE_PEER_ACCESS
    (33, 9264, 9248),     // UVM_MAP_EXTERNAL_ALLOCATION
    (34, 16, -1),         // UVM_FREE
    (35, 24, -1),         // UVM_MEM_MAP
    (37, 40, 24),         // UVM_REGISTER_GPU
    (38, 20, -1),         // UVM_UNREGISTER_GPU
    (39, 8, -1),          // UVM_PAGEABLE_MEM_ACCESS
    (42, 40, -1),         // UVM_SET_PREFERRED_LOCATION
    (43, 24, -1),         // UVM_UNSET_PREFERRED_LOCATION
    (44, 24, -1),         // UVM_ENABLE_READ_DUPLICATION
    (45, 24, -1),         // UVM_DISABLE_READ_DUPLICATION
    (46, 40, -1),         // UVM_SET_ACCESSED_BY
    (47, 40, -1),         // UVM_UNSET_ACCESSED_BY
    (51, 80, -1),         // UVM_MIGRATE
    (56, 56, 44),         // UVM_TOOLS_INIT_EVENT_TRACKER
    (57, 8, -1),          // UVM_TOOLS_SET_NOTIFICATION_THRESHOLD
    (58, 16, -1),         // UVM_TOOLS_EVENT_QUEUE_ENABLE_EVENTS
    (59, 16, -1),         // UVM_TOOLS_EVENT_QUEUE_DISABLE_EVENTS
    (60, 16, -1),         // UVM_TOOLS_ENABLE_COUNTERS
    (61, 16, -1),         // UVM_TOOLS_DISABLE_COUNTERS
    (62, 40, -1),         // UVM_TOOLS_READ_PROCESS_MEMORY
    (63, 40, -1),         // UVM_TOOLS_WRITE_PROCESS_MEMORY
    (64, 16, -1),         // UVM_TOOLS_GET_PROCESSOR_UUID_TABLE
    (65, 40, -1),         // UVM_MAP_DYNAMIC_PARALLELISM_REGION
    (66, 40, -1),         // UVM_UNMAP_EXTERNAL
    (67, 4, -1),          // UVM_TOOLS_FLUSH_EVENTS
    (68, 9248, -1),       // UVM_ALLOC_SEMAPHORE_POOL
    (69, 4, -1),          // UVM_CLEAN_UP_ZOMBIE_RESOURCES
    (70, 24, -1),         // UVM_PAGEABLE_MEM_ACCESS_ON_GPU
    (71, 24, -1),         // UVM_POPULATE_PAGEABLE
    (72, 24, -1),         // UVM_VALIDATE_VA_RANGE
    (73, 24, -1),         // UVM_CREATE_EXTERNAL_RANGE
    (74, 40, -1),         // UVM_MAP_EXTERNAL_SPARSE
    (75, 8, 0),           // UVM_MM_INITIALIZE
    (78, 56, 40),         // UVM_ALLOC_DEVICE_P2P
    (79, 4, -1),          // UVM_CLEAR_ALL_ACCESS_COUNTERS
    (80, 32, -1),         // UVM_DISCARD
    (81, 80, -1),         // UVM_QUERY_RESIDENCY
    (82, 8, -1),          // UVM_IS_DMA_BUF_IMPORT_SUPPORTED
    (83, 24, -1),         // UVM_IMPORT_DMA_BUF
    (84, 40, -1),         // UVM_MAP_DMA_BUF
    (85, 40, -1),         // UVM_UNMAP_DMA_BUF
    (2047, 8, -1),        // UVM_IS_8_SUPPORTED
    (0x30000001, 16, -1), // UVM_INITIALIZE
    (0x30000002, 0, -1),  // UVM_DEINITIALIZE
];

pub const PINNED_CONTROLS: &[(u32, usize)] = &[
    (0x20808163, 4),
    (0x20802209, 4),
    (0x20809001, 8),
    (0x2080a026, 532),
    (0x20808165, 1),
    (0x2080016d, 12),
    (0x2080a028, 2192),
];

pub const CLASS_SIZES_615: &[(u32, usize)] = &[
    (0x0, 4),      // NV01_ROOT
    (0x1, 4),      // NV01_ROOT_NON_PRIV
    (0x41, 4),     // NV01_ROOT_CLIENT
    (0xf, 16),     // FABRIC_MANAGER_SESSION
    (0xf1, 32),    // NV_IMEX_SESSION
    (0x20, 4),     // NV0020_GPU_MANAGEMENT
    (0x90cd, 72),  // NV_EVENT_BUFFER
    (0x90d0, 104), // NV_OPERATIONAL_EVENT_BUFFER_BIND
    (0xda, 16),    // NV_SEMAPHORE_SURFACE
    (0x503b, 88),  // NV50_P2P
    (0x60, 4),     // NV0060_SYNC_GPU_BOOST
    (0x80, 56),    // NV01_DEVICE_0
    (0x83de, 12),  // GT200_DEBUGGER
    (0x30f1, 4),   // NV30_GSYNC
    (0xb1cc, 4),   // MAXWELL_PROFILER_CONTEXT
    (0xb2cc, 8),   // MAXWELL_PROFILER_DEVICE
    (0xb0cd, 8),   // PROFILER_DEVICE_EVENT
    (0xb0ce, 16),  // PROFILER_CONTEXT_EVENT
    (0xcdcd, 8),   // TRACE_DEVICE_EVENT
    (0xd0cd, 8),   // WPPS_CONFIG_SESSION
    (0x906f, 376), // GF100_CHANNEL_GPFIFO
    (0xa06f, 376), // KEPLER_CHANNEL_GPFIFO_A
    (0xa16f, 376), // KEPLER_CHANNEL_GPFIFO_B
    (0xb06f, 376), // MAXWELL_CHANNEL_GPFIFO_A
    (0xc06f, 376), // PASCAL_CHANNEL_GPFIFO_A
    (0xc36f, 376), // VOLTA_CHANNEL_GPFIFO_A
    (0xc46f, 376), // TURING_CHANNEL_GPFIFO_A
    (0xc56f, 376), // AMPERE_CHANNEL_GPFIFO_A
    (0xc86f, 376), // HOPPER_CHANNEL_GPFIFO_A
    (0xc96f, 376), // BLACKWELL_CHANNEL_GPFIFO_A
    (0xca6f, 376), // BLACKWELL_CHANNEL_GPFIFO_B
    (0xc574, 8),   // UVM_CHANNEL_RETAINER
    (0x9067, 12),  // FERMI_CONTEXT_SHARE_A
    (0x2080, 4),   // NV20_SUBDEVICE_0
    (0x2081, 4),   // NV2081_BINAPI
    (0x2082, 4),   // NV2082_BINAPI_PRIVILEGED
    (0xa06c, 28),  // KEPLER_CHANNEL_GROUP_A
    (0x40, 128),   // NV01_MEMORY_LOCAL_USER
    (0xc2, 24),    // NV01_MEMORY_LOCAL_PHYSICAL
    (0x50a0, 128), // NV50_MEMORY_VIRTUAL
    (0x3e, 128),   // NV01_MEMORY_SYSTEM
    (0x70, 24),    // NV01_MEMORY_VIRTUAL
    (0xfe, 24),    // NV_MEMORY_MAPPER
    (0x71, 40),    // NV01_MEMORY_SYSTEM_OS_DESCRIPTOR
    (0xc3, 4),     // NV01_MEMORY_SYNCPOINT
    (0x90ce, 128), // NV01_MEMORY_DEVICELESS
    (0xb1, 120),   // NV01_MEMORY_HW_RESOURCES
    (0x81, 152),   // NV01_MEMORY_LIST_SYSTEM
    (0x82, 152),   // NV01_MEMORY_LIST_FBMEM
    (0x83, 152),   // NV01_MEMORY_LIST_OBJECT
    (0xe0, 244),   // NV_MEMORY_EXPORT
    (0xf9, 64),    // NV_MEMORY_FABRIC_IMPORT_V2
    (0xf8, 48),    // NV_MEMORY_FABRIC
    (0xfb, 32),    // NV_MEMORY_FABRIC_IMPORTED_REF
    (0x90f1, 56),  // FERMI_VASPACE_A
    (0xfd, 80),    // NV_MEMORY_MULTICAST_FABRIC
    (0xa0bc, 20),  // NVENC_SW_SESSION
    (0xa0bd, 20),  // NVFBC_SW_SESSION
    (0xa084, 88),  // NVA084_KERNEL_HOST_VGPU_DEVICE
    (0x503c, 4),   // NV50_THIRD_PARTY_P2P
    (0xdb, 8),     // NV40_DEBUG_BUFFER
    (0xde, 8),     // RM_USER_SHARED_DATA
    (0xc661, 2),   // HOPPER_USERMODE_A
    (0xc761, 2),   // BLACKWELL_USERMODE_A
    (0xc365, 4),   // ACCESS_COUNTER_NOTIFY_BUFFER
    (0xc763, 528), // MMU_VIDMEM_ACCESS_BIT_BUFFER
    (0xc863, 528), // HOPPER_MMU_VIDMEM_ACCESS_BIT_BUFFER
    (0xc637, 16),  // AMPERE_SMC_PARTITION_REF
    (0xc638, 16),  // AMPERE_SMC_EXEC_PARTITION_REF
    (0xc639, 8),   // AMPERE_SMC_CONFIG_SESSION
    (0xc640, 8),   // AMPERE_SMC_MONITOR_SESSION
    (0x9010, 32),  // NV9010_VBLANK_CALLBACK
    (0x92, 32),    // NV0092_RG_LINE_CALLBACK
    (0xc57a, 16),  // NVC57A_CURSOR_IMM_CHANNEL_PIO
    (0xc67a, 16),  // NVC67A_CURSOR_IMM_CHANNEL_PIO
    (0xc87a, 16),  // NVC87A_CURSOR_IMM_CHANNEL_PIO
    (0xc97a, 16),  // NVC97A_CURSOR_IMM_CHANNEL_PIO
    (0xca7a, 16),  // NVCA7A_CURSOR_IMM_CHANNEL_PIO
    (0xcb7a, 16),  // NVCB7A_CURSOR_IMM_CHANNEL_PIO
    (0xcc7a, 16),  // NVCC7A_CURSOR_IMM_CHANNEL_PIO
    (0xc57b, 40),  // NVC57B_WINDOW_IMM_CHANNEL_DMA
    (0xc57d, 40),  // NVC57D_CORE_CHANNEL_DMA
    (0xc57e, 40),  // NVC57E_WINDOW_CHANNEL_DMA
    (0xc67b, 40),  // NVC67B_WINDOW_IMM_CHANNEL_DMA
    (0xc67d, 40),  // NVC67D_CORE_CHANNEL_DMA
    (0xc77d, 40),  // NVC77D_CORE_CHANNEL_DMA
    (0xc77f, 40),  // NVC77F_ANY_CHANNEL_DMA
    (0xc67e, 40),  // NVC67E_WINDOW_CHANNEL_DMA
    (0xc87b, 40),  // NVC87B_WINDOW_IMM_CHANNEL_DMA
    (0xc87d, 40),  // NVC87D_CORE_CHANNEL_DMA
    (0xc87e, 40),  // NVC87E_WINDOW_CHANNEL_DMA
    (0xc97b, 40),  // NVC97B_WINDOW_IMM_CHANNEL_DMA
    (0xc97d, 40),  // NVC97D_CORE_CHANNEL_DMA
    (0xc97e, 40),  // NVC97E_WINDOW_CHANNEL_DMA
    (0xca7b, 40),  // NVCA7B_WINDOW_IMM_CHANNEL_DMA
    (0xca7d, 40),  // NVCA7D_CORE_CHANNEL_DMA
    (0xca7e, 40),  // NVCA7E_WINDOW_CHANNEL_DMA
    (0xcb7b, 40),  // NVCB7B_WINDOW_IMM_CHANNEL_DMA
    (0xcb7d, 40),  // NVCB7D_CORE_CHANNEL_DMA
    (0xcb7e, 40),  // NVCB7E_WINDOW_CHANNEL_DMA
    (0xcc7b, 40),  // NVCC7B_WINDOW_IMM_CHANNEL_DMA
    (0xcc7d, 40),  // NVCC7D_CORE_CHANNEL_DMA
    (0xcc7e, 40),  // NVCC7E_WINDOW_CHANNEL_DMA
    (0x9072, 12),  // GF100_DISP_SW
    (0x5080, 1),   // NV50_DEFERRED_API_CLASS
    (0xb0b5, 8),   // MAXWELL_DMA_COPY_A
    (0xc0b5, 8),   // PASCAL_DMA_COPY_A
    (0xc5b5, 8),   // TURING_DMA_COPY_A
    (0xc6b5, 8),   // AMPERE_DMA_COPY_A
    (0xc7b5, 8),   // AMPERE_DMA_COPY_B
    (0xc8b5, 8),   // HOPPER_DMA_COPY_A
    (0xc9b5, 8),   // BLACKWELL_DMA_COPY_A
    (0xcab5, 8),   // BLACKWELL_DMA_COPY_B
    (0xb8b0, 12),  // NVB8B0_VIDEO_DECODER
    (0xc4b0, 12),  // NVC4B0_VIDEO_DECODER
    (0xc6b0, 12),  // NVC6B0_VIDEO_DECODER
    (0xc7b0, 12),  // NVC7B0_VIDEO_DECODER
    (0xc9b0, 12),  // NVC9B0_VIDEO_DECODER
    (0xcdb0, 12),  // NVCDB0_VIDEO_DECODER
    (0xceb0, 12),  // NVCEB0_VIDEO_DECODER
    (0xcfb0, 12),  // NVCFB0_VIDEO_DECODER
    (0xd1b0, 12),  // NVD1B0_VIDEO_DECODER
    (0xd2b0, 12),  // NVD2B0_VIDEO_DECODER
    (0xb8d1, 12),  // NVB8D1_VIDEO_NVJPG
    (0xc4d1, 12),  // NVC4D1_VIDEO_NVJPG
    (0xc9d1, 12),  // NVC9D1_VIDEO_NVJPG
    (0xcdd1, 12),  // NVCDD1_VIDEO_NVJPG
    (0xced0, 12),  // NVCED0_VIDEO_NVJPG
    (0xcfd1, 12),  // NVCFD1_VIDEO_NVJPG
    (0xd2d1, 12),  // NVD2D1_VIDEO_NVJPG
    (0xb8fa, 12),  // NVB8FA_VIDEO_OFA
    (0xc6fa, 12),  // NVC6FA_VIDEO_OFA
    (0xc7fa, 12),  // NVC7FA_VIDEO_OFA
    (0xc9fa, 12),  // NVC9FA_VIDEO_OFA
    (0xcdfa, 12),  // NVCDFA_VIDEO_OFA
    (0xcefa, 12),  // NVCEFA_VIDEO_OFA
    (0xcffa, 12),  // NVCFFA_VIDEO_OFA
    (0xd1fa, 12),  // NVD1FA_VIDEO_OFA
    (0xd2fa, 12),  // NVD2FA_VIDEO_OFA
    (0xd1b7, 12),  // NVD1B7_VIDEO_ENCODER
    (0xc4b7, 12),  // NVC4B7_VIDEO_ENCODER
    (0xb4b7, 12),  // NVB4B7_VIDEO_ENCODER
    (0xc7b7, 12),  // NVC7B7_VIDEO_ENCODER
    (0xc9b7, 12),  // NVC9B7_VIDEO_ENCODER
    (0xceb7, 12),  // NVCEB7_VIDEO_ENCODER
    (0xcfb7, 12),  // NVCFB7_VIDEO_ENCODER
    (0xc697, 16),  // AMPERE_A
    (0xc6c0, 16),  // AMPERE_COMPUTE_A
    (0xc797, 16),  // AMPERE_B
    (0xc7c0, 16),  // AMPERE_COMPUTE_B
    (0xc997, 16),  // ADA_A
    (0xc9c0, 16),  // ADA_COMPUTE_A
    (0xcb97, 16),  // HOPPER_A
    (0xcbc0, 16),  // HOPPER_COMPUTE_A
    (0xcd97, 16),  // BLACKWELL_A
    (0xcdc0, 16),  // BLACKWELL_COMPUTE_A
    (0xcd40, 16),  // BLACKWELL_INLINE_TO_MEMORY_A
    (0xce97, 16),  // BLACKWELL_B
    (0xcec0, 16),  // BLACKWELL_COMPUTE_B
    (0x902d, 16),  // FERMI_TWOD_A
    (0xa140, 16),  // KEPLER_INLINE_TO_MEMORY_B
    (0xc597, 16),  // TURING_A
    (0xc5c0, 16),  // TURING_COMPUTE_A
    (0x2, 32),     // NV01_CONTEXT_DMA
    (0x5, 24),     // NV01_EVENT
    (0x79, 24),    // NV01_EVENT_OS_EVENT
    (0x78, 24),    // NV01_EVENT_KERNEL_CALLBACK
    (0x7e, 24),    // NV01_EVENT_KERNEL_CALLBACK_EX
    (0xcb33, 4),   // NV_CONFIDENTIAL_COMPUTE
    (0x50, 24),    // NV_CE_UTILS
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Branch {
    #[default]
    V615,
    V620,
}
impl Branch {
    pub fn class_size(self, class: u32) -> usize {
        // class_tables_620.h adds one class and changes two sizes.
        match (self, class) {
            (Self::V620, 0x77cc) => 8,
            (Self::V620, 0x9067) => 16,
            (Self::V620, 0xa06c) => 32,
            _ => CLASS_SIZES_615.iter().find(|row| row.0 == class).map_or(0, |row| row.1),
        }
    }
}
