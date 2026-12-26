/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
/* macOS SCDynamicStore live DNS and split-DNS watcher for Guesthouse-Net.
 * Resolves SystemConfiguration symbols via dlopen so existing C consumers of
 * libguesthouse_bus_host.a require no additional linker flags. */

#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define GH_DNS_MAX_PAYLOAD 3840u
#define GH_DNS_FRAME_HDR 4u

typedef const void *gh_sc_store_ref;

typedef struct {
    CFIndex version;
    void *info;
    const void *(*retain)(const void *info);
    void (*release)(const void *info);
    CFStringRef (*copyDescription)(const void *info);
} gh_sc_context;

typedef void (*gh_sc_callback)(gh_sc_store_ref store, CFArrayRef changed_keys, void *info);

typedef gh_sc_store_ref (*fn_sc_create)(
    CFAllocatorRef allocator,
    CFStringRef name,
    gh_sc_callback callout,
    gh_sc_context *context
);
typedef CFPropertyListRef (*fn_sc_copy_value)(gh_sc_store_ref store, CFStringRef key);
typedef CFArrayRef (*fn_sc_copy_key_list)(gh_sc_store_ref store, CFStringRef pattern);
typedef Boolean (*fn_sc_set_keys)(gh_sc_store_ref store, CFArrayRef keys, CFArrayRef patterns);
typedef Boolean (*fn_sc_set_queue)(gh_sc_store_ref store, dispatch_queue_t queue);

struct sc_api {
    fn_sc_create create;
    fn_sc_copy_value copy_value;
    fn_sc_copy_key_list copy_key_list;
    fn_sc_set_keys set_keys;
    fn_sc_set_queue set_queue;
    bool ready;
};

static pthread_once_t g_sc_once = PTHREAD_ONCE_INIT;
static struct sc_api g_sc;

static void init_sc_api(void) {
    void *lib = dlopen(
        "/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration",
        RTLD_LAZY | RTLD_LOCAL
    );
    if (!lib) {
        return;
    }
    g_sc.create = (fn_sc_create)dlsym(lib, "SCDynamicStoreCreate");
    g_sc.copy_value = (fn_sc_copy_value)dlsym(lib, "SCDynamicStoreCopyValue");
    g_sc.copy_key_list = (fn_sc_copy_key_list)dlsym(lib, "SCDynamicStoreCopyKeyList");
    g_sc.set_keys = (fn_sc_set_keys)dlsym(lib, "SCDynamicStoreSetNotificationKeys");
    g_sc.set_queue = (fn_sc_set_queue)dlsym(lib, "SCDynamicStoreSetDispatchQueue");
    g_sc.ready = g_sc.create && g_sc.copy_value && g_sc.copy_key_list && g_sc.set_keys && g_sc.set_queue;
}

static bool sc_api_ready(void) {
    pthread_once(&g_sc_once, init_sc_api);
    return g_sc.ready;
}

struct text_buf {
    char *data;
    size_t len;
    size_t cap;
};

static bool tb_append(struct text_buf *tb, const char *s, size_t n) {
    if (n > tb->cap - tb->len) {
        return false;
    }
    memcpy(tb->data + tb->len, s, n);
    tb->len += n;
    return true;
}

static bool tb_append_cstr(struct text_buf *tb, const char *s) {
    return tb_append(tb, s, strlen(s));
}

static bool cf_string_copy_ascii(CFTypeRef obj, char *out, size_t cap) {
    if (!obj || CFGetTypeID(obj) != CFStringGetTypeID() || cap < 2) {
        return false;
    }
    if (!CFStringGetCString((CFStringRef)obj, out, (CFIndex)cap, kCFStringEncodingUTF8)) {
        return false;
    }
    for (size_t i = 0; out[i] != '\0'; ++i) {
        unsigned char c = (unsigned char)out[i];
        if (c <= 0x20 || c >= 0x7f) {
            return false;
        }
    }
    return true;
}

static void append_global_servers(struct text_buf *tb, CFArrayRef addrs) {
    if (!addrs || CFGetTypeID(addrs) != CFArrayGetTypeID()) {
        return;
    }
    CFIndex n = CFArrayGetCount(addrs);
    for (CFIndex i = 0; i < n; ++i) {
        char ip[128];
        if (!cf_string_copy_ascii(CFArrayGetValueAtIndex(addrs, i), ip, sizeof(ip)) || ip[0] == '\0') {
            continue;
        }
        size_t mark = tb->len;
        if (!tb_append_cstr(tb, "G ") || !tb_append_cstr(tb, ip) || !tb_append(tb, "\n", 1)) {
            tb->len = mark;
            return;
        }
    }
}

