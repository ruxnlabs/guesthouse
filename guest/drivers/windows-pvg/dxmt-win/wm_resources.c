// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: buffers and textures, over the task's memory or
// over surfaces and buffers. The views of textures are wm_views.c's.

#include "wm_internal.h"

// ---------------------------------------------------------------------
// Buffers and textures.

// RuxnVisibilityBufferNext: the calling thread's next newBuffer is a
// visibility result buffer, put at the start of an object of its own
// (translate.c: the device writes results only within 256 KiB of it).
static _Thread_local bool visibility_next;

__declspec(dllexport) void WINAPI RuxnVisibilityBufferNext(void)
{
	visibility_next = true;
}

obj_handle_t MTLDevice_newBuffer(obj_handle_t dev, struct WMTBufferInfo *info)
{
	struct memory m;
	obj_handle_t h = 0;
	uint32_t number;
	bool alone = visibility_next;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		alone = visibility_next;
		visibility_next = false;
		h = wm_kosm_new_buffer(info, alone);
		LeaveCriticalSection(&lock);
		return h;
	}
	if (info->memory.ptr) {
		// The memory the GPU reads has to be a buffer object's: a
		// program's own pages cannot be handed to the device.
		pvg_log("FAILED: newBuffer with the caller's own memory (%llu bytes)", info->length);
		return 0;
	}
	EnterCriticalSection(&lock);
	if ((info->options & 0xf0) == WMTResourceStorageModePrivate)
		note_once("private storage for a buffer: made shared, as pvgtri's are");
	visibility_next = false;
	// A range of a chunk: the chunk's object, at the range's offset.
	// A Direct3D 12 buffer: a GPU address that is a multiple of 64 KiB.
	if (alone ? allocate_alone(info->length, WM_USE_BUFFER, &m) :
	    (info->options & WMTResourceRuxnGpuAddress64K) ? allocate_aligned(info->length, WM_USE_BUFFER, 64u << 10, &m) :
							      allocate(info->length, WM_USE_BUFFER, &m)) {
		number = m.chunk->number;
		// A Direct3D 12 buffer reads zero when it is made, also over a
		// range another object used before (r143: the 64-bit add test's
		// buffer read the max test's bytes). The range is zeroed here,
		// once, as a texture's is (wm_texture_memory_zero); a range
		// handed out for the first time is zero already.
		if ((info->options & WMTResourceRuxnGpuAddress64K) && !m.zeroed) {
			memset(address(&m), 0, m.length);
			m.zeroed = true;
		}
		h = new_object(K_BUFFER);
		if (h) {
			objects[h].u.buffer.memory = m;
			objects[h].u.buffer.number = number;
			// Zero only when the range is new (wm_memory.c).
			if (m.zeroed) {
				objects[h].u.buffer.fresh = 1;
				InterlockedIncrement(&fresh_buffer_count);
			}
			WMT_MEMPTR_SET(info->memory, address(&m));
			info->gpu_address = m.chunk->gpu_address + m.offset;
		} else {
			wm_give_back(&m);
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newBuffer of %llu bytes", info->length);
	return h;
}

void MTLBuffer_didModifyRange(obj_handle_t buffer, uint64_t start, uint64_t length)
{
	struct object *b;

	CALLED();
	(void)start;
	(void)length;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_buffer_did_modify(buffer);
		LeaveCriticalSection(&lock);
		return;
	}
	// Shared memory: nothing to send. The buffer is no longer fresh.
	b = get(buffer, K_BUFFER);
	if (b && InterlockedExchange(&b->u.buffer.fresh, 0) == 1)
		InterlockedDecrement(&fresh_buffer_count);
}

void MTLBuffer_updateContents(obj_handle_t buffer, uint64_t offset, struct WMTConstMemoryPointer data,
			      uint64_t length)
{
	struct object *b;

	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_buffer_update_contents(buffer, offset, data, length);
		LeaveCriticalSection(&lock);
		return;
	}
	b = get(buffer, K_BUFFER);
	if (!b || offset + length > b->u.buffer.memory.length) {
		pvg_log("FAILED: updateContents out of range");
		return;
	}
	memcpy((UCHAR *)address(&b->u.buffer.memory) + offset, data.ptr, length);
	if (InterlockedExchange(&b->u.buffer.fresh, 0) == 1)
		InterlockedDecrement(&fresh_buffer_count);
}

