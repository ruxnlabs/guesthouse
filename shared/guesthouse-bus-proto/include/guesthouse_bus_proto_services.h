/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0 OR MIT
 *
 * Guesthouse-Bus v1.0 wire ABI definitions for Guesthouse-FS (Service 3),
 * Guesthouse-Net (Service 5), and Guesthouse-Audio (Service 6).
 *
 * Included automatically by guesthouse_bus_proto.h inside its extern "C" block.
 * Mirrors shared/guesthouse-bus-proto/src/services.rs byte-for-byte.
 */

#ifndef GUESTHOUSE_BUS_PROTO_SERVICES_H
#define GUESTHOUSE_BUS_PROTO_SERVICES_H 1

#ifndef GUESTHOUSE_BUS_PROTO_H
#error "Include guesthouse_bus_proto.h instead of guesthouse_bus_proto_services.h directly"
#endif

/* ------------------------------------------------------------------------
 * Service 3 (FS) BAR 4 Slice Sub-Layout (26 MiB at BAR4 + 0x0001_0000)
 *
 *   [0x0000_0000 .. 0x018a_0000): Exact struct ghfs_shm from wire.h
 *                                 (mapped at offset 0 by guesthouse-fsd --shm)
 *   [0x018a_0000 .. 0x0190_0000): 384 KiB guard gap
 *   [0x0190_0000 .. 0x0190_4000): struct gh_fs_ctrl_header (Page 0 of ctrl)
 *   [0x0190_4000 .. 0x0190_8000): Request descriptor ring (64 x 32 B at +512)
 *   [0x0190_8000 .. 0x0190_c000): Reply descriptor ring   (64 x 32 B at +512)
 *   [0x0190_c000 .. 0x0191_0000): Notify descriptor ring  (64 x 32 B at +512)
 * ------------------------------------------------------------------------ */

/* Geometry mirrors of mac/fsd/src/wire.h (struct ghfs_shm) */
#define GH_FS_GHFS_SHM_MAGIC          0x4b4f534d46533032ULL /* "KOSMFS02" */
#define GH_FS_GHFS_SHM_VERSION        2u
#define GH_FS_GHFS_SHM_SIZE           0x018a0000u /* 25,821,184 B */
#define GH_FS_DEPTH                   32u
#define GH_FS_SLOT_BYTES              (528u * 1024u) /* 540,672 B */
#define GH_FS_SLOT_MAX_READ           (512u * 1024u) /* 524,288 B */
#define GH_FS_MAX_WRITE               (256u * 1024u) /* 262,144 B */
#define GH_FS_MAX_READ                (8u * 1024u * 1024u) /* 8 MiB */
#define GH_FS_JUMBO_BYTES             (8u * 1024u * 1024u + 16u * 1024u) /* 8,404,992 B */
#define GH_FS_INVAL_RING              64u
#define GH_FS_INVAL_PATH_MAX          1024u
#define GH_FS_NOTIFY_RING             64u
#define GH_FS_NOTIFY_BYTES            512u

/* Exact byte offsets inside struct ghfs_shm */
#define GH_FS_GHFS_HDR_OFF            0x00000000u
#define GH_FS_GHFS_INVAL_PATHS_OFF    0x00004000u /* +16 KiB */
#define GH_FS_GHFS_NOTIFY_BUFS_OFF    0x00014000u /* +80 KiB */
#define GH_FS_GHFS_SLOTS_OFF          0x0001c000u /* +112 KiB */
#define GH_FS_GHFS_JUMBO_OFF          0x0109c000u /* +17,416,192 B */

/* Control header & guest/host descriptor rings inside trailing 1 MiB */
#define GH_FS_CTRL_MAGIC              0x4b46534du /* "KFSM" */
#define GH_FS_CTRL_VERSION            1u
#define GH_FS_TAG_LEN                 32u

#define GH_FS_F_WRITABLE              (1u << 0)
#define GH_FS_F_PROJECT               (1u << 1)
#define GH_FS_F_NOFLUSH               (1u << 2)
#define GH_FS_F_QUARANTINE            (1u << 3)

#define GH_FS_QUEUE_REQ               0u
#define GH_FS_QUEUE_NOTIFY            1u
#define GH_FS_NUM_QUEUES              2u

#define GH_FS_CTRL_OFF                0x01900000u
#define GH_FS_REQ_RING_OFF            0x01904000u
#define GH_FS_REP_RING_OFF            0x01908000u
#define GH_FS_NOTIFY_RING_OFF         0x0190c000u
#define GH_FS_RING_REGION_SIZE        0x00004000u /* 16 KiB per ring */
#define GH_FS_RING_CAPACITY           64u
#define GH_FS_RING_DESC_OFF           512u        /* sizeof(struct gh_ring_hdr) */

#define GH_FS_REQ_F_JUMBO             (1u << 0)
#define GH_FS_REQ_F_FORGET            (1u << 1)
#define GH_FS_REP_F_JUMBO             (1u << 0)

