/* SPDX-License-Identifier: MIT */
/* Shared inline helpers for pvg_wire.c and pvg_wire_cmd.c. */
#ifndef PVG_WIRE_INTERNAL_H
#define PVG_WIRE_INTERNAL_H

#include "pvg_wire.h"

/* Declared here and not through <string.h>, so that this builds freestanding. */
void *memcpy(void *destination, const void *source, size_t length);
void *memset(void *destination, int value, size_t length);

/*
 * The serializer's operations. Each starts as a command does, with its
 * number and its length, and then has the new object's number.
 */
enum {
   OP_TEXTURE = 1,
   OP_SAMPLER = 3,
   OP_DEPTH_STENCIL = 4,
   OP_TEXTURE_VIEW = 7,
   OP_TEXTURE_VIEW_RANGE = 8,
   OP_TEXTURE_VIEW_SWIZZLE = 27,
   OP_COMPUTE_PIPELINE = 11,
   OP_SURFACE_TEXTURE = 12,
   OP_RENDER_PIPELINE = 14,
   OP_FUNCTION = 15,
};

static inline void
put16(uint8_t *at, uint32_t value)
{
   at[0] = (uint8_t)value;
   at[1] = (uint8_t)(value >> 8);
}

static inline void
put32(uint8_t *at, uint32_t value)
{
   put16(at, value);
   put16(at + 2, value >> 16);
}

static inline void
put64(uint8_t *at, uint64_t value)
{
   put32(at, (uint32_t)value);
   put32(at + 4, (uint32_t)(value >> 32));
}

static inline void
put_float(uint8_t *at, float value)
{
   uint32_t bits;

   memcpy(&bits, &value, sizeof bits);
   put32(at, bits);
}

static inline void
put_double(uint8_t *at, double value)
{
   uint64_t bits;

   memcpy(&bits, &value, sizeof bits);
   put64(at, bits);
}

static inline void
put64s(uint8_t *at, const uint64_t values[3])
{
   put64(at, values[0]);
   put64(at + 8, values[1]);
   put64(at + 16, values[2]);
}

/* Room for `length` bytes, zeroed: what the serializer leaves alone is zero here. */
static inline uint8_t *
take(struct pvg_wire *wire, size_t length)
{
   uint8_t *at;

   if (wire->failed || length > wire->size - wire->used) {
      wire->failed = true;
      return NULL;
   }
   at = wire->bytes + wire->used;
   memset(at, 0, length);
   wire->used += length;
   return at;
}

static inline void
operation(uint8_t *at, uint32_t op, uint32_t length, uint32_t number)
{
   put32(at, op);
   put32(at + 4, length);
   put32(at + 8, number);
}

#endif
