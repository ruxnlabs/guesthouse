// SPDX-License-Identifier: MIT
//
// Host C11 wire test for Kosmodrom 1.12 inline ray query & mesh range records
// (dxmt-win/wm_kosm_as.h) against kosm_protocol.h + kosm_records.h.

#include <assert.h>
#include <stdint.h>
#include <stdio.h>

#include "../wm_kosm_as.h"

static void test_query_and_unpack(void)
{
	struct kosm_query_geometry_sizes rec;
	uint64_t res = 0, scratch = 0;

	assert(wm_kosm_as_query_encode(&rec, KOSM_AS_TRIANGLES, 7u, 42u, 1024u));
	assert(kosm_hdr_op(rec.hdr) == KOSM_OP_QUERY_AS_SIZES);
	assert(kosm_hdr_words(rec.hdr) == KOSM_WORDS(struct kosm_query_geometry_sizes));
	assert(kosm_hdr_arg(rec.hdr) == KOSM_AS_TRIANGLES);
	assert(rec.slot == 7u && rec.serial == 42u && rec.count == 1024u);

	assert(wm_kosm_as_query_encode(&rec, KOSM_AS_INSTANCES, 8u, 43u, 0u));
	assert(kosm_hdr_arg(rec.hdr) == KOSM_AS_INSTANCES);

	assert(wm_kosm_as_query_encode(&rec, KOSM_AS_BOXES, 9u, 44u, KOSM_AS_MAX_COUNT));
	assert(kosm_hdr_arg(rec.hdr) == KOSM_AS_BOXES);

	// Reject out-of-range shape, count, or slot 0.
	assert(!wm_kosm_as_query_encode(&rec, KOSM_AS_BOXES + 1u, 7u, 1u, 1u));
	assert(!wm_kosm_as_query_encode(&rec, KOSM_AS_TRIANGLES, 7u, 1u, KOSM_AS_MAX_COUNT + 1u));
	assert(!wm_kosm_as_query_encode(&rec, KOSM_AS_TRIANGLES, 0u, 1u, 1u));

	// Unpack (scratch << 32 | result).
	uint64_t packed = ((uint64_t)0x00020000u << 32) | 0x00080000u;
	assert(wm_kosm_as_unpack_sizes(packed, &res, &scratch));
	assert(res == 0x80000ull && scratch == 0x20000ull);
	assert(!wm_kosm_as_unpack_sizes(0ull, &res, &scratch));
}

static void test_create_as(void)
{
	struct kosm_create_as_storage rec;

	assert(wm_kosm_as_create_encode(&rec, 11u, 99u, 65536u, 12u));
	assert(kosm_hdr_op(rec.hdr) == KOSM_OP_CREATE_AS);
	assert(kosm_hdr_words(rec.hdr) == KOSM_WORDS(struct kosm_create_as_storage));
	assert(kosm_hdr_arg(rec.hdr) == 0u);
	assert(rec.id == 11u && rec.serial == 99u && rec.bytes == 65536u && rec.token_slot == 12u);

	// Reject invalid IDs, colliding token_slot, or zero bytes.
	assert(!wm_kosm_as_create_encode(&rec, 0u, 1u, 4096u, 2u));
	assert(!wm_kosm_as_create_encode(&rec, 1u, 1u, 4096u, 0u));
	assert(!wm_kosm_as_create_encode(&rec, 5u, 1u, 4096u, 5u));
	assert(!wm_kosm_as_create_encode(&rec, 5u, 1u, 0u, 6u));
}

