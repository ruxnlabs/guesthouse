// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
// Native macOS IOKit USB host shim compiled directly against Apple SDK headers.
// Supports async CFRunLoop transfers (control, bulk, interrupt, isochronous),
// immediate IOKit unplug notifications, endpoint stall clearing, and pipe abort/cancel.

#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOCFPlugIn.h>
#include <IOKit/IOKitLib.h>
#include <IOKit/IOMessage.h>
#include <IOKit/IOReturn.h>
#include <IOKit/usb/IOUSBLib.h>
#include <IOKit/usb/USB.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define GH_USB_OK      0
#define GH_USB_STALL   1
#define GH_USB_NAK     2
#define GH_USB_GONE    3
#define GH_USB_PENDING 4
#define GH_USB_ERR    (-1)

#define GH_MAX_PIPES       64
#define GH_MAX_INTFS       32
#define GH_MAX_ISOC_FRAMES 32

typedef void (*GhUsbDoneCb)(
    void *ctx,
    uint32_t user_id,
    uint8_t ep_addr,
    int32_t rc,
    const uint8_t *data,
    uint32_t len
);
typedef void (*GhUsbUnplugCb)(void *ctx, uint32_t user_id);

typedef struct {
    pthread_t thread;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    CFRunLoopRef runloop;
    IONotificationPortRef notify_port;
    bool ready;
    bool stopping;
    GhUsbDoneCb on_done;
    GhUsbUnplugCb on_unplug;
    void *cb_ctx;
} GhUsbRuntime;

typedef struct {
    uint8_t ep_addr;
    uint8_t pipe_ref;
    uint8_t xfer_type; // kUSBControl / kUSBBulk / kUSBInterrupt / kUSBIsoc
    uint8_t intf_idx;
    uint16_t max_pkt;
} GhPipeEntry;

typedef struct {
    uint8_t intf_num;
    IOUSBInterfaceInterface300 **intf;
    CFRunLoopSourceRef async_src;
} GhIntfEntry;

typedef struct {
    GhUsbRuntime *rt;
    uint32_t user_id;
    IOUSBDeviceInterface300 **dev;
    CFRunLoopSourceRef dev_src;
    io_object_t interest_notif;
    GhIntfEntry intfs[GH_MAX_INTFS];
    size_t num_intfs;
    GhPipeEntry pipes[GH_MAX_PIPES];
    size_t num_pipes;
    uint8_t speed;
    atomic_int refcnt;
    atomic_int closed;
    atomic_int gone;
} GhUsbHandle;

typedef struct {
    GhUsbHandle *h;
    uint8_t ep_addr;
    uint8_t pipe_ref;
    uint8_t intf_idx;
    bool is_in;
    bool is_ctrl;
    bool is_isoc;
    uint16_t max_pkt;
    uint32_t num_frames;
    uint32_t req_len;
    uint8_t *buf;
    IOUSBIsocFrame *frames;
    IOUSBDevRequestTO ctrl_req;
} GhAsyncXfer;

static void gh_usb_handle_ref(GhUsbHandle *h) {
    atomic_fetch_add_explicit(&h->refcnt, 1, memory_order_relaxed);
}

static void gh_usb_handle_unref(GhUsbHandle *h) {
    if (atomic_fetch_sub_explicit(&h->refcnt, 1, memory_order_acq_rel) == 1) {
        free(h);
    }
}

static int gh_map_kr(IOReturn kr) {
    if (kr == kIOReturnSuccess) {
        return GH_USB_OK;
    }
    if (kr == kIOUSBPipeStalled) {
        return GH_USB_STALL;
    }
    if (kr == kIOReturnNoDevice || kr == kIOReturnNotAttached || kr == kIOReturnOffline ||
        kr == kIOReturnNotResponding || kr == kIOUSBNotSent2Err || kr == kIOUSBNotSent1Err) {
        return GH_USB_GONE;
    }
    if (kr == kIOUSBTransactionTimeout || kr == kIOReturnTimeout || kr == kIOReturnAborted) {
        return GH_USB_NAK;
    }
    return GH_USB_ERR;
}

typedef struct {
    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool done;
    void (*fn)(void *);
    void *arg;
} GhRlSync;

