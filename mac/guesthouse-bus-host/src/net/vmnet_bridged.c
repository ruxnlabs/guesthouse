/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
/* macOS network helper bindings for vmnet.framework and the system resolver. */

#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <pthread.h>
#include <resolv.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <unistd.h>
#include <vmnet/vmnet.h>
#include <xpc/xpc.h>

#define GH_VMNET_TIMEOUT_NS (5LL * NSEC_PER_SEC)
#define GH_VMNET_DEFAULT_MTU 1500u
#define GH_VMNET_DEFAULT_MAX_PKT 1514u
#define GH_VMNET_MAX_BATCH 64u

struct gh_vmnet_handle {
    interface_ref iface;
    dispatch_queue_t queue;
    uint32_t mtu;
    uint32_t max_pkt_size;
    int wake_wr_fd;
    size_t max_rx_batch;
    size_t max_tx_batch;
};

struct gh_vmnet_start_state {
    pthread_mutex_t lock;
    dispatch_semaphore_t sem;
    dispatch_queue_t queue;
    interface_ref iface;
    vmnet_return_t start_status;
    uint32_t mtu;
    uint32_t max_pkt_size;
    size_t max_rx_batch;
    size_t max_tx_batch;
    bool callback_ran;
    bool timed_out;
    unsigned int refs;
};

static size_t gh_vmnet_clamp_batch(uint64_t val) {
    if (val == 0) {
        return GH_VMNET_MAX_BATCH;
    }
    return val > GH_VMNET_MAX_BATCH ? GH_VMNET_MAX_BATCH : (size_t)val;
}

static size_t gh_vmnet_param_batch_limit(xpc_object_t param, const char *sym_name) {
    if (!param || !sym_name) {
        return GH_VMNET_MAX_BATCH;
    }
    const char *const *key_ptr = (const char *const *)dlsym(RTLD_DEFAULT, sym_name);
    if (key_ptr && *key_ptr) {
        uint64_t val = xpc_dictionary_get_uint64(param, *key_ptr);
        if (val > 0) {
            return gh_vmnet_clamp_batch(val);
        }
    }
    return GH_VMNET_MAX_BATCH;
}

static void gh_vmnet_start_state_release(struct gh_vmnet_start_state *st) {
    pthread_mutex_lock(&st->lock);
    unsigned int rem = --st->refs;
    pthread_mutex_unlock(&st->lock);
    if (rem == 0) {
        dispatch_release(st->sem);
        dispatch_release(st->queue);
        pthread_mutex_destroy(&st->lock);
        free(st);
    }
}

static void gh_vmnet_stop_and_release_iface(interface_ref iface, dispatch_queue_t queue) {
    if (!iface) {
        return;
    }
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    if (!sem) {
        return;
    }
    /* Plain C blocks without ARC do not retain libdispatch objects automatically. */
    dispatch_retain(sem);
    dispatch_retain(queue);
    vmnet_return_t st = vmnet_stop_interface(iface, queue, ^(vmnet_return_t s) {
        (void)s;
        dispatch_semaphore_signal(sem);
        dispatch_release(sem);
        dispatch_release(queue);
    });
    if (st == VMNET_SUCCESS) {
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, GH_VMNET_TIMEOUT_NS));
    } else {
        /* Completion block was not scheduled; balance the retains taken for it. */
        dispatch_release(sem);
        dispatch_release(queue);
    }
    dispatch_release(sem);
}