static inline uint32_t gh_fs_slot_offset(uint16_t slot)
{
	return GH_FS_GHFS_SLOTS_OFF + (uint32_t)slot * GH_FS_SLOT_BYTES;
}

static inline uint32_t gh_fs_inval_path_offset(uint16_t slot)
{
	return GH_FS_GHFS_INVAL_PATHS_OFF + (uint32_t)slot * GH_FS_INVAL_PATH_MAX;
}

static inline uint32_t gh_fs_notify_buf_offset(uint16_t slot)
{
	return GH_FS_GHFS_NOTIFY_BUFS_OFF + (uint32_t)slot * GH_FS_NOTIFY_BYTES;
}

/* FS control header at GH_FS_CTRL_OFF (256 bytes, fits inside 16 KiB page). */
struct gh_fs_ctrl_header {
	uint32_t magic;           /* GH_FS_CTRL_MAGIC ("KFSM") */
	uint32_t version;         /* GH_FS_CTRL_VERSION (1) */
	uint32_t flags;           /* GH_FS_F_* */
	uint32_t cache_ms;        /* FUSE attr/entry cache timeout in ms */
	uint32_t max_read;        /* negotiated max read bytes */
	uint32_t max_write;       /* negotiated max write bytes */
	uint32_t depth;           /* slot count (GH_FS_DEPTH = 32) */
	uint32_t pad0;            /* explicit alignment padding, 0 */
	uint64_t fsd_epoch;       /* atomic: monotonic fsd lifecycle epoch */
	uint64_t host_restarts;   /* atomic: count of fsd restarts */
	uint32_t req_ring_off;    /* GH_FS_REQ_RING_OFF */
	uint32_t rep_ring_off;    /* GH_FS_REP_RING_OFF */
	uint32_t notify_ring_off; /* GH_FS_NOTIFY_RING_OFF */
	uint32_t slots_off;       /* GH_FS_GHFS_SLOTS_OFF */
	uint32_t jumbo_off;       /* GH_FS_GHFS_JUMBO_OFF */
	uint32_t notify_bufs_off; /* GH_FS_GHFS_NOTIFY_BUFS_OFF */
	uint8_t  tag[GH_FS_TAG_LEN]; /* NUL-padded mount tag (e.g. "guesthouse") */
	uint8_t  reserved[152];
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_fs_ctrl_header) == 256, "gh_fs_ctrl_header size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, magic) == 0, "fs_ctrl.magic");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, version) == 4, "fs_ctrl.version");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, flags) == 8, "fs_ctrl.flags");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, cache_ms) == 12, "fs_ctrl.cache_ms");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, max_read) == 16, "fs_ctrl.max_read");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, max_write) == 20, "fs_ctrl.max_write");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, depth) == 24, "fs_ctrl.depth");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, pad0) == 28, "fs_ctrl.pad0");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, fsd_epoch) == 32, "fs_ctrl.fsd_epoch");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, host_restarts) == 40, "fs_ctrl.host_restarts");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, req_ring_off) == 48, "fs_ctrl.req_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, rep_ring_off) == 52, "fs_ctrl.rep_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, notify_ring_off) == 56, "fs_ctrl.notify_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, slots_off) == 60, "fs_ctrl.slots_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, jumbo_off) == 64, "fs_ctrl.jumbo_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, notify_bufs_off) == 68, "fs_ctrl.notify_bufs_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, tag) == 72, "fs_ctrl.tag");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_ctrl_header, reserved) == 104, "fs_ctrl.reserved");

/* FS request descriptor (32 bytes, guest -> host). */
struct gh_fs_req_desc {
	uint64_t token;
	uint32_t len;
	uint32_t aux;
	uint16_t slot;
	uint16_t flags;    /* GH_FS_REQ_F_* */
	uint32_t pad;
	uint64_t reserved;
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_fs_req_desc) == 32, "gh_fs_req_desc size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, token) == 0, "fs_req.token");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, len) == 8, "fs_req.len");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, aux) == 12, "fs_req.aux");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, slot) == 16, "fs_req.slot");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, flags) == 18, "fs_req.flags");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, pad) == 20, "fs_req.pad");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_req_desc, reserved) == 24, "fs_req.reserved");

/* FS reply descriptor (32 bytes, host -> guest). */
struct gh_fs_rep_desc {
	uint64_t token;
	uint32_t len;
	int32_t  error;    /* 0 or negative Linux errno */
	uint16_t slot;
	uint16_t flags;    /* GH_FS_REP_F_* */
	uint32_t pad;
	uint64_t reserved;
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_fs_rep_desc) == 32, "gh_fs_rep_desc size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, token) == 0, "fs_rep.token");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, len) == 8, "fs_rep.len");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, error) == 12, "fs_rep.error");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, slot) == 16, "fs_rep.slot");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, flags) == 18, "fs_rep.flags");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, pad) == 20, "fs_rep.pad");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_rep_desc, reserved) == 24, "fs_rep.reserved");

