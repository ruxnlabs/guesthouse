/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
/* Off-main-thread GameController (`GCController`) discovery and low-latency state
 * forwarding for up to 4 extended gamepads (`pad` 0..3).
 *
 * All callbacks, quantization, and 2 ms (500 Hz) analog coalescing run on a dedicated
 * QOS_CLASS_USER_INTERACTIVE serial queue; button edges and connect/disconnect events
 * flush immediately with 0 ms delay.
 */
#import "gamepad.h"

#import <Foundation/Foundation.h>
#import <GameController/GameController.h>
#import <math.h>
#import <stdlib.h>
#import <string.h>

#define GH_MAX_GAMEPADS 4
#define GH_ANALOG_COALESCE_NS 2000000ULL /* 2 ms = 500 Hz */

static inline uint64_t gp_monotonic_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static uint8_t quantize_trigger(float v) {
    if (!isfinite(v)) return 0;
    if (v < 0.0f) v = 0.0f;
    if (v > 1.0f) v = 1.0f;
    return (uint8_t)lroundf(v * 255.0f);
}

static int16_t quantize_stick(float v) {
    if (!isfinite(v)) return 0;
    if (v < -1.0f) v = -1.0f;
    if (v > 1.0f) v = 1.0f;
    return (int16_t)lroundf(v * 32767.0f);
}

static bool state_payload_equal(const GHGamepadState *a, const GHGamepadState *b) {
    return a->connected == b->connected &&
           a->buttons == b->buttons &&
           a->lt == b->lt &&
           a->rt == b->rt &&
           a->lx == b->lx &&
           a->ly == b->ly &&
           a->rx == b->rx &&
           a->ry == b->ry;
}

typedef struct {
    bool has_last;
    GHGamepadState last;
    bool has_pending;
    GHGamepadState pending;
    uint64_t last_sent_ns;
    bool flush_scheduled;
} GHPadCoalescer;

typedef enum {
    GH_PAD_DROP = 0,
    GH_PAD_EMIT_NOW = 1,
    GH_PAD_DEFER = 2,
} GHPadStep;

static GHPadStep pad_coalescer_push(
    GHPadCoalescer *c,
    const GHGamepadState *next,
    uint64_t now_ns,
    uint64_t *out_deadline_ns)
{
    *out_deadline_ns = 0;
    const GHGamepadState *effective = c->has_pending ? &c->pending : (c->has_last ? &c->last : NULL);
    if (effective && state_payload_equal(effective, next)) {
        return GH_PAD_DROP;
    }

    /* Button edge or connect/disconnect flushes immediately with 0 ms wait. */
    bool edge = !c->has_last || c->last.connected != next->connected || c->last.buttons != next->buttons;
    if (edge) {
        c->has_pending = false;
        c->last = *next;
        c->has_last = true;
        c->last_sent_ns = now_ns;
        return GH_PAD_EMIT_NOW;
    }

    /* Analog returned to the last transmitted state before the deferred flush fired. */
    if (c->has_last && state_payload_equal(&c->last, next)) {
        c->has_pending = false;
        return GH_PAD_DROP;
    }

    if (c->last_sent_ns == 0 || now_ns < c->last_sent_ns || (now_ns - c->last_sent_ns) >= GH_ANALOG_COALESCE_NS) {
        c->has_pending = false;
        c->last = *next;
        c->has_last = true;
        c->last_sent_ns = now_ns;
        return GH_PAD_EMIT_NOW;
    }

    c->pending = *next;
    c->has_pending = true;
    if (!c->flush_scheduled) {
        c->flush_scheduled = true;
        *out_deadline_ns = c->last_sent_ns + GH_ANALOG_COALESCE_NS;
        return GH_PAD_DEFER;
    }
    return GH_PAD_DROP;
}

static bool pad_coalescer_flush(GHPadCoalescer *c, uint64_t now_ns, GHGamepadState *out_state) {
    c->flush_scheduled = false;
    if (!c->has_pending) return false;
    GHGamepadState next = c->pending;
    c->has_pending = false;
    if (c->has_last && state_payload_equal(&c->last, &next)) return false;
    c->last = next;
    c->has_last = true;
    c->last_sent_ns = now_ns;
    *out_state = next;
    return true;
}

