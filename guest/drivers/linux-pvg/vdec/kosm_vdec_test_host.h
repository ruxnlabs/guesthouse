/* SPDX-License-Identifier: MIT */
/*
 * What the driver asks a host and makes of its answers. The host is a process
 * of its own that knows as much as a check gives it. Part of kosm_vdec_test.c.
 */
#ifndef KOSM_VDEC_TEST_HOST_H
#define KOSM_VDEC_TEST_HOST_H

/* What a host knows, and what it says of a picture. */
struct fake_host {
	uint32_t codecs;	/* a bit each */
	uint32_t features;	/* granted of those asked for */
	uint32_t w, h;
	/* Places for pictures, up to 4. With them all taken a picture gets the
	 * oldest one's and its handle, and the n-th is n brighter than the
	 * first. 0: one place, and every picture is the same. */
	uint32_t places;
};

static const uint8_t kFrame[] = { 0x82, 0x49, 0x83, 0x42, 0, 0, 1, 0, 0, 3, 0xc0 };

static uint8_t fake_sample(uint32_t row, uint32_t col) { return (uint8_t)(row * 7u + col * 3u + 1u); }

static bool fake_pixels(int fd, const struct fake_host *host, uint32_t sid, uint32_t number) {
	const uint32_t row = kosm_vdec_chroma_row(host->w), bytes = (uint32_t)kosm_vdec_packed(host->w, host->h, 1);
	uint8_t line[256];
	bool ok = kosm_vdec_send_hdr(fd, VDEC_RSP_FRAME, sid, bytes, 0, host->w, host->h, 0);
	for (uint32_t y = 0; ok && y < host->h + (host->h + 1u) / 2u; y++) {
		for (uint32_t x = 0; x < row; x++) line[x] = (uint8_t)(fake_sample(y, x) + number);
		ok = kosm_vdec_write_all(fd, line, y < host->h ? host->w : row);
	}
	return ok;
}

static void fake_host_serve(int fd, const struct fake_host *host) {
	struct vdec_msg_hdr q;
	uint8_t unit[64];
	uint32_t pictures = 0, held[4] = { 0 };	/* which one is in a place, from 1 */
	while (kosm_vdec_read_all(fd, &q, sizeof(q)) && q.payload_len <= sizeof(unit) &&
	       (!q.payload_len || kosm_vdec_read_all(fd, unit, q.payload_len))) {
		uint32_t cmd = VDEC_RSP_DONE, sid = q.session_id, extra = 0;
		uint64_t pts = 0;
		if (q.cmd == VDEC_CMD_OPEN) {
			const bool known = q.extra < 32 && (host->codecs & (1u << q.extra));
			cmd = known ? VDEC_RSP_OK : VDEC_RSP_ERR;
			sid = known ? 1 : 0;
			extra = known ? q.session_id & host->features : 1;
			/* As the real one: a refusal does not repeat the time. */
			pts = known ? ((uint64_t)q.pts_hi << 32) | q.pts_lo : 0;
		} else if (q.cmd == VDEC_CMD_DECODE) {
			const uint32_t place = pictures % (host->places ? host->places : 1);
			struct vdec_surface_meta meta = {
				.surface_handle = 5 + place, .width = host->w, .height = host->h, .fourcc = VDEC_FOURCC_NV12,
			};
			const bool same = q.payload_len == sizeof(kFrame) && !memcmp(unit, kFrame, sizeof(kFrame));
			if (same) held[place] = ++pictures;
			if (same && (!kosm_vdec_send_hdr(fd, VDEC_RSP_SURFACE, sid, sizeof(meta), 0, 0, 0, 5) ||
				     !kosm_vdec_write_all(fd, &meta, sizeof(meta))))
				return;
			if (!same) cmd = VDEC_RSP_ERR;
		} else if (q.cmd == VDEC_CMD_FREE_SURFACE && q.extra - 5 < 4) {
			held[q.extra - 5] = 0;
		} else if (q.cmd == VDEC_CMD_READ_SURFACE) {
			const uint32_t number = q.extra - 5 < 4 ? held[q.extra - 5] : 0;
			if (!number) cmd = VDEC_RSP_ERR;
			else if (!fake_pixels(fd, host, sid, host->places ? number - 1 : 0)) return;
		}
		if (!kosm_vdec_send_hdr(fd, cmd, sid, 0, pts, 0, 0, extra)) return;
	}
}