/* FS async notify descriptor (32 bytes, host -> guest). */
struct gh_fs_notify_desc {
	uint64_t seq;
	uint32_t len;
	int32_t  notify_code; /* FUSE_NOTIFY_* code */
	uint16_t slot;
	uint16_t flags;
	uint32_t pad;
	uint64_t reserved;
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_fs_notify_desc) == 32, "gh_fs_notify_desc size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, seq) == 0, "fs_notify.seq");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, len) == 8, "fs_notify.len");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, notify_code) == 12, "fs_notify.notify_code");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, slot) == 16, "fs_notify.slot");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, flags) == 18, "fs_notify.flags");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, pad) == 20, "fs_notify.pad");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_fs_notify_desc, reserved) == 24, "fs_notify.reserved");

/* ------------------------------------------------------------------------
 * Service 5 (Net) BAR 4 Slice Sub-Layout (16 MiB at BAR4 + 0x02a1_0000)
 *
 *   [0x0000_0000 .. 0x0000_4000): struct gh_net_header (Page 0)
 *   [0x0000_4000 .. 0x0004_4000): 8 x 32 KiB control ring regions:
 *                                 TX 0..3 at 0x0000_4000 + q * 0x8000
 *                                 RX 0..3 at 0x0002_4000 + q * 0x8000
 *     Each 32 KiB ring region:
 *       +0x0000 .. +0x0200: struct gh_ring_hdr     (512 B)
 *       +0x0200 .. +0x0280: struct gh_net_ring_ctrl (128 B)
 *       +0x0280 .. +0x4280: 512 x struct gh_net_desc (16,384 B)
 *   [0x0004_4000 .. 0x00f4_4000): Circular packet data arenas (15 MiB total)
 *                                 2Q: 4 x 0x003c_0000 (3,932,160 B each)
 *                                 4Q: 8 x 0x001e_0000 (1,966,080 B each)
 *
 * Doorbell Page 5 queues:
 *   0..3 = TX kick (queue q), 4..7 = RX replenish/kick (queue 4 + q).
 * MSI-X vectors:
 *   16..19 = RX queues 0..3, 20..23 = TX queues 0..3.
 * ------------------------------------------------------------------------ */

#define GH_NET_MAGIC                  0x4b4e4554u /* "KNET" */
#define GH_NET_VERSION                1u
#define GH_NET_MAX_QUEUES             4u
#define GH_NET_DEFAULT_QUEUES         2u
#define GH_NET_TX_QUEUE_BASE          0u
#define GH_NET_RX_QUEUE_BASE          4u
#define GH_NET_MAX_DOORBELL_QUEUES    (GH_NET_MAX_QUEUES * 2u)
#define GH_NET_RING_ENTRIES           512u

#define GH_NET_MIN_MTU                68u
#define GH_NET_DEFAULT_MTU            32768u
#define GH_NET_MAX_MTU                65535u
#define GH_NET_MIN_FRAME_LEN          14u
#define GH_NET_MAX_FRAME_LEN          65535u
#define GH_NET_ARENA_ALIGN            64u

/* Feature flags in gh_net_header.features */
#define GH_NET_F_CSUM                 (1u << 0)
#define GH_NET_F_TSO4                 (1u << 1)
#define GH_NET_F_TSO6                 (1u << 2)
#define GH_NET_F_GRO                  (1u << 3)
#define GH_NET_F_MTU                  (1u << 4)
#define GH_NET_F_HOST_LOOPBACK_OFF    (1u << 5)

/* Link state bits in gh_net_header.link_state */
#define GH_NET_LINK_UP                (1u << 0)

/* Descriptor flags in gh_net_desc.flags */
#define GH_NET_DESC_F_NEEDS_CSUM      (1u << 0)
#define GH_NET_DESC_F_DATA_VALID      (1u << 1)
#define GH_NET_DESC_F_GSO_TCPV4       (1u << 2)
#define GH_NET_DESC_F_GSO_TCPV6       (1u << 3)
#define GH_NET_DESC_F_WRAPPED         (1u << 4)

/*
 * IPv4 addresses in gh_net_header and GuesthouseBusNetGuestFwd are stored as
 * host-order packed big-endian integers: (a << 24) | (b << 16) | (c << 8) | d
 * (matching Rust Ipv4Addr::to_bits() and C htonl() input).
 */
#define GH_NET_IPV4(a, b, c, d) \
	(((uint32_t)(a) << 24) | ((uint32_t)(b) << 16) | ((uint32_t)(c) << 8) | (uint32_t)(d))

#define GH_NET_DEFAULT_GUEST_IPV4     GH_NET_IPV4(10, 0, 2, 15)   /* 0x0a00020f */
#define GH_NET_DEFAULT_GW_IPV4        GH_NET_IPV4(10, 0, 2, 2)    /* 0x0a000202 */
#define GH_NET_DEFAULT_DNS_IPV4       GH_NET_IPV4(10, 0, 2, 3)    /* 0x0a000203 */
#define GH_NET_DEFAULT_MASK_IPV4      GH_NET_IPV4(255, 255, 255, 0) /* 0xffffff00 */

