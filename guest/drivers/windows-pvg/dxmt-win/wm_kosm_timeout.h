// SPDX-License-Identifier: MIT
// Configurable production wait timeout helper for Kosmodrom waits (default 8 s,
// overridable via RUXN_KOSM_TIMEOUT_MS in [1000, 600000] ms for debugging).

#ifndef WM_KOSM_TIMEOUT_H
#define WM_KOSM_TIMEOUT_H

#include <stdint.h>

#define WM_KOSM_TIMEOUT_DEFAULT_MS	8000u
#define WM_KOSM_TIMEOUT_MIN_MS		1000u
#define WM_KOSM_TIMEOUT_MAX_MS		600000u

// Milliseconds in the limits above, or fallback for anything but a number.
static inline uint32_t wm_kosm_parse_ms(const char *text, uint32_t fallback)
{
	uint64_t v = 0;

	if (!text || !*text)
		return fallback;
	while (*text == ' ' || *text == '\t')
		text++;
	if (*text < '0' || *text > '9')
		return fallback;
	while (*text >= '0' && *text <= '9') {
		v = v * 10u + (uint64_t)(*text - '0');
		if (v > WM_KOSM_TIMEOUT_MAX_MS)
			return WM_KOSM_TIMEOUT_MAX_MS;
		text++;
	}
	if (v < WM_KOSM_TIMEOUT_MIN_MS)
		return WM_KOSM_TIMEOUT_MIN_MS;
	return (uint32_t)v;
}

static inline uint32_t wm_kosm_parse_timeout_ms(const char *text)
{
	return wm_kosm_parse_ms(text, WM_KOSM_TIMEOUT_DEFAULT_MS);
}

#endif
