/* SPDX-License-Identifier: MIT */
#include <stdio.h>
#include <string.h>
#include "kosm_cursor.h"

/* Golden little-endian wire words, independent of the encoder and its macros. */
struct cursor_case {
	const char *name;
	int shown, glyph;
	uint32_t width, height, hot_x, hot_y;
	int accepted;
	uint32_t words[10];
};

static const struct cursor_case cases[] = {
	{ "hide", 0, 0, 0, 0, 0, 0, 0, { 0xa36, 0, 13, 0xfffffff9 } },
	{ "move", 1, 0, 0, 0, 0, 0, 0, { 0xa36, 1, 13, 0xfffffff9 } },
	{ "one pixel", 1, 1, 1, 1, 1, 1, 1,
	  { 0xa36, 3, 13, 0xfffffff9, 1, 1, 0, 0, 0x9abcc000, 0x12345678 } },
	{ "clamp x", 0, 1, 10, 4, UINT32_MAX, 2, 1,
	  { 0xa36, 2, 13, 0xfffffff9, 10, 4, 9, 2, 0x9abcc000, 0x12345678 } },
	{ "clamp y", 1, 1, 256, 256, 71, 256, 1,
	  { 0xa36, 3, 13, 0xfffffff9, 256, 256, 71, 255, 0x9abcc000, 0x12345678 } },
	{ "zero width", 1, 1, 0, 1, 0, 0, 0, { 0xa36, 1, 13, 0xfffffff9 } },
	{ "zero height", 1, 1, 1, 0, 0, 0, 0, { 0xa36, 1, 13, 0xfffffff9 } },
	{ "over width", 1, 1, 257, 1, 0, 0, 0, { 0xa36, 1, 13, 0xfffffff9 } },
	{ "over height", 1, 1, 1, 257, 0, 0, 0, { 0xa36, 1, 13, 0xfffffff9 } },
};

int main(void)
{
	for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
		const struct cursor_case *c = &cases[i];
		struct kosm_k_cursor record = kosm_cursor_record(c->shown, 13, -7);
		int accepted = c->glyph && kosm_cursor_set_glyph(&record, c->width, c->height,
				c->hot_x, c->hot_y, UINT64_C(0x123456789abcc000));

		if (accepted != c->accepted || memcmp(&record, c->words, sizeof(c->words))) {
			fprintf(stderr, "K_CURSOR failed: %s\n", c->name);
			return 1;
		}
	}
	return 0;
}