static void gh_rl_sync_run(GhUsbRuntime *rt, void (*fn)(void *), void *arg) {
    if (rt == NULL || rt->runloop == NULL || rt->stopping) {
        fn(arg);
        return;
    }
    if (CFRunLoopGetCurrent() == rt->runloop) {
        fn(arg);
        return;
    }
    GhRlSync sync;
    pthread_mutex_init(&sync.mu, NULL);
    pthread_cond_init(&sync.cv, NULL);
    sync.done = false;
    sync.fn = fn;
    sync.arg = arg;
    GhRlSync *ps = &sync;
    CFRunLoopPerformBlock(rt->runloop, kCFRunLoopDefaultMode, ^{
        ps->fn(ps->arg);
        pthread_mutex_lock(&ps->mu);
        ps->done = true;
        pthread_cond_signal(&ps->cv);
        pthread_mutex_unlock(&ps->mu);
    });
    CFRunLoopWakeUp(rt->runloop);
    pthread_mutex_lock(&sync.mu);
    while (!sync.done) {
        pthread_cond_wait(&sync.cv, &sync.mu);
    }
    pthread_mutex_unlock(&sync.mu);
    pthread_cond_destroy(&sync.cv);
    pthread_mutex_destroy(&sync.mu);
}

static void *gh_usb_rl_thread(void *arg) {
    GhUsbRuntime *rt = (GhUsbRuntime *)arg;
    CFRunLoopRef rl = CFRunLoopGetCurrent();
    CFRetain(rl);
    IONotificationPortRef port = IONotificationPortCreate(kIOMainPortDefault);
    if (port != NULL) {
        CFRunLoopSourceRef src = IONotificationPortGetRunLoopSource(port);
        if (src != NULL) {
            CFRunLoopAddSource(rl, src, kCFRunLoopDefaultMode);
        }
    }

    pthread_mutex_lock(&rt->mu);
    rt->runloop = rl;
    rt->notify_port = port;
    rt->ready = true;
    pthread_cond_broadcast(&rt->cv);
    pthread_mutex_unlock(&rt->mu);

    while (true) {
        pthread_mutex_lock(&rt->mu);
        bool stop = rt->stopping;
        pthread_mutex_unlock(&rt->mu);
        if (stop) {
            break;
        }
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.5, false);
    }

    if (port != NULL) {
        CFRunLoopSourceRef src = IONotificationPortGetRunLoopSource(port);
        if (src != NULL) {
            CFRunLoopRemoveSource(rl, src, kCFRunLoopDefaultMode);
        }
        IONotificationPortDestroy(port);
    }
    CFRelease(rl);
    return NULL;
}

void *gh_usb_runtime_new(GhUsbDoneCb on_done, GhUsbUnplugCb on_unplug, void *cb_ctx) {
    GhUsbRuntime *rt = (GhUsbRuntime *)calloc(1, sizeof(GhUsbRuntime));
    if (rt == NULL) {
        return NULL;
    }
    pthread_mutex_init(&rt->mu, NULL);
    pthread_cond_init(&rt->cv, NULL);
    rt->on_done = on_done;
    rt->on_unplug = on_unplug;
    rt->cb_ctx = cb_ctx;
    if (pthread_create(&rt->thread, NULL, gh_usb_rl_thread, rt) != 0) {
        pthread_cond_destroy(&rt->cv);
        pthread_mutex_destroy(&rt->mu);
        free(rt);
        return NULL;
    }
    pthread_mutex_lock(&rt->mu);
    while (!rt->ready) {
        pthread_cond_wait(&rt->cv, &rt->mu);
    }
    pthread_mutex_unlock(&rt->mu);
    return rt;
}

void gh_usb_runtime_destroy(void *runtime) {
    GhUsbRuntime *rt = (GhUsbRuntime *)runtime;
    if (rt == NULL) {
        return;
    }
    pthread_mutex_lock(&rt->mu);
    rt->stopping = true;
    CFRunLoopRef rl = rt->runloop;
    pthread_mutex_unlock(&rt->mu);
    if (rl != NULL) {
        CFRunLoopStop(rl);
    }
    pthread_join(rt->thread, NULL);
    pthread_cond_destroy(&rt->cv);
    pthread_mutex_destroy(&rt->mu);
    free(rt);
}

static void gh_release_intfs_on_rl(void *arg) {
    GhUsbHandle *h = (GhUsbHandle *)arg;
    for (size_t i = 0; i < h->num_intfs; i++) {
        if (h->intfs[i].async_src != NULL) {
            if (h->rt != NULL && h->rt->runloop != NULL) {
                CFRunLoopRemoveSource(h->rt->runloop, h->intfs[i].async_src, kCFRunLoopDefaultMode);
            }
            CFRelease(h->intfs[i].async_src);
            h->intfs[i].async_src = NULL;
        }
        IOUSBInterfaceInterface300 **intf = h->intfs[i].intf;
        if (intf != NULL) {
            (*intf)->USBInterfaceClose(intf);
            (*intf)->Release(intf);
            h->intfs[i].intf = NULL;
        }
    }
    h->num_intfs = 0;
    h->num_pipes = 0;
}