static uint32_t bytes_per_pixel(uint32_t format)
{
	switch (format) {
	case WMTPixelFormatA8Unorm: case WMTPixelFormatR8Unorm: case WMTPixelFormatR8Unorm_sRGB:
	case WMTPixelFormatR8Snorm: case WMTPixelFormatR8Uint: case WMTPixelFormatR8Sint:
	case WMTPixelFormatStencil8:
		return 1;
	case WMTPixelFormatR16Unorm: case WMTPixelFormatR16Snorm: case WMTPixelFormatR16Uint:
	case WMTPixelFormatR16Sint: case WMTPixelFormatR16Float: case WMTPixelFormatRG8Unorm:
	case WMTPixelFormatRG8Unorm_sRGB: case WMTPixelFormatRG8Snorm: case WMTPixelFormatRG8Uint:
	case WMTPixelFormatRG8Sint: case WMTPixelFormatB5G6R5Unorm: case WMTPixelFormatDepth16Unorm:
		return 2;
	case WMTPixelFormatR32Uint: case WMTPixelFormatR32Sint: case WMTPixelFormatR32Float:
	case WMTPixelFormatRG16Unorm: case WMTPixelFormatRG16Snorm: case WMTPixelFormatRG16Uint:
	case WMTPixelFormatRG16Sint: case WMTPixelFormatRG16Float: case WMTPixelFormatRGBA8Unorm:
	case WMTPixelFormatRGBA8Unorm_sRGB: case WMTPixelFormatRGBA8Snorm: case WMTPixelFormatRGBA8Uint:
	case WMTPixelFormatRGBA8Sint: case WMTPixelFormatBGRA8Unorm: case WMTPixelFormatBGRA8Unorm_sRGB:
	case WMTPixelFormatRGB10A2Unorm: case WMTPixelFormatRGB10A2Uint: case WMTPixelFormatRG11B10Float:
	case WMTPixelFormatRGB9E5Float: case WMTPixelFormatBGR10A2Unorm: case WMTPixelFormatDepth32Float:
		return 4;
	case WMTPixelFormatRG32Uint: case WMTPixelFormatRG32Sint: case WMTPixelFormatRG32Float:
	case WMTPixelFormatRGBA16Unorm: case WMTPixelFormatRGBA16Snorm: case WMTPixelFormatRGBA16Uint:
	case WMTPixelFormatRGBA16Sint: case WMTPixelFormatRGBA16Float:
		return 8;
	case WMTPixelFormatRGBA32Uint: case WMTPixelFormatRGBA32Sint: case WMTPixelFormatRGBA32Float:
		return 16;
	default:
		return 0;
	}
}

// A texture's memory is what the device loads it from at first use, so a
// range taken again (wm_memory.c) is zeroed first, as a new one is. Once,
// when the texture is made: not in any frame's path.
bool wm_texture_memory_zero(const struct memory *m)
{
	if (!m->zeroed)
		memset(address(m), 0, m->length);
	return true;
}

#define PVG_STORAGE_PRIVATE 2	// MTLStorageModePrivate

static bool is_depth_or_stencil(uint32_t format)
{
	return format == WMTPixelFormatDepth16Unorm || format == WMTPixelFormatDepth32Float ||
	       format == WMTPixelFormatStencil8;
}

// Metal's Depth32Float_Stencil8, which DXMT makes for D24S8 and D32S8, is
// made as a Depth32Float texture and a Stencil8 texture of the same size,
// the pair the device takes in passes and pipelines (scenes depth and
// stencil-test); as one texture of its own format the helper refused it
// (scene depth-stencil-260). Pipelines name the two formats.
uint32_t wm_base_format(uint32_t format)
{
	/* Strip DXMT custom-swizzle bits (0xfff000) above the base Metal format. */
	return (format & 0xff000000u) == 0 ? (format & 0xfffu) : format;
}

uint32_t wm_depth_format(uint32_t format)
{
	return format == WMTPixelFormatDepth32Float_Stencil8 ? WMTPixelFormatDepth32Float : format;
}

