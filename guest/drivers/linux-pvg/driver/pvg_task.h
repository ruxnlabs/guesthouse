/* SPDX-License-Identifier: GPL-2.0 */
/*
 * A task as pvg_task.c, pvg_object.c and debugfs' tasks see it: its layout's
 * numbers, the task, its objects and its submits. What a task is and how it
 * is laid out is at the top of pvg_task.c.
 */
#ifndef PVG_TASK_H
#define PVG_TASK_H

#include <linux/dma-fence.h>
#include <linux/sched/clock.h>

#include "pvg.h"

/*
 * How long a command that hands the GPU work is waited for: its stamp comes
 * when the work is done.
 */
#define PVG_TASK_TIMEOUT	msecs_to_jiffies(RUXNPVG_TASK_TIMEOUT_MS)

/*
 * A task is PVG_TASK_BYTES, 4 GiB, with a table of two levels, its layout
 * otherwise that of ruxnpvg_proto.h. That header has 1 GiB,
 * RUXNPVG_TASK_BYTES; the length is the drivers' choice, and Guesthouse's
 * guard takes a task of up to 4 GiB. A page of the table holds 4096 entries, so the top page
 * names tables of 64 MiB each, 64 of them.
 */
#define PVG_TASK_BYTES		(4ull << 30)
#define PVG_TASK_PAGES		(PVG_TASK_BYTES >> RUXNPVG_PAGE_SHIFT)
#define PVG_TASK_TABLES		(PVG_TASK_PAGES >> RUXNPVG_TABLE_SHIFT)

/*
 * The object list's and the placement list's room, for RUXNPVG_MAX_OBJECTS:
 * the device takes the pair only if both have room for the same count. An
 * object's entry is three 32-bit words, a placement's two of 64 bits. A
 * task has its `scale` times each of these.
 */
#define PVG_OBJECT_WORDS	(RUXNPVG_OBJECT_ENTRY_BYTES / 4)
#define PVG_PLACEMENT_WORDS	(RUXNPVG_PLACEMENT_ENTRY_BYTES / 8)
#define PVG_OBJECTS_BYTES	(RUXNPVG_MAX_OBJECTS * RUXNPVG_OBJECT_ENTRY_BYTES)
#define PVG_PLACEMENTS_BYTES	(RUXNPVG_MAX_OBJECTS * RUXNPVG_PLACEMENT_ENTRY_BYTES)
/* Each list lies in pages of its own, one piece of the guest's memory. */
#define PVG_OBJECTS_PAGES	DIV_ROUND_UP(PVG_OBJECTS_BYTES, PVG_PAGE_SIZE)
#define PVG_PLACEMENTS_PAGES	DIV_ROUND_UP(PVG_PLACEMENTS_BYTES, PVG_PAGE_SIZE)

/* Descriptions are given room in pieces of RUXNPVG_DESCRIPTION_SLOT bytes. */
#define PVG_DESCRIPTION_SLOTS	\
	(RUXNPVG_TASK_DESCRIPTION_PAGES * PVG_PAGE_SIZE / RUXNPVG_DESCRIPTION_SLOT)

/*
 * The most queued submits of a file in flight, and for how many of the last
 * numbers a refusal is remembered.
 */
#define PVG_MAX_QUEUED		256
#define PVG_TASK_WINDOW		4096

struct pvg_object {
	u8 kind;			/* 0 while the number is free */
	bool retired;			/* destroyed by its program, kept by the host */
	u16 delete_op;			/* what deletes it, if it is no resource */
	u16 slots;			/* the description's room */
	u32 slot;
	struct pvg_placement *placement;	/* the memory it names, if it names some */
	struct drm_gem_object *surface;	/* the surface it names, if it names one */
	u32 base;			/* a view's texture, or the buffer under it */
	u32 views;			/* a texture's views, a buffer's textures */
	u64 size;			/* a buffer's bytes */
	/* delete_nowait: its DELETE is in the ring and has no stamp yet. */
	bool deleting;
	u32 views_going;		/* of its views, those deleting */
};