static void gh_release_intfs(GhUsbHandle *h) {
    gh_rl_sync_run(h->rt, gh_release_intfs_on_rl, h);
}

static void gh_refresh_pipes_for_intf(GhUsbHandle *h, uint8_t intf_idx) {
    IOUSBInterfaceInterface300 **intf = h->intfs[intf_idx].intf;
    if (intf == NULL) {
        return;
    }
    uint8_t num_eps = 0;
    if ((*intf)->GetNumEndpoints(intf, &num_eps) != kIOReturnSuccess) {
        return;
    }
    for (uint8_t pipe_ref = 1; pipe_ref <= num_eps && h->num_pipes < GH_MAX_PIPES; pipe_ref++) {
        uint8_t direction = 0, number = 0, xfer_type = 0, interval = 0;
        uint16_t max_pkt = 0;
        if ((*intf)->GetPipeProperties(intf, pipe_ref, &direction, &number, &xfer_type, &max_pkt, &interval) !=
            kIOReturnSuccess) {
            continue;
        }
        uint8_t ep_addr = (uint8_t)(((direction == kUSBIn) ? 0x80 : 0x00) | (number & 0x0f));
        GhPipeEntry *p = &h->pipes[h->num_pipes++];
        p->ep_addr = ep_addr;
        p->pipe_ref = pipe_ref;
        p->xfer_type = xfer_type;
        p->intf_idx = intf_idx;
        p->max_pkt = max_pkt;
    }
}

static void gh_attach_intf_src_on_rl(void *arg) {
    GhUsbHandle *h = (GhUsbHandle *)arg;
    if (h->rt == NULL || h->rt->runloop == NULL) {
        return;
    }
    for (size_t i = 0; i < h->num_intfs; i++) {
        if (h->intfs[i].intf != NULL && h->intfs[i].async_src == NULL) {
            CFRunLoopSourceRef src = NULL;
            if ((*h->intfs[i].intf)->CreateInterfaceAsyncEventSource(h->intfs[i].intf, &src) ==
                    kIOReturnSuccess &&
                src != NULL) {
                CFRunLoopAddSource(h->rt->runloop, src, kCFRunLoopDefaultMode);
                h->intfs[i].async_src = src;
            }
        }
    }
}

typedef struct {
    GhUsbHandle *h;
    int rc;
} GhClaimIntfsArg;

static void gh_claim_all_intfs_on_rl(void *arg) {
    GhClaimIntfsArg *a = (GhClaimIntfsArg *)arg;
    GhUsbHandle *h = a->h;
    gh_release_intfs_on_rl(h);
    IOUSBFindInterfaceRequest req;
    req.bInterfaceClass = kIOUSBFindInterfaceDontCare;
    req.bInterfaceSubClass = kIOUSBFindInterfaceDontCare;
    req.bInterfaceProtocol = kIOUSBFindInterfaceDontCare;
    req.bAlternateSetting = kIOUSBFindInterfaceDontCare;

    io_iterator_t iter = IO_OBJECT_NULL;
    if ((*h->dev)->CreateInterfaceIterator(h->dev, &req, &iter) != kIOReturnSuccess) {
        a->rc = GH_USB_ERR;
        return;
    }
    io_service_t svc;
    while ((svc = IOIteratorNext(iter)) != IO_OBJECT_NULL && h->num_intfs < GH_MAX_INTFS) {
        IOCFPlugInInterface **plugin = NULL;
        SInt32 score = 0;
        if (IOCreatePlugInInterfaceForService(svc, kIOUSBInterfaceUserClientTypeID,
                                              kIOCFPlugInInterfaceID, &plugin, &score) == kIOReturnSuccess &&
            plugin != NULL) {
            IOUSBInterfaceInterface300 **intf = NULL;
            HRESULT hr = (*plugin)->QueryInterface(
                plugin, CFUUIDGetUUIDBytes(kIOUSBInterfaceInterfaceID300), (LPVOID *)&intf);
            (*plugin)->Release(plugin);
            if (hr == S_OK && intf != NULL) {
                IOReturn open_kr = (*intf)->USBInterfaceOpen(intf);
                if (open_kr != kIOReturnSuccess) {
                    open_kr = (*intf)->USBInterfaceOpenSeize(intf);
                }
                if (open_kr == kIOReturnSuccess) {
                    uint8_t num = 0;
                    (*intf)->GetInterfaceNumber(intf, &num);
                    uint8_t idx = (uint8_t)h->num_intfs++;
                    h->intfs[idx].intf_num = num;
                    h->intfs[idx].intf = intf;
                    h->intfs[idx].async_src = NULL;
                    gh_refresh_pipes_for_intf(h, idx);
                } else {
                    (*intf)->Release(intf);
                }
            }
        }
        IOObjectRelease(svc);
    }
    IOObjectRelease(iter);
    gh_attach_intf_src_on_rl(h);
    a->rc = GH_USB_OK;
}