uint32_t wm_stencil_format(uint32_t format)
{
	return format == WMTPixelFormatDepth32Float_Stencil8 ? WMTPixelFormatStencil8 : format;
}

// A compressed format's block of 4 x 4 pixels: its bytes, 0 for a format
// that is not compressed. Every BC format was drawn through the helper as
// Metal on the Mac draws the same bytes (harness/kinds.sh).
static uint32_t block_bytes(uint32_t format)
{
	switch (format) {
	case WMTPixelFormatBC1_RGBA: case WMTPixelFormatBC1_RGBA_sRGB: case WMTPixelFormatBC4_RUnorm:
	case WMTPixelFormatBC4_RSnorm:
		return 8;
	case WMTPixelFormatBC2_RGBA: case WMTPixelFormatBC2_RGBA_sRGB: case WMTPixelFormatBC3_RGBA:
	case WMTPixelFormatBC3_RGBA_sRGB: case WMTPixelFormatBC5_RGUnorm: case WMTPixelFormatBC5_RGSnorm:
	case WMTPixelFormatBC6H_RGBFloat: case WMTPixelFormatBC6H_RGBUfloat: case WMTPixelFormatBC7_RGBAUnorm:
	case WMTPixelFormatBC7_RGBAUnorm_sRGB:
		return 16;
	default:
		return 0;
	}
}

// The levels of a compressed texture that are a whole block or more each
// way: with a level of 2 x 2 or 1 x 1 the device fails the command buffer
// (scenes bc1-levels, bc1-levels-shared), so the device's texture stops
// before them. Copies into the smaller levels are dropped (translate.c);
// a sampler that reaches past the last level reads the last.
static uint32_t whole_block_levels(uint32_t width, uint32_t height, uint32_t levels)
{
	uint32_t n = 0;

	while (n < levels && (width >> n) >= 4 && (height >> n) >= 4)
		n++;
	return n;
}

// RUXN_TEXTURE_ATOMIC: 0 off, 1 on for every texture DXMT asks it for, -1
// (unset) the default, RG32Uint textures only.
static int texture_atomics_wanted(void)
{
	static int wanted = -2;
	char value[4];

	if (wanted == -2) {
		wanted = -1;
		if (GetEnvironmentVariableA("RUXN_TEXTURE_ATOMIC", value, sizeof(value)) == 1)
			wanted = value[0] == '1' ? 1 : value[0] == '0' ? 0 : -1;
	}
	return wanted;
}

