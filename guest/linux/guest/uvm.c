// SPDX-License-Identifier: GPL-2.0-or-later
/* UVM calls, and keeping each process's UVM addresses apart in QEMU's one address space. */
#include <linux/file.h>
#include <linux/list.h>
#include <linux/mman.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <uapi/asm-generic/mman-common.h>
#include "nvfwd_guest.h"

#define UVM_INITIALIZE 0x30000001

struct uvm_call {
	u32 cmd, size;
	int fd_off;
};
static const struct uvm_call uvm_calls[] = {
#include "uvm_tables.h"
	{ 0x30000002, 0, -1 }, /* UVM_DEINITIALIZE */
};

static int uvm_client_add(struct uvm_space *space, int fd);

long uvm_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg)
{
	const struct uvm_call *u = NULL;
	struct call *c;
	u32 base;
	size_t i;
	long rc;
	int j;

	for (i = 0; i < ARRAY_SIZE(uvm_calls); i++)
		if (uvm_calls[i].cmd == cmd)
			u = &uvm_calls[i];
	if (!u) {
		pr_warn("nvfwd: unknown uvm call %x\n", cmd);
		return -ENOTTY;
	}
	/* The program that sets a file up is the one that will look for addresses, and it may have been given the file. */
	if (cmd == UVM_INITIALIZE) {
		rc = uvm_process_join(nf);
		if (rc)
			return rc;
	}
	c = call_new(nf->fdid, cmd);
	if (!c)
		return -ENOMEM;
	rc = u->size ? place(c, arg, u->size, &base) : 0;
	if (!rc && u->fd_off >= 0) {
		s32 fd;

		memcpy(&fd, c->data + u->fd_off, sizeof(fd));
		rc = uvm_client_add(nf->space, fd);
		if (!rc)
			rc = fix_fd(c, u->fd_off);
	}
	if (rc)
		goto out;
	c->req->len = c->next;
	kick(c->slot);
	rc = c->req->ret;
	if (rc < 0)
		goto out;
	for (j = c->nsaved - 1; j >= 0; j--)
		memcpy(c->data + c->saved[j].at, &c->saved[j].value, c->saved[j].size);
	if (u->size && copy_to_user((void __user *)arg, c->data, u->size))
		rc = -EFAULT;
out:
	call_free(c);
	return rc;
}

/*
 * UVM needs a mapping's address on the host to equal its address here, and every process here shares QEMU's one address
 * space there, so no two can use the same address. CUDA always starts from the same one, but goes elsewhere when it is
 * taken. So each process after the first has the addresses below its own place held, before CUDA looks.
 *
 * A place is free again once its process has closed its UVM files and nothing is mapped on the host at the place's
 * addresses, whichever process mapped it: see uvm_map_closed().
 */
#define UVM_FIRST_ADDRESS 0x200000000ull
#define UVM_ADDRESSES_EACH (64ull << 30)
#define UVM_MAX_PROCESSES 16
#define UVM_UNMAP_TRIES 3

static struct uvm_process {
	struct mm_struct *mm; /* grabbed, so that no other process's can have the same address */
	int files;
	int maps;
} uvm_processes[UVM_MAX_PROCESSES];

/* A file of UVM's, and what is left of it on the host after it has closed. */
struct uvm_space {
	struct list_head all;
	bool open;
	struct list_head clients; /* the control files whose clients have work that uses this memory */
	struct list_head kept; /* mappings whose program has ended */
};

struct uvm_client {
	struct list_head of_space;
	const struct nvf_file *file;
};

static LIST_HEAD(uvm_spaces);
static LIST_HEAD(refused_maps); /* that the host didn't unmap */
static DEFINE_MUTEX(uvm_lock); /* taken with a process's mmap_lock held, so never the other way round */

static void uvm_process_leave(int place)
{
	struct uvm_process *p = &uvm_processes[place];

	if (--p->files)
		return;
	mmdrop(p->mm);
	p->mm = NULL;
}

/* Gives the file the place of the process that calls, and no longer the one it had. */
int uvm_process_join(struct nvf_file *nf)
{
	int place, free_place = -1, had;
	unsigned long held;

	mutex_lock(&uvm_lock);
	had = nf->uvm_process; /* two threads can set the same file up */
	for (place = 0; place < UVM_MAX_PROCESSES; place++) {
		struct uvm_process *p = &uvm_processes[place];

		if (p->mm == current->mm) {
			if (place != had) {
				p->files++;
				goto joined;
			}
			goto out;
		}
		if (free_place < 0 && !p->mm && !p->maps)
			free_place = place;
	}
	if (free_place < 0) {
		mutex_unlock(&uvm_lock);
		return -EBUSY;
	}
	place = free_place;
	mmgrab(current->mm);
	uvm_processes[place].mm = current->mm;
	uvm_processes[place].files = 1;
joined:
	nf->uvm_process = place;
	if (had >= 0)
		uvm_process_leave(had);
out:
	mutex_unlock(&uvm_lock);
	if (place != free_place || !place)
		return 0;
	held = vm_mmap(NULL, UVM_FIRST_ADDRESS, place * UVM_ADDRESSES_EACH, PROT_NONE,
		       MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE, 0);
	/* Something of the program's is there already. CUDA then looks elsewhere by itself. */
	if (IS_ERR_VALUE(held))
		pr_info("nvfwd: addresses below place %d not held\n", place);
	return 0;
}