static int gh_claim_all_intfs(GhUsbHandle *h) {
    GhClaimIntfsArg a = { .h = h, .rc = GH_USB_ERR };
    gh_rl_sync_run(h->rt, gh_claim_all_intfs_on_rl, &a);
    return a.rc;
}

typedef struct {
    GhUsbHandle *h;
    uint8_t intf_num;
    uint8_t alt;
    bool handled;
    int rc;
} GhSetAltArg;

static void gh_set_alt_on_rl(void *arg) {
    GhSetAltArg *a = (GhSetAltArg *)arg;
    GhUsbHandle *h = a->h;
    for (size_t i = 0; i < h->num_intfs; i++) {
        if (h->intfs[i].intf_num == a->intf_num && h->intfs[i].intf != NULL) {
            a->handled = true;
            IOReturn kr = (*h->intfs[i].intf)->SetAlternateInterface(h->intfs[i].intf, a->alt);
            if (kr != kIOReturnSuccess) {
                a->rc = gh_map_kr(kr);
                return;
            }
            h->num_pipes = 0;
            for (size_t j = 0; j < h->num_intfs; j++) {
                gh_refresh_pipes_for_intf(h, (uint8_t)j);
            }
            a->rc = GH_USB_OK;
            return;
        }
    }
}

typedef struct {
    GhUsbHandle *h;
    uint8_t ep_addr;
    bool handled;
    int rc;
} GhClearHaltArg;

static void gh_clear_halt_on_rl(void *arg) {
    GhClearHaltArg *a = (GhClearHaltArg *)arg;
    GhUsbHandle *h = a->h;
    for (size_t i = 0; i < h->num_pipes; i++) {
        if (h->pipes[i].ep_addr == a->ep_addr) {
            uint8_t intf_idx = h->pipes[i].intf_idx;
            if (intf_idx < h->num_intfs && h->intfs[intf_idx].intf != NULL) {
                a->handled = true;
                IOUSBInterfaceInterface300 **intf = h->intfs[intf_idx].intf;
                IOReturn kr = (*intf)->ClearPipeStallBothEnds(intf, h->pipes[i].pipe_ref);
                a->rc = gh_map_kr(kr);
                if (a->rc == GH_USB_GONE) {
                    atomic_store_explicit(&h->gone, 1, memory_order_release);
                }
            }
            return;
        }
    }
}

static void gh_usb_interest_cb(void *refcon, io_service_t service, natural_t msg_type, void *msg_arg) {
    (void)service;
    (void)msg_arg;
    GhUsbHandle *h = (GhUsbHandle *)refcon;
    if (h == NULL || msg_type != kIOMessageServiceIsTerminated) {
        return;
    }
    atomic_store_explicit(&h->gone, 1, memory_order_release);
    if (!atomic_load_explicit(&h->closed, memory_order_acquire) && h->rt != NULL &&
        h->rt->on_unplug != NULL) {
        h->rt->on_unplug(h->rt->cb_ctx, h->user_id);
    }
}

typedef struct {
    GhUsbHandle *h;
    io_service_t svc;
} GhAttachDevArg;

static void gh_attach_dev_on_rl(void *arg) {
    GhAttachDevArg *a = (GhAttachDevArg *)arg;
    GhUsbHandle *h = a->h;
    if (h->rt == NULL || h->rt->runloop == NULL) {
        return;
    }
    CFRunLoopSourceRef dev_src = NULL;
    if ((*h->dev)->CreateDeviceAsyncEventSource(h->dev, &dev_src) == kIOReturnSuccess && dev_src != NULL) {
        CFRunLoopAddSource(h->rt->runloop, dev_src, kCFRunLoopDefaultMode);
        h->dev_src = dev_src;
    }
    if (h->rt->notify_port != NULL) {
        io_object_t notif = IO_OBJECT_NULL;
        if (IOServiceAddInterestNotification(h->rt->notify_port, a->svc, kIOGeneralInterest,
                                             gh_usb_interest_cb, h, &notif) == kIOReturnSuccess) {
            gh_usb_handle_ref(h);
            h->interest_notif = notif;
        }
    }
}