// The texture the device makes for DXMT's description: 2D, a 2D array, a
// cube or a 3D texture, each with levels (harness/kinds.sh), or 2D
// multisample of 2, 4 or 8 samples and one level (scenes msaa-small-clear,
// msaa-small). A cube array, a multisample array and 1D textures (DXMT
// makes none) are refused. False with the reason logged.
bool wm_device_texture(const struct WMTTextureInfo *info, struct pvg_wire_texture *texture)
{
	bool multisample = info->type == WMTTextureType2DMultisample && info->mipmap_level_count <= 1 &&
			   (info->sample_count == 2 || info->sample_count == 4 || info->sample_count == 8);
	bool kind = info->type == WMTTextureType2D || info->type == WMTTextureType2DArray ||
		    info->type == WMTTextureTypeCube || info->type == WMTTextureTypeCubeArray ||
		    info->type == WMTTextureType3D;
	// RUXN_NO_TEXTURE_KINDS in a process's environment keeps it to 2D, as
	// before 0.3.63: one new device behaviour a guest run (BC, then kinds).
	static int plain_only = -1;

	if (plain_only < 0)
		plain_only = GetEnvironmentVariableA("RUXN_NO_TEXTURE_KINDS", NULL, 0) != 0;
	if (plain_only && info->type != WMTTextureType2D)
		kind = false;

	if ((!kind || info->sample_count > 1) && !multisample) {
		pvg_log("FAILED: newTexture of type %u, %u samples, %u slices: 2D, 2D arrays, cubes and 3D "
			"textures, and 2D multisample ones of 2, 4 or 8 samples", (unsigned)info->type,
			(unsigned)info->sample_count, info->array_length);
		return false;
	}
	pvg_wire_texture_init(texture);
	// A kind-2 CubeArray samples its second cube as its first on the host PVG device,
	// so store it as a 2D array of 6*N slices with a CubeArray view (kind 8).
	texture->type = info->type == WMTTextureTypeCubeArray ? WMTTextureType2DArray : info->type;
	texture->format = wm_depth_format(wm_base_format(info->pixel_format));
	texture->width = info->width;
	texture->height = info->height;
	texture->depth = info->type == WMTTextureType3D && info->depth ? info->depth : 1;
	if (info->type == WMTTextureTypeCubeArray)
		texture->array_length = (info->array_length ? info->array_length : 1) * 6;
	else
		texture->array_length = info->type == WMTTextureType2DArray && info->array_length ? info->array_length : 1;
	texture->levels = info->mipmap_level_count ? info->mipmap_level_count : 1;
	texture->usage = info->usage & (WMTTextureUsageShaderRead | WMTTextureUsageShaderWrite |
					WMTTextureUsageRenderTarget | WMTTextureUsagePixelFormatView);
	// Texture atomics: on the RG32Uint backing of 64-bit typed UAVs,
	// where Metal's 64-bit min/max need them (measured: the host device
	// takes the bit, d3d12sm6 test 6 in pkg124); RUXN_TEXTURE_ATOMIC=0
	// turns them off, =1 passes them for every texture DXMT asks them for
	// (its R32 UAV textures too).
	if ((info->usage & WMTTextureUsageShaderAtomic) &&
	    (texture_atomics_wanted() == 1 ||
	     (texture_atomics_wanted() < 0 && info->pixel_format == WMTPixelFormatRG32Uint)))
		texture->usage |= WMTTextureUsageShaderAtomic;
	if (info->options & 0xf0)
		note_once("a texture's storage mode: kept shared, as pvgtri's (its content is the host's)");
	// Depth and stencil are private, as the device took them in the
	// scenes (depth, stencil-test); nothing reads them back. So are the
	// kinds and compressed formats, as the scenes that held them made them.
	if (is_depth_or_stencil(texture->format) || info->type != WMTTextureType2D ||
	    block_bytes(info->pixel_format))
		texture->storage = PVG_STORAGE_PRIVATE;
	// A multisample texture lives on the GPU alone, as Metal has it.
	if (multisample) {
		texture->samples = info->sample_count;
		texture->storage = PVG_STORAGE_PRIVATE;
	}
	if (block_bytes(info->pixel_format)) {
		uint32_t levels = whole_block_levels(info->width, info->height, texture->levels);

		if (!levels) {
			pvg_log("FAILED: newTexture %ux%u of compressed format %u, type %u: smaller than a block",
				info->width, info->height, (unsigned)info->pixel_format, (unsigned)info->type);
			return false;
		}
		if (levels < texture->levels)
			note_once("a compressed texture's levels smaller than a block: left out on the device");
		texture->levels = levels;
	}
	return true;
}

// The description and the bytes of the task's memory of a texture.
size_t wm_texture_describe(UCHAR *description, size_t size, uint32_t number, const struct pvg_wire_texture *texture,
			   uint32_t format, uint64_t *bytes)
{
	uint32_t block = block_bytes(format), bpp = bytes_per_pixel(texture->format);

	if (block) {
		*bytes = pvg_wire_compressed_texture_bytes(texture, 4, 4, block);
		return pvg_wire_compressed_texture(description, size, number, texture, 0, 4, 4, block);
	}
	*bytes = bpp ? pvg_wire_texture_bytes(texture, bpp) : 0;
	return bpp ? pvg_wire_texture(description, size, number, texture, 0, bpp) : 0;
}

