/* SPDX-License-Identifier: MIT */
/* sh mac/build-kosm-host.sh --test-dxva */
#import <CoreVideo/CoreVideo.h>
#import <Metal/Metal.h>
#include <assert.h>
#include <unistd.h>
#include "kosm_host_priv.h"
#include "kosm_host_vdec.h"
#include "dxva_import.h"
#include "../../guest/drivers/windows-pvg/ruxnwddm/kosm_dxva.h"

static _Atomic uint64_t *reply;

static void submit(struct kosm_host *h, unsigned context, struct kosm_dxva_import *req)
{
	req->sequence += 4;
	atomic_store(reply, req->sequence);
	kh_dxva_import(h, context, (const uint32_t *)req, KOSM_WORDS(*req));
}

static void drain(struct kh_ctx *c)
{
	for (int i = 0; i < 2000 && atomic_load(&c->dxva_pending); ++i) usleep(1000);
	assert(!atomic_load(&c->dxva_pending));
}

int main(void)
{
	@autoreleasepool {
		struct kosm_host *h = calloc(1, sizeof(*h));
		struct kh_ctx *c = calloc(1, sizeof(*c));
		id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
		assert(h && c && dev);
		h->device = dev;
		h->kb = calloc(1, KOSM_KERNEL_BLOCK_MOST + sizeof(*reply));
		h->kring = (uint8_t *)h->kb + KOSM_KERNEL_BLOCK_MOST + sizeof(*reply);
		reply = (_Atomic uint64_t *)(h->kring - sizeof(*reply));
		h->ctx[2] = c;
		c->host = h;
		c->open_serial = 17;
		c->regions_count = 3;
		c->regions = calloc(c->regions_count, sizeof(*c->regions));
		pthread_mutex_init(&c->compl_lock, NULL);

		CVPixelBufferRef pb = NULL;
		NSDictionary *opts = @{ (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
					   (id)kCVPixelBufferMetalCompatibilityKey: @YES };
		assert(!CVPixelBufferCreate(NULL, 64, 32, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
		                            (CFDictionaryRef)opts, &pb));
		assert(!CVPixelBufferLockBaseAddress(pb, 0));
		id<MTLBuffer> buffer[2];
		struct kh_region region[2];
		for (unsigned i = 0; i < 2; ++i) {
			memset(CVPixelBufferGetBaseAddressOfPlane(pb, i), 73 + i,
			       CVPixelBufferGetBytesPerRowOfPlane(pb, i) * (32 >> i));
			buffer[i] = [dev newBufferWithLength:4 << 20 options:MTLResourceStorageModeShared];
			assert(buffer[i]);
			memset(buffer[i].contents, 0, 8192);
			region[i] = (struct kh_region){ .id = i + 1, .serial = i + 3, .refs = 1, .size = 8192,
							   .kind = KOSM_REGION_GUEST, .buffer = buffer[i] };
			atomic_store(&c->regions[i + 1], &region[i]);
		}
		assert(!CVPixelBufferUnlockBaseAddress(pb, 0));
		IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
		unsigned id = KOSM_SURFACE_OWN | KOSM_VDEC_SURFACE_BASE;
		assert(!kosm_host_vdec_bind_iosurface(h, id, surf, 64, 32, KOSM_VDEC_FMT_NV12, 57));
		assert(kh_vdec_shows(id, 64, 32));
		void *plane = kosm_host_vdec_plane_texture(h, id, KOSM_VDEC_PLANE_Y);
		assert(plane);
		[(NSObject *)plane release];

		struct kosm_dxva_import req = { .version = KOSM_DXVA_VERSION, .open_serial = 17, .stamp = 57,
			.iosurface_id = IOSurfaceGetID(surf), .width = 64, .height = 32,
			.plane = {{1, 3, 256, 128}, {2, 4, 256, 128}} };
		submit(h, 0, &req);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_DONE));
		assert(!kh_vdec_shows(id, 64, 32));
		assert(!kh_vdec_retain_iosurface(id, NULL, NULL, NULL));
		assert(!kosm_host_vdec_plane_texture(h, id, KOSM_VDEC_PLANE_Y));
		req.surface = id;
		for (int i = 0; i < 8; ++i) {
			struct kosm_dxva_import bad = req;
			if (i == 0) bad.stamp++;
			if (i == 1) bad.iosurface_id++;
			if (i == 2) bad.open_serial++;
			if (i == 3) bad.plane[0].serial++;
			if (i == 4) bad.plane[1].offset = 8192;
			if (i >= 6) {
				// Enough storage for the rows, but too wide for Metal.
				region[0].size = buffer[0].length;
				bad.plane[0].pitch = i == 6 ? 16388 : 65536;
			}
			submit(h, i == 5 ? 3 : 2, &bad);
			region[0].size = 8192;
			assert(atomic_load(reply) == (bad.sequence | KOSM_DXVA_REFUSED));
			req.sequence = bad.sequence;
		}

		// A failed picture can outlive its decoder. A new probe must not
		// authorize recycling a staging suballocation until the blit retires.
		pthread_mutex_lock(&c->compl_lock);
		submit(h, 2, &req);
		assert(atomic_load(&c->dxva_pending) == 1);
		assert(!kosm_host_vdec_unbind_iosurface(h, id));
		assert(atomic_load(&region[0].refs) == 2 && atomic_load(&region[1].refs) == 2);
		req.surface = 0;
		submit(h, 0, &req);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_REFUSED));
		pthread_mutex_unlock(&c->compl_lock);
		drain(c);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_REFUSED));
		submit(h, 0, &req);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_DONE));
		req.surface = id;
		assert(!kosm_host_vdec_bind_iosurface(h, id, surf, 64, 32, KOSM_VDEC_FMT_NV12, 58));
		submit(h, 2, &req);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_REFUSED));
		req.stamp = 58;
		submit(h, 2, &req);
		drain(c);
		assert(atomic_load(reply) == (req.sequence | KOSM_DXVA_DONE));
		for (unsigned i = 0; i < 2; ++i) {
			assert(atomic_load(&region[i].refs) == 1);
			for (unsigned j = 0; j < 8192; ++j) {
				bool copied = j >= 256 && j < 256 + 128 * (32 >> i) && j % 128 < 64;
				assert(((uint8_t *)buffer[i].contents)[j] == (copied ? 73 + i : 0));
			}
			[buffer[i] release];
		}
		assert(!kosm_host_vdec_unbind_iosurface(h, id));
		CVPixelBufferRelease(pb);
		pthread_mutex_destroy(&c->compl_lock);
		free(c->regions);
		free(c);
		free(h->kb);
		free(h);
	}
	puts("DXVA import isolation, stale completions and NV12 Metal blit passed");
	return 0;
}