static GHGamepadState read_extended_gamepad(uint8_t pad, GCExtendedGamepad *g) {
    uint16_t b = 0;
    if (g.dpad.up.isPressed) b |= 0x0001u;
    if (g.dpad.down.isPressed) b |= 0x0002u;
    if (g.dpad.left.isPressed) b |= 0x0004u;
    if (g.dpad.right.isPressed) b |= 0x0008u;
    if (g.buttonMenu.isPressed) b |= 0x0010u;
    if (g.buttonOptions && g.buttonOptions.isPressed) b |= 0x0020u;
    if (g.leftThumbstickButton && g.leftThumbstickButton.isPressed) b |= 0x0040u;
    if (g.rightThumbstickButton && g.rightThumbstickButton.isPressed) b |= 0x0080u;
    if (g.leftShoulder.isPressed) b |= 0x0100u;
    if (g.rightShoulder.isPressed) b |= 0x0200u;
    if (g.buttonHome && g.buttonHome.isPressed) b |= 0x0400u;
    if (g.buttonA.isPressed) b |= 0x1000u;
    if (g.buttonB.isPressed) b |= 0x2000u;
    if (g.buttonX.isPressed) b |= 0x4000u;
    if (g.buttonY.isPressed) b |= 0x8000u;

    GHGamepadState s = {
        .pad = pad,
        .connected = true,
        .buttons = b,
        .lt = quantize_trigger(g.leftTrigger.value),
        .rt = quantize_trigger(g.rightTrigger.value),
        .lx = quantize_stick(g.leftThumbstick.xAxis.value),
        .ly = quantize_stick(g.leftThumbstick.yAxis.value),
        .rx = quantize_stick(g.rightThumbstick.xAxis.value),
        .ry = quantize_stick(g.rightThumbstick.yAxis.value),
    };
    return s;
}

@interface GHGamepadBridge : NSObject {
    dispatch_queue_t _queue;
    gh_gamepad_state_cb _cb;
    void *_ctx;
    BOOL _running;
    BOOL _active;
    uint64_t _generation;
    GCController *_slots[GH_MAX_GAMEPADS];
    GHPadCoalescer _coalescers[GH_MAX_GAMEPADS];
    id _connectObs;
    id _disconnectObs;
}
- (instancetype)initWithCallback:(gh_gamepad_state_cb)cb ctx:(void *)ctx;
- (void)start;
- (void)setActive:(BOOL)active;
- (void)stop;
@end

@implementation GHGamepadBridge

- (instancetype)initWithCallback:(gh_gamepad_state_cb)cb ctx:(void *)ctx {
    self = [super init];
    if (!self) return nil;
    _cb = cb;
    _ctx = ctx;
    _active = YES;
    dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
        DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
    _queue = dispatch_queue_create("com.ruxn.guesthouse.gamepad", attr);
    return self;
}

- (void)start {
    NSArray<GCController *> *existing = [GCController controllers];
    dispatch_sync(_queue, ^{
        if (self->_running) return;
        self->_running = YES;
        self->_generation += 1;
        uint64_t gen = self->_generation;
        for (GCController *c in existing) {
            [self addControllerLocked:c generation:gen];
        }
    });

    __weak GHGamepadBridge *weakSelf = self;
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    _connectObs = [nc addObserverForName:GCControllerDidConnectNotification
                                  object:nil
                                   queue:nil
                              usingBlock:^(NSNotification *n) {
        GHGamepadBridge *strong = weakSelf;
        GCController *c = n.object;
        if (!strong || ![c isKindOfClass:[GCController class]]) return;
        dispatch_async(strong->_queue, ^{
            if (strong->_running) {
                [strong addControllerLocked:c generation:strong->_generation];
            }
        });
    }];
    _disconnectObs = [nc addObserverForName:GCControllerDidDisconnectNotification
                                     object:nil
                                      queue:nil
                                 usingBlock:^(NSNotification *n) {
        GHGamepadBridge *strong = weakSelf;
        GCController *c = n.object;
        if (!strong || ![c isKindOfClass:[GCController class]]) return;
        dispatch_async(strong->_queue, ^{
            if (strong->_running) {
                [strong removeControllerLocked:c];
            }
        });
    }];
}