#define GH_NET_HDR_OFF                0x00000000u
#define GH_NET_RINGS_BASE_OFF         0x00004000u
#define GH_NET_RING_REGION_SIZE       0x00008000u /* 32 KiB per ring */
#define GH_NET_RING_CTRL_OFF          512u        /* sizeof(struct gh_ring_hdr) */
#define GH_NET_RING_DESC_OFF          640u        /* 512 + sizeof(struct gh_net_ring_ctrl) */
#define GH_NET_ARENAS_BASE_OFF        0x00044000u
#define GH_NET_ARENAS_TOTAL_SIZE      0x00f00000u /* 15 MiB total */
#define GH_NET_ARENA_SIZE_1Q          0x00780000u /* 2 x 7.5 MiB */
#define GH_NET_ARENA_SIZE_2Q          0x003c0000u /* 4 x 3.75 MiB (3,932,160 B) */
#define GH_NET_ARENA_SIZE_3Q          0x00280000u /* 6 x 2.5 MiB */
#define GH_NET_ARENA_SIZE_4Q          0x001e0000u /* 8 x 1.875 MiB (1,966,080 B) */

static inline uint32_t gh_net_tx_queue(uint32_t q)
{
	return GH_NET_TX_QUEUE_BASE + q;
}

static inline uint32_t gh_net_rx_queue(uint32_t q)
{
	return GH_NET_RX_QUEUE_BASE + q;
}

static inline uint32_t gh_net_tx_ring_offset(uint32_t q)
{
	return GH_NET_RINGS_BASE_OFF + q * GH_NET_RING_REGION_SIZE;
}

static inline uint32_t gh_net_rx_ring_offset(uint32_t q)
{
	return GH_NET_RINGS_BASE_OFF + (GH_NET_MAX_QUEUES + q) * GH_NET_RING_REGION_SIZE;
}

/* Net slice Page 0 header (256 bytes, fits inside 16 KiB page). */
struct gh_net_header {
	uint32_t magic;                             /* GH_NET_MAGIC ("KNET") */
	uint32_t version;                           /* GH_NET_VERSION (1) */
	uint32_t features;                          /* GH_NET_F_* */
	uint32_t link_state;                        /* GH_NET_LINK_UP */
	uint32_t mtu;                               /* default 32768, max 65535 */
	uint16_t num_queues;                        /* active TX/RX queue pairs (1..4) */
	uint16_t ring_entries;                      /* GH_NET_RING_ENTRIES (512) */
	uint8_t  mac[6];                            /* guest NIC MAC address */
	uint16_t pad0;                              /* explicit alignment padding, 0 */
	uint32_t tx_ring_off[GH_NET_MAX_QUEUES];  /* TX ring offsets in BAR 4 Net slice */
	uint32_t rx_ring_off[GH_NET_MAX_QUEUES];  /* RX ring offsets in BAR 4 Net slice */
	uint32_t tx_arena_off[GH_NET_MAX_QUEUES]; /* TX data arena offsets */
	uint32_t rx_arena_off[GH_NET_MAX_QUEUES]; /* RX data arena offsets */
	uint32_t tx_arena_size;                     /* byte size of each TX arena */
	uint32_t rx_arena_size;                     /* byte size of each RX arena */
	uint32_t guest_ipv4;                        /* packed BE host-order IPv4 hint */
	uint32_t gw_ipv4;                           /* packed BE host-order gateway IPv4 */
	uint32_t dns_ipv4;                          /* packed BE host-order DNS IPv4 */
	uint32_t mask_ipv4;                         /* packed BE host-order netmask */
	uint8_t  reserved[136];                     /* [0] is between a VMM and its net helper; not for drivers */
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_net_header) == 256, "gh_net_header size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, magic) == 0, "net_hdr.magic");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, version) == 4, "net_hdr.version");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, features) == 8, "net_hdr.features");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, link_state) == 12, "net_hdr.link_state");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, mtu) == 16, "net_hdr.mtu");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, num_queues) == 20, "net_hdr.num_queues");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, ring_entries) == 22, "net_hdr.ring_entries");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, mac) == 24, "net_hdr.mac");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, pad0) == 30, "net_hdr.pad0");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, tx_ring_off) == 32, "net_hdr.tx_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, rx_ring_off) == 48, "net_hdr.rx_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, tx_arena_off) == 64, "net_hdr.tx_arena_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, rx_arena_off) == 80, "net_hdr.rx_arena_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, tx_arena_size) == 96, "net_hdr.tx_arena_size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, rx_arena_size) == 100, "net_hdr.rx_arena_size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, guest_ipv4) == 104, "net_hdr.guest_ipv4");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, gw_ipv4) == 108, "net_hdr.gw_ipv4");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, dns_ipv4) == 112, "net_hdr.dns_ipv4");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, mask_ipv4) == 116, "net_hdr.mask_ipv4");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_header, reserved) == 120, "net_hdr.reserved");

