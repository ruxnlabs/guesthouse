/*
 * Single-frame CLI snapshot helper over rmframes (MIT).
 *
 * SPDX-License-Identifier: MIT
 * Copyright (c) 2026 RUXN LLC and contributors
 *
 * Usage: guesthouse-frame-snap <mach-service-name> <out-file> [timeout-ms]
 * Output header (little-endian): [u32 magic 'RMFS'][u32 width][u32 height][u32 stride][u32 fmt]
 *   fmt: 0 = BGRA8 (4 bytes/px), 1 = RGBA16F (8 bytes/px)
 */
#include "rmframes_sub.h"

#include <CoreFoundation/CoreFoundation.h>
#include <IOSurface/IOSurface.h>
#include <dispatch/dispatch.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct snap_state {
    const char *out_path;
    dispatch_semaphore_t done;
    rmf_sub *sub;
    uint32_t generation;
    IOSurfaceRef slots[RMF_MAX_SLOTS];
    uint32_t slot_count;
    int finished;
    int status;
} snap_state;

static void clear_slots(snap_state *st) {
    for (uint32_t i = 0; i < st->slot_count; i++) {
        if (st->slots[i]) {
            CFRelease(st->slots[i]);
            st->slots[i] = NULL;
        }
    }
    st->slot_count = 0;
}

static void write_u32_le(FILE *f, uint32_t v) {
    uint8_t b[4] = { (uint8_t)(v & 0xffu), (uint8_t)((v >> 8) & 0xffu),
                     (uint8_t)((v >> 16) & 0xffu), (uint8_t)((v >> 24) & 0xffu) };
    fwrite(b, 1, 4, f);
}

/* Decode 10-bit SMPTE ST.2084 PQ code values to linear light relative to 203-nit SDR white. */
static void build_pq10_lut(float lut[1024]) {
    const double m1 = 2610.0 / 16384.0;
    const double m2 = 2523.0 / 32.0;
    const double c1 = 3424.0 / 4096.0;
    const double c2 = 2413.0 / 128.0;
    const double c3 = 2392.0 / 128.0;
    const double sdr_white_nits = 203.0;
    for (uint32_t i = 0; i < 1024; i++) {
        double v = (double)i / 1023.0;
        double vp = pow(v, 1.0 / m2);
        double num = vp > c1 ? (vp - c1) : 0.0;
        double den = c2 - c3 * vp;
        double nits = den > 1e-12 ? pow(num / den, 1.0 / m1) * 10000.0 : 10000.0;
        lut[i] = (float)(nits / sdr_white_nits);
    }
}

