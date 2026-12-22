/* SPDX-License-Identifier: MIT */
/*
 * The headers the driver writes for an AV1 frame, read back as the
 * specification does. Part of kosm_vdec_test.c.
 */
#ifndef KOSM_VDEC_TEST_AV1_H
#define KOSM_VDEC_TEST_AV1_H

/* What a decoder reads at the start of a frame's header made by av1_build()
 * with 7 bits of order hint and no tools a test does not ask for. */
struct av1_seen {
	uint32_t type, show, hint, slots, ref[AV1_REFS];
};

static uint32_t take(const uint8_t *b, size_t *at, unsigned n) {
	uint32_t v = 0;
	for (; n--; ++*at) v = v << 1 | (b[*at >> 3] >> (7 - (*at & 7)) & 1u);
	return v;
}

/* The OBU at `at`: its type, and where its payload begins and ends. */
static uint32_t av1_obu(const struct bs_writer *au, size_t at, size_t *from, size_t *to) {
	size_t size = 0, p = at + 1;
	unsigned shift = 0;
	do size |= (size_t)(au->buf[p] & 0x7f) << shift, shift += 7;
	while (au->buf[p++] & 0x80);
	CHECK((au->buf[at] & 0x87) == 2 && p + size <= au->len);
	*from = p;
	*to = p + size;
	return au->buf[at] >> 3;
}

static struct av1_seen av1_look(const uint8_t *b) {
	size_t at = 0;
	struct av1_seen s = { 0 };
	CHECK(take(b, &at, 1) == 0);
	s.type = take(b, &at, 2);
	s.show = take(b, &at, 1);
	if (!s.show) take(b, &at, 1);
	const bool key_shown = s.type == AV1_KEY && s.show;
	if (!key_shown) CHECK(take(b, &at, 1) == 0);
	CHECK(take(b, &at, 3) == 0);	/* CDF update on, no screen content, the sequence's size */
	s.hint = take(b, &at, 7);
	if (s.type == AV1_INTER) CHECK(take(b, &at, 3) == AV1_NO_PRIMARY);
	s.slots = key_shown ? 0xff : take(b, &at, 8);
	if (s.type != AV1_INTER) return s;
	CHECK(take(b, &at, 1) == 0);
	for (uint32_t i = 0; i < AV1_REFS; i++) s.ref[i] = take(b, &at, 3);
	return s;
}

static void av1_plain(VADecPictureParameterBufferAV1 *p, uint32_t type, bool show) {
	memset(p, 0, sizeof(*p));
	p->order_hint_bits_minus_1 = 6;
	p->matrix_coefficients = 2;
	p->seq_info_fields.fields.enable_order_hint = 1;
	p->seq_info_fields.fields.subsampling_x = p->seq_info_fields.fields.subsampling_y = 1;
	p->frame_width_minus1 = 127;
	p->frame_height_minus1 = 95;
	p->primary_ref_frame = AV1_NO_PRIMARY;
	p->tile_cols = p->tile_rows = 1;
	p->base_qindex = 80;
	p->mode_control_fields.bits.tx_mode = 2;
	p->superres_scale_denominator = 8;
	p->pic_info_fields.bits.frame_type = type;
	p->pic_info_fields.bits.show_frame = show;
	p->pic_info_fields.bits.uniform_tile_spacing_flag = 1;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p->ref_frame_map[i] = VA_INVALID_SURFACE;
}

/* An application with eight slots of its own that sends frames to any of them,
 * and a decoder that knows only the units: what a frame names has to be the
 * picture the application means. A tile's bytes are the picture's number. */
