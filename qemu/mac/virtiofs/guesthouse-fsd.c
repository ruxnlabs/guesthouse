/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Read-only VirtIO-FS for a directory selected on the Mac. The dispatcher
 * owns inode and directory state. Workers read from duplicated descriptors. */
#include <dirent.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <pthread.h>
#include <fcntl.h>
#include <limits.h>
#include <libproc.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <unistd.h>
#include "fsd-sandbox.h"
#include "wire.h"

#define MAX_NODES 2048
#define MAX_DIRS 32
#define MAX_ENTRIES 8192

typedef struct {
    uint64_t id, refs, opens;
    ino_t ino;
    int fd;
    bool dir;
} Node;

typedef struct {
    ino_t ino;
    unsigned type;
    char name[256];
} Entry;

typedef struct {
    uint64_t fh, node;
    size_t count;
    Entry *entries;
} Listing;

static Node nodes[MAX_NODES];
static Listing dirs[MAX_DIRS];
static dev_t device;
static uint64_t serial = FUSE_ROOT_ID;
static dispatch_group_t group;
static dispatch_queue_t workers[FS_DEPTH];
static pthread_mutex_t output = PTHREAD_MUTEX_INITIALIZER;
static struct ghfs_reply buffers[FS_DEPTH];
static struct ghfs_reply reply;

static Node *find_node(uint64_t id)
{
    for (size_t i = 0; id && i < MAX_NODES; i++) {
        if (nodes[i].id == id) {
            return &nodes[i];
        }
    }
    return NULL;
}

static void forget(Node *n, uint64_t count)
{
    if (!n || n == nodes) {
        return;
    }
    n->refs = count < n->refs ? n->refs - count : 0;
    if (!n->refs && !n->opens) {
        close(n->fd);
        n->id = 0;
    }
}

static void reset_nodes(void)
{
    for (size_t i = 0; i < MAX_DIRS; i++) {
        free(dirs[i].entries);
        dirs[i] = (Listing){0};
    }
    for (size_t i = 1; i < MAX_NODES; i++) {
        if (nodes[i].id) {
            close(nodes[i].fd);
            nodes[i].id = 0;
        }
    }
    nodes[0].opens = 0;
}

/* The host can move directories while a guest still has a reference.
 * Check the open directory against the pinned root for each traversal. */
static bool inside(Node *parent)
{
    char root[PATH_MAX], path[PATH_MAX];
    if (!parent->dir) {
        return false;
    }
    if (parent == nodes) {
        return true;
    }
    if (fcntl(nodes->fd, F_GETPATH, root) || fcntl(parent->fd, F_GETPATH, path)) {
        return false;
    }
    size_t len = strlen(root);
    return !strncmp(path, root, len) && path[len] == '/';
}

static bool allowed(const struct stat *st)
{
    return st->st_dev == device && st->st_uid == getuid() &&
        (S_ISDIR(st->st_mode) || (S_ISREG(st->st_mode) && st->st_nlink == 1));
}

static int lookup(Node *parent, const char *name, Node **result)
{
    struct stat st, opened;
    Node *slot = NULL;
    if (!*name || name[0] == '.' || strchr(name, '/') || !inside(parent) ||
        fstatat(parent->fd, name, &st, AT_SYMLINK_NOFOLLOW) || !allowed(&st)) {
        return -2;
    }
    for (size_t i = 1; i < MAX_NODES; i++) {
        if (nodes[i].id && nodes[i].ino == st.st_ino) {
            *result = &nodes[i];
            return 0;
        }
        if (!nodes[i].id && !slot) {
            slot = &nodes[i];
        }
    }
    if (!slot) {
        return -24;
    }
    int fd = openat(parent->fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return errno == EMFILE ? -24 : -2;
    }
    if (fstat(fd, &opened) || opened.st_ino != st.st_ino || !allowed(&opened) || !inside(parent)) {
        close(fd);
        return -2;
    }
    *slot = (Node){ .id = ++serial, .ino = st.st_ino, .fd = fd, .dir = S_ISDIR(st.st_mode) };
    *result = slot;
    return 0;
}

static bool attributes(Node *n, struct fuse_attr *a)
{
    struct stat st;
    if (fstat(n->fd, &st)) {
        return false;
    }
    *a = (struct fuse_attr) {
        .ino = n->ino, .size = st.st_size, .blocks = st.st_blocks,
        .mode = n->dir ? S_IFDIR | 0555 : S_IFREG | 0444,
        .nlink = n->dir ? 2 : 1, .blksize = 4096,
        .atime = st.st_atimespec.tv_sec, .atimensec = st.st_atimespec.tv_nsec,
        .mtime = st.st_mtimespec.tv_sec, .mtimensec = st.st_mtimespec.tv_nsec,
        .ctime = st.st_ctimespec.tv_sec, .ctimensec = st.st_ctimespec.tv_nsec,
    };
    return true;
}