static void uvm_addresses_count(u64 at, u64 len, int add)
{
	int place;

	for (place = 0; place < UVM_MAX_PROCESSES; place++) {
		u64 start = UVM_FIRST_ADDRESS + place * UVM_ADDRESSES_EACH;

		if (at < start + UVM_ADDRESSES_EACH && start < at + len)
			uvm_processes[place].maps += add;
	}
}

/* Before the host is asked to map there, and undone if it doesn't. */
void uvm_addresses_take(u64 at, u64 len)
{
	mutex_lock(&uvm_lock);
	uvm_addresses_count(at, len, 1);
	mutex_unlock(&uvm_lock);
}

void uvm_addresses_give(u64 at, u64 len)
{
	mutex_lock(&uvm_lock);
	uvm_addresses_count(at, len, -1);
	mutex_unlock(&uvm_lock);
}

/* The host may still have a mapping it refused to unmap, so its addresses stay taken and it is asked again. */
static void uvm_unmap(struct nvf_map *m)
{
	int rc = map_unmap(m);

	mutex_lock(&uvm_lock);
	if (!rc) {
		uvm_addresses_count(m->addr, m->len, -1);
	} else {
		pr_warn_ratelimited("nvfwd: the host kept a mapping at %llx: %d\n", m->addr, rc);
		m->tries++;
		list_add_tail(&m->kept, &refused_maps);
	}
	mutex_unlock(&uvm_lock);
	if (!rc)
		kfree(m);
}

/*
 * A program that ends has its memory unmapped first and its files closed after that. The host's UVM knows
 * a program that is ending and stops its channels before it lets go of its memory, but on the host this
 * program is only a part of another process. So the card would go on with the program's work, run into
 * memory that is gone, and log a fault. The memory stays mapped on the host until the clients whose
 * channels use it are gone, which is when their control files close. Another process may have been left
 * one of those, so that can be long after, and the addresses are nobody else's until then.
 */
void uvm_map_closed(struct vm_area_struct *vma, struct nvf_map *m)
{
	struct uvm_space *space = ((struct nvf_file *)vma->vm_file->private_data)->space;
	bool ending = !atomic_read(&vma->vm_mm->mm_users);
	bool keep;

	mutex_lock(&uvm_lock);
	keep = ending && !list_empty(&space->clients);
	if (keep)
		list_add_tail(&m->kept, &space->kept);
	mutex_unlock(&uvm_lock);
	if (!keep)
		uvm_unmap(m);
}

/* Before the call that names the file, as after it the client's work may use the memory at once. */
static int uvm_client_add(struct uvm_space *space, int fd)
{
	struct file *file = fd >= 0 ? fget(fd) : NULL;
	struct uvm_client *client, *known;
	const struct nvf_file *nf;

	if (!file)
		return 0;
	nf = file->private_data;
	client = file->f_op == nv.fops && nf->kind == NVFWD_DEV_CTL ? kmalloc(sizeof(*client), GFP_KERNEL) : NULL;
	if (!client) {
		int rc = file->f_op == nv.fops && nf->kind == NVFWD_DEV_CTL ? -ENOMEM : 0;

		fput(file);
		return rc;
	}
	client->file = nf;
	mutex_lock(&uvm_lock);
	list_for_each_entry(known, &space->clients, of_space)
		if (known->file == nf) {
			kfree(client);
			client = NULL;
			break;
		}
	if (client)
		list_add(&client->of_space, &space->clients);
	mutex_unlock(&uvm_lock);
	fput(file); /* not before: a file that closes takes itself off the lists */
	return 0;
}

int uvm_file_opened(struct nvf_file *nf)
{
	struct uvm_space *space = kmalloc(sizeof(*space), GFP_KERNEL);

	nf->uvm_process = -1;
	if (!space)
		return -ENOMEM;
	space->open = true;
	INIT_LIST_HEAD(&space->clients);
	INIT_LIST_HEAD(&space->kept);
	nf->space = space;
	mutex_lock(&uvm_lock);
	list_add(&space->all, &uvm_spaces);
	mutex_unlock(&uvm_lock);
	return uvm_process_join(nf);
}

/* After the close on the host, of a file of any kind. */
void uvm_file_closed(struct nvf_file *nf)
{
	struct uvm_space *space, *next_space;
	struct uvm_client *client, *next_client;
	struct nvf_map *m, *next;
	LIST_HEAD(gone);

	mutex_lock(&uvm_lock);
	if (nf->space) {
		nf->space->open = false;
		if (nf->uvm_process >= 0)
			uvm_process_leave(nf->uvm_process);
	}
	list_for_each_entry_safe(space, next_space, &uvm_spaces, all) {
		/* Nothing more can be mapped by a file that has closed. */
		bool over = !space->open && list_empty(&space->kept);

		list_for_each_entry_safe(client, next_client, &space->clients, of_space)
			if (over || client->file == nf) {
				list_del(&client->of_space);
				kfree(client);
			}
		if (!list_empty(&space->clients))
			continue;
		list_splice_tail_init(&space->kept, &gone);
		if (!space->open) {
			list_del(&space->all);
			kfree(space);
		}
	}
	list_for_each_entry_safe(m, next, &refused_maps, kept)
		if (m->tries < UVM_UNMAP_TRIES)
			list_move_tail(&m->kept, &gone);
	mutex_unlock(&uvm_lock);
	list_for_each_entry_safe(m, next, &gone, kept)
		uvm_unmap(m);
}