static int gh_try_open_service(GhUsbRuntime *rt, uint32_t user_id, io_service_t svc, uint16_t want_vid,
                               uint16_t want_pid, uint32_t want_loc, uint8_t *out_speed, void **out_handle) {
    IOCFPlugInInterface **plugin = NULL;
    SInt32 score = 0;
    if (IOCreatePlugInInterfaceForService(svc, kIOUSBDeviceUserClientTypeID, kIOCFPlugInInterfaceID,
                                          &plugin, &score) != kIOReturnSuccess ||
        plugin == NULL) {
        return 0;
    }
    IOUSBDeviceInterface300 **dev = NULL;
    HRESULT hr = (*plugin)->QueryInterface(plugin, CFUUIDGetUUIDBytes(kIOUSBDeviceInterfaceID300),
                                           (LPVOID *)&dev);
    (*plugin)->Release(plugin);
    if (hr != S_OK || dev == NULL) {
        return 0;
    }
    uint16_t vid = 0, pid = 0;
    uint32_t loc = 0;
    (*dev)->GetDeviceVendor(dev, &vid);
    (*dev)->GetDeviceProduct(dev, &pid);
    (*dev)->GetLocationID(dev, &loc);
    if (vid != want_vid || pid != want_pid || (want_loc != 0 && loc != want_loc)) {
        (*dev)->Release(dev);
        return 0;
    }
    IOReturn kr = (*dev)->USBDeviceOpen(dev);
    if (kr != kIOReturnSuccess) {
        kr = (*dev)->USBDeviceOpenSeize(dev);
    }
    if (kr != kIOReturnSuccess) {
        (*dev)->Release(dev);
        return -1;
    }
    GhUsbHandle *h = (GhUsbHandle *)calloc(1, sizeof(GhUsbHandle));
    if (h == NULL) {
        (*dev)->USBDeviceClose(dev);
        (*dev)->Release(dev);
        return -1;
    }
    h->rt = rt;
    h->user_id = user_id;
    h->dev = dev;
    atomic_init(&h->refcnt, 1);
    atomic_init(&h->closed, 0);
    atomic_init(&h->gone, 0);
    uint8_t sp = 0;
    if ((*dev)->GetDeviceSpeed(dev, &sp) == kIOReturnSuccess) {
        h->speed = sp;
    }
    GhAttachDevArg attach = { .h = h, .svc = svc };
    gh_rl_sync_run(rt, gh_attach_dev_on_rl, &attach);
    uint8_t active_cfg = 0;
    if ((*dev)->GetConfiguration(dev, &active_cfg) == kIOReturnSuccess && active_cfg != 0) {
        (void)gh_claim_all_intfs(h);
    }
    *out_speed = h->speed;
    *out_handle = h;
    return 1;
}

int gh_usb_open_async(void *runtime, uint32_t user_id, uint16_t vid, uint16_t pid, uint32_t location_id,
                      uint8_t *out_speed, void **out_handle) {
    if (runtime == NULL || out_speed == NULL || out_handle == NULL) {
        return GH_USB_ERR;
    }
    *out_handle = NULL;
    GhUsbRuntime *rt = (GhUsbRuntime *)runtime;
    const char *classes[2] = { "IOUSBHostDevice", kIOUSBDeviceClassName };
    for (int c = 0; c < 2; c++) {
        CFMutableDictionaryRef match = IOServiceMatching(classes[c]);
        if (match == NULL) {
            continue;
        }
        io_iterator_t iter = IO_OBJECT_NULL;
        if (IOServiceGetMatchingServices(kIOMainPortDefault, match, &iter) != kIOReturnSuccess) {
            continue;
        }
        io_service_t svc;
        int found = 0;
        while ((svc = IOIteratorNext(iter)) != IO_OBJECT_NULL) {
            int r = gh_try_open_service(rt, user_id, svc, vid, pid, location_id, out_speed, out_handle);
            IOObjectRelease(svc);
            if (r == 1) {
                found = 1;
                break;
            }
            if (r == -1) {
                found = -1;
                break;
            }
        }
        IOObjectRelease(iter);
        if (found == 1) {
            return GH_USB_OK;
        }
        if (found == -1) {
            return GH_USB_ERR;
        }
    }
    return GH_USB_ERR;
}

static void gh_close_on_rl(void *arg) {
    GhUsbHandle *h = (GhUsbHandle *)arg;
    if (h->interest_notif != IO_OBJECT_NULL) {
        IOObjectRelease(h->interest_notif);
        h->interest_notif = IO_OBJECT_NULL;
        gh_usb_handle_unref(h);
    }
    for (size_t i = 0; i < h->num_intfs; i++) {
        IOUSBInterfaceInterface300 **intf = h->intfs[i].intf;
        if (intf != NULL) {
            for (size_t p = 0; p < h->num_pipes; p++) {
                if (h->pipes[p].intf_idx == i) {
                    (void)(*intf)->AbortPipe(intf, h->pipes[p].pipe_ref);
                }
            }
        }
    }
    if (h->dev != NULL) {
        (void)(*h->dev)->USBDeviceAbortPipeZero(h->dev);
    }
    gh_release_intfs_on_rl(h);
    if (h->dev_src != NULL) {
        if (h->rt != NULL && h->rt->runloop != NULL) {
            CFRunLoopRemoveSource(h->rt->runloop, h->dev_src, kCFRunLoopDefaultMode);
        }
        CFRelease(h->dev_src);
        h->dev_src = NULL;
    }
    if (h->dev != NULL) {
        (*h->dev)->USBDeviceClose(h->dev);
        (*h->dev)->Release(h->dev);
        h->dev = NULL;
    }
}