static uint8_t linear_to_srgb8(float c) {
    if (c <= 0.0f) return 0u;
    if (c >= 1.0f) return 255u;
    float s = (c <= 0.0031308f) ? (c * 12.92f) : (1.055f * powf(c, 1.0f / 2.4f) - 0.055f);
    int v = (int)lroundf(s * 255.0f);
    return (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
}

/* SDR-preserving luminance shoulder: identity up to 0.8, smooth Reinhard compression above. */
static void tonemap_bt709(float *r, float *g, float *b) {
    float rf = *r > 0.0f ? *r : 0.0f;
    float gf = *g > 0.0f ? *g : 0.0f;
    float bf = *b > 0.0f ? *b : 0.0f;
    float lum = 0.2126f * rf + 0.7152f * gf + 0.0722f * bf;
    const float knee = 0.8f;
    if (lum > knee) {
        float over = lum - knee;
        float mapped = knee + (1.0f - knee) * (over / ((1.0f - knee) + over));
        float scale = mapped / lum;
        rf *= scale;
        gf *= scale;
        bf *= scale;
    }
    *r = rf;
    *g = gf;
    *b = bf;
}

static int dump_surface(const char *path, IOSurfaceRef surf, uint32_t width, uint32_t height) {
    if (IOSurfaceLock(surf, kIOSurfaceLockReadOnly, NULL) != kIOReturnSuccess) {
        return -1;
    }
    uint32_t fmt = IOSurfaceGetPixelFormat(surf);
    size_t row_bytes = IOSurfaceGetBytesPerRow(surf);
    const uint8_t *base = (const uint8_t *)IOSurfaceGetBaseAddress(surf);
    FILE *f = fopen(path, "wb");
    if (!base || !f || width == 0 || height == 0) {
        if (f) fclose(f);
        IOSurfaceUnlock(surf, kIOSurfaceLockReadOnly, NULL);
        return -1;
    }
    uint32_t out_fmt = (fmt == RMF_FORMAT_RGBA16F) ? 1u : 0u;
    uint32_t out_stride = width * (out_fmt == 1u ? 8u : 4u);
    write_u32_le(f, 0x53464D52u); /* 'RMFS' little-endian */
    write_u32_le(f, width);
    write_u32_le(f, height);
    write_u32_le(f, out_stride);
    write_u32_le(f, out_fmt);

    if (fmt == RMF_FORMAT_BGR10A2 || fmt == RMF_FORMAT_RGB10A2) {
        const uint32_t red = fmt == RMF_FORMAT_RGB10A2 ? 0u : 20u;
        float pq_lut[1024];
        build_pq10_lut(pq_lut);
        uint8_t *row_buf = malloc(out_stride);
        if (!row_buf) {
            fclose(f);
            IOSurfaceUnlock(surf, kIOSurfaceLockReadOnly, NULL);
            return -1;
        }
        for (uint32_t y = 0; y < height; y++) {
            const uint32_t *src = (const uint32_t *)(base + (size_t)y * row_bytes);
            for (uint32_t x = 0; x < width; x++) {
                uint32_t p = src[x];
                float b2020 = pq_lut[(p >> (20u - red)) & 0x3ffu];
                float g2020 = pq_lut[(p >> 10) & 0x3ffu];
                float r2020 = pq_lut[(p >> red) & 0x3ffu];
                /* ITU-R BT.2087 linear BT.2020 to linear BT.709/sRGB primaries. */
                float r709 = 1.6604910f * r2020 - 0.5876411f * g2020 - 0.0728499f * b2020;
                float g709 = -0.1245505f * r2020 + 1.1328999f * g2020 - 0.0083494f * b2020;
                float b709 = -0.0181508f * r2020 - 0.1005789f * g2020 + 1.1187297f * b2020;
                tonemap_bt709(&r709, &g709, &b709);
                row_buf[x * 4 + 0] = linear_to_srgb8(b709);
                row_buf[x * 4 + 1] = linear_to_srgb8(g709);
                row_buf[x * 4 + 2] = linear_to_srgb8(r709);
                row_buf[x * 4 + 3] = 255u;
            }
            fwrite(row_buf, 1, out_stride, f);
        }
        free(row_buf);
    } else {
        for (uint32_t y = 0; y < height; y++) {
            fwrite(base + (size_t)y * row_bytes, 1, out_stride, f);
        }
    }
    int err = ferror(f);
    fclose(f);
    IOSurfaceUnlock(surf, kIOSurfaceLockReadOnly, NULL);
    return err ? -1 : 0;
}

static void on_slots(void *ctx, uint32_t generation, uint32_t width, uint32_t height,
                     uint32_t count, IOSurfaceRef const *surfaces) {
    (void)width;
    (void)height;
    snap_state *st = (snap_state *)ctx;
    clear_slots(st);
    st->generation = generation;
    st->slot_count = count < RMF_MAX_SLOTS ? count : RMF_MAX_SLOTS;
    for (uint32_t i = 0; i < st->slot_count; i++) {
        if (surfaces[i]) {
            st->slots[i] = (IOSurfaceRef)CFRetain(surfaces[i]);
        }
    }
}

static void on_frame(void *ctx, const rmf_frame_msg *frame) {
    snap_state *st = (snap_state *)ctx;
    if (st->finished || frame->generation != st->generation || frame->slot >= st->slot_count) {
        return;
    }
    IOSurfaceRef surf = st->slots[frame->slot];
    if (surf && dump_surface(st->out_path, surf, frame->width, frame->height) == 0) {
        st->status = 0;
    }
    if (st->sub) {
        rmf_sub_release(st->sub, frame->generation, frame->slot);
    }
    st->finished = 1;
    dispatch_semaphore_signal(st->done);
}

static void on_gone(void *ctx) {
    snap_state *st = (snap_state *)ctx;
    if (!st->finished) {
        st->finished = 1;
        dispatch_semaphore_signal(st->done);
    }
}

static void on_refused(void *ctx, const char *reason) {
    if (reason && *reason) {
        fprintf(stderr, "rmframes refused: %s\n", reason);
    }
    on_gone(ctx);
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: guesthouse-frame-snap SERVICE OUT [TIMEOUT_MS]\n");
        return 2;
    }
    const char *service = argv[1];
    const char *out_path = argv[2];
    long timeout_ms = argc >= 4 ? strtol(argv[3], NULL, 10) : 1500;
    if (timeout_ms <= 0) timeout_ms = 1500;

    snap_state st;
    memset(&st, 0, sizeof(st));
    st.out_path = out_path;
    st.done = dispatch_semaphore_create(0);
    st.status = 1;

    dispatch_queue_t queue = dispatch_queue_create("com.ruxn.guesthouse.frame-snap", DISPATCH_QUEUE_SERIAL);
    rmf_sub_callbacks cb = { &st, on_slots, on_frame, on_gone, on_refused };
    char err[256] = { 0 };
    st.sub = rmf_sub_open_flags(service, queue, cb, RMF_HELLO_RGB10, err, sizeof(err));
    if (!st.sub) {
        fprintf(stderr, "rmf_sub_open(%s): %s\n", service, err);
        return 1;
    }
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout_ms * NSEC_PER_MSEC);
    if (dispatch_semaphore_wait(st.done, deadline) != 0) {
        fprintf(stderr, "timeout waiting for frame from %s\n", service);
    }
    rmf_sub *sub = st.sub;
    st.sub = NULL;
    rmf_sub_close(sub);
    dispatch_sync(queue, ^{});
    clear_slots(&st);
    return st.status;
}