static pid_t fake_host_start(const struct fake_host *host, char *path, size_t size) {
	static unsigned number;
	snprintf(path, size, "/tmp/kosm-vdec-test-%d-%u", (int)getpid(), number++);
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", path);
	int ls = socket(AF_UNIX, SOCK_STREAM, 0);
	if (ls < 0 || bind(ls, (struct sockaddr *)&addr, sizeof(addr)) || listen(ls, 4)) abort();
	pid_t child = fork();
	if (child == 0) {
		for (int fd; (fd = accept(ls, NULL, NULL)) >= 0; close(fd)) fake_host_serve(fd, host);
		_exit(0);
	}
	close(ls);
	setenv(KOSM_VDEC_ENV_DEV, path, 1);
	return child;
}

static void fake_host_end(pid_t child, const char *path) {
	kill(child, SIGKILL);
	(void)waitpid(child, NULL, 0);
	unlink(path);
}

static bool offered(VADriverContextP ctx, VAProfile profile) {
	VAProfile list[KOSM_VA_PROFILES];
	int n = 0;
	CHECK(kosm_QueryConfigProfiles(ctx, list, &n) == VA_STATUS_SUCCESS);
	bool listed = false;
	for (int i = 0; i < n; i++) listed |= list[i] == profile;
	VAConfigID id;
	const VAStatus made = kosm_CreateConfig(ctx, profile, VAEntrypointVLD, NULL, 0, &id);
	CHECK(made == (listed ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_UNSUPPORTED_PROFILE));
	if (made == VA_STATUS_SUCCESS) CHECK(kosm_DestroyConfig(ctx, id) == VA_STATUS_SUCCESS);
	return listed;
}

/* A codec is offered when the host says that it has it, and only then. */
static void only_what_the_host_decodes_is_offered(void) {
	const uint32_t old = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_HEVC, all = old | 1u << VDEC_CODEC_VP9;
	const struct {
		struct fake_host host;
		bool there, vp9, vp9_10;
	} kinds[] = {
		{ { .codecs = old, .features = ~0u }, true, false, false },
		{ { .codecs = all, .features = ~0u }, true, true, true },
		{ { .codecs = all, .features = ~VDEC_FEAT_10BIT }, true, true, false },
		{ { .codecs = all }, false, false, false },	/* the helper is not there */
	};
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		char path[80];
		pid_t child = fake_host_start(&kinds[i].host, path, sizeof(path));
		if (!kinds[i].there) unlink(path);
		struct VADriverVTable table;
		struct VADriverContext ctx;
		memset(&table, 0, sizeof(table));
		memset(&ctx, 0, sizeof(ctx));
		ctx.vtable = &table;
		CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
		struct timespec from, to;
		clock_gettime(CLOCK_MONOTONIC, &from);
		CHECK(offered(&ctx, VAProfileVP9Profile0) == kinds[i].vp9);
		CHECK(offered(&ctx, VAProfileVP9Profile2) == kinds[i].vp9_10);
		CHECK(offered(&ctx, VAProfileH264High) && offered(&ctx, VAProfileHEVCMain10));
		/* A no is an answer: nobody waits for the time it takes to give up. */
		clock_gettime(CLOCK_MONOTONIC, &to);
		CHECK(to.tv_sec - from.tv_sec < 2);
		/* The channel is free for the next program. */
		CHECK(drv_of(&ctx)->vdec_fd < 0);
		CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
		fake_host_end(child, path);
	}
}

