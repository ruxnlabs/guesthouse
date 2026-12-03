// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Objects of kind 8: textures one operation describes from
// another object. The kernel writes no head for them, so it checks the
// whole operation instead: that it names the new object's own number, that
// what it is made from is an object of this task of the right kind, and for
// a texture over a buffer that every byte it can reach lies inside the
// buffer, so the host never reads past what the task owns.
//
//   operation 7, 20 bytes: a view of a whole texture over a surface (kind
//     11), the base's number at 12 (seam study, view-look).
//   operation 8, 52 bytes: a view of some levels and slices of a texture
//     (kind 2 or 11), of a type view_held allows, the base's format: the base at 12,
//     format at 16, type at 18, first level, levels, first slice and slices
//     from 20, 64 bits each (wire library, held by the helper in view-level).
//   operation 27, 56 bytes: operation 8 with a swizzle of four bytes after it.
//   operation 9, 64 bytes: a texture over a buffer (kind 1): the buffer's
//     number at 12, the offset at 16 and the bytes a row at 24, 64 bits
//     each, the texture descriptor at 32 (held by the helper in scene
//     texture-buffer, 2026-11-26).

#include "pvg.h"
#include "pvg_task.h"

#define OP_RANGE		8
#define OP_RANGE_BYTES		52
#define RANGE_FORMAT		16
#define RANGE_TYPE		18
#define RANGE_FIRST_LEVEL	20
#define RANGE_LEVELS		28
#define RANGE_FIRST_SLICE	36
#define RANGE_SLICES		44
#define OP_OVER_BUFFER		9
// Operation 27: operation 8 and four bytes more, the view's red, green,
// blue and alpha each one of Metal's swizzles (0 zero, 1 one, 2 to 5 the
// channels); held by the helper in 3d-view-swizzle and bgrx-view.
#define OP_SWIZZLE		27
#define OP_SWIZZLE_BYTES	56
#define SWIZZLE_AT		52
#define MOST_SWIZZLE		5
#define OP_OVER_BUFFER_BYTES	64
#define OVER_BUFFER_BASE	12
#define OVER_BUFFER_OFFSET	16
#define OVER_BUFFER_ROW		24
#define DESCRIPTOR		32	// the texture descriptor in an operation 9
#define DESC_TYPE		0	// low four bits
#define DESC_FORMAT		2	// 16 bits
#define DESC_WIDTH		4
#define DESC_HEIGHT		8
#define DESC_DEPTH		12
#define DESC_LEVELS		16	// 16 bits each from here
#define DESC_SAMPLES		18
#define DESC_ARRAY		20
#define TYPE_2D			2	// MTLTextureType2D
#define TYPE_2D_ARRAY		3
#define TYPE_CUBE		5
#define TYPE_CUBE_ARRAY		6
#define TYPE_3D			7
#define TYPE_BUFFER		9	// MTLTextureTypeTextureBuffer
#define MOST_SIDE		16384
#define LEVELS_MASK		0x3fff	// a plain texture's level count, 14 bits
#define PLAIN_DIMENSION		24	// in a kind 2 tail: before the levels
#define PLAIN_LEVEL		36	// each level's layout
#define OP_HEAD			12	// an operation's number, length and object
#define SURFACE_DESCRIPTOR	12	// in operation 12

static ULONG get32(const UCHAR *at)
{
	return (ULONG)at[0] | (ULONG)at[1] << 8 | (ULONG)at[2] << 16 | (ULONG)at[3] << 24;
}

static ULONG64 get64(const UCHAR *at)
{
	return (ULONG64)get32(at) | (ULONG64)get32(at + 4) << 32;
}

static USHORT get16(const UCHAR *at)
{
	return (USHORT)(at[0] | at[1] << 8);
}