static void av1_references_are_the_ones_meant(unsigned frames) {
	struct kosm_av1 a = { 0 };
	uint32_t app[AV1_SLOTS] = { 0 }, host[AV1_SLOTS] = { 0 }, hint_of[64] = { 0 };
	unsigned twice = 0, full = 0;
	for (uint32_t n = 1; n <= frames; n++) {
		VADecPictureParameterBufferAV1 p;
		const uint32_t kind = n == 1 ? 0 : rnd() % 40;
		const uint32_t type = kind < 2 ? AV1_KEY : kind < 4 ? AV1_INTRA_ONLY : kind < 6 ? AV1_SWITCH : AV1_INTER;
		const bool show = n == 1 || (rnd() & 1u), all = (type == AV1_KEY && show) || type == AV1_SWITCH;
		av1_plain(&p, type, show);
		p.order_hint = (uint8_t)(rnd() & 0x7f);
		/* A surface that no slot has: there are more surfaces than slots. */
		uint32_t surface;
		bool used;
		do {
			surface = 1 + rnd() % 63;
			used = false;
			for (uint32_t i = 0; i < AV1_SLOTS; i++) used |= app[i] >> 16 == surface;
		} while (used);
		p.current_frame = surface;
		uint32_t distinct = 0;
		for (uint32_t i = 0; i < AV1_SLOTS; i++) {
			bool first = app[i] != 0;
			for (uint32_t k = 0; k < i; k++) first &= app[k] != app[i];
			distinct += first;
			if (app[i]) p.ref_frame_map[i] = app[i] >> 16;
		}
		full += distinct == AV1_SLOTS;
		for (uint32_t i = 0; i < AV1_REFS; i++) p.ref_frame_idx[i] = (uint8_t)(rnd() % AV1_SLOTS);

		uint8_t number[4] = { (uint8_t)n, (uint8_t)(n >> 8), (uint8_t)surface, 0x5a };
		const struct av1_tile tile = { number, sizeof(number) };
		struct bs_writer au;
		bs_init(&au);
		CHECK(av1_build(&au, &a, &p, 128, 96, &tile, 1));
		size_t from, to = 0, count = 0;
		CHECK(av1_obu(&au, 0, &from, &to) == 1);
		while (to < au.len) {
			CHECK(av1_obu(&au, to, &from, &to) == 6);
			const struct av1_seen s = av1_look(au.buf + from);
			const uint8_t *t = au.buf + to - sizeof(number);
			const uint32_t picture = (uint32_t)(t[0] | t[1] << 8) | (uint32_t)t[2] << 16;
			CHECK(t[3] == 0x5a);
			if (to == au.len) {
				CHECK(picture == (n & 0xffff) + (surface << 16) && s.hint == p.order_hint && s.show == show);
				CHECK(s.type == (type == AV1_SWITCH ? (uint32_t)AV1_INTER : type));
				for (uint32_t i = 0; s.type == AV1_INTER && i < AV1_REFS; i++) {
					CHECK(host[s.ref[i]] == app[p.ref_frame_idx[i]]);
					CHECK(a.slots[s.ref[i]].order_hint == hint_of[app[p.ref_frame_idx[i]] >> 16] ||
					      s.slots >> s.ref[i] & 1u);
				}
			}
			for (uint32_t i = 0; i < AV1_SLOTS; i++)
				if (s.slots >> i & 1u) host[i] = picture;
			count++;
		}
		CHECK(count == 1 || count == 2);
		twice += count == 2;
		bs_free(&au);
		hint_of[surface] = p.order_hint;
		const uint32_t refresh = all ? 0xff : rnd() % 4 ? 1u << rnd() % 8 : rnd() & rnd() & 0xff;
		for (uint32_t i = 0; i < AV1_SLOTS; i++)
			if (refresh >> i & 1u) app[i] = (n & 0xffff) + (surface << 16);
	}
	/* It did come to the case that this is about, and not always. */
	CHECK(full > frames / 100 && twice > frames / 200 && twice < full);
	av1_forget(&a);
}

/* Nothing is made up for a picture that is not there. */
static void av1_refuses_what_it_cannot_say(void) {
	struct kosm_av1 a = { 0 };
	uint8_t byte = 1;
	const struct av1_tile tile[2] = { { &byte, 1 }, { &byte, 1 } };
	VADecPictureParameterBufferAV1 p;
	struct bs_writer au;
	bs_init(&au);
	av1_plain(&p, AV1_INTER, true);
	p.current_frame = 5;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p.ref_frame_map[i] = 4;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));	/* a start in the middle */
	av1_plain(&p, AV1_KEY, true);
	p.current_frame = 4;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 2));	/* more tiles than it says */
	CHECK(av1_build(&au, &a, &p, 128, 96, tile, 1));
	av1_plain(&p, AV1_INTER, true);
	p.current_frame = 5;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p.ref_frame_map[i] = 4;
	p.ref_frame_idx[3] = 8;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.ref_frame_idx[3] = 0;
	p.frame_width_minus1 = 128;	/* wider than the sequence */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.frame_width_minus1 = 127;
	p.current_frame = 4;		/* onto its own reference */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.current_frame = 5;
	p.bit_depth_idx = 1;		/* another sequence: the host's decoder is a new one */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	av1_plain(&p, AV1_KEY, true);
	CHECK(av1_fits(&p, false) && !av1_fits(&p, true));
	p.seq_info_fields.fields.mono_chrome = 1;
	CHECK(!av1_fits(&p, false));
	bs_free(&au);
	av1_forget(&a);
}

/* decode_signed_subexp_with_ref() and read_global_param() as in the
 * specification (5.9.25 to 5.9.28), to read back what was written. */
static uint32_t read_ns(const uint8_t *b, size_t *at, uint32_t n) {
	unsigned w = 0;
	while (n >> w) w++;
	const uint32_t m = (1u << w) - n, v = take(b, at, w - 1);
	return v < m ? v : (v << 1) - m + take(b, at, 1);
}