// The stencil half of a depth-and-stencil texture: its own object of the
// same type, size and slices, a byte a pixel, private. Under winemetal's lock.
bool wm_stencil_half(const struct pvg_wire_texture *depth, uint32_t *number, struct memory *m)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_texture texture = *depth;
	uint64_t bytes = 0;
	size_t length;

	texture.format = WMTPixelFormatStencil8;
	texture.usage = depth->usage & (WMTTextureUsageShaderRead | WMTTextureUsageRenderTarget);
	texture.storage = PVG_STORAGE_PRIVATE;
	*number = wm_take_number();
	length = wm_texture_describe(description, sizeof(description), *number, &texture, texture.format, &bytes);
	return *number && length && allocate(bytes, WM_USE_TEXTURE, m) && wm_texture_memory_zero(m) &&
	       create_object(*number, RUXNPVG_OBJECT_TEXTURE, m, 0, description + PVG_WIRE_HEAD_TEXTURE,
			     (ULONG)(length - PVG_WIRE_HEAD_TEXTURE));
}

// Creates a kind-8 CubeArray view over a 2DArray backing texture. Under winemetal's lock.
uint32_t wm_cube_array_view(uint32_t base_number, const struct pvg_wire_texture *texture, uint64_t *id_inout)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	uint32_t vnum = wm_take_number();
	size_t vlen = vnum ? pvg_wire_texture_view_range(description, sizeof(description), vnum, base_number,
							 texture->format, WMTTextureTypeCubeArray, 0,
							 texture->levels, 0, texture->array_length, NULL)
			   : 0;
	uint64_t vid = 0;

	if (vnum && vlen &&
	    wm_create_bare_object(vnum, RUXNPVG_OBJECT_TEXTURE_VIEW, 0, description, (ULONG)vlen) &&
	    wm_place(vnum, WM_PLACE_VIEW, base_number, &vid)) {
		*id_inout = vid;
		return vnum;
	}
	pvg_log("FAILED: cube array view over texture %u", base_number);
	if (vnum)
		wm_destroy_task_object(vnum);
	return 0;
}

// The user-mode driver may have asked that this one lie over a device
// surface (wm_surface.c). The host gives such a texture no placement; its
// resource id is a view's. Under winemetal's lock.
static obj_handle_t surface_texture(struct WMTTextureInfo *info)
{
	uint64_t id = 0;
	uint32_t view = 0, number;
	ULONG handle = 0;
	obj_handle_t h = 0;

	number = wm_surface_texture(info, &view, &id, &handle);
	if (number) {
		h = new_object(K_TEXTURE);
		if (h) {
			objects[h].u.texture.surface_handle = handle;
			objects[h].u.texture.number = number;
			objects[h].u.texture.view_number = view;
			objects[h].u.texture.resource_id = id;
			objects[h].u.texture.info = *info;
			objects[h].u.texture.info.pixel_format = wm_base_format(info->pixel_format);
			objects[h].u.texture.surface = true;
			info->gpu_resource_id = id;
		}
	}
	if (!h)
		pvg_log("FAILED: newTexture %ux%u over a surface", info->width, info->height);
	return h;
}

