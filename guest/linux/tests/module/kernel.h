/* SPDX-License-Identifier: GPL-2.0-or-later */
/* As much of the kernel as uvm.c and files.c use, for one thread and what a second one does before a lock. */
#ifndef KERNEL_H
#define KERNEL_H
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef unsigned int irqreturn_t, __poll_t;
typedef struct { unsigned long pgprot; } pgprot_t;
typedef u64 resource_size_t;
typedef struct { int counter; } atomic_t, refcount_t, spinlock_t, wait_queue_head_t;
enum hrtimer_restart { HRTIMER_NORESTART };
enum hrtimer_mode { HRTIMER_MODE_REL };
struct hrtimer { int unused; };
struct semaphore { int unused; };
struct page;
struct class;
struct device;
#define __iomem
#define __user
#define __force
#define THIS_MODULE NULL
#define module_param(...)
#define GFP_KERNEL 0
#define PAGE_SHIFT 12
#define O_NONBLOCK 04000
#define POLLIN 1
#define POLLPRI 2
#define POLLOUT 4
#define IRQ_HANDLED 1
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define atomic_read(a) ((a)->counter)
#define atomic_read_acquire atomic_read
#define atomic_inc(a) ((void)(a)->counter++)
#define refcount_set(r, n) ((void)((r)->counter = (n)))
#define refcount_inc atomic_inc
#define refcount_dec_and_test(r) (!--(r)->counter)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((void)((x) = (v)))
#define smp_rmb() ((void)0)
#define smp_wmb() ((void)0)
#define __ffs64 __builtin_ctzll
#define xchg(p, v) ({ typeof(*(p)) was = *(p); *(p) = (v); was; })
#define init_waitqueue_head(q) ((void)(q))
#define wake_up_all(q) ((void)(q))
#define poll_wait(file, q, table) ((void)(file), (void)(q), (void)(table))
#define ns_to_ktime(ns) (ns)
#define hrtimer_start(t, after, mode) ((void)(t), (void)(after))
#define kmalloc(n, f) malloc(n)
#define kzalloc(n, f) calloc(1, n)
#define kfree free
#define pr_info(...) ((void)0)
#define pr_info_ratelimited pr_info
#define pr_warn(...) ((void)0)
#define pr_warn_ratelimited(...) ((void)0)
#define u64_to_user_ptr(x) ((void *)(uintptr_t)(x))
#define copy_from_user(to, from, n) (memcpy(to, from, n), 0)
#define copy_to_user(to, from, n) ((void)(to), (void)(from), (void)(n), 0)
#define IS_ERR_VALUE(x) ((unsigned long)(x) >= (unsigned long)-4095)
#define PROT_NONE 0
#define PROT_READ 1
#define PROT_WRITE 2
#define MAP_PRIVATE 2
#define MAP_ANONYMOUS 0x20
#define MAP_NORESERVE 0x4000
#define MAP_FIXED_NOREPLACE 0x100000

struct mm_struct {
	atomic_t mm_users, mm_count;
	u64 held; /* the end of what uvm.c had it hold */
};
struct task_struct {
	struct mm_struct *mm;
};
extern struct task_struct *current;
#define mmgrab(m) ((void)(m)->mm_count.counter++)
#define mmdrop(m) ((void)(m)->mm_count.counter--)
unsigned long vm_mmap(void *file, unsigned long at, unsigned long len, int prot, int flags, unsigned long off);

/* No file here is one the device's interrupt wakes. */
struct xarray { int unused; };
#define DEFINE_XARRAY_FLAGS(x, flags) struct xarray x
#define xa_store_irq(x, at, entry, f) ((void)(x), NULL)
#define xa_err(entry) ((void)(entry), 0)
#define xa_erase_irq(x, at) ((void)(x))
#define xa_load(x, at) ((void)(x), (void)(at), (void *)NULL)
#define xa_lock(x) ((void)(x))
#define xa_unlock(x) ((void)(x))