/* Per-ring arena consumer cursor and counters (128 bytes = 1 cache line at +512). */
struct gh_net_ring_ctrl {
	uint32_t arena_tail; /* atomic consumer byte cursor into queue data arena */
	uint32_t pad0;
	uint64_t packets;    /* atomic completed packet counter */
	uint64_t bytes;      /* atomic completed byte counter */
	uint64_t drops;      /* atomic dropped packet counter */
	uint8_t  reserved[96];
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_net_ring_ctrl) == 128, "gh_net_ring_ctrl size");
GH_BUS_STATIC_ASSERT(sizeof(struct gh_net_ring_ctrl) == GH_BUS_CACHE_LINE, "net_ring_ctrl 1 line");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, arena_tail) == 0, "net_ctrl.arena_tail");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, pad0) == 4, "net_ctrl.pad0");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, packets) == 8, "net_ctrl.packets");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, bytes) == 16, "net_ctrl.bytes");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, drops) == 24, "net_ctrl.drops");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_ring_ctrl, reserved) == 32, "net_ctrl.reserved");

/* Packet descriptor (32 bytes, 512 entries per ring starting at +640). */
struct gh_net_desc {
	uint32_t data_off;    /* 64 B aligned byte offset into queue circular data arena */
	uint32_t data_len;    /* Ethernet frame length in bytes (14..=65535) */
	uint32_t arena_next;  /* producer arena cursor immediately after this frame */
	uint16_t flags;       /* GH_NET_DESC_F_* */
	uint16_t hdr_len;     /* L2+L3+L4 header length for GSO/TSO */
	uint16_t csum_start;  /* byte offset from frame start where checksum begins */
	uint16_t csum_offset; /* byte offset from csum_start to write checksum */
	uint16_t gso_size;    /* MSS for TSO/GSO */
	uint16_t pad;
	uint64_t reserved;
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_net_desc) == 32, "gh_net_desc size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, data_off) == 0, "net_desc.data_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, data_len) == 4, "net_desc.data_len");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, arena_next) == 8, "net_desc.arena_next");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, flags) == 12, "net_desc.flags");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, hdr_len) == 14, "net_desc.hdr_len");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, csum_start) == 16, "net_desc.csum_start");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, csum_offset) == 18, "net_desc.csum_offset");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, gso_size) == 20, "net_desc.gso_size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, pad) == 22, "net_desc.pad");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_net_desc, reserved) == 24, "net_desc.reserved");

/* ------------------------------------------------------------------------
 * Service 6 (Audio) BAR 4 Slice Sub-Layout (2 MiB at BAR4 + 0x03a1_0000)
 *
 *   [0x0000_0000 .. 0x0000_4000): struct gh_audio_header (Page 0)
 *   [0x0001_0000 .. 0x0009_4000): Playback byte-stream ring
 *                                 (+0x0000 gh_ring_hdr, +0x4000 512 KiB PCM)
 *   [0x000a_0000 .. 0x0012_4000): Capture byte-stream ring
 *                                 (+0x0000 gh_ring_hdr, +0x4000 512 KiB PCM)
 *
 * Doorbell Page 6 queues: 0 = playback kick/state, 1 = capture kick/state.
 * MSI-X vectors: 24 = playback, 25 = capture.
 * ------------------------------------------------------------------------ */

#define GH_AUDIO_MAGIC                0x4b415544u /* "KAUD" */
#define GH_AUDIO_VERSION              1u

#define GH_AUDIO_CAP_PLAYBACK         (1u << 0)
#define GH_AUDIO_CAP_CAPTURE          (1u << 1)
#define GH_AUDIO_CAP_FMT_S16_LE       (1u << 2)
#define GH_AUDIO_CAP_FMT_F32_LE       (1u << 3)

#define GH_AUDIO_FMT_S16_LE           1u
#define GH_AUDIO_FMT_F32_LE           2u

#define GH_AUDIO_DEFAULT_RATE         48000u
#define GH_AUDIO_DEFAULT_CHANNELS     2u
#define GH_AUDIO_DEFAULT_PERIOD_FRAMES 256u
#define GH_AUDIO_DEFAULT_VOLUME       204u
#define GH_AUDIO_MAX_VOLUME           255u

#define GH_AUDIO_QUEUE_PLAYBACK       0u
#define GH_AUDIO_QUEUE_CAPTURE        1u
#define GH_AUDIO_NUM_QUEUES           2u

