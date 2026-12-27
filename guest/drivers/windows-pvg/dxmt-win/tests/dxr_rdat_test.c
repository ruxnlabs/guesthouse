// SPDX-License-Identifier: MIT
// clang -std=c11 tests/dxr_rdat_test.c -o dxr-rdat
#include "../pvg_dxr_rdat.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>

static void check(const uint8_t *bytes, uint32_t size)
{
	struct pvg_dxr_names names;
	const char *name;
	assert(pvg_dxr_names_init(&names, bytes, size));
	for (uint32_t i = 0; i < names.count; ++i) {
		int valid = pvg_dxr_name(&names, i, &name);
		assert(valid >= 0);
		if (valid)
			printf("%s\n", name);
	}
	assert(pvg_dxr_name(&names, names.count, &name) == -1);
}

int main(int argc, char **argv)
{
	uint32_t words[] = {
		0x43425844, 0,0,0,0, 1, 120, 1, 36, 0x54414452, 76,
		0x10, 2, 16, 32, 1, 8, 0x6e654700, 0,
		4, 36, 1, 28, 0, 1, 0, 0, 7, 0, 0,
	};
	const uint8_t *data = (const uint8_t *)words;
	struct pvg_dxr_names names;
	const char *name;
	assert(sizeof(words) == 120);
	check(data, sizeof(words));
	for (unsigned i = 0; i < sizeof(words); ++i)
		assert(!pvg_dxr_names_init(&names, data, i));
	assert(pvg_dxr_names_init(&names, data, 120));
	assert(pvg_dxr_name(&names, 0, &name) == 1 && !strcmp(name, "Gen"));
	uint32_t indices[] = {1, 0}, resource[] = {1, 0, 0, 0, 0, 0};
	struct pvg_dxr_binding binding = {123, 0, 0, 4, 0, 0};
	names.indices = (const uint8_t *)indices;
	names.nindices = 2;
	names.resources = (const uint8_t *)resource;
	names.resource_stride = sizeof(resource);
	names.nresources = 1;
	assert(pvg_dxr_local_covers(&names, 0, 123, &binding, 1));
	assert(!pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	binding.selector = 0;
	assert(pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	binding.space = 1;
	assert(!pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	binding.space = 0;
	resource[5] = 2;
	assert(!pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	binding.kind = 0x11;
	binding.count = 3;
	assert(pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	indices[1] = UINT32_MAX;
	assert(!pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	indices[0] = UINT32_MAX;
	assert(!pvg_dxr_local_covers(&names, 0, 124, &binding, 1));
	words[24] = 8;
	assert(pvg_dxr_name(&names, 0, &name) == -1);
	words[24] = 1;
	words[18] = UINT32_MAX;
	assert(pvg_dxr_name(&names, 0, &name) == -1);
	words[22] = UINT32_MAX;
	assert(!pvg_dxr_names_init(&names, data, 120));
	words[22] = 28;
	words[14] = UINT32_MAX;
	assert(!pvg_dxr_names_init(&names, data, 120));
	for (int i = 1; i < argc; ++i) {
		FILE *f = fopen(argv[i], "rb");
		assert(f && !fseek(f, 0, SEEK_END));
		long length = ftell(f);
		assert(length > 0 && length < 16*1024*1024);
		rewind(f);
		uint8_t *b = malloc(length);
		assert(b && fread(b, 1, length, f) == (size_t)length);
		fclose(f);
		check(b, (uint32_t)length);
		free(b);
	}
}