/* A VP9 frame goes out as it came, and its picture of odd sides comes back whole. */
static void a_vp9_frame_goes_out_as_it_is(void) {
	const struct fake_host host = {
		.codecs = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_VP9, .features = ~0u, .w = 67, .h = 65,
	};
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	VAConfigID config;
	VAContextID context;
	VASurfaceID surface;
	CHECK(kosm_CreateConfig(&ctx, VAProfileVP9Profile0, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 67, 65, VA_RT_FORMAT_YUV420, 1, &surface) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateContext(&ctx, config, 67, 65, 0, &surface, 1, &context) == VA_STATUS_SUCCESS);

	VADecPictureParameterBufferVP9 pic;
	memset(&pic, 0, sizeof(pic));
	uint8_t data[4 + sizeof(kFrame)] = { 0xff, 0xff, 0xff, 0xff };
	memcpy(data + 4, kFrame, sizeof(kFrame));
	/* Right; two slices; more bytes than there are; an offset past the end; none. */
	const struct {
		uint32_t offset, size;
		unsigned count;
		bool good;
	} kinds[] = {
		{ 4, sizeof(kFrame), 1, true },
		{ 4, sizeof(kFrame), 2, false },
		{ 4, sizeof(kFrame) + 1, 1, false },
		{ 0xfffffff0u, 0x20, 1, false },
		{ 4, 0, 1, false },
		{ 4, sizeof(kFrame), 1, true },
	};
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		VASliceParameterBufferVP9 slice[2];
		memset(slice, 0, sizeof(slice));
		for (int k = 0; k < 2; k++) {
			slice[k].slice_data_offset = kinds[i].offset;
			slice[k].slice_data_size = kinds[i].size;
		}
		VABufferID b[3];
		CHECK(!kosm_CreateBuffer(&ctx, context, VAPictureParameterBufferType, sizeof(pic), 1, &pic, &b[0]));
		CHECK(!kosm_CreateBuffer(&ctx, context, VASliceParameterBufferType, sizeof(slice[0]), kinds[i].count,
					 slice, &b[1]));
		CHECK(!kosm_CreateBuffer(&ctx, context, VASliceDataBufferType, sizeof(data), 1, data, &b[2]));
		CHECK(kosm_BeginPicture(&ctx, context, surface) == VA_STATUS_SUCCESS);
		CHECK(kosm_RenderPicture(&ctx, context, b, 3) == VA_STATUS_SUCCESS);
		const VAStatus end = kosm_EndPicture(&ctx, context);
		CHECK(end == (kinds[i].good ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_DECODING_ERROR));
		for (int k = 0; k < 3; k++) CHECK(kosm_DestroyBuffer(&ctx, b[k]) == VA_STATUS_SUCCESS);
	}

	VAImage image;
	uint8_t *at = NULL;
	CHECK(kosm_DeriveImage(&ctx, surface, &image) == VA_STATUS_SUCCESS);
	CHECK(kosm_MapBuffer(&ctx, image.buf, (void **)&at) == VA_STATUS_SUCCESS);
	unsigned wrong = 0;
	for (uint32_t y = 0; at && y < 65 + 33; y++) {
		const uint8_t *row = y < 65 ? at + image.offsets[0] + (size_t)y * image.pitches[0]
					    : at + image.offsets[1] + (size_t)(y - 65) * image.pitches[1];
		for (uint32_t x = 0; x < (y < 65 ? 67u : 68u); x++) wrong += row[x] != fake_sample(y, x);
	}
	CHECK(at && wrong == 0);
	CHECK(kosm_DestroyImage(&ctx, image.image_id) == VA_STATUS_SUCCESS);
	CHECK(kosm_DestroySurfaces(&ctx, &surface, 1) == VA_STATUS_SUCCESS);
	CHECK(kosm_DestroyContext(&ctx, context) == VA_STATUS_SUCCESS);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
	fake_host_end(child, path);
}