obj_handle_t MTLDevice_newTexture(obj_handle_t dev, struct WMTTextureInfo *info)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_texture texture;
	struct memory m;
	obj_handle_t h = 0;
	bool split = info->pixel_format == WMTPixelFormatDepth32Float_Stencil8;
	uint64_t bytes = 0;
	uint32_t number;
	size_t length;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_texture(info);
		LeaveCriticalSection(&lock);
		return h;
	}
	if (!wm_device_texture(info, &texture))
		return 0;
	EnterCriticalSection(&lock);
	if (wm_surface_wanted(info)) {
		h = surface_texture(info);
		LeaveCriticalSection(&lock);
		return h;
	}
	number = 0;
	length = wm_texture_describe(description, sizeof(description), 0, &texture, info->pixel_format, &bytes);
	if (length && allocate(bytes, WM_USE_TEXTURE, &m) && wm_texture_memory_zero(&m)) {
		number = wm_take_number();
		length = number ? wm_texture_describe(description, sizeof(description), number, &texture,
						      info->pixel_format, &bytes) : 0;
	}
	if (number && length &&
	    create_object(number, RUXNPVG_OBJECT_TEXTURE, &m, 0, description + PVG_WIRE_HEAD_TEXTURE,
			  (ULONG)(length - PVG_WIRE_HEAD_TEXTURE))) {
		uint64_t id = 0;
		uint32_t view_num = 0;

		// The resource id DXMT writes into its tables: the host's.
		if (((info->usage & (WMTTextureUsageShaderRead | WMTTextureUsageShaderWrite)) ||
		     info->type == WMTTextureTypeCubeArray) &&
		    !wm_place(number, WM_PLACE_LISTED, 0, &id))
			pvg_log("FAILED: the placement of texture %u", number);
		if (info->type == WMTTextureTypeCubeArray)
			view_num = wm_cube_array_view(number, &texture, &id);
		// Big textures said one by one, where their memory and number are
		// (memgrow, run rn77: at 243 MB a new texture read back an older
		// one's colour).
		static int every = -1;

		if (every < 0)
			every = GetEnvironmentVariableA("RUXN_LOG_TEXTURES", NULL, 0) != 0;
		if (every || m.length >= (1u << 20))
			pvg_log("texture %u: %ux%ux%u type %u, %u slices, %u levels, format %u, %llu bytes at chunk %u "
				"offset %#llx, resource id %llu", number, info->width, info->height, texture.depth,
				(unsigned)info->type, texture.array_length, texture.levels, (unsigned)info->pixel_format,
				(unsigned long long)m.length, wm_chunk_index(m.chunk), (unsigned long long)m.offset,
				(unsigned long long)id);
		h = new_object(K_TEXTURE);
		if (h) {
			objects[h].u.texture.memory = m;
			objects[h].u.texture.number = number;
			objects[h].u.texture.view_number = view_num;
			objects[h].u.texture.resource_id = id;
			objects[h].u.texture.info = *info;
			objects[h].u.texture.info.pixel_format = wm_base_format(info->pixel_format);
			objects[h].u.texture.device_levels = (uint16_t)texture.levels;
			info->gpu_resource_id = id;
			if (split && !wm_stencil_half(&texture, &objects[h].u.texture.stencil_number,
						      &objects[h].u.texture.stencil_memory))
				pvg_log("FAILED: the stencil half of a %ux%u depth-and-stencil texture", info->width,
					info->height);
			else if (split)
				note_first("a depth-and-stencil texture: made as a depth and a stencil texture");
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newTexture %ux%u type %u format %u", info->width, info->height, (unsigned)info->type,
			(unsigned)info->pixel_format);
	else if (info->type != WMTTextureType2D && info->type != WMTTextureType2DMultisample)
		note_first("a 2D array, cube or 3D texture");
	if (h && block_bytes(info->pixel_format))
		note_first("a block-compressed texture");
	return h;
}

// A texture over a buffer's memory (kind 8, operation 9, as Metal's
// newTextureWithDescriptor:offset:bytesPerRow: makes): DirectWrite's glyphs and other typed buffer views
// are read through these. The buffer's bytes are the texture's, so nothing
// is copied. It lies over the buffer's chunk object at the buffer's place in
// it; command 67 lists that object, never the texture, and its resource id
// comes from naming it with the object listed (wm_place). It is deleted
// when its last reference goes (wm_objects.c).
#define TEXTURE_OVER_BUFFER_ALIGN 16u