struct pvg_submit;

/* Version 3: a fence a held-back submit waits for, with its callback. */
struct pvg_in {
	struct dma_fence_cb cb;
	struct dma_fence *fence;
	struct pvg_submit *submit;
};

/*
 * A queued submit. Its fence is its life: the fence's last reference frees
 * it, which is why the fence comes first. The task's lists hold one
 * reference until the submit is reaped, and with it the holds on the places
 * of the command buffers' memory.
 *
 * Since version 3 a submit can be held back: it has its number and its
 * fence, and keeps its command's words until every fence going in has
 * signalled and the submits before it have gone into the ring.
 */
struct pvg_submit {
	struct dma_fence fence;
	spinlock_t lock;		/* the fence's */
	struct pvg_job job;
	struct list_head link;		/* among the task's queued or held back, oldest first */
	struct pvg_device *pvg;
	struct pvg_task *task;
	u64 stamp;
	bool sent;			/* in the ring: the job is the ring's */
	unsigned int held_count;
	struct pvg_placement *held[PVG_MAX_BUFFERS];

	/* Held back: the command, and the fences going in. */
	u32 number;
	u32 *payload;			/* kvmalloc'ed, freed with kvfree */
	unsigned int words;
	struct pvg_in *ins;
	unsigned int in_count;
	unsigned int in_room;
	/* Fences going in not yet signalled, and one while QUEUE sets them up. */
	atomic_t pending;
};

struct pvg_task {
	struct pvg_device *pvg;
	struct mutex lock;
	u32 id;
	bool defined;			/* the device knows the task */
	bool lost;			/* the device would not let it go: its pages stay */
	bool given_up;			/* work in flight did not end: nothing is sent */
	struct pvg_child *child;	/* its own ring, or NULL for the first ring */

	/* Version 2's submits: in flight or not yet reaped, oldest first. */
	struct list_head queued;
	unsigned int queued_count;
	/*
	 * Version 3's held-back submits, oldest first; all their numbers are
	 * above the queued ones'. The work sends what is due.
	 */
	struct list_head held_back;
	unsigned int held_back_count;
	struct work_struct send_work;
	u64 last_stamp;			/* the last number handed out */
	/* delete_nowait: DELETEs in the ring, oldest first; see pvg_delete.c. */
	struct list_head deletes;
	u64 reaped;			/* every number up to this one is reaped */
	u64 fence_context;
	DECLARE_BITMAP(refused, PVG_TASK_WINDOW);	/* by number, of the reaped */

	struct page *root_page;
	struct page *top_page;
	struct page *tables[PVG_TASK_TABLES];
	/*
	 * How many times the header's layout the task's is, pvg_objects_scale()
	 * when it was made: it has scale * RUXNPVG_MAX_OBJECTS object numbers.
	 */
	unsigned int scale;
	struct page *objects_pages;	/* scale * PVG_OBJECTS_PAGES of them, in one piece */
	struct page *placements_pages;	/* scale * PVG_PLACEMENTS_PAGES of them, in one piece */
	struct page **description_pages;	/* scale * RUXNPVG_TASK_DESCRIPTION_PAGES */
	unsigned long *description_slots;	/* a bit for each of scale * PVG_DESCRIPTION_SLOTS */

	struct drm_mm mm;		/* buffer objects' places, in device pages */
	struct list_head stale;		/* places the device may still have mapped */
	struct pvg_object *objects;	/* scale * RUXNPVG_MAX_OBJECTS of them */

	/*
	 * For debugfs' tasks, see pvg_tasks_show(). Written under the task's
	 * lock and read without it: a line is a look, not a snapshot.
	 */
	struct list_head link;		/* among the device's, under task_list_lock */
	pid_t pid;			/* the process that made it, and its name */
	char comm[TASK_COMM_LEN];
	u64 made;			/* local_clock() */
	unsigned int objects_in_use;
	unsigned int objects_most;
	bool objects_full;		/* objects-full noted, until well fewer are in use */
	unsigned int surfaces;		/* objects that name a surface */
	unsigned int bos;		/* buffer objects placed in the task */
	u64 bo_bytes;
	unsigned int stale_count;	/* places not unmapped, see stale */
	u64 submits;			/* taken */
	u64 refusals;			/* submits refused by the driver or the device */
	u16 last_code;			/* the last refusal or fault noted, 0 for none */
	u64 last_at;
};