void gh_usb_close(void *handle) {
    GhUsbHandle *h = (GhUsbHandle *)handle;
    if (h == NULL) {
        return;
    }
    atomic_store_explicit(&h->closed, 1, memory_order_release);
    gh_rl_sync_run(h->rt, gh_close_on_rl, h);
    gh_usb_handle_unref(h);
}

int gh_usb_reset(void *handle) {
    GhUsbHandle *h = (GhUsbHandle *)handle;
    if (h == NULL || h->dev == NULL) {
        return GH_USB_ERR;
    }
    if (atomic_load_explicit(&h->gone, memory_order_acquire)) {
        return GH_USB_GONE;
    }
    gh_release_intfs(h);
    IOReturn kr = (*h->dev)->ResetDevice(h->dev);
    int rc = gh_map_kr(kr);
    if (rc == GH_USB_GONE) {
        atomic_store_explicit(&h->gone, 1, memory_order_release);
        return rc;
    }
    uint8_t active_cfg = 0;
    if ((*h->dev)->GetConfiguration(h->dev, &active_cfg) == kIOReturnSuccess && active_cfg != 0) {
        (void)gh_claim_all_intfs(h);
    }
    return rc;
}

static void gh_usb_async_cb(void *refcon, IOReturn result, void *arg0) {
    GhAsyncXfer *x = (GhAsyncXfer *)refcon;
    if (x == NULL) {
        return;
    }
    GhUsbHandle *h = x->h;
    int rc = gh_map_kr(result);
    uint32_t actual = 0;

    if (x->is_isoc && x->frames != NULL) {
        if (rc == GH_USB_OK && x->is_in && x->buf != NULL) {
            uint32_t dst = 0;
            for (uint32_t i = 0; i < x->num_frames; i++) {
                uint32_t src = i * (uint32_t)x->max_pkt;
                uint32_t n = x->frames[i].frActCount;
                if (src + n <= x->req_len && n > 0) {
                    if (dst != src) {
                        memmove(x->buf + dst, x->buf + src, n);
                    }
                    dst += n;
                }
            }
            actual = dst;
        } else if (rc == GH_USB_OK) {
            actual = x->req_len;
        }
    } else if (rc == GH_USB_OK) {
        actual = x->is_in ? (uint32_t)(uintptr_t)arg0 : x->req_len;
        if (actual > x->req_len) {
            actual = x->req_len;
        }
    } else if (rc == GH_USB_STALL && !x->is_ctrl && !atomic_load_explicit(&h->closed, memory_order_acquire)) {
        if (x->intf_idx < h->num_intfs && h->intfs[x->intf_idx].intf != NULL) {
            IOUSBInterfaceInterface300 **intf = h->intfs[x->intf_idx].intf;
            (void)(*intf)->ClearPipeStallBothEnds(intf, x->pipe_ref);
        }
    }

    if (rc == GH_USB_GONE) {
        atomic_store_explicit(&h->gone, 1, memory_order_release);
    }

    if (!atomic_load_explicit(&h->closed, memory_order_acquire) && h->rt != NULL &&
        h->rt->on_done != NULL) {
        h->rt->on_done(h->rt->cb_ctx, h->user_id, x->ep_addr, rc, x->is_in ? x->buf : NULL, actual);
    }

    free(x->frames);
    free(x->buf);
    gh_usb_handle_unref(h);
    free(x);
}

