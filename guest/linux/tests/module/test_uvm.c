/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Who gets which of UVM's addresses, and when the host is asked to let go of a mapping. */
#include "../../guest/uvm.c"

#define GIB (1ull << 30)
#define FIRST UVM_FIRST_ADDRESS
#define MAPS 64

struct nvf_state nv;
static const struct file_operations ours;
static struct task_struct task;
void (*before_lock)(void);
struct task_struct *current = &task;
static struct file *fds[8];

/* ---- the host: one address space, as QEMU's and the VMM's is ---- */

static struct { u64 at, len; } host[MAPS];
static int host_refuses, asked;

static int host_map(u64 at, u64 len)
{
	int i, room = -1;

	for (i = 0; i < MAPS; i++) {
		if (!host[i].len)
			room = i;
		else if (at < host[i].at + host[i].len && host[i].at < at + len)
			return -EEXIST;
	}
	assert(room >= 0);
	host[room].at = at;
	host[room].len = len;
	return 0;
}

static bool host_has(u64 at)
{
	for (int i = 0; i < MAPS; i++)
		if (host[i].len && host[i].at == at)
			return true;
	return false;
}

int map_unmap(struct nvf_map *m)
{
	asked++;
	if (host_refuses) {
		host_refuses--;
		return -EIO;
	}
	for (int i = 0; i < MAPS; i++)
		if (host[i].len == m->len && host[i].at == m->addr) {
			host[i].len = 0;
			return 0;
		}
	return -EINVAL;
}

/* ---- the kernel ---- */

unsigned long vm_mmap(void *file, unsigned long at, unsigned long len, int prot, int flags, unsigned long off)
{
	assert(at == FIRST);
	current->mm->held = at + len;
	return at;
}

struct file *fget(int fd)
{
	if (fd >= 0 && fd < 8 && fds[fd])
		fds[fd]->refs++;
	return fd >= 0 && fd < 8 ? fds[fd] : NULL;
}

void fput(struct file *file)
{
	if (--file->refs)
		return;
	uvm_file_closed(file->private_data);
	free(file->private_data);
	free(file);
}

/* A call is only what uvm_ioctl() does with it before the kick. */
static u8 call_data[64];
static struct nvfwd_req call_req;
static struct call the_call = { .req = &call_req, .data = call_data };
struct call *call_new(u32 fdid, u32 cmd) { return &the_call; }
void call_free(struct call *c) { }
int place(struct call *c, u64 user, u32 len, u32 *off)
{
	memcpy(c->data, (void *)(uintptr_t)user, len);
	return 0;
}
int fix_fd(struct call *c, u32 at) { return 0; }
void kick(int slot) { }

/* ---- programs ---- */

static struct mm_struct *start(void)
{
	struct mm_struct *mm = calloc(1, sizeof(*mm));

	mm->mm_users.counter = 1;
	mm->mm_count.counter = 1;
	current->mm = mm;
	return mm;
}

static struct file *open_file(int kind)
{
	struct file *file = calloc(1, sizeof(*file));
	struct nvf_file *nf = calloc(1, sizeof(*nf));

	nf->kind = kind;
	file->f_op = nv.fops = &ours;
	file->private_data = nf;
	file->refs = 1;
	if (kind == NVFWD_DEV_UVM && uvm_file_opened(nf)) {
		fput(file);
		return NULL;
	}
	return file;
}

static int place_of(struct file *uvm) { return ((struct nvf_file *)uvm->private_data)->uvm_process; }

static void uvm_call(struct file *uvm, u32 cmd, struct file *client)
{
	u8 arg[64] = { 0 };
	s32 fd = client ? 5 : -1;

	fds[5] = client;
	if (cmd != UVM_INITIALIZE)
		memcpy(arg + 16, &fd, 4);
	assert(uvm_ioctl(uvm->private_data, cmd, (uintptr_t)arg) == 0);
	fds[5] = NULL;
}

/* A program that uses UVM: its file set up, and a channel of the client's registered with it. */
static struct file *with_channel(struct file *uvm, struct file *client)
{
	uvm_call(uvm, UVM_INITIALIZE, NULL);
	uvm_call(uvm, 25, client);
	uvm_call(uvm, 27, client);
	return uvm;
}

static struct vm_area_struct map(struct file *uvm, u64 at, u64 len, int want)
{
	struct vm_area_struct vma = { .vm_mm = current->mm, .vm_file = uvm, .vm_start = at, .vm_end = at + len };
	struct nvf_map *m;
	int rc;