// Bytes a pixel of the uncompressed colour formats a texture over a buffer
// may have, by Metal's MTLPixelFormat numbers; 0 for any other, which is
// refused.
static ULONG bytes_per_pixel(ULONG format)
{
	switch (format) {
	case 1:							// A8
	case 10: case 12: case 13: case 14:			// R8
		return 1;
	case 20: case 22: case 23: case 24: case 25:		// R16
	case 30: case 32: case 33: case 34:			// RG8
		return 2;
	case 53: case 54: case 55:				// R32
	case 60: case 62: case 63: case 64: case 65:		// RG16
	case 70: case 71: case 72: case 73: case 74:		// RGBA8
	case 80: case 81:					// BGRA8
	case 90: case 91: case 92: case 93: case 94:		// packed 32-bit
		return 4;
	case 103: case 104: case 105:				// RG32
	case 110: case 112: case 113: case 114: case 115:	// RGBA16
		return 8;
	case 123: case 124: case 125:				// RGBA32
		return 16;
	default:
		return 0;
	}
}

static NTSTATUS check_over_buffer(struct pvg_task *task, const struct pvg_object *self, const UCHAR *tail)
{
	const struct pvg_object *base = task_object(task, get32(tail + OVER_BUFFER_BASE));
	const UCHAR *d = tail + DESCRIPTOR;
	ULONG64 offset = get64(tail + OVER_BUFFER_OFFSET), row = get64(tail + OVER_BUFFER_ROW);
	ULONG type = d[DESC_TYPE] & 15, width = get32(d + DESC_WIDTH), height = get32(d + DESC_HEIGHT);
	ULONG bpp = bytes_per_pixel(get16(d + DESC_FORMAT));

	if (!base || base == self || base->kind != RUXNPVG_OBJECT_BUFFER)
		return E_INVAL;
	if ((type != TYPE_2D && type != TYPE_BUFFER) || get32(d + DESC_DEPTH) != 1 || get16(d + DESC_LEVELS) != 1 ||
	    get16(d + DESC_SAMPLES) != 1 || get16(d + DESC_ARRAY) != 1 || !bpp)
		return E_INVAL;
	if (!width || !height || width > MOST_SIDE * MOST_SIDE || height > MOST_SIDE ||
	    row < (ULONG64)width * bpp || row > base->bytes)
		return E_INVAL;
	// The last row ends inside the buffer; the sums cannot wrap, as each
	// part is below the buffer's length or bounded above.
	if (offset > base->bytes || row * (height - 1) + (ULONG64)width * bpp > base->bytes - offset)
		return E_INVAL;
	return STATUS_SUCCESS;
}

// Whether a texture over a surface (operation 12, descriptor at 12) fits the
// surface's rows: BGRA8 as wide as the surface, or a format of one byte a
// pixel four times as wide (helper scene surface-r8), in each case short of
// the surface's width by less than the padding that makes a surface a
// multiple of 4 pixels wide (ruxnwddm_umd.h; helper scene surface-narrow).
// Any other format is refused.
#define BGRA8_UNORM	80
#define BGRA8_SRGB	81
#define RGBA8_UNORM	70
#define RGBA8_SRGB	71
#define RGB10A2_UNORM	90
#define RGB10A2_UINT	91
#define BGR10A2_UNORM	94
#define RGBA16_FLOAT	115

BOOLEAN pvg_surface_texture_fits(const UCHAR *tail, ULONG surface_width, ULONG surface_pixel_bytes)
{
	ULONG format = get16(tail + SURFACE_DESCRIPTOR + DESC_FORMAT);
	ULONG width = get32(tail + SURFACE_DESCRIPTOR + DESC_WIDTH);

	if (surface_pixel_bytes == 8)
		return format == RGBA16_FLOAT && width && RUXNWDDM_SURFACE_WIDTH(width) == surface_width;

	// Four bytes a pixel, as the surface: BGRA8, or RGBA8 / RGB10A2 shared
	// between programs that read it so (helper scene surface-rgba).
	if (format == BGRA8_UNORM || format == BGRA8_SRGB || format == RGBA8_UNORM || format == RGBA8_SRGB ||
	    format == RGB10A2_UNORM || format == RGB10A2_UINT || format == BGR10A2_UNORM)
		return width && RUXNWDDM_SURFACE_WIDTH(width) == surface_width;
	if (bytes_per_pixel(format) != 1 || !width)
		return FALSE;
	return RUXNWDDM_SURFACE_WIDTH_ONE_BYTE(width) == surface_width;
}