#define GH_AUDIO_HDR_OFF              0x00000000u
#define GH_AUDIO_RING_DATA_OFF        GH_BUS_PAGE_SIZE /* 0x4000 (16 KiB) */
#define GH_AUDIO_PLAYBACK_RING_OFF    0x00010000u
#define GH_AUDIO_PLAYBACK_RING_CAP    0x00080000u /* 512 KiB PCM */
#define GH_AUDIO_PLAYBACK_REGION_SIZE 0x00084000u /* 16 KiB hdr + 512 KiB PCM */
#define GH_AUDIO_CAPTURE_RING_OFF     0x000a0000u
#define GH_AUDIO_CAPTURE_RING_CAP     0x00080000u /* 512 KiB PCM */
#define GH_AUDIO_CAPTURE_REGION_SIZE  0x00084000u /* 16 KiB hdr + 512 KiB PCM */

/* Audio slice Page 0 header (256 bytes, fits inside 16 KiB page). */
struct gh_audio_header {
	uint32_t magic;                  /* GH_AUDIO_MAGIC ("KAUD") */
	uint32_t version;                /* GH_AUDIO_VERSION (1) */
	uint32_t capabilities;           /* GH_AUDIO_CAP_* */
	uint32_t playback_rate;          /* default 48000 Hz */
	uint16_t playback_channels;      /* default 2 */
	uint16_t playback_format;        /* GH_AUDIO_FMT_* */
	uint32_t playback_period_frames; /* default 256 */
	uint32_t capture_rate;           /* default 48000 Hz */
	uint16_t capture_channels;       /* default 2 */
	uint16_t capture_format;         /* GH_AUDIO_FMT_* */
	uint32_t capture_period_frames;  /* default 256 */
	uint32_t mixer_volume;           /* atomic 0..=255, default 204 */
	uint32_t mixer_muted;            /* atomic 0 | 1 */
	uint32_t playback_active;        /* atomic guest->host: 0=stopped, 1=running */
	uint32_t capture_active;         /* atomic guest->host: 0=stopped, 1=running */
	uint32_t host_playback_running;  /* atomic host->guest: 1 while AudioUnit active */
	uint32_t host_capture_running;   /* atomic host->guest: 1 while capture active */
	uint32_t playback_ring_off;      /* GH_AUDIO_PLAYBACK_RING_OFF */
	uint32_t playback_ring_cap;      /* GH_AUDIO_PLAYBACK_RING_CAP */
	uint32_t capture_ring_off;       /* GH_AUDIO_CAPTURE_RING_OFF */
	uint32_t capture_ring_cap;       /* GH_AUDIO_CAPTURE_RING_CAP */
	uint32_t pad0;                   /* explicit alignment padding, 0 */
	uint64_t playback_frames_consumed; /* atomic */
	uint64_t playback_underruns;       /* atomic */
	uint64_t capture_frames_produced;  /* atomic */
	uint64_t capture_overruns;         /* atomic */
	uint8_t  reserved[144];
};

GH_BUS_STATIC_ASSERT(sizeof(struct gh_audio_header) == 256, "gh_audio_header size");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, magic) == 0, "audio_hdr.magic");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, version) == 4, "audio_hdr.version");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capabilities) == 8, "audio_hdr.capabilities");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_rate) == 12, "audio_hdr.playback_rate");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_channels) == 16, "audio_hdr.playback_channels");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_format) == 18, "audio_hdr.playback_format");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_period_frames) == 20, "audio_hdr.playback_period_frames");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_rate) == 24, "audio_hdr.capture_rate");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_channels) == 28, "audio_hdr.capture_channels");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_format) == 30, "audio_hdr.capture_format");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_period_frames) == 32, "audio_hdr.capture_period_frames");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, mixer_volume) == 36, "audio_hdr.mixer_volume");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, mixer_muted) == 40, "audio_hdr.mixer_muted");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_active) == 44, "audio_hdr.playback_active");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_active) == 48, "audio_hdr.capture_active");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, host_playback_running) == 52, "audio_hdr.host_playback_running");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, host_capture_running) == 56, "audio_hdr.host_capture_running");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_ring_off) == 60, "audio_hdr.playback_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_ring_cap) == 64, "audio_hdr.playback_ring_cap");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_ring_off) == 68, "audio_hdr.capture_ring_off");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_ring_cap) == 72, "audio_hdr.capture_ring_cap");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, pad0) == 76, "audio_hdr.pad0");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_frames_consumed) == 80, "audio_hdr.playback_frames_consumed");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, playback_underruns) == 88, "audio_hdr.playback_underruns");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_frames_produced) == 96, "audio_hdr.capture_frames_produced");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, capture_overruns) == 104, "audio_hdr.capture_overruns");
GH_BUS_STATIC_ASSERT(offsetof(struct gh_audio_header, reserved) == 112, "audio_hdr.reserved");

/* ------------------------------------------------------------------------
 * Service 3 (FS), Service 5 (Net), and Service 6 (Audio) Layout Invariants
 * ------------------------------------------------------------------------ */