- (void)setActive:(BOOL)active {
    dispatch_async(_queue, ^{
        if (self->_active == active) return;
        self->_active = active;
        if (!self->_running) return;
        for (uint8_t pad = 0; pad < GH_MAX_GAMEPADS; pad++) {
            if (!self->_slots[pad]) continue;
            if (!active) {
                GHGamepadState neutral = { .pad = pad, .connected = true };
                self->_coalescers[pad].has_pending = false;
                self->_coalescers[pad].last = neutral;
                self->_coalescers[pad].has_last = true;
                if (self->_cb) self->_cb(self->_ctx, &neutral);
            } else if (self->_slots[pad].extendedGamepad) {
                GHGamepadState live = read_extended_gamepad(pad, self->_slots[pad].extendedGamepad);
                self->_coalescers[pad].has_pending = false;
                self->_coalescers[pad].last = live;
                self->_coalescers[pad].has_last = true;
                if (self->_cb) self->_cb(self->_ctx, &live);
            }
        }
    });
}

- (void)stop {
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    if (_connectObs) { [nc removeObserver:_connectObs]; _connectObs = nil; }
    if (_disconnectObs) { [nc removeObserver:_disconnectObs]; _disconnectObs = nil; }

    dispatch_sync(_queue, ^{
        if (!self->_running) return;
        self->_running = NO;
        self->_generation += 1;
        for (uint8_t pad = 0; pad < GH_MAX_GAMEPADS; pad++) {
            GCController *c = self->_slots[pad];
            if (!c) continue;
            c.extendedGamepad.valueChangedHandler = nil;
            self->_slots[pad] = nil;
            memset(&self->_coalescers[pad], 0, sizeof(GHPadCoalescer));
            GHGamepadState gone = { .pad = pad, .connected = false };
            if (self->_cb) self->_cb(self->_ctx, &gone);
        }
    });
}

- (void)addControllerLocked:(GCController *)c generation:(uint64_t)gen {
    if (!c.extendedGamepad) return;
    int freeSlot = -1;
    for (int i = 0; i < GH_MAX_GAMEPADS; i++) {
        if (_slots[i] == c) return;
        if (!_slots[i] && freeSlot < 0) freeSlot = i;
    }
    if (freeSlot < 0) return;

    uint8_t pad = (uint8_t)freeSlot;
    _slots[pad] = c;
    memset(&_coalescers[pad], 0, sizeof(GHPadCoalescer));
    c.handlerQueue = _queue;

    __weak GHGamepadBridge *weakSelf = self;
    c.extendedGamepad.valueChangedHandler = ^(GCExtendedGamepad *gamepad, GCControllerElement *element) {
        (void)element;
        GHGamepadBridge *strong = weakSelf;
        if (!strong || !strong->_running || strong->_generation != gen || strong->_slots[pad] != c) return;
        if (!strong->_active) return;
        GHGamepadState s = read_extended_gamepad(pad, gamepad);
        [strong handleStateLocked:pad state:&s generation:gen];
    };

    GHGamepadState initial = _active
        ? read_extended_gamepad(pad, c.extendedGamepad)
        : (GHGamepadState){ .pad = pad, .connected = true };
    [self handleStateLocked:pad state:&initial generation:gen];
}

- (void)removeControllerLocked:(GCController *)c {
    for (uint8_t pad = 0; pad < GH_MAX_GAMEPADS; pad++) {
        if (_slots[pad] != c) continue;
        c.extendedGamepad.valueChangedHandler = nil;
        _slots[pad] = nil;
        memset(&_coalescers[pad], 0, sizeof(GHPadCoalescer));
        GHGamepadState gone = { .pad = pad, .connected = false };
        if (_cb) _cb(_ctx, &gone);
        return;
    }
}