/* The object numbers a task has, 0 with them, and without: 0 is none. */
#define pvg_task_max_objects(task)	((task)->scale * RUXNPVG_MAX_OBJECTS)
#define pvg_task_objects(task)		(pvg_task_max_objects(task) - 1)

/*
 * Notes a refusal or fault of a task, see pvg_report(): in events and the
 * kernel's log, and as the last in the task's line of debugfs' tasks.
 */
#define pvg_task_report(task, code, a, b, c, fmt, ...)				\
do {										\
	struct pvg_task *_task = (task);					\
										\
	WRITE_ONCE(_task->last_code, (code));					\
	WRITE_ONCE(_task->last_at, local_clock());				\
	pvg_report(_task->pvg, _task->id, (code), (a), (b), (c),		\
		   "task %u (%s %d): " fmt, _task->id, _task->comm, _task->pid,	\
		   ##__VA_ARGS__);						\
} while (0)

/* In pvg_task.c. */
int pvg_task_send(struct pvg_task *task, u32 number, const u32 *payload,
		  unsigned int words);
int pvg_task_enter(struct pvg_task *task, u32 page, struct page *memory,
		   bool writable);
void pvg_placement_put(struct pvg_placement *placement);
int pvg_task_drain(struct pvg_task *task, unsigned long timeout,
		   bool interruptible);
void pvg_task_reap(struct pvg_task *task);
void pvg_task_give_up(struct pvg_task *task);
struct pvg_placement *pvg_task_memory(struct pvg_task *task,
				      struct drm_file *file, u32 handle,
				      u64 offset, u64 size,
				      struct drm_gem_object **held);

int pvg_get_param_ioctl(struct drm_device *drm, void *data,
			struct drm_file *file);
int pvg_submit_ioctl(struct drm_device *drm, void *data,
		     struct drm_file *file);
int pvg_queue_ioctl(struct drm_device *drm, void *data,
		    struct drm_file *file);
int pvg_wait_ioctl(struct drm_device *drm, void *data,
		   struct drm_file *file);
int pvg_sync_ioctl(struct drm_device *drm, void *data,
		   struct drm_file *file);

/* In pvg_object.c. */
struct pvg_object *pvg_task_object(struct pvg_task *task, u32 id);
struct pvg_task *pvg_file_task_if_any(struct drm_file *file);
/* For pvg_task_file.c, which makes a file's task when it first needs one. */
struct pvg_task *pvg_task_create(struct pvg_device *pvg);
bool pvg_kind_is_resource(u8 kind);
void pvg_object_release(struct pvg_task *task, struct pvg_object *object);
void pvg_object_clear_entry(struct pvg_task *task, u32 id);
int pvg_object_create_ioctl(struct drm_device *drm, void *data,
			    struct drm_file *file);
int pvg_object_destroy_ioctl(struct drm_device *drm, void *data,
			     struct drm_file *file);
int pvg_object_placement_ioctl(struct drm_device *drm, void *data,
			       struct drm_file *file);

/* In pvg_delete.c, for delete_nowait. */
void pvg_task_reap_deletes(struct pvg_task *task);
void pvg_task_reap_all(struct pvg_task *task);
void pvg_task_end_work(struct pvg_task *task);
bool pvg_task_wait_number(struct pvg_task *task, u32 id);
int pvg_task_flush_held(struct pvg_task *task, unsigned long timeout,
			bool interruptible);
int pvg_object_delete_queue(struct pvg_task *task, struct pvg_object *object,
			    u32 id, const u32 *payload, unsigned int words);

#endif
