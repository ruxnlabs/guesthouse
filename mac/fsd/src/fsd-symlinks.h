/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Root-confined symlink validation, relative target rewriting, and FUSE_READLINK/SYMLINK helpers. */
#pragma once

#define GHFS_SYMLINK_MAX_DEPTH 40
#define GHFS_SYMLINK_MAX_STACK 128

static const char *rel_from_export(const char *abs_path)
{
    size_t len = strlen(export_path);
    if (strncmp(abs_path, export_path, len) != 0) {
        return NULL;
    }
    if (abs_path[len] == '\0') {
        return abs_path + len;
    }
    if (abs_path[len] == '/') {
        return abs_path + len + 1;
    }
    return NULL;
}

static bool build_relative_target(const char *from_rel,
                                  const char (*to_comps)[MAX_NAME_BYTES + 1],
                                  size_t to_count,
                                  char out[PATH_MAX],
                                  size_t *out_len)
{
    char from_comps[GHFS_SYMLINK_MAX_STACK][MAX_NAME_BYTES + 1];
    size_t from_count = 0;
    const char *p = from_rel;
    while (*p) {
        while (*p == '/') {
            p++;
        }
        if (!*p) {
            break;
        }
        const char *slash = strchr(p, '/');
        size_t clen = slash ? (size_t)(slash - p) : strlen(p);
        if (clen == 0 || clen > MAX_NAME_BYTES || from_count >= GHFS_SYMLINK_MAX_STACK) {
            return false;
        }
        memcpy(from_comps[from_count], p, clen);
        from_comps[from_count][clen] = '\0';
        from_count++;
        if (!slash) {
            break;
        }
        p = slash + 1;
    }

    size_t common = 0;
    while (common < from_count && common < to_count &&
           strcmp(from_comps[common], to_comps[common]) == 0) {
        common++;
    }

    size_t pos = 0;
    for (size_t i = common; i < from_count; i++) {
        size_t need = (pos ? 1 : 0) + 2;
        if (pos + need >= PATH_MAX) {
            return false;
        }
        if (pos) {
            out[pos++] = '/';
        }
        out[pos++] = '.';
        out[pos++] = '.';
    }
    for (size_t i = common; i < to_count; i++) {
        size_t clen = strlen(to_comps[i]);
        size_t need = (pos ? 1 : 0) + clen;
        if (pos + need >= PATH_MAX) {
            return false;
        }
        if (pos) {
            out[pos++] = '/';
        }
        memcpy(out + pos, to_comps[i], clen);
        pos += clen;
    }
    if (pos == 0) {
        out[pos++] = '.';
    }
    out[pos] = '\0';
    if (out_len) {
        *out_len = pos;
    }
    return true;
}

static void close_stack_fds(int dir_fds[GHFS_SYMLINK_MAX_STACK + 1], size_t sp)
{
    for (size_t i = 1; i <= sp; i++) {
        if (dir_fds[i] >= 0) {
            close(dir_fds[i]);
            dir_fds[i] = -1;
        }
    }
}

/* Validate raw_target starting from directory start_rel (relative to export_path)
 * by walking every component with openat(O_NOFOLLOW), canonical fd_current_path checks,
 * loop depth bounding, and visibility enforcement.
 * Returns 0 on success (filling out_target / out_len if non-NULL), -40 on loop, or -2/-13. */