struct inode { unsigned int major, minor; };
#define imajor(i) ((i)->major)
#define iminor(i) ((i)->minor)
typedef struct poll_table poll_table;
struct file;
struct vm_area_struct;
struct file_operations {
	void *owner;
	int (*open)(struct inode *inode, struct file *file);
	int (*release)(struct inode *inode, struct file *file);
	long (*unlocked_ioctl)(struct file *file, unsigned int cmd, unsigned long arg);
	__poll_t (*poll)(struct file *file, poll_table *table);
	int (*mmap)(struct file *file, struct vm_area_struct *vma);
};
struct file {
	const struct file_operations *f_op;
	unsigned int f_flags;
	void *private_data;
	int refs;
};
struct file *fget(int fd);
void fput(struct file *file);
struct vm_operations_struct {
	void (*open)(struct vm_area_struct *vma);
	void (*close)(struct vm_area_struct *vma);
};
struct vm_area_struct {
	struct mm_struct *vm_mm;
	struct file *vm_file;
	unsigned long vm_start, vm_end, vm_pgoff, vm_flags;
	pgprot_t vm_page_prot;
	const struct vm_operations_struct *vm_ops;
	void *vm_private_data;
};
enum {
	VM_READ = 1, VM_WRITE = 2, VM_MAYWRITE = 4, VM_IO = 8, VM_PFNMAP = 16, VM_DONTEXPAND = 32, VM_DONTDUMP = 64,
	VM_DONTCOPY = 128,
};
#define vm_flags_set(vma, flags) ((void)((vma)->vm_flags |= (flags)))
#define vm_flags_clear(vma, flags) ((void)((vma)->vm_flags &= ~(flags)))
#define pgprot_writecombine(prot) (prot)
#define pgprot_noncached(prot) (prot)
int remap_pfn_range(struct vm_area_struct *vma, unsigned long at, unsigned long pfn, unsigned long len, pgprot_t prot);

struct mutex { bool taken; };
#define DEFINE_MUTEX(m) struct mutex m
/* What another thread does right before this one gets the lock. */
extern void (*before_lock)(void);
#define mutex_lock(m) do { \
	void (*other)(void) = before_lock; \
	before_lock = NULL; \
	if (other) \
		other(); \
	assert(!(m)->taken); \
	(m)->taken = true; \
} while (0)
#define mutex_unlock(m) do { assert((m)->taken); (m)->taken = false; } while (0)

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(l) struct list_head l = { &(l), &(l) }
#define INIT_LIST_HEAD(l) ((l)->next = (l)->prev = (l))
#define list_empty(l) ((l)->next == (l))
static inline void list_add(struct list_head *e, struct list_head *l)
{
	e->next = l->next;
	e->prev = l;
	l->next->prev = e;
	l->next = e;
}
#define list_add_tail(e, l) list_add(e, (l)->prev)
static inline void list_del(struct list_head *e)
{
	e->prev->next = e->next;
	e->next->prev = e->prev;
}
static inline void list_move_tail(struct list_head *e, struct list_head *l)
{
	list_del(e);
	list_add_tail(e, l);
}
static inline void list_splice_tail_init(struct list_head *from, struct list_head *l)
{
	while (!list_empty(from))
		list_move_tail(from->next, l);
}
#define list_entry(p, type, field) ((type *)((char *)(p) - offsetof(type, field)))
#define list_for_each_entry(e, l, field) \
	for (e = list_entry((l)->next, typeof(*e), field); &e->field != (l); e = list_entry(e->field.next, typeof(*e), field))
#define list_for_each_entry_safe(e, n, l, field) \
	for (e = list_entry((l)->next, typeof(*e), field), n = list_entry(e->field.next, typeof(*e), field); \
	     &e->field != (l); e = n, n = list_entry(n->field.next, typeof(*n), field))
#endif
