// SPDX-License-Identifier: MIT
// What a new library's bytes say, looked up without the global lock. Included by wm_kosm_state.c.

static bool has_bytes(const void *hay, size_t hay_len, const char *needle)
{
	size_t nlen = strlen(needle);
	const unsigned char *p = hay;
	const unsigned char *end;
	unsigned char first;

	if (!nlen || hay_len < nlen)
		return false;
	first = (unsigned char)needle[0];
	end = p + (hay_len - nlen + 1);
	while (p < end) {
		const unsigned char *hit = memchr(p, first, (size_t)(end - p));
		if (!hit)
			return false;
		if (nlen == 1 || memcmp(hit + 1, needle + 1, nlen - 1) == 0)
			return true;
		p = hit + 1;
	}
	return false;
}

void wm_kosm_prep_library(const void *bytes, size_t size, struct wm_library_prep *out)
{
	out->hash = fnv1a_64(bytes, size);
	out->persistent_compute =
		has_bytes(bytes, size, "air.load.device_coherent") &&
		has_bytes(bytes, size, "air.wg.barrier") &&
		!has_bytes(bytes, size, "threadgroup_position_in_grid") &&
		!has_bytes(bytes, size, "thread_position_in_grid");
	out->pixel_order = has_bytes(bytes, size, "dxmt.rov.per_pixel");
}
