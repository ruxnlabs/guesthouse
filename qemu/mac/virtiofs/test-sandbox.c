/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Run in an empty disposable directory. See ../README.md. */
#include <errno.h>
#include <stdio.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include "fsd-sandbox.h"

#define CHECK(expr) do { \
    if (!(expr)) { \
        fprintf(stderr, "failed: %s (errno %d)\n", #expr, errno); \
        return 1; \
    } \
} while (0)

#define DENIED(expr) do { \
    errno = 0; \
    CHECK((expr) == -1 && (errno == EPERM || errno == EACCES)); \
    printf("denied: %s (errno %d)\n", #expr, errno); \
} while (0)

int main(void)
{
    /* Exercise parameter passing with profile syntax in the folder name. */
    const char *name = "Shared, \"Files\" (test)";
    const char *outside = "../Shared, \"Files\" (test)-other";
    CHECK(mkdir(name, 0700) == 0);
    int root = open(name, O_DIRECTORY | O_RDONLY);
    CHECK(root >= 0);
    int file = openat(root, "sample", O_CREAT | O_EXCL | O_WRONLY, 0600);
    CHECK(file >= 0 && write(file, "x", 1) == 1 && close(file) == 0);
    int sibling = openat(root, outside, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(sibling >= 0 && close(sibling) == 0);
    CHECK(symlinkat(outside, root, "link") == 0);

    /* Call the same policy as the service, without any FUSE filtering. */
    CHECK(sandbox_export(root));
    char byte;
    file = openat(root, "sample", O_RDONLY);
    CHECK(file >= 0 && read(file, &byte, 1) == 1 && byte == 'x');
    CHECK(close(file) == 0);
    puts("read inside export succeeded");
    DENIED(openat(root, outside, O_RDONLY));
    DENIED(openat(root, "link", O_RDONLY));
    struct stat st;
    DENIED(fstatat(root, outside, &st, 0));
    DENIED(openat(root, "sample", O_WRONLY));
    DENIED(openat(root, "new", O_CREAT | O_EXCL | O_WRONLY, 0600));
    DENIED(unlinkat(root, "sample", 0));

    int sock = socket(AF_INET, SOCK_STREAM, 0);
    if (sock >= 0) {
        struct sockaddr_in addr = {
            .sin_family = AF_INET,
            .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        };
        DENIED(bind(sock, (struct sockaddr *)&addr, sizeof(addr)));
    } else {
        CHECK(errno == EPERM || errno == EACCES);
        puts("denied: TCP socket");
    }
    return 0;
}
