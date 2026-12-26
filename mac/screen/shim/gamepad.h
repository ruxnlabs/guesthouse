/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#ifndef GH_GAMEPAD_H
#define GH_GAMEPAD_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    uint8_t pad;
    bool connected;
    uint16_t buttons;
    uint8_t lt;
    uint8_t rt;
    int16_t lx;
    int16_t ly;
    int16_t rx;
    int16_t ry;
} GHGamepadState;

typedef void (*gh_gamepad_state_cb)(void *ctx, const GHGamepadState *state);

typedef struct GHGamepadBridgeHandle GHGamepadBridgeHandle;

GHGamepadBridgeHandle *gh_screen_gamepad_start(gh_gamepad_state_cb cb, void *ctx);
void gh_screen_gamepad_set_active(GHGamepadBridgeHandle *handle, bool active);
void gh_screen_gamepad_stop(GHGamepadBridgeHandle *handle);

/* Pure quantization and coalescer self-test called by Rust cargo test. */
int gh_screen_test_gamepad(void);

#ifdef __cplusplus
}
#endif

#endif
