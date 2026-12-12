/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Native-endian FUSE frames on two private pipes. QEMU supplies its own
 * correlation token in unique. Only the pipe acknowledges FORGET. */
#pragma once
#include "standard-headers/linux/fuse.h"

#define FS_DEPTH 4
#define MAX_READ (1024 * 1024)
#define GHFS_MAX_WRITE (256 * 1024)
struct ghfs_request {
    struct fuse_in_header h;
    uint64_t args[(sizeof(struct fuse_write_in) + GHFS_MAX_WRITE) / sizeof(uint64_t)];
};
struct ghfs_reply {
    struct fuse_out_header h;
    uint8_t data[MAX_READ];
};