static VAStatus decode_vp9_frame(VADriverContextP ctx, VAContextID context, VASurfaceID surface) {
	VADecPictureParameterBufferVP9 pic;
	VASliceParameterBufferVP9 slice;
	uint8_t data[sizeof(kFrame)];
	memset(&pic, 0, sizeof(pic));
	memset(&slice, 0, sizeof(slice));
	slice.slice_data_size = sizeof(kFrame);
	memcpy(data, kFrame, sizeof(kFrame));
	VABufferID b[3];
	CHECK(!kosm_CreateBuffer(ctx, context, VAPictureParameterBufferType, sizeof(pic), 1, &pic, &b[0]));
	CHECK(!kosm_CreateBuffer(ctx, context, VASliceParameterBufferType, sizeof(slice), 1, &slice, &b[1]));
	CHECK(!kosm_CreateBuffer(ctx, context, VASliceDataBufferType, sizeof(data), 1, data, &b[2]));
	CHECK(kosm_BeginPicture(ctx, context, surface) == VA_STATUS_SUCCESS);
	CHECK(kosm_RenderPicture(ctx, context, b, 3) == VA_STATUS_SUCCESS);
	const VAStatus end = kosm_EndPicture(ctx, context);
	for (int k = 0; k < 3; k++) CHECK(kosm_DestroyBuffer(ctx, b[k]) == VA_STATUS_SUCCESS);
	return end;
}

/* The fake host's picture, from 0, that vaGetImage gives for the surface; -1 for an error. */
static int picture_of(VADriverContextP ctx, VASurfaceID surface) {
	VAImageFormat format = kImageFormats[0];
	VAImage image;
	uint8_t *at = NULL;
	CHECK(kosm_CreateImage(ctx, &format, 64, 64, &image) == VA_STATUS_SUCCESS);
	const VAStatus got = kosm_GetImage(ctx, surface, 0, 0, 64, 64, image.image_id);
	CHECK(kosm_MapBuffer(ctx, image.buf, (void **)&at) == VA_STATUS_SUCCESS);
	const int number = (uint8_t)(at[image.pitches[0] + 1] - fake_sample(1, 1));
	CHECK(kosm_DestroyImage(ctx, image.image_id) == VA_STATUS_SUCCESS);
	return got == VA_STATUS_SUCCESS ? number : -1;
}

/* The host keeps so many pictures and no more. What a surface shows is its own, or nothing. */
static void a_surface_has_its_own_picture_or_none(void) {
	const struct fake_host host = {
		.codecs = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_VP9, .features = ~0u, .w = 64, .h = 64, .places = 3,
	};
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	/* With the pvg driver the surfaces have memory and lose nothing. */
	const bool own = kosm_gpu_open(&drv_of(&ctx)->gpu);
	VAConfigID config;
	VAContextID context;
	VASurfaceID s[5];
	CHECK(kosm_CreateConfig(&ctx, VAProfileVP9Profile0, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 64, 64, VA_RT_FORMAT_YUV420, 5, s) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateContext(&ctx, config, 64, 64, 0, s, 5, &context) == VA_STATUS_SUCCESS);
	for (int i = 0; i < 5; i++) CHECK(decode_vp9_frame(&ctx, context, s[i]) == VA_STATUS_SUCCESS);
	/* The fourth took the first one's place, the fifth the second's. */
	for (int i = 0; i < 5; i++) CHECK(picture_of(&ctx, s[i]) == (own || i >= 2 ? i : -1));
	/* Nor does the first give that place back when it goes. */
	CHECK(kosm_DestroySurfaces(&ctx, &s[0], 1) == VA_STATUS_SUCCESS);
	CHECK(picture_of(&ctx, s[3]) == 3);
	/* Used again, it has a picture again. */
	CHECK(decode_vp9_frame(&ctx, context, s[1]) == VA_STATUS_SUCCESS);
	CHECK(own || picture_of(&ctx, s[1]) == 5);
	CHECK(picture_of(&ctx, s[4]) == 4);
	/* The host goes, and its pictures with it. */
	fake_host_end(child, path);
	CHECK(decode_vp9_frame(&ctx, context, s[2]) != VA_STATUS_SUCCESS);
	for (int i = 1; i < 5; i++) CHECK(own || picture_of(&ctx, s[i]) == -1);
	CHECK(kosm_DestroyContext(&ctx, context) == VA_STATUS_SUCCESS);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
}

#endif