/* Service 3 (FS) BAR 4 slice sub-layout invariants */
GH_BUS_STATIC_ASSERT((uint64_t)GH_FS_GHFS_SHM_SIZE == GH_BUS_GHFS_SHM_MIN_SIZE,
                       "fs ghfs_shm size matches minimum");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_HDR_OFF + GH_BUS_PAGE_SIZE == GH_FS_GHFS_INVAL_PATHS_OFF,
                       "ghfs hdr -> inval_paths");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_INVAL_PATHS_OFF + GH_FS_INVAL_RING * GH_FS_INVAL_PATH_MAX ==
                       GH_FS_GHFS_NOTIFY_BUFS_OFF, "ghfs inval_paths -> notify_bufs");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_NOTIFY_BUFS_OFF + GH_FS_NOTIFY_RING * GH_FS_NOTIFY_BYTES ==
                       GH_FS_GHFS_SLOTS_OFF, "ghfs notify_bufs -> slots");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_SLOTS_OFF + GH_FS_DEPTH * GH_FS_SLOT_BYTES ==
                       GH_FS_GHFS_JUMBO_OFF, "ghfs slots -> jumbo");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_JUMBO_OFF + GH_FS_JUMBO_BYTES == GH_FS_GHFS_SHM_SIZE,
                       "ghfs jumbo -> shm end");
GH_BUS_STATIC_ASSERT(GH_FS_GHFS_SHM_SIZE <= GH_FS_CTRL_OFF,
                       "fs ctrl page does not overlap ghfs_shm");
GH_BUS_STATIC_ASSERT((GH_FS_CTRL_OFF % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_FS_REQ_RING_OFF % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_FS_REP_RING_OFF % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_FS_NOTIFY_RING_OFF % GH_BUS_PAGE_SIZE) == 0u,
                       "fs ctrl and rings 16 KiB aligned");
GH_BUS_STATIC_ASSERT(GH_FS_CTRL_OFF + GH_BUS_PAGE_SIZE == GH_FS_REQ_RING_OFF &&
                       GH_FS_REQ_RING_OFF + GH_FS_RING_REGION_SIZE == GH_FS_REP_RING_OFF &&
                       GH_FS_REP_RING_OFF + GH_FS_RING_REGION_SIZE == GH_FS_NOTIFY_RING_OFF,
                       "fs ctrl/req/rep/notify contiguous");
GH_BUS_STATIC_ASSERT((uint64_t)GH_FS_NOTIFY_RING_OFF + GH_FS_RING_REGION_SIZE <=
                       GH_BUS_BAR4_FS_SIZE, "fs rings fit inside 26 MiB BAR 4 slice");
GH_BUS_STATIC_ASSERT(GH_FS_RING_DESC_OFF >= sizeof(struct gh_ring_hdr),
                       "fs ring descs follow gh_ring_hdr");
GH_BUS_STATIC_ASSERT((GH_FS_RING_CAPACITY & (GH_FS_RING_CAPACITY - 1u)) == 0u,
                       "fs ring capacity power-of-two");
GH_BUS_STATIC_ASSERT(GH_FS_RING_DESC_OFF + GH_FS_RING_CAPACITY * sizeof(struct gh_fs_req_desc) <=
                       GH_FS_RING_REGION_SIZE, "fs req ring fits 16 KiB");
GH_BUS_STATIC_ASSERT(GH_FS_RING_DESC_OFF + GH_FS_RING_CAPACITY * sizeof(struct gh_fs_rep_desc) <=
                       GH_FS_RING_REGION_SIZE, "fs rep ring fits 16 KiB");
GH_BUS_STATIC_ASSERT(GH_FS_RING_DESC_OFF + GH_FS_RING_CAPACITY * sizeof(struct gh_fs_notify_desc) <=
                       GH_FS_RING_REGION_SIZE, "fs notify ring fits 16 KiB");
GH_BUS_STATIC_ASSERT(sizeof(struct gh_fs_ctrl_header) <= GH_BUS_PAGE_SIZE,
                       "fs ctrl header fits page");
GH_BUS_STATIC_ASSERT(GH_BUS_MSIX_FS_REP == GH_BUS_MSIX_FS_BASE &&
                       GH_BUS_MSIX_FS_NOTIFY == GH_BUS_MSIX_FS_BASE + 2u,
                       "fs msix vectors");

/* Service 5 (Net) BAR 4 slice sub-layout invariants */
GH_BUS_STATIC_ASSERT(sizeof(struct gh_net_header) <= GH_BUS_PAGE_SIZE,
                       "net header fits page 0");
GH_BUS_STATIC_ASSERT(GH_NET_HDR_OFF + GH_BUS_PAGE_SIZE == GH_NET_RINGS_BASE_OFF,
                       "net hdr -> rings");
GH_BUS_STATIC_ASSERT(GH_NET_RINGS_BASE_OFF +
                       GH_NET_MAX_DOORBELL_QUEUES * GH_NET_RING_REGION_SIZE ==
                       GH_NET_ARENAS_BASE_OFF, "net rings -> arenas");
