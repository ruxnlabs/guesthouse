/* SPDX-License-Identifier: GPL-2.0-or-later */
/* What the host has mapped, and whose addresses are taken, after an mmap that worked and one that failed. */
#include "../../guest/uvm.c"
#include "../../guest/files.c"

#define AT UVM_FIRST_ADDRESS
#define LEN (1ull << 21)
#define WINDOW_OFFSET 0x5000ull

struct nvf_state nv = { .fops = &nvf_fops };
void (*before_lock)(void);
static struct mm_struct mm;
static struct task_struct task = { .mm = &mm };
struct task_struct *current = &task;

/* ---- the host, which has room for one mapping ---- */

static struct { bool there; u64 off, len, at; } host;
static int files_open, unmaps, unmap_refused, map_refused;
static struct nvfwd_req req;

struct nvfwd_req *slot_req(int i) { return &req; }
int slot_get(void) { return 0; }
void slot_put(int i) { }

void kick(int i)
{
	req.ret = 0;
	switch (req.op) {
	case NVFWD_OP_OPEN:
		req.ret = ++files_open;
		break;
	case NVFWD_OP_CLOSE:
		files_open--;
		break;
	case NVFWD_OP_MMAP:
		assert(!host.there);
		req.ret = map_refused;
		if (map_refused)
			break;
		host.there = true;
		host.off = WINDOW_OFFSET;
		host.len = req.a0;
		host.at = req.a3 ? req.a2 << PAGE_SHIFT : 0;
		req.a3 = host.off;
		req.a2 = NVFWD_MAP_KNOWN | NVFWD_MAP_CACHED;
		break;
	case NVFWD_OP_MUNMAP:
		unmaps++;
		assert(host.there && host.off == req.a0 && host.len == req.a1);
		assert(!req.a2 || host.at == req.a3);
		req.ret = unmap_refused;
		host.there = unmap_refused;
		break;
	default:
		assert(!"a call of another kind");
	}
}

/* ---- the kernel ---- */

static int no_pages, pages_there;

int remap_pfn_range(struct vm_area_struct *vma, unsigned long at, unsigned long pfn, unsigned long len, pgprot_t prot)
{
	assert(at == vma->vm_start && len == vma->vm_end - vma->vm_start && pfn == (nv.win_base + host.off) >> PAGE_SHIFT);
	pages_there = !no_pages;
	return no_pages;
}

/* On an error the kernel calls nothing of the area's any more, and lets go of the file and of the area. */
static int map(struct file *file, struct vm_area_struct *vma)
{
	int rc;

	*vma = (struct vm_area_struct){
		.vm_mm = &mm, .vm_file = file, .vm_start = AT, .vm_end = AT + LEN, .vm_flags = VM_READ | VM_WRITE,
		.vm_pgoff = ((struct nvf_file *)file->private_data)->kind == NVFWD_DEV_UVM ? AT >> PAGE_SHIFT : 0,
	};
	rc = nvf_fops.mmap(file, vma);
	if (!rc)
		assert(vma->vm_ops && host.there && pages_there);
	return rc;
}

static void unmap(struct vm_area_struct *vma)
{
	pages_there = 0;
	vma->vm_ops->close(vma);
}

unsigned long vm_mmap(void *file, unsigned long at, unsigned long len, int prot, int flags, unsigned long off) { return at; }
struct file *fget(int fd) { return NULL; }
void fput(struct file *file) { }

/* ---- the rest of the module ---- */

struct call *call_new(u32 fdid, u32 cmd) { return NULL; }
void call_free(struct call *c) { }
int place(struct call *c, u64 user, u32 len, u32 *off) { return -EFAULT; }
int fix_fd(struct call *c, u32 at) { return 0; }
long rm_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg) { return 0; }
long show_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg) { return 0; }
void show_file_closed(struct nvf_file *nf) { }
void pins_check(void) { }

static struct file open_file(int kind)
{
	struct file file = { .f_op = &nvf_fops };

	mm.mm_users.counter = 1;
	assert(!nvf_open_kind(&file, kind));
	return file;
}

static void nothing_left(void)
{
	assert(!host.there && !files_open && list_empty(&refused_maps) && list_empty(&uvm_spaces));
	for (int i = 0; i < UVM_MAX_PROCESSES; i++)
		assert(!uvm_processes[i].maps && !uvm_processes[i].files);
}

static void a_mapping_is_the_hosts_for_as_long_as_the_programs(int kind)
{
	struct file file = open_file(kind);
	struct vm_area_struct vma, copy;

	unmaps = 0;
	assert(!map(&file, &vma));
	assert(uvm_processes[0].maps == (kind == NVFWD_DEV_UVM));
	copy = vma;
	copy.vm_ops->open(&copy);
	unmap(&vma);
	assert(host.there && !unmaps);
	unmap(&copy);
	assert(unmaps == 1);
	nvf_fops.release(NULL, &file);
	nothing_left();
}

static void a_mapping_that_gets_no_pages_is_gone_on_the_host_too(int kind)
{
	struct file file = open_file(kind);
	struct vm_area_struct vma;

	unmaps = 0;
	no_pages = -ENOMEM;
	for (int i = 0; i < 3; i++) {
		assert(map(&file, &vma) == -ENOMEM);
		assert(!host.there && unmaps == i + 1 && !uvm_processes[0].maps);
		assert(!vma.vm_ops && !vma.vm_private_data); /* nothing that a close could free again */
	}
	no_pages = 0;
	assert(!map(&file, &vma)); /* the same addresses again */
	unmap(&vma);
	assert(unmaps == 4);
	nvf_fops.release(NULL, &file);
	nothing_left();
}

static void addresses_the_host_keeps_after_a_failed_mapping_stay_taken(void)
{
	struct file file = open_file(NVFWD_DEV_UVM);
	struct vm_area_struct vma;

	unmaps = 0;
	no_pages = -ENOMEM;
	unmap_refused = -EIO;
	assert(map(&file, &vma) == -ENOMEM);
	assert(host.there && uvm_processes[0].maps == 1);
	no_pages = unmap_refused = 0;
	nvf_fops.release(NULL, &file); /* asks once more */
	assert(unmaps == 2);
	nothing_left();
}

static void a_mapping_the_host_refuses_takes_nothing(int kind)
{
	struct file file = open_file(kind);
	struct vm_area_struct vma;

	unmaps = 0;
	map_refused = -ENOMEM;
	assert(map(&file, &vma) == -ENOMEM);
	assert(!unmaps && !vma.vm_ops);
	map_refused = 0;
	nvf_fops.release(NULL, &file);
	nothing_left();
}

int main(void)
{
	static const int kinds[] = { NVFWD_DEV_CTL, NVFWD_DEV_GPU, NVFWD_DEV_UVM };

	for (size_t i = 0; i < ARRAY_SIZE(kinds); i++) {
		a_mapping_is_the_hosts_for_as_long_as_the_programs(kinds[i]);
		a_mapping_that_gets_no_pages_is_gone_on_the_host_too(kinds[i]);
		a_mapping_the_host_refuses_takes_nothing(kinds[i]);
	}
	addresses_the_host_keeps_after_a_failed_mapping_stay_taken();
	puts("mmap: all right");
	return 0;
}