obj_handle_t MTLBuffer_newTexture(obj_handle_t buffer, struct WMTTextureInfo *info, uint64_t offset,
				  uint64_t bytes_per_row)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_texture texture;
	struct object *b;
	obj_handle_t h = 0;
	uint32_t number = 0, chunk = 0;
	uint64_t id = 0;
	size_t length;

	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_buffer_new_texture(buffer, info, offset, bytes_per_row);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	b = get(buffer, K_BUFFER);
	// The device takes a texture over a buffer only from a start that is a
	// multiple of 16 bytes into the buffer's object: at 4 the helper said
	// "Failed to get texture" and refused the command buffer that read it
	// (harness scenes texel-buffer-offset4, -offset16). Such a view is
	// refused here, so its create fails instead of the work that uses it.
	if (b && (b->u.buffer.memory.offset + offset) % TEXTURE_OVER_BUFFER_ALIGN) {
		pvg_log("FAILED: newTexture over buffer %llu at %llu bytes into its object, not a multiple of %u",
			(unsigned long long)buffer, (unsigned long long)(b->u.buffer.memory.offset + offset),
			TEXTURE_OVER_BUFFER_ALIGN);
		b = NULL;
	}
	if (b) {
		chunk = b->u.buffer.number;
		pvg_wire_texture_init(&texture);
		texture.type = info->type;
		texture.format = wm_base_format(info->pixel_format);
		texture.width = info->width;
		texture.height = info->height ? info->height : 1;
		texture.usage = info->usage & (WMTTextureUsageShaderRead | WMTTextureUsageShaderWrite |
					       WMTTextureUsageRenderTarget | WMTTextureUsagePixelFormatView);
		texture.storage = 0;	// shared, as the buffer
		number = wm_take_number();
		length = pvg_wire_texture_over_buffer(description, sizeof(description), number, chunk,
						      b->u.buffer.memory.offset + offset, bytes_per_row, &texture);
		if (number && length &&
		    wm_create_bare_object(number, RUXNPVG_OBJECT_TEXTURE_VIEW, 0, description, (ULONG)length)) {
			if (!wm_place(number, WM_PLACE_VIEW, chunk, &id))
				pvg_log("FAILED: the placement of texture %u over buffer object %u", number, chunk);
			h = new_object(K_TEXTURE);
			if (h) {
				objects[h].u.texture.number = number;
				objects[h].u.texture.listed = chunk;
				objects[h].u.texture.resource_id = id;
				objects[h].u.texture.info = *info;
				objects[h].u.texture.info.pixel_format = wm_base_format(info->pixel_format);
				objects[h].u.texture.view = true;	// not a texture's own memory
				objects[h].u.texture.own_view = true;	// deleted with its handle
				// Held: the buffer's memory must not be given back
				// while the texture reads it.
				objects[h].u.texture.over = buffer;
				InterlockedIncrement(&objects[buffer].references);
				info->gpu_resource_id = id;
			}
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newTexture over buffer %llu: format %u, %ux%u, type %u, offset %llu, %llu bytes a row",
			(unsigned long long)buffer, (unsigned)info->pixel_format, info->width, info->height,
			(unsigned)info->type, (unsigned long long)offset, (unsigned long long)bytes_per_row);
	else
		// Each one said (lab log), to read a refused submit against its
		// format, offset and rows (rn121: typed buffer views refused).
		pvg_log("texture %u over buffer object %u: format %u, %ux%u, type %u, offset %llu (%llu into the "
			"object), %llu bytes a row", number, chunk, (unsigned)info->pixel_format, info->width,
			info->height, (unsigned)info->type, (unsigned long long)offset,
			(unsigned long long)(objects[buffer].u.buffer.memory.offset + offset),
			(unsigned long long)bytes_per_row);
	return h;
}

static bool texture_region_layout(const struct WMTTextureInfo *info, struct WMTOrigin origin, struct WMTSize size,
				  uint64_t level, uint64_t slice, uint64_t *offset_out, uint64_t *row_stride_out,
				  uint64_t *slice_stride_out, uint64_t *copy_row_bytes_out, uint64_t *rows_out)
{
	struct pvg_wire_texture wt;
	uint32_t block = block_bytes(info->pixel_format);
	uint32_t bpp = bytes_per_pixel(wm_depth_format(wm_base_format(info->pixel_format)));
	uint32_t bw = block ? 4 : 1, bh = block ? 4 : 1, bpb = block ? block : bpp;
	uint64_t slice_bytes = 0, level_off = 0, cur_row = 0, cur_slice = 0;
	uint32_t l, levels, w, h;

	if (!bpb || !wm_device_texture(info, &wt) || level >= wt.levels)
		return false;
	levels = wt.levels ? wt.levels : 1;
	for (l = 0; l < levels; l++) {
		uint32_t lw = wt.width >> l ? wt.width >> l : 1;
		uint32_t lh = wt.height >> l ? wt.height >> l : 1;
		uint32_t ld = (wt.type == WMTTextureType3D && (wt.depth >> l)) ? (wt.depth >> l) : 1;
		uint64_t rbytes = ((lw + bw - 1) / bw) * (uint64_t)bpb;
		uint64_t sbytes = rbytes * ((lh + bh - 1) / bh);
		uint64_t lbytes = sbytes * ld;

		if (l == level) {
			level_off = slice_bytes;
			cur_row = rbytes;
			cur_slice = sbytes;
		}
		slice_bytes += lbytes;
	}
	w = (uint32_t)size.width;
	h = (uint32_t)size.height;
	*row_stride_out = cur_row;
	*slice_stride_out = cur_slice;
	*copy_row_bytes_out = ((w + bw - 1) / bw) * (uint64_t)bpb;
	*rows_out = (h + bh - 1) / bh;
	*offset_out = slice * slice_bytes + level_off + origin.z * cur_slice +
		      (origin.y / bh) * cur_row + (origin.x / bw) * (uint64_t)bpb;
	return true;
}