static void test_build_as(void)
{
	struct kosm_s_build_geometry rec;

	// Valid BLAS triangles build.
	assert(wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, 100u, 1u,
				       0x100000ull, 0x200000ull, 8192u));
	assert(kosm_hdr_op(rec.hdr) == KOSM_OP_S_BUILD_AS);
	assert(kosm_hdr_words(rec.hdr) == KOSM_WORDS(struct kosm_s_build_geometry));
	assert(kosm_hdr_arg(rec.hdr) == KOSM_AS_TRIANGLES);
	assert(rec.id == 11u && rec.count == 100u && rec.opaque == 1u);
	assert(kosm_u64_get(rec.input) == 0x100000ull);
	assert(kosm_u64_get(rec.scratch) == 0x200000ull);

	// Valid TLAS instances build (input 8-byte aligned, scratch 256-byte aligned).
	assert(wm_kosm_as_build_encode(&rec, 12u, KOSM_AS_INSTANCES, 16u, 0u,
				       0x300008ull, 0x400000ull, 4096u));
	assert(kosm_hdr_arg(rec.hdr) == KOSM_AS_INSTANCES);

	// Reject unaligned scratch (must be 256-byte aligned).
	assert(!wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, 10u, 0u,
					0x100000ull, 0x200080ull, 4096u));
	// Reject unaligned TLAS input (must be 8-byte aligned).
	assert(!wm_kosm_as_build_encode(&rec, 12u, KOSM_AS_INSTANCES, 10u, 0u,
					0x300004ull, 0x400000ull, 4096u));
	// Reject overlapping input -> scratch (100 * 36 = 3600 bytes).
	assert(!wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, 100u, 0u,
					0x200000ull, 0x200800ull, 4096u));
	// Reject overlapping scratch -> input.
	assert(!wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, 10u, 0u,
					0x200800ull, 0x200000ull, 4096u));
	// Reject opaque > 1 and count > KOSM_AS_MAX_COUNT.
	assert(!wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, 10u, 2u,
					0x100000ull, 0x200000ull, 4096u));
	assert(!wm_kosm_as_build_encode(&rec, 11u, KOSM_AS_TRIANGLES, KOSM_AS_MAX_COUNT + 1u, 0u,
					0x100000ull, 0x200000ull, 4096u));
}

static void test_bind_as_and_mesh_range(void)
{
	struct kosm_s_bind_as brec;
	struct kosm_s_mesh_range mrec;

	assert(wm_kosm_as_bind_encode(&brec, 3u, 31u, 5u, 12u));
	assert(kosm_hdr_op(brec.hdr) == KOSM_OP_S_BIND_AS);
	assert(kosm_hdr_words(brec.hdr) == KOSM_WORDS(struct kosm_s_bind_as));
	assert(kosm_hdr_arg(brec.hdr) == 3u);
	assert(brec.table == 5u && brec.scene == 12u);
	assert(!wm_kosm_as_bind_encode(&brec, 31u, 31u, 5u, 12u));
	assert(!wm_kosm_as_bind_encode(&brec, 0u, 31u, 0u, 12u));

	assert(wm_kosm_mesh_range_encode(&mrec, 0x500004ull));
	assert(kosm_hdr_op(mrec.hdr) == KOSM_OP_S_MESH_RANGE);
	assert(kosm_hdr_words(mrec.hdr) == KOSM_WORDS(struct kosm_s_mesh_range));
	assert(kosm_hdr_arg(mrec.hdr) == 0u);
	assert(kosm_u64_get(mrec.count) == 0x500004ull);
	assert(!wm_kosm_mesh_range_encode(&mrec, 0ull));
	assert(!wm_kosm_mesh_range_encode(&mrec, 0x500002ull));

	uint32_t next_hdr = wm_kosm_mesh_next_hdr();
	assert(kosm_hdr_op(next_hdr) == KOSM_OP_S_MESH_NEXT);
	assert(kosm_hdr_words(next_hdr) == 1u);
	assert(kosm_hdr_arg(next_hdr) == 0u);
}

int main(void)
{
	test_query_and_unpack();
	test_create_as();
	test_build_as();
	test_bind_as_and_mesh_range();
	printf("ray_query_wire_test: all assertions passed\n");
	return 0;
}