static Listing *listing(Node *n, uint64_t fh)
{
    for (size_t i = 0; i < MAX_DIRS; i++) {
        if (dirs[i].node == n->id && dirs[i].fh == fh) {
            return &dirs[i];
        }
    }
    return NULL;
}

/* Freeze the order for this one open stream. Cookies are entry indices. */
static int snapshot(Node *n, uint64_t *fh)
{
    size_t i = 0;
    while (i < MAX_DIRS && dirs[i].fh) {
        i++;
    }
    if (i == MAX_DIRS || !inside(n)) {
        return i == MAX_DIRS ? -24 : -2;
    }
    int fd = openat(n->fd, ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    DIR *dir = fd < 0 ? NULL : fdopendir(fd);
    if (!dir) {
        if (fd >= 0) {
            close(fd);
        }
        return -5;
    }
    size_t count = 0, cap = 0;
    Entry *items = NULL;
    int error = 0;
    for (;;) {
        errno = 0;
        struct dirent *d = readdir(dir);
        if (!d) {
            error = errno ? -5 : 0;
            break;
        }
        const char *name = d->d_name;
        struct stat st;
        bool dot = !strcmp(name, ".") || !strcmp(name, "..");
        if (!dot && (name[0] == '.' || strlen(name) > 255 ||
                     fstatat(n->fd, name, &st, AT_SYMLINK_NOFOLLOW) || !allowed(&st))) {
            continue;
        }
        if (count == MAX_ENTRIES) {
            error = -75;
            break;
        }
        if (count == cap) {
            cap = cap ? cap * 2 : 32;
            Entry *grown = realloc(items, cap * sizeof(*items));
            if (!grown) {
                error = -12;
                break;
            }
            items = grown;
        }
        Entry *item = &items[count++];
        item->ino = dot ? (!strcmp(name, ".") ? n->ino : 0) : st.st_ino;
        item->type = dot || S_ISDIR(st.st_mode) ? DT_DIR : DT_REG;
        memcpy(item->name, name, strlen(name) + 1);
    }
    closedir(dir);
    if (!error && !inside(n)) {
        error = -2;
    }
    if (error) {
        free(items);
        return error;
    }
    *fh = ++serial;
    dirs[i] = (Listing){ .fh = *fh, .node = n->id, .entries = items, .count = count };
    return 0;
}

static int list_dir(Node *n, const struct fuse_read_in *in)
{
    Listing *s = listing(n, in->fh);
    if (!s || in->offset > s->count) {
        return -22;
    }
    size_t pos = 0;
    for (size_t i = in->offset; i < s->count; i++) {
        Entry *item = &s->entries[i];
        size_t len = strlen(item->name);
        size_t size = FUSE_DIRENT_ALIGN(FUSE_NAME_OFFSET + len);
        if (pos + size > in->size) {
            break;
        }
        struct fuse_dirent *d = (void *)(reply.data + pos);
        memset(d, 0, size);
        d->ino = item->ino;
        d->off = i + 1;
        d->namelen = len;
        d->type = item->type;
        memcpy(d->name, item->name, len);
        pos += size;
    }
    return pos;
}

/* Linux wire errors. Darwin's ENOSYS and Linux's ENOSYS differ. */
static int request(const struct fuse_in_header *h, const void *arg,
                   size_t len)
{
    uint64_t id = h->nodeid;
    if (h->opcode == FUSE_INIT) {
        const struct fuse_init_in *in = arg;
        if (len < 16 || in->major != 7 || in->minor < 31) {
            return -22;
        }
        reset_nodes();
        struct fuse_init_out init = {
            .major = 7, .minor = 31, .max_readahead = in->max_readahead,
            .flags = in->flags & (FUSE_ASYNC_READ | FUSE_BIG_WRITES | FUSE_MAX_PAGES),
            .max_write = 8192, .max_pages = 64, .time_gran = 1,
            .max_background = 16, .congestion_threshold = 12,
        };
        memcpy(reply.data, &init, sizeof(init));
        return sizeof(init);
    }
    if (h->opcode == FUSE_DESTROY) {
        reset_nodes();
        return 0;
    }
    if (h->opcode == FUSE_BATCH_FORGET) {
        const struct fuse_batch_forget_in *in = arg;
        const struct fuse_forget_one *list = (const void *)(in + 1);
        if (len < sizeof(*in) || in->count > (len - sizeof(*in)) / sizeof(*list)) {
            return -22;
        }
        for (size_t i = 0; i < in->count; i++) {
            forget(find_node(list[i].nodeid), list[i].nlookup);
        }
        return 0;
    }
    Node *node = find_node(id);
    if (!node) {
        return -2;
    }
    switch (h->opcode) {
    case FUSE_STATFS: {
        struct statvfs stats;
        if (fstatvfs(nodes[0].fd, &stats)) {
            return -5;
        }
        struct fuse_statfs_out out = { .st = {
            .blocks = stats.f_blocks, .bfree = stats.f_bfree, .bavail = stats.f_bavail,
            .files = stats.f_files, .ffree = stats.f_ffree,
            .bsize = stats.f_bsize, .frsize = stats.f_frsize, .namelen = 255,
        } };
        memcpy(reply.data, &out, sizeof(out));
        return sizeof(out);
    }
    case FUSE_FORGET: {
        const struct fuse_forget_in *in = arg;
        if (len < sizeof(*in)) {
            return -22;
        }
        forget(node, in->nlookup);
        return 0;
    }
    case FUSE_LOOKUP: {
        if (!len || len > 256 || memchr(arg, 0, len) != (const char *)arg + len - 1) {
            return -22;
        }
        Node *child;
        int err = lookup(node, arg, &child);
        if (err) {
            return err;
        }
        struct fuse_entry_out out = { .nodeid = child->id, .generation = 1 };
        if (!attributes(child, &out.attr)) {
            forget(child, 0);
            return -5;
        }
        child->refs++;
        memcpy(reply.data, &out, sizeof(out));
        return sizeof(out);
    }
    case FUSE_GETATTR: {
        struct fuse_attr_out out = {0};
        if (!attributes(node, &out.attr)) {
            return -5;
        }
        memcpy(reply.data, &out, sizeof(out));
        return sizeof(out);
    }
    case FUSE_OPEN:
    case FUSE_OPENDIR: {
        const struct fuse_open_in *in = arg;
        if (len < sizeof(*in) || node->dir != (h->opcode == FUSE_OPENDIR)) {
            return -22;
        }
        if (in->flags & (3 | 01000)) { /* Linux access mode and O_TRUNC */
            return -30;
        }
        struct fuse_open_out out = { .fh = id };
        if (node->dir) {
            int err = snapshot(node, &out.fh);
            if (err) {
                return err;
            }
        }
        node->opens++;
        memcpy(reply.data, &out, sizeof(out));
        return sizeof(out);
    }
    case FUSE_READDIR: {
        const struct fuse_read_in *in = arg;
        if (len < sizeof(*in) || !node->dir || !node->opens || in->size > MAX_READ) {
            return -22;
        }
        return list_dir(node, in);
    }
    case FUSE_RELEASE:
    case FUSE_RELEASEDIR: {
        const struct fuse_release_in *in = arg;
        if (len < sizeof(*in) || !node->opens || node->dir != (h->opcode == FUSE_RELEASEDIR)) {
            return -22;
        }
        if (node->dir) {
            Listing *s = listing(node, in->fh);
            if (!s) {
                return -9;
            }
            free(s->entries);
            *s = (Listing){0};
        } else if (in->fh != id) {
            return -9;
        }
        node->opens--;
        forget(node, 0);
        return 0;
    }
    case FUSE_FLUSH:
    case FUSE_FSYNC:
    case FUSE_FSYNCDIR:
        return 0;
    case FUSE_SETXATTR:
    case FUSE_REMOVEXATTR:
    case FUSE_FALLOCATE:
    case FUSE_COPY_FILE_RANGE:
    case FUSE_WRITE:
    case FUSE_CREATE:
    case FUSE_SETATTR:
    case FUSE_UNLINK:
    case FUSE_RENAME:
    case FUSE_RENAME2:
    case FUSE_MKDIR:
    case FUSE_RMDIR:
    case FUSE_MKNOD:
    case FUSE_LINK:
    case FUSE_SYMLINK:
        return -30;
    default:
        return -38;
    }
}

static bool transfer(bool send, void *buf, size_t len)
{
    uint8_t *p = buf;
    while (len) {
        ssize_t n = send ? write(STDOUT_FILENO, p, len) : read(STDIN_FILENO, p, len);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            return false;
        }
        p += n;
        len -= n;
    }
    return true;
}