static int validate_symlink_target(const char *start_rel,
                                   const char *raw_target,
                                   bool allow_absolute,
                                   char out_target[PATH_MAX],
                                   size_t *out_len)
{
    size_t raw_len = strlen(raw_target);
    if (raw_len == 0 || raw_len >= PATH_MAX) {
        return -22;
    }

    char stack_comps[GHFS_SYMLINK_MAX_STACK][MAX_NAME_BYTES + 1];
    int dir_fds[GHFS_SYMLINK_MAX_STACK + 1];
    for (size_t i = 0; i <= GHFS_SYMLINK_MAX_STACK; i++) {
        dir_fds[i] = -1;
    }
    dir_fds[0] = nodes[0].fd;
    size_t sp = 0;

    char root_check[PATH_MAX];
    if (!fd_path(nodes[0].fd, root_check) || strcmp(root_check, export_path) != 0) {
        return -2;
    }

    /* Seed the stack with verified open directory descriptors for start_rel. */
    if (start_rel[0] != '\0') {
        const char *p = start_rel;
        while (*p) {
            while (*p == '/') {
                p++;
            }
            if (!*p) {
                break;
            }
            const char *slash = strchr(p, '/');
            size_t clen = slash ? (size_t)(slash - p) : strlen(p);
            if (clen == 0 || clen > MAX_NAME_BYTES || !visible_n(p, clen) ||
                sp >= GHFS_SYMLINK_MAX_STACK) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            char comp[MAX_NAME_BYTES + 1];
            memcpy(comp, p, clen);
            comp[clen] = '\0';
            int cfd = openat(dir_fds[sp], comp, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
            if (cfd < 0) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            struct stat st;
            char verify[PATH_MAX];
            if (fstat(cfd, &st) || !allowed(&st) || !S_ISDIR(st.st_mode) ||
                !fd_current_path(cfd, false, verify)) {
                close(cfd);
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            memcpy(stack_comps[sp], comp, clen + 1);
            sp++;
            dir_fds[sp] = cfd;
            if (!slash) {
                break;
            }
            p = slash + 1;
        }
    }

    char pending[PATH_MAX];
    if (raw_target[0] == '/') {
        if (!allow_absolute) {
            close_stack_fds(dir_fds, sp);
            return -13;
        }
        const char *rel = rel_from_export(raw_target);
        if (!rel || strlen(rel) >= sizeof(pending)) {
            close_stack_fds(dir_fds, sp);
            return -2;
        }
        close_stack_fds(dir_fds, sp);
        sp = 0;
        memcpy(pending, rel, strlen(rel) + 1);
    } else {
        memcpy(pending, raw_target, raw_len + 1);
    }

    unsigned depth = 0;
    bool missing_tail = false;
    bool hit_file = false;
    char *cur = pending;

    while (*cur) {
        while (*cur == '/') {
            cur++;
        }
        if (!*cur) {
            break;
        }
        char *slash = strchr(cur, '/');
        size_t clen = slash ? (size_t)(slash - cur) : strlen(cur);
        const char *rest = slash ? slash + 1 : "";
        while (*rest == '/') {
            rest++;
        }
        bool has_more = (*rest != '\0');

        if (clen == 1 && cur[0] == '.') {
            cur = slash ? slash + 1 : cur + clen;
            continue;
        }
        if (clen == 2 && cur[0] == '.' && cur[1] == '.') {
            if (sp == 0 || missing_tail || hit_file) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            if (dir_fds[sp] >= 0) {
                close(dir_fds[sp]);
                dir_fds[sp] = -1;
            }
            sp--;
            cur = slash ? slash + 1 : cur + clen;
            continue;
        }
        if (hit_file || clen > MAX_NAME_BYTES || !visible_n(cur, clen) ||
            sp >= GHFS_SYMLINK_MAX_STACK) {
            close_stack_fds(dir_fds, sp);
            return -2;
        }

        char comp[MAX_NAME_BYTES + 1];
        memcpy(comp, cur, clen);
        comp[clen] = '\0';

        if (missing_tail) {
            memcpy(stack_comps[sp], comp, clen + 1);
            sp++;
            dir_fds[sp] = -1;
            cur = slash ? slash + 1 : cur + clen;
            continue;
        }

        struct stat cst;
        if (fstatat(dir_fds[sp], comp, &cst, AT_SYMLINK_NOFOLLOW)) {
            if (errno == ENOENT) {
                memcpy(stack_comps[sp], comp, clen + 1);
                sp++;
                dir_fds[sp] = -1;
                missing_tail = true;
                cur = slash ? slash + 1 : cur + clen;
                continue;
            }
            close_stack_fds(dir_fds, sp);
            return -2;
        }

        if (S_ISLNK(cst.st_mode)) {
            if (cst.st_dev != device || cst.st_uid != owner) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            if (++depth > GHFS_SYMLINK_MAX_DEPTH) {
                close_stack_fds(dir_fds, sp);
                return -40;
            }
            char linkbuf[PATH_MAX];
            ssize_t llen = readlinkat(dir_fds[sp], comp, linkbuf, sizeof(linkbuf) - 1);
            if (llen <= 0 || (size_t)llen >= sizeof(linkbuf) || memchr(linkbuf, 0, (size_t)llen)) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            linkbuf[llen] = '\0';

            const char *link_rel = linkbuf;
            if (linkbuf[0] == '/') {
                link_rel = rel_from_export(linkbuf);
                if (!link_rel) {
                    close_stack_fds(dir_fds, sp);
                    return -2;
                }
                close_stack_fds(dir_fds, sp);
                sp = 0;
            }
            char next_pending[PATH_MAX];
            size_t lrel_len = strlen(link_rel);
            size_t rest_len = strlen(rest);
            if (has_more) {
                if (lrel_len + 1 + rest_len >= sizeof(next_pending)) {
                    close_stack_fds(dir_fds, sp);
                    return -36;
                }
                memcpy(next_pending, link_rel, lrel_len);
                next_pending[lrel_len] = '/';
                memcpy(next_pending + lrel_len + 1, rest, rest_len + 1);
            } else {
                if (lrel_len >= sizeof(next_pending)) {
                    close_stack_fds(dir_fds, sp);
                    return -36;
                }
                memcpy(next_pending, link_rel, lrel_len + 1);
            }
            memcpy(pending, next_pending, strlen(next_pending) + 1);
            cur = pending;
            continue;
        }

        if (S_ISDIR(cst.st_mode)) {
            if (!allowed(&cst)) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            int cfd = openat(dir_fds[sp], comp, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
            if (cfd < 0) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            struct stat fst;
            char verify[PATH_MAX];
            if (fstat(cfd, &fst) || fst.st_ino != cst.st_ino || !allowed(&fst) ||
                !S_ISDIR(fst.st_mode) || !fd_current_path(cfd, false, verify)) {
                close(cfd);
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            memcpy(stack_comps[sp], comp, clen + 1);
            sp++;
            dir_fds[sp] = cfd;
            cur = slash ? slash + 1 : cur + clen;
            continue;
        }

        if (S_ISREG(cst.st_mode)) {
            if (has_more || !allowed(&cst)) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            int cfd = openat(dir_fds[sp], comp, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
            if (cfd < 0) {
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            struct stat fst;
            char verify[PATH_MAX];
            if (fstat(cfd, &fst) || fst.st_ino != cst.st_ino || !allowed(&fst) ||
                !S_ISREG(fst.st_mode) || !fd_current_path(cfd, false, verify)) {
                close(cfd);
                close_stack_fds(dir_fds, sp);
                return -2;
            }
            close(cfd);
            memcpy(stack_comps[sp], comp, clen + 1);
            sp++;
            dir_fds[sp] = -1;
            hit_file = true;
            cur = slash ? slash + 1 : cur + clen;
            continue;
        }

        close_stack_fds(dir_fds, sp);
        return -2;
    }

    close_stack_fds(dir_fds, sp);
    if (!fd_path(nodes[0].fd, root_check) || strcmp(root_check, export_path) != 0) {
        return -2;
    }

    if (out_target || out_len) {
        if (raw_target[0] == '/') {
            char tmp_target[PATH_MAX];
            char *dst = out_target ? out_target : tmp_target;
            if (!build_relative_target(start_rel,
                                       (const char (*)[MAX_NAME_BYTES + 1])stack_comps,
                                       sp, dst, out_len)) {
                return -36;
            }
        } else {
            if (out_target) {
                memcpy(out_target, raw_target, raw_len + 1);
            }
            if (out_len) {
                *out_len = raw_len;
            }
        }
    }
    return 0;
}

static int inspect_confined_symlink(int parent_fd,
                                    const char *parent_rel,
                                    const char *name,
                                    struct stat *st_out,
                                    char out_target[PATH_MAX],
                                    size_t *out_len)
{
    struct stat st;
    if (fstatat(parent_fd, name, &st, AT_SYMLINK_NOFOLLOW) ||
        !S_ISLNK(st.st_mode) || st.st_dev != device || st.st_uid != owner) {
        return -2;
    }
    char raw[PATH_MAX];
    ssize_t n = readlinkat(parent_fd, name, raw, sizeof(raw) - 1);
    if (n <= 0 || (size_t)n >= sizeof(raw) || memchr(raw, 0, (size_t)n)) {
        return -2;
    }
    raw[n] = '\0';
    int err = validate_symlink_target(parent_rel, raw, true, out_target, out_len);
    if (err) {
        return err;
    }
    if (st_out) {
        *st_out = st;
    }
    return 0;
}

static int check_symlink_node(Node *node,
                              struct stat *st_out,
                              char out_target[PATH_MAX],
                              size_t *out_len)
{
    if (!node || !node->symlink || node->link_parent_fd < 0 || !node->link_name) {
        return -22;
    }
    struct stat fst;
    if (fstat(node->fd, &fst) || fst.st_ino != node->ino ||
        !S_ISLNK(fst.st_mode) || fst.st_dev != device || fst.st_uid != owner) {
        return -2;
    }
    char parent_path[PATH_MAX];
    struct stat dst;
    if (!fd_current_path(node->link_parent_fd, node->link_parent_root, parent_path) ||
        fstat(node->link_parent_fd, &dst) || dst.st_dev != device ||
        dst.st_uid != owner || !S_ISDIR(dst.st_mode)) {
        return -2;
    }
    const char *parent_rel = rel_from_export(parent_path);
    if (!parent_rel || !visible(node->link_name)) {
        return -2;
    }
    struct stat lst;
    int err = inspect_confined_symlink(node->link_parent_fd, parent_rel, node->link_name,
                                       &lst, out_target, out_len);
    if (err) {
        return err;
    }
    if (lst.st_ino != node->ino) {
        return -2;
    }
    if (st_out) {
        *st_out = lst;
    }
    return 0;
}