	uvm_addresses_take(at, len);
	rc = host_map(at, len);
	assert(rc == want);
	if (rc) {
		uvm_addresses_give(at, len);
		return vma;
	}
	m = calloc(1, sizeof(*m));
	m->addr = at;
	m->len = len;
	m->uvm = 1;
	vma.vm_private_data = m;
	uvm->refs++;
	return vma;
}

static void unmap(struct vm_area_struct *vma)
{
	uvm_map_closed(vma, vma->vm_private_data);
	fput(vma->vm_file);
}

static void end(struct mm_struct *mm, struct vm_area_struct *vma)
{
	current->mm = NULL;
	mm->mm_users.counter = 0;
	if (vma)
		unmap(vma);
	mm->mm_count.counter--;
}

static void nothing_left(void)
{
	for (int i = 0; i < MAPS; i++)
		assert(!host[i].len);
	for (int i = 0; i < UVM_MAX_PROCESSES; i++)
		assert(!uvm_processes[i].mm && !uvm_processes[i].files && !uvm_processes[i].maps);
	assert(list_empty(&uvm_spaces) && list_empty(&refused_maps));
}

static void a_program_that_ends_keeps_its_memory_until_its_client_is_gone(void)
{
	struct mm_struct *mm = start();
	struct file *ctl = open_file(NVFWD_DEV_CTL), *other = open_file(NVFWD_DEV_CTL);
	struct file *uvm = with_channel(open_file(NVFWD_DEV_UVM), ctl);
	struct vm_area_struct vma = map(uvm, FIRST, GIB, 0);

	end(mm, &vma);
	fput(uvm);
	fput(other);
	assert(host_has(FIRST));
	fput(ctl);
	assert(!host_has(FIRST));
	assert(mm->mm_count.counter == 0);
	free(mm);
	nothing_left();
}

static void a_program_that_goes_on_unmaps_at_once(void)
{
	struct mm_struct *mm = start();
	struct file *ctl = open_file(NVFWD_DEV_CTL), *uvm = with_channel(open_file(NVFWD_DEV_UVM), ctl);
	struct vm_area_struct vma = map(uvm, FIRST, GIB, 0);

	unmap(&vma);
	assert(!host_has(FIRST));
	vma = map(uvm, FIRST, GIB, 0);
	end(mm, &vma);
	fput(ctl);
	fput(uvm);
	free(mm);
	nothing_left();
}

/* A child, or a program started over it, that was left the control file. */
static void nobody_gets_the_addresses_of_memory_a_left_over_file_holds(void)
{
	struct mm_struct *old = start(), *mm;
	struct file *ctl = open_file(NVFWD_DEV_CTL), *uvm = with_channel(open_file(NVFWD_DEV_UVM), ctl), *next;
	struct vm_area_struct vma = map(uvm, FIRST, GIB, 0);

	ctl->refs++;
	end(old, &vma);
	fput(uvm);
	fput(ctl);
	free(old);
	for (int i = 0; i < 3; i++) {
		struct file *client;

		mm = start();
		client = open_file(NVFWD_DEV_CTL);
		next = with_channel(open_file(NVFWD_DEV_UVM), client);
		assert(place_of(next) == 1 && mm->held == FIRST + UVM_ADDRESSES_EACH);
		vma = map(next, mm->held, GIB, 0);
		end(mm, &vma);
		fput(next);
		fput(client);
		free(mm);
		assert(host_has(FIRST) && !host_has(FIRST + UVM_ADDRESSES_EACH));
	}
	fput(ctl);
	assert(!host_has(FIRST));
	mm = start();
	next = open_file(NVFWD_DEV_UVM);
	assert(place_of(next) == 0);
	end(mm, NULL);
	fput(next);
	free(mm);
	nothing_left();
}

static void a_file_that_was_passed_on_belongs_to_the_program_that_sets_it_up(void)
{
	struct mm_struct *a = start(), *b;
	struct file *uvm = open_file(NVFWD_DEV_UVM), *second = open_file(NVFWD_DEV_UVM), *ctl;
	struct vm_area_struct vma;

	assert(place_of(uvm) == 0 && place_of(second) == 0);
	b = start();
	ctl = open_file(NVFWD_DEV_CTL);
	with_channel(uvm, ctl);
	assert(place_of(uvm) == 1 && b->held == FIRST + UVM_ADDRESSES_EACH);
	vma = map(uvm, b->held, GIB, 0);
	end(b, &vma);
	fput(uvm);
	assert(host_has(FIRST + UVM_ADDRESSES_EACH));
	fput(ctl);
	assert(!host_has(FIRST + UVM_ADDRESSES_EACH));
	current->mm = a;
	end(a, NULL);
	fput(second);
	free(a);
	free(b);
	nothing_left();
}

