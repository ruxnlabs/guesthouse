// SPDX-License-Identifier: MIT
// Host-side unit test for configurable Kosmodrom TDR/wait timeout parsing.
// From dxmt-win, run:
//   cc -std=c11 -Wall -Wextra -Werror -I. tests/timeout_test.c -o /tmp/timeout-test && /tmp/timeout-test

#include <assert.h>
#include <stdio.h>

#include "wm_kosm_timeout.h"

int main(void)
{
	assert(wm_kosm_parse_timeout_ms(NULL) == WM_KOSM_TIMEOUT_DEFAULT_MS);
	assert(wm_kosm_parse_timeout_ms("") == WM_KOSM_TIMEOUT_DEFAULT_MS);
	assert(wm_kosm_parse_timeout_ms("abc") == WM_KOSM_TIMEOUT_DEFAULT_MS);
	assert(wm_kosm_parse_timeout_ms("-5") == WM_KOSM_TIMEOUT_DEFAULT_MS);
	assert(wm_kosm_parse_timeout_ms("0") == WM_KOSM_TIMEOUT_MIN_MS);
	assert(wm_kosm_parse_timeout_ms("500") == WM_KOSM_TIMEOUT_MIN_MS);
	assert(wm_kosm_parse_timeout_ms("5000") == 5000u);
	assert(wm_kosm_parse_timeout_ms("  10000") == 10000u);
	assert(wm_kosm_parse_timeout_ms("600000") == WM_KOSM_TIMEOUT_MAX_MS);
	assert(wm_kosm_parse_timeout_ms("999999999") == WM_KOSM_TIMEOUT_MAX_MS);
	// Another limit has its own default.
	assert(wm_kosm_parse_ms(NULL, 10000) == 10000 && wm_kosm_parse_ms("", 10000) == 10000);
	assert(wm_kosm_parse_ms("soon", 10000) == 10000 && wm_kosm_parse_ms("30000", 10000) == 30000);
	printf("timeout_test: PASS\n");
	return 0;
}