static void copy_texture_cpu(obj_handle_t tex_h, struct WMTOrigin origin, struct WMTSize size, uint64_t level,
			     uint64_t slice, struct WMTMemoryPointer data, uint64_t bytes_per_row,
			     uint64_t bytes_per_image, bool to_texture)
{
	struct object *t;
	uint64_t tex_off = 0, tex_row = 0, tex_slice = 0, copy_bytes = 0, rows = 0;
	uint64_t z, y, depth;
	UCHAR *base;

	if (!data.ptr || !size.width || !size.height)
		return;
	EnterCriticalSection(&lock);
	if (!to_texture && wm_in_flight_active())
		wm_drain_in_flight();
	t = get(tex_h, K_TEXTURE);
	if (!t || t->u.texture.surface || t->u.texture.view || !t->u.texture.memory.chunk)
		goto out;
	if (!to_texture) {
		struct {
			struct ruxnpvg_sync hdr;
			uint32_t id;
		} s = { { 1, 0 }, t->u.texture.number };

		wm_control("sync", RUXNPVG_IOCTL_SYNC, &s, sizeof(s), NULL, 0);
	}
	if (!texture_region_layout(&t->u.texture.info, origin, size, level, slice, &tex_off, &tex_row, &tex_slice,
				   &copy_bytes, &rows))
		goto out;
	depth = size.depth ? size.depth : 1;
	if (!bytes_per_row)
		bytes_per_row = copy_bytes;
	if (!bytes_per_image)
		bytes_per_image = bytes_per_row * rows;
	if (tex_off + (depth - 1) * tex_slice + (rows - 1) * tex_row + copy_bytes > t->u.texture.memory.length)
		goto out;
	base = (UCHAR *)address(&t->u.texture.memory) + tex_off;
	for (z = 0; z < depth; z++) {
		const UCHAR *usr_slice = (const UCHAR *)data.ptr + z * bytes_per_image;
		UCHAR *tex_z = base + z * tex_slice;

		for (y = 0; y < rows; y++) {
			if (to_texture)
				memcpy(tex_z + y * tex_row, usr_slice + y * bytes_per_row, (size_t)copy_bytes);
			else
				memcpy((UCHAR *)usr_slice + y * bytes_per_row, tex_z + y * tex_row, (size_t)copy_bytes);
		}
	}
out:
	LeaveCriticalSection(&lock);
}

void MTLTexture_replaceRegion(obj_handle_t texture, struct WMTOrigin origin, struct WMTSize size, uint64_t level,
			      uint64_t slice, struct WMTMemoryPointer data, uint64_t bytes_per_row,
			      uint64_t bytes_per_image)
{
	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_texture_cpu_copy(texture, origin, size, level, slice, data, bytes_per_row,
					 bytes_per_image, true);
		LeaveCriticalSection(&lock);
		return;
	}
	copy_texture_cpu(texture, origin, size, level, slice, data, bytes_per_row, bytes_per_image, true);
}

void MTLTexture_getBytes(obj_handle_t texture, struct WMTOrigin origin, struct WMTSize size, uint64_t level,
			 uint64_t slice, struct WMTMemoryPointer data, uint64_t bytes_per_row,
			 uint64_t bytes_per_image)
{
	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_texture_cpu_copy(texture, origin, size, level, slice, data, bytes_per_row,
					 bytes_per_image, false);
		LeaveCriticalSection(&lock);
		return;
	}
	copy_texture_cpu(texture, origin, size, level, slice, data, bytes_per_row, bytes_per_image, false);
}