// Notes what a view will be checked against: a texture's levels and pixel
// format, read from its own description as the program gave it (kind 2:
// the levels' layout, then operation 1 with its descriptor; kind 11:
// operation 12 with its descriptor). Unreadable, they stay 0 and no view
// of it passes.
void pvg_view_note_texture(struct pvg_object *object, const UCHAR *tail, ULONG size)
{
	ULONG at;

	object->levels = 0;
	object->format = 0;
	object->type = TYPE_2D;
	object->slices = 1;
	if (object->kind == RUXNPVG_OBJECT_SURFACE_TEXTURE) {
		if (size >= SURFACE_DESCRIPTOR + DESC_FORMAT + 2) {
			object->levels = 1;
			object->format = get16(tail + SURFACE_DESCRIPTOR + DESC_FORMAT);
		}
		return;
	}
	if (object->kind != RUXNPVG_OBJECT_TEXTURE || size < 2)
		return;
	at = PLAIN_DIMENSION + PLAIN_LEVEL * (get16(tail) & LEVELS_MASK) + OP_HEAD + DESC_FORMAT;
	if (at + 2 > size)
		return;
	object->levels = get16(tail) & LEVELS_MASK;
	object->format = get16(tail + at);
	// The descriptor's type and array length (from 0.3.64: arrays, cubes, 3D).
	if (at - DESC_FORMAT + DESC_ARRAY + 2 <= size) {
		ULONG length = get16(tail + at - DESC_FORMAT + DESC_ARRAY);

		object->type = tail[at - DESC_FORMAT + DESC_TYPE] & 15;
		object->slices = (length ? length : 1) * (object->type == TYPE_CUBE || object->type == TYPE_CUBE_ARRAY ? 6 : 1);
	}
}

static NTSTATUS check_view_base(struct pvg_task *task, const struct pvg_object *self, const UCHAR *tail)
{
	const struct pvg_object *base = task_object(task, get32(tail + OP_VIEW_BASE));

	if (!base || base == self ||
	    (base->kind != RUXNPVG_OBJECT_TEXTURE && base->kind != RUXNPVG_OBJECT_SURFACE_TEXTURE))
		return E_INVAL;
	return STATUS_SUCCESS;
}

// Whether the tail is a kind 8 operation this driver lets through for the
// object `self` of number `id`.
NTSTATUS pvg_view_check(struct pvg_task *task, const struct pvg_object *self, ULONG id, const UCHAR *tail,
			ULONG size)
{
	if (size < OP_TEXTURE_VIEW_BYTES || get32(tail + 4) != size || get32(tail + 8) != id)
		return E_INVAL;
	switch (get32(tail)) {
	case OP_TEXTURE_VIEW:
		if (size != OP_TEXTURE_VIEW_BYTES)
			return E_INVAL;
		return check_view_base(task, self, tail);
	case OP_RANGE:
		if (size != OP_RANGE_BYTES)
			return E_INVAL;
		return check_view_base(task, self, tail);
	case OP_SWIZZLE: {
		ULONG i;

		if (size != OP_SWIZZLE_BYTES)
			return E_INVAL;
		for (i = 0; i < 4; i++)
			if (tail[SWIZZLE_AT + i] > MOST_SWIZZLE)
				return E_INVAL;
		return check_view_base(task, self, tail);
	}
	case OP_OVER_BUFFER:
		if (size != OP_OVER_BUFFER_BYTES)
			return E_INVAL;
		return check_over_buffer(task, self, tail);
	default:
		return E_INVAL;
	}
}