static struct file *set_up_twice;
static void other_thread_sets_it_up(void) { uvm_process_join(set_up_twice->private_data); }

static void two_threads_that_set_up_a_passed_on_file_count_it_once(void)
{
	struct mm_struct *a = start(), *b;
	struct file *uvm = open_file(NVFWD_DEV_UVM);

	b = start();
	set_up_twice = uvm;
	before_lock = other_thread_sets_it_up;
	uvm_process_join(uvm->private_data);
	assert(place_of(uvm) == 1 && uvm_processes[1].files == 1 && !uvm_processes[0].files);
	end(b, NULL);
	fput(uvm);
	current->mm = a;
	end(a, NULL);
	assert(!a->mm_count.counter && !b->mm_count.counter);
	free(a);
	free(b);
	nothing_left();
}

static void files_that_closed_with_nothing_mapped_are_forgotten_while_their_client_goes_on(void)
{
	struct mm_struct *mm = start();
	struct file *ctl = open_file(NVFWD_DEV_CTL);

	for (int i = 0; i < 20; i++)
		fput(with_channel(open_file(NVFWD_DEV_UVM), ctl));
	assert(list_empty(&uvm_spaces));
	fput(ctl);
	end(mm, NULL);
	free(mm);
	nothing_left();
}

static void a_processs_address_is_its_own_while_its_place_is(void)
{
	struct mm_struct *mm = start();
	struct file *uvm = open_file(NVFWD_DEV_UVM);

	uvm->refs++;
	end(mm, NULL);
	fput(uvm);
	assert(mm->mm_count.counter == 1);
	fput(uvm);
	assert(mm->mm_count.counter == 0);
	free(mm);
	nothing_left();
}

static void what_the_host_did_not_unmap_stays_taken_and_is_asked_for_again(void)
{
	struct mm_struct *mm = start(), *next;
	struct file *uvm = open_file(NVFWD_DEV_UVM), *file;
	struct vm_area_struct vma = map(uvm, FIRST, GIB, 0);

	host_refuses = 1;
	unmap(&vma);
	assert(host_has(FIRST));
	next = start();
	file = open_file(NVFWD_DEV_UVM);
	assert(place_of(file) == 1);
	host_refuses = 100;
	fput(file);
	fput(uvm);
	assert(host_has(FIRST));
	host_refuses = asked = 0;
	file = open_file(NVFWD_DEV_CTL);
	fput(file);
	assert(!asked); /* a host that keeps refusing isn't asked for ever */
	file = open_file(NVFWD_DEV_UVM);
	assert(place_of(file) == 1);
	fput(file);
	free(mm);
	free(next);
	free(list_entry(refused_maps.next, struct nvf_map, kept));
	INIT_LIST_HEAD(&refused_maps);
	uvm_addresses_give(FIRST, GIB);
	memset(host, 0, sizeof(host));
	nothing_left();
}

static void with_every_place_taken_a_file_does_not_open(void)
{
	struct mm_struct *mm[UVM_MAX_PROCESSES], *more;
	struct file *uvm[UVM_MAX_PROCESSES];
	int i;

	for (i = 0; i < UVM_MAX_PROCESSES; i++) {
		mm[i] = start();
		uvm[i] = open_file(NVFWD_DEV_UVM);
		assert(place_of(uvm[i]) == i);
	}
	more = start();
	assert(!open_file(NVFWD_DEV_UVM));
	free(more);
	for (i = 0; i < UVM_MAX_PROCESSES; i++) {
		end(mm[i], NULL);
		fput(uvm[i]);
		free(mm[i]);
	}
	nothing_left();
}

int main(void)
{
	a_program_that_ends_keeps_its_memory_until_its_client_is_gone();
	a_program_that_goes_on_unmaps_at_once();
	nobody_gets_the_addresses_of_memory_a_left_over_file_holds();
	a_file_that_was_passed_on_belongs_to_the_program_that_sets_it_up();
	two_threads_that_set_up_a_passed_on_file_count_it_once();
	files_that_closed_with_nothing_mapped_are_forgotten_while_their_client_goes_on();
	a_processs_address_is_its_own_while_its_place_is();
	what_the_host_did_not_unmap_stays_taken_and_is_asked_for_again();
	with_every_place_taken_a_file_does_not_open();
	puts("uvm: all right");
	return 0;
}
