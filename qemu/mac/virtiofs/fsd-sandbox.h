/* SPDX-License-Identifier: GPL-2.0-or-later */
#pragma once

#include <fcntl.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

/* Private libSystem interface. Never substitute an unsandboxed service. */
extern int sandbox_init_with_parameters(const char *, uint64_t,
                                        const char *const [], char **)
    __attribute__((weak_import));

static bool sandbox_export(int fd, bool writable, char root[PATH_MAX])
{
    static const char *const profile[] = {
        "(version 1)"
        "(deny default)"
        "(allow file-read-data file-read-metadata (subpath (param \"ROOT\")))",
        "(version 1)"
        "(deny default)"
        "(allow file-read-data file-read-metadata (subpath (param \"ROOT\")))"
        "(allow file-write-data file-write-create file-write-unlink"
        " (require-all (subpath (param \"ROOT\")) (require-not (literal (param \"ROOT\")))))",
    };
    const char *const params[] = { "ROOT", root, NULL };

    /* Use the directory we pinned, including its actual spelling on disk.
     * The path is data, never part of the profile source. */
    if (!sandbox_init_with_parameters || fcntl(fd, F_GETPATH, root) ||
        root[0] != '/' || !root[1] ||
        sandbox_init_with_parameters(profile[writable], 0, params, NULL)) {
        return false;
    }

    /* Verify we can still open the pinned directory under the new policy. */
    int check = openat(fd, ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    if (check < 0) {
        return false;
    }
    close(check);
    return true;
}