int gh_usb_control_async(void *handle, const uint8_t setup[8], const uint8_t *data_out, uint32_t len) {
    GhUsbHandle *h = (GhUsbHandle *)handle;
    if (h == NULL || h->dev == NULL || setup == NULL) {
        return GH_USB_ERR;
    }
    if (atomic_load_explicit(&h->gone, memory_order_acquire)) {
        return GH_USB_GONE;
    }
    uint8_t bm = setup[0];
    uint8_t breq = setup[1];
    uint16_t wval = (uint16_t)setup[2] | ((uint16_t)setup[3] << 8);
    uint16_t widx = (uint16_t)setup[4] | ((uint16_t)setup[5] << 8);
    uint16_t wlen = (uint16_t)setup[6] | ((uint16_t)setup[7] << 8);

    // Intercept SET_CONFIGURATION so IOKit drops old handles before reconfiguration,
    // claims the new interfaces, and attaches async sources.
    if (bm == 0x00 && breq == 0x09) {
        gh_release_intfs(h);
        IOReturn kr = (*h->dev)->SetConfiguration(h->dev, (uint8_t)(wval & 0xff));
        if (kr != kIOReturnSuccess) {
            int rc = gh_map_kr(kr);
            if (rc == GH_USB_GONE) {
                atomic_store_explicit(&h->gone, 1, memory_order_release);
            } else {
                uint8_t active_cfg = 0;
                if ((*h->dev)->GetConfiguration(h->dev, &active_cfg) == kIOReturnSuccess &&
                    active_cfg != 0) {
                    (void)gh_claim_all_intfs(h);
                }
            }
            return rc;
        }
        if ((wval & 0xff) != 0) {
            (void)gh_claim_all_intfs(h);
        }
        return GH_USB_OK;
    }
    // Intercept SET_INTERFACE on the runloop to keep pipe map synchronized with async callbacks.
    if (bm == 0x01 && breq == 0x0b) {
        GhSetAltArg alt = {
            .h = h,
            .intf_num = (uint8_t)(widx & 0xff),
            .alt = (uint8_t)(wval & 0xff),
            .handled = false,
            .rc = GH_USB_OK,
        };
        gh_rl_sync_run(h->rt, gh_set_alt_on_rl, &alt);
        if (alt.handled) {
            return alt.rc;
        }
    }
    // Intercept standard endpoint CLEAR_FEATURE(ENDPOINT_HALT) on the runloop so host-side
    // IOKit pipe toggle and halt state reset alongside the device endpoint.
    if (bm == 0x02 && breq == 0x01 && wval == 0x0000 && widx <= 0xff && wlen == 0) {
        uint8_t ep_addr = (uint8_t)(widx & 0xff);
        if (ep_addr != 0) {
            GhClearHaltArg ch = {
                .h = h,
                .ep_addr = ep_addr,
                .handled = false,
                .rc = GH_USB_OK,
            };
            gh_rl_sync_run(h->rt, gh_clear_halt_on_rl, &ch);
            if (ch.handled) {
                return ch.rc;
            }
        }
    }

    bool is_in = (bm & 0x80) != 0;
    uint16_t xfer_len = (wlen < len) ? wlen : (uint16_t)len;
    GhAsyncXfer *x = (GhAsyncXfer *)calloc(1, sizeof(GhAsyncXfer));
    if (x == NULL) {
        return GH_USB_ERR;
    }
    if (xfer_len > 0) {
        x->buf = (uint8_t *)calloc(1, xfer_len);
        if (x->buf == NULL) {
            free(x);
            return GH_USB_ERR;
        }
        if (!is_in && data_out != NULL) {
            memcpy(x->buf, data_out, xfer_len);
        }
    }
    x->h = h;
    x->ep_addr = 0;
    x->is_in = is_in;
    x->is_ctrl = true;
    x->req_len = xfer_len;
    x->ctrl_req.bmRequestType = bm;
    x->ctrl_req.bRequest = breq;
    x->ctrl_req.wValue = wval;
    x->ctrl_req.wIndex = widx;
    x->ctrl_req.wLength = xfer_len;
    x->ctrl_req.pData = x->buf;
    x->ctrl_req.noDataTimeout = 2000;
    x->ctrl_req.completionTimeout = 5000;

    gh_usb_handle_ref(h);
    IOReturn kr = (*h->dev)->DeviceRequestAsyncTO(h->dev, &x->ctrl_req, gh_usb_async_cb, x);
    if (kr == kIOReturnSuccess) {
        return GH_USB_PENDING;
    }
    free(x->buf);
    gh_usb_handle_unref(h);
    free(x);
    return gh_map_kr(kr);
}

