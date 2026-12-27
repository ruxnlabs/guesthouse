// SPDX-License-Identifier: MIT
// Execute the converted shader against scalar or four-component texture
// callbacks. Model only a single logical element, even at very large offsets.
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef LANE vec4 __attribute__((vector_size(16)));

struct texture {
	uint32_t expected, width, calls;
	vec4 value;
};
struct descriptor {
	struct texture *view;
	uint32_t first, count;
	uint64_t rgb32, pad;
};
_Static_assert(sizeof(struct descriptor) == 32, "descriptor stride");
extern void cs_main(struct descriptor **table);

vec4 fetch(struct texture *t, uint32_t address)
{
	if (t->expected == UINT32_MAX) {
		assert(t->calls == 0 && address == UINT32_MAX);
		t->calls++;
		return (vec4){0};
	}
	assert(address == t->expected + t->calls);
	unsigned lane = t->calls++;
	if (t->width == 1)
		return t->value;
	assert(lane < 3);
	return (vec4){t->value[lane], 0, 0, 1};
}

void emit(struct texture *t, uint32_t address, vec4 data, uint32_t access)
{
	(void)access;
	if (t->expected == UINT32_MAX) {
		assert(t->calls == 0 && address == UINT32_MAX);
		t->calls++;
		return;
	}
	assert(address == t->expected + t->calls);
	unsigned lane = t->calls++;
	if (t->width == 1)
		t->value = data;
	else {
		assert(lane < 3);
		t->value[lane] = data[0];
	}
}

static void check(unsigned src, unsigned dst, uint32_t count, uint32_t size)
{
	const uint32_t first = 0x01000005, out = 0x01400007;
	struct texture input = {count < 2 ? UINT32_MAX : (first + count - 2) * src, src, 0,
				{3, -3, 5, 9}};
	struct texture output = {size ? (out + size - 1) * dst : UINT32_MAX, dst, 0, {0}};
	struct descriptor descriptors[2] = {{&input, first, count, src == 3, 0}, {&output, out, size, dst == 3, 0}};
	struct descriptor *table = descriptors;
	cs_main(&table);
	assert(input.calls == (count < 2 ? 1 : src));
	assert(output.calls == (size ? dst : 1));
	vec4 expected = input.value;
	if (src == 3)
		expected[3] = 1;
	if (dst == 3)
		expected[3] = 0;
	if (count < 2 || !size)
		expected = (vec4){0};
	assert(!memcmp(&expected, &output.value, sizeof(expected)));
}

int main(void)
{
	for (unsigned src = 1; src <= 3; src += 2)
		for (unsigned dst = 1; dst <= 3; dst += 2) {
			check(src, dst, 4, 3);
			check(src, dst, 1, 3);
			check(src, dst, 4, 0);
			check(src, dst, 0x02000004, 0x01000001);
		}
	puts("typed buffer addressing, components, bounds and dimensions passed");
}