/* Only the dispatcher touches nodes and listings. A worker owns an FD
 * and immutable arguments, even if a later RELEASE drops the last ref. */
typedef struct {
    int fd;
    uint64_t token;
    struct fuse_read_in in;
} Job;

static void respond(struct ghfs_reply *buf, uint64_t token, int ret)
{
    buf->h = (struct fuse_out_header){
        .len = sizeof(buf->h) + (ret > 0 ? ret : 0),
        .error = ret < 0 ? ret : 0, .unique = token,
    };
    pthread_mutex_lock(&output);
    if (!transfer(true, buf, buf->h.len)) {
        _exit(1);
    }
    pthread_mutex_unlock(&output);
}

static int perform(Job *job, struct ghfs_reply *buf)
{
    const struct fuse_read_in *in = &job->in;
    size_t done = 0;
    while (done < in->size) {
        ssize_t n = pread(job->fd, buf->data + done, in->size - done,
                          in->offset + done);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0) {
            return -5;
        }
        if (n == 0) {
            break;
        }
        done += n;
    }
    return done;
}

static void run_job(void *opaque)
{
    Job *job = opaque;
    struct ghfs_reply *buf = &buffers[job->token % FS_DEPTH];
    int ret = perform(job, buf);
    close(job->fd);
    respond(buf, job->token, ret);
    free(job);
}