static void append_split_rules(struct text_buf *tb, CFArrayRef domains, CFArrayRef addrs) {
    if (!domains || CFGetTypeID(domains) != CFArrayGetTypeID() || !addrs ||
        CFGetTypeID(addrs) != CFArrayGetTypeID()) {
        return;
    }
    CFIndex nd = CFArrayGetCount(domains);
    CFIndex na = CFArrayGetCount(addrs);
    if (nd <= 0 || na <= 0) {
        return;
    }
    for (CFIndex i = 0; i < nd; ++i) {
        char dom[256];
        CFTypeRef item = CFArrayGetValueAtIndex(domains, i);
        if (!item || CFGetTypeID(item) != CFStringGetTypeID()) {
            continue;
        }
        if (!CFStringGetCString((CFStringRef)item, dom, (CFIndex)sizeof(dom), kCFStringEncodingUTF8)) {
            continue;
        }
        /* Empty domain in SupplementalMatchDomains acts as a catch-all VPN resolver. */
        if (dom[0] == '\0' || strcmp(dom, "*") == 0) {
            append_global_servers(tb, addrs);
            continue;
        }
        if (!cf_string_copy_ascii(item, dom, sizeof(dom))) {
            continue;
        }
        size_t mark = tb->len;
        bool ok = tb_append_cstr(tb, "S ") && tb_append_cstr(tb, dom) && tb_append(tb, " ", 1);
        bool any = false;
        for (CFIndex j = 0; ok && j < na; ++j) {
            char ip[128];
            if (!cf_string_copy_ascii(CFArrayGetValueAtIndex(addrs, j), ip, sizeof(ip)) || ip[0] == '\0') {
                continue;
            }
            if (any) {
                ok = tb_append(tb, ",", 1);
            }
            if (ok) {
                ok = tb_append_cstr(tb, ip);
                any = true;
            }
        }
        if (ok && any) {
            ok = tb_append(tb, "\n", 1);
        }
        if (!ok || !any) {
            tb->len = mark;
        }
    }
}

static size_t format_store_dns(gh_sc_store_ref store, char *buf, size_t cap) {
    if (!store || !buf || cap == 0) {
        return 0;
    }
    struct text_buf tb = { .data = buf, .len = 0, .cap = cap };

    CFPropertyListRef global_val = g_sc.copy_value(store, CFSTR("State:/Network/Global/DNS"));
    if (global_val) {
        if (CFGetTypeID(global_val) == CFDictionaryGetTypeID()) {
            CFArrayRef addrs =
                (CFArrayRef)CFDictionaryGetValue((CFDictionaryRef)global_val, CFSTR("ServerAddresses"));
            append_global_servers(&tb, addrs);
        }
        CFRelease(global_val);
    }

    CFArrayRef keys = g_sc.copy_key_list(store, CFSTR("State:/Network/Service/[^/]+/DNS"));
    if (keys) {
        CFIndex count = CFArrayGetCount(keys);
        for (CFIndex i = 0; i < count; ++i) {
            CFTypeRef key = CFArrayGetValueAtIndex(keys, i);
            if (!key || CFGetTypeID(key) != CFStringGetTypeID()) {
                continue;
            }
            CFPropertyListRef svc = g_sc.copy_value(store, (CFStringRef)key);
            if (!svc) {
                continue;
            }
            if (CFGetTypeID(svc) == CFDictionaryGetTypeID()) {
                CFDictionaryRef dict = (CFDictionaryRef)svc;
                CFArrayRef addrs = (CFArrayRef)CFDictionaryGetValue(dict, CFSTR("ServerAddresses"));
                CFArrayRef supp = (CFArrayRef)CFDictionaryGetValue(dict, CFSTR("SupplementalMatchDomains"));
                if (supp) {
                    append_split_rules(&tb, supp, addrs);
                } else {
                    CFArrayRef match = (CFArrayRef)CFDictionaryGetValue(dict, CFSTR("MatchDomains"));
                    if (match) {
                        append_split_rules(&tb, match, addrs);
                    }
                }
            }
            CFRelease(svc);
        }
        CFRelease(keys);
    }

    return tb.len;
}