- (void)handleStateLocked:(uint8_t)pad state:(const GHGamepadState *)s generation:(uint64_t)gen {
    uint64_t now = gp_monotonic_ns();
    uint64_t deadline = 0;
    GHPadStep step = pad_coalescer_push(&_coalescers[pad], s, now, &deadline);
    if (step == GH_PAD_EMIT_NOW) {
        if (_cb) _cb(_ctx, s);
    } else if (step == GH_PAD_DEFER) {
        int64_t delay = (deadline > now) ? (int64_t)(deadline - now) : 0;
        __weak GHGamepadBridge *weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, delay), _queue, ^{
            GHGamepadBridge *strong = weakSelf;
            if (!strong || !strong->_running || strong->_generation != gen || !strong->_slots[pad]) return;
            GHGamepadState flushed = {0};
            if (pad_coalescer_flush(&strong->_coalescers[pad], gp_monotonic_ns(), &flushed)) {
                if (strong->_active && strong->_cb) {
                    strong->_cb(strong->_ctx, &flushed);
                }
            }
        });
    }
}

@end

struct GHGamepadBridgeHandle {
    GHGamepadBridge *bridge;
};

GHGamepadBridgeHandle *gh_screen_gamepad_start(gh_gamepad_state_cb cb, void *ctx) {
    GHGamepadBridge *b = [[GHGamepadBridge alloc] initWithCallback:cb ctx:ctx];
    if (!b) return NULL;
    [b start];
    GHGamepadBridgeHandle *h = calloc(1, sizeof(GHGamepadBridgeHandle));
    h->bridge = b;
    return h;
}

void gh_screen_gamepad_set_active(GHGamepadBridgeHandle *handle, bool active) {
    if (handle && handle->bridge) {
        [handle->bridge setActive:active];
    }
}

void gh_screen_gamepad_stop(GHGamepadBridgeHandle *handle) {
    if (!handle) return;
    if (handle->bridge) {
        [handle->bridge stop];
        handle->bridge = nil;
    }
    free(handle);
}

int gh_screen_test_gamepad(void) {
    /* 1. Quantization clamping and NaN handling. */
    if (quantize_trigger(0.0f) != 0 || quantize_trigger(1.0f) != 255 ||
        quantize_trigger(2.0f) != 255 || quantize_trigger(-1.0f) != 0 ||
        quantize_trigger(NAN) != 0) {
        return -1;
    }
    if (quantize_stick(0.0f) != 0 || quantize_stick(1.0f) != 32767 ||
        quantize_stick(-1.0f) != -32767 || quantize_stick(5.0f) != 32767 ||
        quantize_stick(-5.0f) != -32767 || quantize_stick(NAN) != 0) {
        return -2;
    }

    /* 2. Coalescer: initial connect emits immediately; sub-2ms analog defers and flushes;
     *    button edges flush immediately with 0 ms wait. */
    GHPadCoalescer c = {0};
    uint64_t dl = 0;
    GHGamepadState s0 = { .pad = 0, .connected = true };
    if (pad_coalescer_push(&c, &s0, 10000000ULL, &dl) != GH_PAD_EMIT_NOW) return -3;
    if (pad_coalescer_push(&c, &s0, 10100000ULL, &dl) != GH_PAD_DROP) return -4;

    GHGamepadState a1 = { .pad = 0, .connected = true, .lx = 1000 };
    if (pad_coalescer_push(&c, &a1, 10500000ULL, &dl) != GH_PAD_DEFER || dl != 12000000ULL) return -5;
    GHGamepadState a2 = { .pad = 0, .connected = true, .lx = 2500 };
    if (pad_coalescer_push(&c, &a2, 11000000ULL, &dl) != GH_PAD_DROP) return -6;

    GHGamepadState flushed = {0};
    if (!pad_coalescer_flush(&c, 12000000ULL, &flushed) || flushed.lx != 2500) return -7;

    /* Button edge within 0.2 ms emits immediately. */
    GHGamepadState btn = { .pad = 0, .connected = true, .buttons = 0x1000, .lx = 2500 };
    if (pad_coalescer_push(&c, &btn, 12200000ULL, &dl) != GH_PAD_EMIT_NOW) return -8;

    /* Disconnect emits immediately. */
    GHGamepadState gone = { .pad = 0, .connected = false };
    if (pad_coalescer_push(&c, &gone, 12300000ULL, &dl) != GH_PAD_EMIT_NOW) return -9;

    return 0;
}