static void submit(const struct ghfs_request *r)
{
    const struct fuse_in_header *h = &r->h;
    size_t len = h->len - sizeof(*h);
    if (h->opcode == FUSE_INIT || h->opcode == FUSE_DESTROY) {
        dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
    }
    if (h->opcode != FUSE_READ) {
        respond(&reply, h->unique, request(h, r->args, len));
        return;
    }
    Node *node = find_node(h->nodeid);
    if (!node) {
        respond(&reply, h->unique, -2);
        return;
    }
    Job job = { .fd = node->fd, .token = h->unique };
    if (len < sizeof(job.in) || node->dir || !node->opens) {
        respond(&reply, h->unique, -22);
        return;
    }
    memcpy(&job.in, r->args, sizeof(job.in));
    if (job.in.size > MAX_READ || job.in.offset > INT64_MAX - job.in.size ||
        job.in.fh != node->id) {
        respond(&reply, h->unique, -22);
        return;
    }
    Job *copy = malloc(sizeof(job));
    if (!copy) {
        respond(&reply, h->unique, -12);
        return;
    }
    *copy = job;
    copy->fd = dup(node->fd);
    if (copy->fd < 0) {
        free(copy);
        respond(&reply, h->unique, -24);
        return;
    }
    dispatch_group_async_f(group, workers[h->unique % FS_DEPTH], copy, run_job);
}

/* Before opening the export, require only the two anonymous pipes and
 * stderr for startup diagnostics. Check one extra slot to catch overflow. */
static bool service_pipes(void)
{
    struct proc_fdinfo fds[4];
    int bytes = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, fds, sizeof(fds));
    if (bytes != 3 * sizeof(*fds)) {
        return false;
    }
    for (unsigned i = 0; i < 3; i++) {
        if (fds[i].proc_fd != STDERR_FILENO &&
            (fds[i].proc_fdtype != PROX_FDTYPE_PIPE ||
             (fds[i].proc_fd != STDIN_FILENO && fds[i].proc_fd != STDOUT_FILENO))) {
            return false;
        }
    }
    return true;
}

int main(int argc, char **argv)
{
    if (argc != 3 || strcmp(argv[1], "--sandbox") || argv[2][0] != '/' ||
        !argv[2][1] || !service_pipes()) {
        return 1;
    }
    signal(SIGPIPE, SIG_IGN);
    struct stat st;
    int fd = open(argv[2], O_RDONLY | O_DIRECTORY | O_NOFOLLOW_ANY | O_CLOEXEC);
    if (fd < 0 || fstat(fd, &st) || st.st_uid != getuid()) {
        return 1;
    }
    if (!sandbox_export(fd)) {
        fprintf(stderr, "guesthouse-fsd: cannot sandbox the shared folder\n");
        return 1;
    }
    if (close(STDERR_FILENO)) {
        return 1;
    }
    nodes[0] = (Node){ .id = FUSE_ROOT_ID, .ino = st.st_ino, .fd = fd, .dir = true };
    device = st.st_dev;
    group = dispatch_group_create();
    for (unsigned i = 0; i < FS_DEPTH; i++) {
        workers[i] = dispatch_queue_create("guesthouse-fsd.io", DISPATCH_QUEUE_SERIAL);
    }
    struct ghfs_request r;
    while (transfer(false, &r.h, sizeof(r.h))) {
        if (r.h.len < sizeof(r.h) || r.h.len > sizeof(r) ||
            !transfer(false, r.args, r.h.len - sizeof(r.h))) {
            return 1;
        }
        submit(&r);
    }
    return 0;
}