GH_BUS_STATIC_ASSERT(GH_NET_RING_CTRL_OFF == sizeof(struct gh_ring_hdr) &&
                       GH_NET_RING_DESC_OFF == GH_NET_RING_CTRL_OFF + sizeof(struct gh_net_ring_ctrl),
                       "net ring ctrl and desc layout");
GH_BUS_STATIC_ASSERT((GH_NET_RING_ENTRIES & (GH_NET_RING_ENTRIES - 1u)) == 0u,
                       "net ring entries power-of-two");
GH_BUS_STATIC_ASSERT(GH_NET_RING_DESC_OFF +
                       GH_NET_RING_ENTRIES * sizeof(struct gh_net_desc) <=
                       GH_NET_RING_REGION_SIZE, "net ring fits 32 KiB");
GH_BUS_STATIC_ASSERT((GH_NET_ARENAS_BASE_OFF % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_NET_ARENA_SIZE_1Q % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_NET_ARENA_SIZE_2Q % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_NET_ARENA_SIZE_3Q % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_NET_ARENA_SIZE_4Q % GH_BUS_PAGE_SIZE) == 0u,
                       "net arenas 16 KiB aligned");
GH_BUS_STATIC_ASSERT(2u * GH_NET_ARENA_SIZE_1Q == GH_NET_ARENAS_TOTAL_SIZE &&
                       4u * GH_NET_ARENA_SIZE_2Q == GH_NET_ARENAS_TOTAL_SIZE &&
                       6u * GH_NET_ARENA_SIZE_3Q == GH_NET_ARENAS_TOTAL_SIZE &&
                       8u * GH_NET_ARENA_SIZE_4Q == GH_NET_ARENAS_TOTAL_SIZE,
                       "net arena partition sums match 15 MiB");
GH_BUS_STATIC_ASSERT((uint64_t)GH_NET_ARENAS_BASE_OFF + GH_NET_ARENAS_TOTAL_SIZE <=
                       GH_BUS_BAR4_NET_SIZE, "net slice fits inside 16 MiB BAR 4 slice");

/* Service 6 (Audio) BAR 4 slice sub-layout invariants */
GH_BUS_STATIC_ASSERT(sizeof(struct gh_audio_header) <= GH_BUS_PAGE_SIZE,
                       "audio header fits page 0");
GH_BUS_STATIC_ASSERT((GH_AUDIO_PLAYBACK_RING_OFF % GH_BUS_PAGE_SIZE) == 0u &&
                       (GH_AUDIO_CAPTURE_RING_OFF % GH_BUS_PAGE_SIZE) == 0u,
                       "audio rings 16 KiB aligned");
GH_BUS_STATIC_ASSERT(GH_AUDIO_HDR_OFF + GH_BUS_PAGE_SIZE <= GH_AUDIO_PLAYBACK_RING_OFF,
                       "audio hdr does not overlap playback ring");
GH_BUS_STATIC_ASSERT(GH_AUDIO_RING_DATA_OFF >= sizeof(struct gh_ring_hdr) &&
                       (GH_AUDIO_RING_DATA_OFF % GH_BUS_PAGE_SIZE) == 0u,
                       "audio ring data follows gh_ring_hdr");
GH_BUS_STATIC_ASSERT((GH_AUDIO_PLAYBACK_RING_CAP & (GH_AUDIO_PLAYBACK_RING_CAP - 1u)) == 0u &&
                       (GH_AUDIO_CAPTURE_RING_CAP & (GH_AUDIO_CAPTURE_RING_CAP - 1u)) == 0u,
                       "audio ring capacities power-of-two");
GH_BUS_STATIC_ASSERT(GH_AUDIO_RING_DATA_OFF + GH_AUDIO_PLAYBACK_RING_CAP ==
                       GH_AUDIO_PLAYBACK_REGION_SIZE &&
                       GH_AUDIO_RING_DATA_OFF + GH_AUDIO_CAPTURE_RING_CAP ==
                       GH_AUDIO_CAPTURE_REGION_SIZE, "audio ring region sizes");
GH_BUS_STATIC_ASSERT(GH_AUDIO_PLAYBACK_RING_OFF + GH_AUDIO_PLAYBACK_REGION_SIZE <=
                       GH_AUDIO_CAPTURE_RING_OFF,
                       "audio playback ring does not overlap capture ring");
GH_BUS_STATIC_ASSERT((uint64_t)GH_AUDIO_CAPTURE_RING_OFF + GH_AUDIO_CAPTURE_REGION_SIZE <=
                       GH_BUS_BAR4_AUDIO_SIZE,
                       "audio rings fit inside 2 MiB BAR 4 slice");
GH_BUS_STATIC_ASSERT(GH_BUS_MSIX_AUDIO_PLAYBACK == GH_BUS_MSIX_AUDIO_BASE &&
                       GH_BUS_MSIX_AUDIO_CAPTURE == GH_BUS_MSIX_AUDIO_BASE + 1u,
                       "audio msix vectors");

#endif /* GUESTHOUSE_BUS_PROTO_SERVICES_H */