int gh_usb_transfer_async(void *handle, uint8_t ep_addr, const uint8_t *data_out, uint32_t len) {
    GhUsbHandle *h = (GhUsbHandle *)handle;
    if (h == NULL) {
        return GH_USB_ERR;
    }
    if (atomic_load_explicit(&h->gone, memory_order_acquire)) {
        return GH_USB_GONE;
    }
    const GhPipeEntry *found = NULL;
    for (size_t i = 0; i < h->num_pipes; i++) {
        if (h->pipes[i].ep_addr == ep_addr) {
            found = &h->pipes[i];
            break;
        }
    }
    if (found == NULL) {
        return GH_USB_STALL;
    }
    IOUSBInterfaceInterface300 **intf = h->intfs[found->intf_idx].intf;
    if (intf == NULL) {
        return GH_USB_ERR;
    }

    bool is_in = (ep_addr & 0x80) != 0;
    GhAsyncXfer *x = (GhAsyncXfer *)calloc(1, sizeof(GhAsyncXfer));
    if (x == NULL) {
        return GH_USB_ERR;
    }
    x->h = h;
    x->ep_addr = ep_addr;
    x->pipe_ref = found->pipe_ref;
    x->intf_idx = found->intf_idx;
    x->is_in = is_in;
    x->req_len = len;
    if (len > 0) {
        x->buf = (uint8_t *)calloc(1, len);
        if (x->buf == NULL) {
            free(x);
            return GH_USB_ERR;
        }
        if (!is_in && data_out != NULL) {
            memcpy(x->buf, data_out, len);
        }
    }

    gh_usb_handle_ref(h);
    IOReturn kr;
    if (found->xfer_type == kUSBIsoc) {
        uint16_t max_pkt = found->max_pkt != 0 ? found->max_pkt : 1023;
        uint32_t num_frames = (len == 0) ? 1 : (len + max_pkt - 1) / max_pkt;
        if (num_frames > GH_MAX_ISOC_FRAMES) {
            num_frames = GH_MAX_ISOC_FRAMES;
        }
        IOUSBIsocFrame *frames = (IOUSBIsocFrame *)calloc(num_frames, sizeof(IOUSBIsocFrame));
        if (frames == NULL) {
            free(x->buf);
            gh_usb_handle_unref(h);
            free(x);
            return GH_USB_ERR;
        }
        uint32_t left = len;
        for (uint32_t i = 0; i < num_frames; i++) {
            uint32_t chunk = (left > max_pkt) ? max_pkt : left;
            frames[i].frReqCount = (uint16_t)chunk;
            left -= chunk;
        }
        x->is_isoc = true;
        x->max_pkt = max_pkt;
        x->num_frames = num_frames;
        x->frames = frames;

        UInt64 bus_frame = 0;
        AbsoluteTime at_time = { 0 };
        kr = (*intf)->GetBusFrameNumber(intf, &bus_frame, &at_time);
        if (kr == kIOReturnSuccess) {
            UInt64 start_frame = bus_frame + 2;
            if (is_in) {
                kr = (*intf)->ReadIsochPipeAsync(intf, found->pipe_ref, x->buf, start_frame, num_frames,
                                                 frames, gh_usb_async_cb, x);
            } else {
                kr = (*intf)->WriteIsochPipeAsync(intf, found->pipe_ref, x->buf, start_frame, num_frames,
                                                  frames, gh_usb_async_cb, x);
            }
        }
    } else {
        // Leave interrupt/bulk IN pipes open asynchronously until device responds or is cancelled;
        // keep a generous timeout on OUT pipes so a wedged sink does not hang indefinitely.
        uint32_t timeout_ms = is_in ? 0 : 5000;
        if (is_in) {
            kr = (*intf)->ReadPipeAsyncTO(intf, found->pipe_ref, x->buf, len, timeout_ms, timeout_ms,
                                          gh_usb_async_cb, x);
        } else {
            kr = (*intf)->WritePipeAsyncTO(intf, found->pipe_ref, x->buf, len, timeout_ms, timeout_ms,
                                           gh_usb_async_cb, x);
        }
    }

    if (kr == kIOReturnSuccess) {
        return GH_USB_PENDING;
    }
    if (kr == kIOUSBPipeStalled) {
        (void)(*intf)->ClearPipeStallBothEnds(intf, found->pipe_ref);
    }
    free(x->frames);
    free(x->buf);
    gh_usb_handle_unref(h);
    free(x);
    return gh_map_kr(kr);
}

void gh_usb_cancel(void *handle, uint8_t ep_addr) {
    GhUsbHandle *h = (GhUsbHandle *)handle;
    if (h == NULL || atomic_load_explicit(&h->closed, memory_order_acquire)) {
        return;
    }
    if (ep_addr == 0) {
        if (h->dev != NULL) {
            (void)(*h->dev)->USBDeviceAbortPipeZero(h->dev);
        }
        return;
    }
    for (size_t i = 0; i < h->num_pipes; i++) {
        if (h->pipes[i].ep_addr == ep_addr) {
            IOUSBInterfaceInterface300 **intf = h->intfs[h->pipes[i].intf_idx].intf;
            if (intf != NULL) {
                (void)(*intf)->AbortPipe(intf, h->pipes[i].pipe_ref);
            }
            break;
        }
    }
}