int gh_vmnet_open_bridged(
    const char *ifname,
    int wake_wr_fd,
    struct gh_vmnet_handle **out_handle,
    uint32_t *out_mtu,
    uint32_t *out_max_pkt_size,
    uint32_t *out_status
) {
    if (!ifname || ifname[0] == '\0' || wake_wr_fd < 0 || !out_handle || !out_mtu ||
        !out_max_pkt_size || !out_status) {
        if (out_status) {
            *out_status = VMNET_INVALID_ARGUMENT;
        }
        return -1;
    }

    *out_handle = NULL;
    *out_mtu = 0;
    *out_max_pkt_size = 0;
    *out_status = VMNET_FAILURE;

    xpc_object_t desc = xpc_dictionary_create(NULL, NULL, 0);
    if (!desc) {
        *out_status = VMNET_MEM_FAILURE;
        return -1;
    }
    /* Never set vmnet_mtu_key in desc for VMNET_BRIDGED_MODE; vmnet.h returns an error. */
    xpc_dictionary_set_uint64(desc, vmnet_operation_mode_key, VMNET_BRIDGED_MODE);
    xpc_dictionary_set_string(desc, vmnet_shared_interface_name_key, ifname);
    xpc_dictionary_set_bool(desc, vmnet_allocate_mac_address_key, false);

    dispatch_queue_t queue = dispatch_queue_create("com.guesthouse.vmnet-bridged", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    struct gh_vmnet_start_state *st = calloc(1, sizeof(*st));
    if (!queue || !sem || !st || pthread_mutex_init(&st->lock, NULL) != 0) {
        free(st);
        if (sem) {
            dispatch_release(sem);
        }
        if (queue) {
            dispatch_release(queue);
        }
        xpc_release(desc);
        *out_status = VMNET_MEM_FAILURE;
        return -1;
    }

    /* Ownership of `sem` moves into `st`; `st` also retains its own reference to `queue`
     * so late timeout cleanup can safely run on `st->queue` after this function returns. */
    st->sem = sem;
    dispatch_retain(queue);
    st->queue = queue;
    st->start_status = VMNET_FAILURE;
    st->max_rx_batch = GH_VMNET_MAX_BATCH;
    st->max_tx_batch = GH_VMNET_MAX_BATCH;
    st->refs = 2; /* 1 for caller, 1 for vmnet_start_interface completion block */

    interface_ref iface = vmnet_start_interface(
        desc,
        queue,
        ^(vmnet_return_t status, xpc_object_t param) {
            uint32_t cb_mtu = 0;
            uint32_t cb_max_pkt = 0;
            size_t cb_max_rx = GH_VMNET_MAX_BATCH;
            size_t cb_max_tx = GH_VMNET_MAX_BATCH;
            if (status == VMNET_SUCCESS && param) {
                uint64_t m = xpc_dictionary_get_uint64(param, vmnet_mtu_key);
                uint64_t p = xpc_dictionary_get_uint64(param, vmnet_max_packet_size_key);
                cb_mtu = (uint32_t)(m > UINT32_MAX ? UINT32_MAX : m);
                cb_max_pkt = (uint32_t)(p > UINT32_MAX ? UINT32_MAX : p);
                cb_max_rx = gh_vmnet_param_batch_limit(param, "vmnet_read_max_packets_key");
                cb_max_tx = gh_vmnet_param_batch_limit(param, "vmnet_write_max_packets_key");
            }

            pthread_mutex_lock(&st->lock);
            st->start_status = status;
            st->mtu = cb_mtu;
            st->max_pkt_size = cb_max_pkt;
            st->max_rx_batch = cb_max_rx;
            st->max_tx_batch = cb_max_tx;
            st->callback_ran = true;
            bool was_timed_out = st->timed_out;
            interface_ref late_iface = st->iface;
            pthread_mutex_unlock(&st->lock);

            if (was_timed_out) {
                /* Running on serial `st->queue`: never block waiting for stop on the same queue.
                 * Hand off this block's ref on `st` to the stop completion block when scheduled. */
                if (status == VMNET_SUCCESS && late_iface) {
                    vmnet_return_t stop_rc = vmnet_stop_interface(
                        late_iface,
                        st->queue,
                        ^(vmnet_return_t stop_st) {
                            (void)stop_st;
                            gh_vmnet_start_state_release(st);
                        }
                    );
                    if (stop_rc != VMNET_SUCCESS) {
                        gh_vmnet_start_state_release(st);
                    }
                } else {
                    gh_vmnet_start_state_release(st);
                }
                return;
            }

            dispatch_semaphore_signal(st->sem);
            gh_vmnet_start_state_release(st);
        }
    );

    xpc_release(desc);

    if (!iface) {
        /* Completion handler will not be invoked when vmnet_start_interface returns NULL. */
        gh_vmnet_start_state_release(st);
        gh_vmnet_start_state_release(st);
        dispatch_release(queue);
        *out_status = VMNET_FAILURE;
        return -1;
    }

    pthread_mutex_lock(&st->lock);
    st->iface = iface;
    pthread_mutex_unlock(&st->lock);

    long wait_rc = dispatch_semaphore_wait(st->sem, dispatch_time(DISPATCH_TIME_NOW, GH_VMNET_TIMEOUT_NS));

    pthread_mutex_lock(&st->lock);
    bool callback_ran = st->callback_ran;
    vmnet_return_t start_status = st->start_status;
    uint32_t mtu = st->mtu;
    uint32_t max_pkt_size = st->max_pkt_size;
    size_t max_rx_batch = st->max_rx_batch;
    size_t max_tx_batch = st->max_tx_batch;
    if (!callback_ran) {
        /* Callback has not run yet; hand off late interface teardown to the callback. */
        st->timed_out = true;
    }
    pthread_mutex_unlock(&st->lock);

    gh_vmnet_start_state_release(st);

    if (!callback_ran) {
        dispatch_release(queue);
        *out_status = VMNET_FAILURE;
        return -1;
    }

    if (wait_rc != 0 || start_status != VMNET_SUCCESS) {
        if (start_status == VMNET_SUCCESS) {
            gh_vmnet_stop_and_release_iface(iface, queue);
        }
        dispatch_release(queue);
        *out_status = (wait_rc != 0) ? VMNET_FAILURE : (uint32_t)start_status;
        return -1;
    }

    struct gh_vmnet_handle *h = calloc(1, sizeof(*h));
    if (!h) {
        gh_vmnet_stop_and_release_iface(iface, queue);
        dispatch_release(queue);
        *out_status = VMNET_MEM_FAILURE;
        return -1;
    }

    h->iface = iface;
    h->queue = queue;
    h->mtu = mtu != 0 ? mtu : GH_VMNET_DEFAULT_MTU;
    h->max_pkt_size = max_pkt_size != 0 ? max_pkt_size : GH_VMNET_DEFAULT_MAX_PKT;
    h->wake_wr_fd = wake_wr_fd;
    h->max_rx_batch = max_rx_batch > 0 ? max_rx_batch : GH_VMNET_MAX_BATCH;
    h->max_tx_batch = max_tx_batch > 0 ? max_tx_batch : GH_VMNET_MAX_BATCH;

    int wake_fd = h->wake_wr_fd;
    vmnet_return_t cb_status = vmnet_interface_set_event_callback(
        h->iface,
        VMNET_INTERFACE_PACKETS_AVAILABLE,
        h->queue,
        ^(interface_event_t mask, xpc_object_t ev) {
            (void)mask;
            (void)ev;
            uint8_t b = 1;
            ssize_t r = write(wake_fd, &b, 1);
            (void)r;
        }
    );
    if (cb_status != VMNET_SUCCESS) {
        gh_vmnet_stop_and_release_iface(h->iface, h->queue);
        dispatch_release(h->queue);
        free(h);
        *out_status = (uint32_t)cb_status;
        return -1;
    }

    *out_handle = h;
    *out_mtu = h->mtu;
    *out_max_pkt_size = h->max_pkt_size;
    *out_status = VMNET_SUCCESS;
    return 0;
}

ssize_t gh_vmnet_read(struct gh_vmnet_handle *h, uint8_t *buf, size_t buf_len, uint32_t *out_status) {
    if (!h || !buf || buf_len == 0) {
        if (out_status) {
            *out_status = VMNET_INVALID_ARGUMENT;
        }
        return -1;
    }
    struct iovec iov = { .iov_base = buf, .iov_len = buf_len };
    struct vmpktdesc pkt = {
        .vm_pkt_size = buf_len,
        .vm_pkt_iov = &iov,
        .vm_pkt_iovcnt = 1,
        .vm_flags = 0,
    };
    int cnt = 1;
    vmnet_return_t st = vmnet_read(h->iface, &pkt, &cnt);
    if (out_status) {
        *out_status = (uint32_t)st;
    }
    if (st != VMNET_SUCCESS) {
        return -1;
    }
    if (cnt <= 0) {
        return 0;
    }
    return (ssize_t)pkt.vm_pkt_size;
}

int gh_vmnet_write(struct gh_vmnet_handle *h, const uint8_t *buf, size_t len, uint32_t *out_status) {
    if (!h || !buf || len == 0) {
        if (out_status) {
            *out_status = VMNET_INVALID_ARGUMENT;
        }
        return -1;
    }
    struct iovec iov = { .iov_base = (void *)buf, .iov_len = len };
    struct vmpktdesc pkt = {
        .vm_pkt_size = len,
        .vm_pkt_iov = &iov,
        .vm_pkt_iovcnt = 1,
        .vm_flags = 0,
    };
    int cnt = 1;
    vmnet_return_t st = vmnet_write(h->iface, &pkt, &cnt);
    if (out_status) {
        *out_status = (uint32_t)st;
    }
    if (st != VMNET_SUCCESS) {
        return -1;
    }
    return (cnt == 1) ? 0 : -1;
}

ssize_t gh_vmnet_read_batch(
    struct gh_vmnet_handle *h,
    uint8_t *buf,
    size_t slot_len,
    size_t max_pkts,
    size_t *out_lens,
    uint32_t *out_status
) {
    if (max_pkts == 0) {
        if (out_status) {
            *out_status = VMNET_SUCCESS;
        }
        return 0;
    }
    if (!h || !buf || slot_len == 0 || !out_lens || max_pkts > SIZE_MAX / slot_len) {
        if (out_status) {
            *out_status = VMNET_INVALID_ARGUMENT;
        }
        return -1;
    }

    struct iovec iovs[GH_VMNET_MAX_BATCH];
    struct vmpktdesc pkts[GH_VMNET_MAX_BATCH];
    size_t total = 0;

    while (total < max_pkts) {
        size_t rem = max_pkts - total;
        size_t cap = h->max_rx_batch > 0 ? h->max_rx_batch : 1u;
        if (cap > GH_VMNET_MAX_BATCH) {
            cap = GH_VMNET_MAX_BATCH;
        }
        int req = (int)(rem < cap ? rem : cap);
        vmnet_return_t st = VMNET_FAILURE;
        int cnt = 0;

        for (;;) {
            for (int i = 0; i < req; ++i) {
                iovs[i].iov_base = buf + (total + (size_t)i) * slot_len;
                iovs[i].iov_len = slot_len;
                pkts[i].vm_pkt_size = slot_len;
                pkts[i].vm_pkt_iov = &iovs[i];
                pkts[i].vm_pkt_iovcnt = 1;
                pkts[i].vm_flags = 0;
            }
            cnt = req;
            st = vmnet_read(h->iface, pkts, &cnt);
            if (st == VMNET_TOO_MANY_PACKETS && req > 1) {
                req /= 2;
                h->max_rx_batch = (size_t)req;
                continue;
            }
            break;
        }

        if (st != VMNET_SUCCESS) {
            if (total > 0) {
                if (out_status) {
                    *out_status = VMNET_SUCCESS;
                }
                return (ssize_t)total;
            }
            if (out_status) {
                *out_status = (uint32_t)st;
            }
            return -1;
        }
        if (cnt <= 0) {
            break;
        }
        if (cnt > req) {
            cnt = req;
        }
        for (int i = 0; i < cnt; ++i) {
            out_lens[total + (size_t)i] = pkts[i].vm_pkt_size;
        }
        total += (size_t)cnt;
        if (cnt < req) {
            break;
        }
    }

    if (out_status) {
        *out_status = VMNET_SUCCESS;
    }
    return (ssize_t)total;
}

ssize_t gh_vmnet_write_batch(
    struct gh_vmnet_handle *h,
    const uint8_t *const *bufs,
    const size_t *lens,
    size_t count,
    uint32_t *out_status
) {
    if (count == 0) {
        if (out_status) {
            *out_status = VMNET_SUCCESS;
        }
        return 0;
    }
    if (!h || !bufs || !lens) {
        if (out_status) {
            *out_status = VMNET_INVALID_ARGUMENT;
        }
        return -1;
    }

    struct iovec iovs[GH_VMNET_MAX_BATCH];
    struct vmpktdesc pkts[GH_VMNET_MAX_BATCH];
    size_t sent = 0;

    while (sent < count) {
        size_t rem = count - sent;
        size_t cap = h->max_tx_batch > 0 ? h->max_tx_batch : 1u;
        if (cap > GH_VMNET_MAX_BATCH) {
            cap = GH_VMNET_MAX_BATCH;
        }
        int req = (int)(rem < cap ? rem : cap);
        bool hit_invalid = false;
        for (int i = 0; i < req; ++i) {
            size_t pkt_len = lens[sent + (size_t)i];
            if (!bufs[sent + (size_t)i] || pkt_len == 0 || pkt_len > h->max_pkt_size) {
                if (i == 0) {
                    if (out_status) {
                        *out_status = (bufs[sent] && pkt_len > h->max_pkt_size)
                            ? VMNET_PACKET_TOO_BIG
                            : VMNET_INVALID_ARGUMENT;
                    }
                    return sent > 0 ? (ssize_t)sent : -1;
                }
                req = i;
                hit_invalid = true;
                break;
            }
        }

        vmnet_return_t st = VMNET_FAILURE;
        int cnt = 0;

        for (;;) {
            for (int i = 0; i < req; ++i) {
                iovs[i].iov_base = (void *)bufs[sent + (size_t)i];
                iovs[i].iov_len = lens[sent + (size_t)i];
                pkts[i].vm_pkt_size = lens[sent + (size_t)i];
                pkts[i].vm_pkt_iov = &iovs[i];
                pkts[i].vm_pkt_iovcnt = 1;
                pkts[i].vm_flags = 0;
            }
            cnt = req;
            st = vmnet_write(h->iface, pkts, &cnt);
            if (st == VMNET_TOO_MANY_PACKETS && req > 1) {
                req /= 2;
                h->max_tx_batch = (size_t)req;
                continue;
            }
            break;
        }

        if (st != VMNET_SUCCESS) {
            if (out_status) {
                *out_status = (uint32_t)st;
            }
            return sent > 0 ? (ssize_t)sent : -1;
        }
        if (cnt < 0) {
            cnt = 0;
        } else if (cnt > req) {
            cnt = req;
        }
        sent += (size_t)cnt;
        if (cnt < req || hit_invalid) {
            if (out_status) {
                *out_status = VMNET_SUCCESS;
            }
            return (ssize_t)sent;
        }
    }

    if (out_status) {
        *out_status = VMNET_SUCCESS;
    }
    return (ssize_t)sent;
}

void gh_vmnet_close(struct gh_vmnet_handle *h) {
    if (!h) {
        return;
    }
    vmnet_interface_set_event_callback(h->iface, 0, NULL, NULL);
    dispatch_sync(h->queue, ^{});
    gh_vmnet_stop_and_release_iface(h->iface, h->queue);
    dispatch_release(h->queue);
    free(h);
}

/* Read the default resolver with a private res_state. Resolve the symbols here
 * so existing C users of libguesthouse_bus_host.a need no additional linker flags.
 * Return IPv6 addresses in network byte order, mapping IPv4 into ::ffff:0:0/96. */
size_t gh_net_dns_servers(uint8_t (*addresses)[16], size_t capacity) {
    void *lib = dlopen("/usr/lib/libresolv.9.dylib", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) {
        return 0;
    }
    __typeof__(&res_ninit) init = dlsym(lib, "res_9_ninit");
    __typeof__(&res_getservers) get_servers = dlsym(lib, "res_9_getservers");
    __typeof__(&res_ndestroy) destroy = dlsym(lib, "res_9_ndestroy");
    struct __res_state state = {0};
    union res_sockaddr_union servers[MAXNS] = {0};
    int count = 0;
    if (init && get_servers && destroy && init(&state) == 0) {
        count = get_servers(&state, servers, MAXNS);
        destroy(&state);
    }
    dlclose(lib);

    size_t written = 0;
    for (int i = 0; i < count && i < MAXNS && written < capacity; ++i) {
        if (servers[i].sin.sin_family == AF_INET) {
            memset(addresses[written], 0, 10);
            addresses[written][10] = addresses[written][11] = 0xff;
            memcpy(addresses[written++] + 12, &servers[i].sin.sin_addr, 4);
        } else if (servers[i].sin6.sin6_family == AF_INET6 && servers[i].sin6.sin6_scope_id == 0) {
            memcpy(addresses[written++], &servers[i].sin6.sin6_addr, 16);
        }
    }
    return written;
}