size_t gh_net_sc_dns_snapshot(char *buf, size_t cap) {
    if (!buf || cap == 0 || !sc_api_ready()) {
        return 0;
    }
    gh_sc_store_ref store = g_sc.create(NULL, CFSTR("com.ruxn.guesthouse.dns-snap"), NULL, NULL);
    if (!store) {
        return 0;
    }
    size_t len = format_store_dns(store, buf, cap);
    CFRelease(store);
    return len;
}

struct gh_dns_watch {
    gh_sc_store_ref store;
    dispatch_queue_t queue;
    int pipe_wr_fd;
    char last_payload[GH_DNS_MAX_PAYLOAD];
    size_t last_len;
    bool has_last;
};

static void write_frame_best_effort(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        break;
    }
}

static void push_snapshot(struct gh_dns_watch *w) {
    uint8_t frame[GH_DNS_FRAME_HDR + GH_DNS_MAX_PAYLOAD];
    size_t len = format_store_dns(w->store, (char *)(frame + GH_DNS_FRAME_HDR), GH_DNS_MAX_PAYLOAD);
    if (w->has_last && len == w->last_len && (len == 0 || memcmp(w->last_payload, frame + GH_DNS_FRAME_HDR, len) == 0)) {
        return;
    }
    w->last_len = len;
    if (len > 0) {
        memcpy(w->last_payload, frame + GH_DNS_FRAME_HDR, len);
    }
    w->has_last = true;

    uint32_t hdr = (uint32_t)len;
    frame[0] = (uint8_t)(hdr & 0xffu);
    frame[1] = (uint8_t)((hdr >> 8) & 0xffu);
    frame[2] = (uint8_t)((hdr >> 16) & 0xffu);
    frame[3] = (uint8_t)((hdr >> 24) & 0xffu);
    write_frame_best_effort(w->pipe_wr_fd, frame, GH_DNS_FRAME_HDR + len);
}

static void on_sc_dns_change(gh_sc_store_ref store, CFArrayRef changed_keys, void *info) {
    (void)store;
    (void)changed_keys;
    struct gh_dns_watch *w = (struct gh_dns_watch *)info;
    if (!w) {
        return;
    }
    push_snapshot(w);
}

struct gh_dns_watch *gh_net_dns_watch_start(int pipe_wr_fd) {
    if (pipe_wr_fd < 0 || !sc_api_ready()) {
        return NULL;
    }
    struct gh_dns_watch *w = calloc(1, sizeof(*w));
    if (!w) {
        return NULL;
    }
    w->pipe_wr_fd = pipe_wr_fd;
    w->queue = dispatch_queue_create("com.ruxn.guesthouse.dns-watch", DISPATCH_QUEUE_SERIAL);
    if (!w->queue) {
        free(w);
        return NULL;
    }
    gh_sc_context ctx = { 0, w, NULL, NULL, NULL };
    w->store = g_sc.create(NULL, CFSTR("com.ruxn.guesthouse.dns-watch"), on_sc_dns_change, &ctx);
    if (!w->store) {
        dispatch_release(w->queue);
        free(w);
        return NULL;
    }

    CFStringRef keys_arr[3] = {
        CFSTR("State:/Network/Global/DNS"),
        CFSTR("State:/Network/Global/IPv4"),
        CFSTR("State:/Network/Global/IPv6"),
    };
    CFStringRef pats_arr[1] = {
        CFSTR("State:/Network/Service/[^/]+/DNS"),
    };
    CFArrayRef keys = CFArrayCreate(NULL, (const void **)keys_arr, 3, &kCFTypeArrayCallBacks);
    CFArrayRef pats = CFArrayCreate(NULL, (const void **)pats_arr, 1, &kCFTypeArrayCallBacks);
    bool ok = keys && pats && g_sc.set_keys(w->store, keys, pats) && g_sc.set_queue(w->store, w->queue);
    if (keys) {
        CFRelease(keys);
    }
    if (pats) {
        CFRelease(pats);
    }
    if (!ok) {
        g_sc.set_queue(w->store, NULL);
        CFRelease(w->store);
        dispatch_release(w->queue);
        free(w);
        return NULL;
    }

    /* Emit the initial snapshot synchronously on the serial queue so the sandboxed helper
     * receives any active split-DNS rules immediately without waiting for the next change. */
    dispatch_sync(w->queue, ^{
        push_snapshot(w);
    });
    return w;
}

void gh_net_dns_watch_stop(struct gh_dns_watch *w) {
    if (!w) {
        return;
    }
    g_sc.set_queue(w->store, NULL);
    dispatch_sync(w->queue, ^{});
    CFRelease(w->store);
    dispatch_release(w->queue);
    free(w);
}
