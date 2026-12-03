// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * ghkms's buffers. A D3D12 buffer is dxgkrnl's file for a shared resource and nothing else: the
 * pixels stay on the host's GPU, and this driver only keeps the file alive and hands it back.
 * Dumb buffers are ordinary shmem objects, wrapped so that each buffer has an id too.
 */
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_gem.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_prime.h>
#include <linux/dcache.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/magic.h>
#include <linux/slab.h>

#include "ghkms.h"

static struct ghkms_d3d12 *to_d3d12(struct drm_gem_object *object)
{
	return container_of(object, struct ghkms_d3d12, base);
}

static void ghkms_d3d12_free(struct drm_gem_object *object)
{
	struct ghkms_d3d12 *buffer = to_d3d12(object);

	fput(buffer->resource);
	drm_gem_object_release(object);
	kfree(buffer);
}

/* The CPU has no view of a D3D12 resource. */
static int ghkms_d3d12_mmap(struct drm_gem_object *object, struct vm_area_struct *vma)
{
	return -EINVAL;
}

/*
 * With no get_sg_table, another device can't attach the dma-buf this exports; it only travels
 * between processes and comes back here, where drm_gem_prime_import finds this same object.
 */
const struct drm_gem_object_funcs ghkms_d3d12_funcs = {
	.free = ghkms_d3d12_free,
	.mmap = ghkms_d3d12_mmap,
};

struct drm_gem_object *ghkms_create_object(struct drm_device *drm, size_t size)
{
	struct ghkms_memory *memory = kzalloc(sizeof(*memory), GFP_KERNEL);

	if (!memory)
		return ERR_PTR(-ENOMEM);
	memory->id = atomic64_inc_return(&to_ghkms(drm)->next_id);
	return &memory->shmem.base;
}

u64 ghkms_buffer_id(struct drm_gem_object *object)
{
	if (object->funcs == &ghkms_d3d12_funcs)
		return to_d3d12(object)->id;
	return container_of(to_drm_gem_shmem_obj(object), struct ghkms_memory, shmem)->id;
}

u32 ghkms_buffer_kind(struct drm_gem_object *object)
{
	return object->funcs == &ghkms_d3d12_funcs ? GHKMS_BUFFER_D3D12 : GHKMS_BUFFER_MEMORY;
}

/* dxgkrnl makes these with anon_inode_getfile("dxgresource", ...); nothing else is taken. */
static bool is_dxg_resource(struct file *file)
{
	struct inode *inode = file_inode(file);

	return inode->i_sb->s_magic == ANON_INODE_FS_MAGIC &&
	       !strcmp(file->f_path.dentry->d_name.name, "dxgresource");
}

int ghkms_import_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_import *args = data;
	struct ghkms_d3d12 *buffer;
	struct file *resource;
	u64 size;
	int ret;

	if (!args->width || !args->height || args->width > GHKMS_MAX_SIZE ||
	    args->height > GHKMS_MAX_SIZE || args->pitch < args->width ||
	    args->modifier != GHKMS_FORMAT_MOD_D3D12)
		return -EINVAL;
	size = PAGE_ALIGN((u64)args->pitch * args->height);
	if (size > SZ_1G)
		return -EINVAL;

	resource = fget(args->fd);
	if (!resource)
		return -EBADF;
	if (!is_dxg_resource(resource)) {
		fput(resource);
		return -EINVAL;
	}

	buffer = kzalloc(sizeof(*buffer), GFP_KERNEL);
	if (!buffer) {
		fput(resource);
		return -ENOMEM;
	}
	buffer->base.funcs = &ghkms_d3d12_funcs;
	drm_gem_private_object_init(drm, &buffer->base, size);
	buffer->resource = resource;
	buffer->id = atomic64_inc_return(&to_ghkms(drm)->next_id);
	buffer->width = args->width;
	buffer->height = args->height;
	buffer->format = args->format;
	buffer->pitch = args->pitch;
	buffer->modifier = args->modifier;

	ret = drm_gem_handle_create(file, &buffer->base, &args->handle);
	drm_gem_object_put(&buffer->base);
	return ret;
}

int ghkms_export_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_export *args = data;
	struct drm_gem_object *object;
	int fd;

	object = drm_gem_object_lookup(file, args->handle);
	if (!object)
		return -ENOENT;
	if (object->funcs != &ghkms_d3d12_funcs) {
		drm_gem_object_put(object);
		return -EINVAL;
	}
	fd = get_unused_fd_flags(O_CLOEXEC);
	if (fd >= 0) {
		fd_install(fd, get_file(to_d3d12(object)->resource));
		args->fd = fd;
	}
	drm_gem_object_put(object);
	return fd < 0 ? fd : 0;
}