static uint32_t read_subexp(const uint8_t *b, size_t *at, uint32_t count) {
	uint32_t mk = 0;
	for (unsigned i = 0;; i++) {
		const unsigned b2 = i ? 3 + i - 1 : 3;
		if (count <= mk + (3u << b2)) return read_ns(b, at, count - mk) + mk;
		if (!take(b, at, 1)) return take(b, at, b2) + mk;
		mk += 1u << b2;
	}
}

static int32_t recentered(int32_t r, int32_t v) {
	return v > 2 * r ? v : v & 1 ? r - ((v + 1) >> 1) : r + (v >> 1);
}

static int32_t read_motion(const uint8_t *b, size_t *at, bool translation, bool high_precision, int k, int32_t before) {
	const int abs_bits = k >= 2 ? 12 : translation ? 9 - !high_precision : 12;
	const int bits = k >= 2 ? 15 : translation ? 3 - !high_precision : 6, diff = 16 - bits;
	const int32_t round = k % 3 == 2 ? 1 << 16 : 0, sub = k % 3 == 2 ? 1 << bits : 0, mx = 1 << abs_bits;
	const int32_t count = 2 * mx + 1, r = (before >> diff) - sub + mx;
	const int32_t v = (int32_t)read_subexp(b, at, (uint32_t)count);
	const int32_t x = r << 1 <= count ? recentered(r, v) : count - 1 - recentered(count - 1 - r, v);
	return ((x - mx) * (1 << diff)) + round;
}

static void av1_motion_reads_back(unsigned rounds) {
	for (unsigned i = 0; i < rounds; i++) {
		const bool translation = rnd() & 1u, high = rnd() & 1u;
		const int k = translation ? (int)(rnd() % 2) : (int)(rnd() % 6);
		const int mx = 1 << (k >= 2 || !translation ? 12 : 9 - !high);
		const int unit = 1 << (k >= 2 ? 1 : translation ? 13 + !high : 10);
		const int32_t round = k % 3 == 2 ? 1 << 16 : 0;
		int32_t v[2];
		for (int n = 0; n < 2; n++) {
			const int span = rnd() % 4 ? mx : 9;
			v[n] = ((int32_t)(rnd() % (2u * (unsigned)span + 1u)) - span) * unit + round;
		}
		struct bs_writer w;
		bs_init(&w);
		CHECK(av1_put_motion(&w, translation, high, k, v[0], v[1]));
		const size_t bits = w.len * 8 + (size_t)w.bit_pos;
		bs_put_rbsp_trailing(&w);
		size_t at = 0;
		CHECK(read_motion(w.buf, &at, translation, high, k, v[1]) == v[0] && at == bits);
		CHECK(!av1_put_motion(&w, translation, high, k, v[0] + unit / 2, v[1]));
		CHECK(!av1_put_motion(&w, translation, high, k, (mx + 1) * unit + round, v[1]));
		bs_free(&w);
	}
}

/* Any parameters, with buffers exactly as large as they say. */
static void broken_av1_stays_in_its_buffers(unsigned rounds) {
	struct kosm_av1 a = { 0 };
	unsigned built = 0;
	for (unsigned i = 0; i < rounds; i++) {
		VADecPictureParameterBufferAV1 p;
		av1_plain(&p, i % 8 ? rnd() % 4 : (uint32_t)AV1_KEY, rnd() & 1u);
		for (unsigned k = rnd() % 12; k--;) {
			/* Not past the global motion, and no enum with a value it has not. */
			const size_t at = rnd() % offsetof(VADecPictureParameterBufferAV1, wm);
			((uint8_t *)&p)[at] = (uint8_t)(rnd() >> 8);
		}
		p.anchor_frames_list = NULL;
		for (uint32_t k = 0; k < AV1_SLOTS; k++) p.ref_frame_map[k] = 1 + rnd() % 12;
		p.current_frame = 1 + rnd() % 12;
		struct av1_tile tiles[8];
		const uint32_t n = 1 + rnd() % 8;
		if (rnd() & 1u) p.tile_cols = (uint8_t)n, p.tile_rows = 1;
		for (uint32_t k = 0; k < n; k++) {
			tiles[k].size = 1 + rnd() % 40;
			uint8_t *data = malloc(tiles[k].size);
			if (!data) abort();
			memset(data, (int)k, tiles[k].size);
			tiles[k].data = data;
		}
		struct bs_writer au;
		bs_init(&au);
		if (av1_fits(&p, rnd() & 1u) && av1_build(&au, &a, &p, 128, 96, tiles, n)) built++;
		else av1_forget(&a);
		bs_free(&au);
		for (uint32_t k = 0; k < n; k++) free((void *)(uintptr_t)tiles[k].data);
	}
	CHECK(built > rounds / 100);
	av1_forget(&a);
}

#endif
