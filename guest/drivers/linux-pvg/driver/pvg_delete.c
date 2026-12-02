// SPDX-License-Identifier: GPL-2.0
/*
 * A destroy that does not wait for its DELETE, behind the module's
 * delete_nowait switch, which is off by default.
 *
 * Without it a destroy sends the object's DELETE and waits for its stamp,
 * and before that for every submit of the task to end, all under the task's
 * lock, so that the task's next submits wait behind it. With it a destroy
 * puts the DELETE into the task's ring and returns. The device reads a ring
 * in order and stamps its commands in order: every submit already in the
 * ring is read before the DELETE, and the DELETE's stamp comes after theirs,
 * when their work is done. So until that stamp the object keeps its number,
 * its entry in the list, its description and what it names, retired as one
 * the host keeps: no submit may name it, and a new object of that number
 * waits for the stamp. Held-back submits are not in the ring yet and may
 * name it: the destroy waits, without the lock, until those there are have
 * gone in.
 *
 * What a DELETE held is let go of once its stamp is there, by the task's
 * next destroy, a buffer object's end, a new object of its number or the
 * file's end, not by a submit, since a buffer's unmapping waits in the
 * ring. One the device did not stamp as done is counted and said as E17
 * with c = 1, and its number is never given out again, as for a DELETE
 * waited for. The file's end waits for every DELETE in flight. A task with
 * no ring of its own, and every destroy while the switch is off, sends and
 * waits as before; both kinds of destroy may be in one task at once.
 */

#include <linux/module.h>
#include <linux/slab.h>

#include "pvg_task.h"

bool pvg_delete_nowait;
module_param_named(delete_nowait, pvg_delete_nowait, bool, 0644);
MODULE_PARM_DESC(delete_nowait, "A destroy puts its DELETE into the task's ring with no wait for its stamp (default off)");

/* A DELETE in a task's ring, the task's until its stamp has come and it is reaped. */
struct pvg_delete {
	struct pvg_job job;
	struct list_head link;		/* among the task's, oldest first */
	u32 id;
};

/*
 * Lets go of the objects whose DELETE has its stamp, oldest first. A ring
 * stamps in order, so it stops at the first without one: a view's DELETE,
 * put in before its texture's, is let go of first. Only now is the entry
 * cleared, so that every submit read before the DELETE found it. An object
 * a view of which the device did not delete stays retired, as the view
 * does: the host may still have the view. Under the task's lock.
 */
void pvg_task_reap_deletes(struct pvg_task *task)
{
	struct pvg_delete *del, *next;

	lockdep_assert_held(&task->lock);
	list_for_each_entry_safe(del, next, &task->deletes, link) {
		struct pvg_object *object = &task->objects[del->id];
		int result;

		if (!pvg_job_ended(&del->job))
			break;
		result = del->job.result;
		pvg_object_clear_entry(task, del->id);
		object->deleting = false;
		if (object->base && !WARN_ON(!task->objects[object->base].views_going))
			task->objects[object->base].views_going--;
		if (result) {
			atomic64_inc(&task->pvg->deletes_failed);
			if (!task->given_up)
				pvg_task_report(task, PVG_OBJECT_NOT_DELETED, del->id, result, 1,
						"object %u not deleted: %d (its DELETE not waited for)\n",
						del->id, result);
		} else if (!object->views) {
			pvg_object_release(task, object);
		}
		list_del(&del->link);
		kfree(del);
	}
}

/* pvg_task_reap(), and the DELETEs that have their stamp. */
void pvg_task_reap_all(struct pvg_task *task)
{
	pvg_task_reap(task);
	pvg_task_reap_deletes(task);
}

/*
 * The file ends: waits for the task's work to end, or gives it up, and
 * then for every DELETE in the ring to have its stamp, and lets go of what
 * they held. One whose stamp does not come is taken back from the ring
 * (E35) and its object stays. Nothing of the task's may be left in its
 * ring, which goes with it.
 */
void pvg_task_end_work(struct pvg_task *task)
{
	unsigned long deadline;
	struct pvg_delete *del;

	lockdep_assert_held(&task->lock);
	if (pvg_task_drain(task, PVG_TASK_TIMEOUT, false))
		pvg_task_give_up(task);
	deadline = jiffies + PVG_TASK_TIMEOUT;
	while ((del = list_first_entry_or_null(&task->deletes, struct pvg_delete, link))) {
		if (!pvg_job_ended(&del->job)) {
			if (!WARN_ON(!task->child))
				pvg_child_wait_job(task->pvg, task->child, &del->job, deadline);
			else
				smp_store_release(&del->job.result, -ENODEV);
		}
		pvg_task_reap_deletes(task);
	}
}

/*
 * A new object of a number whose DELETE has no stamp yet waits for it,
 * under the task's lock. A program that hands out its numbers in turn
 * seldom comes to such a one. Returns whether the number is free after.
 */
bool pvg_task_wait_number(struct pvg_task *task, u32 id)
{
	struct pvg_delete *del;

	lockdep_assert_held(&task->lock);
	atomic64_inc(&task->pvg->deletes_waited);
	list_for_each_entry(del, &task->deletes, link) {
		if (del->id != id)
			continue;
		if (!pvg_job_ended(&del->job) && !WARN_ON(!task->child))
			pvg_child_wait_job(task->pvg, task->child, &del->job,
					   jiffies + PVG_TASK_TIMEOUT);
		break;
	}
	pvg_task_reap_deletes(task);
	return !task->objects[id].kind;
}

/* Whether a held-back submit has gone into the ring, or ended without. */
static bool pvg_submit_left_held(struct pvg_submit *submit)
{
	return smp_load_acquire(&submit->sent) || pvg_job_ended(&submit->job);
}

/*
 * Waits until every held-back submit the task has now has left the held
 * back, by the ring or with an error, up to timeout in jiffies. Those go
 * out in order, so it waits for the last one, whose fence keeps it. The
 * lock is let go while it waits, as in pvg_task_drain(), so the caller
 * looks at what it holds again after. Returns 0, -ETIMEDOUT, or
 * -ERESTARTSYS if interruptible.
 */
int pvg_task_flush_held(struct pvg_task *task, unsigned long timeout,
			bool interruptible)
{
	wait_queue_head_t *wait = &task->pvg->child_wait;
	struct pvg_submit *last;
	struct dma_fence *fence;
	long ret;

	lockdep_assert_held(&task->lock);
	if (list_empty(&task->held_back))
		return 0;
	last = list_last_entry(&task->held_back, struct pvg_submit, link);
	fence = dma_fence_get(&last->fence);
	atomic64_inc(&task->pvg->deletes_flushed);
	mutex_unlock(&task->lock);
	/* pvg_task_send_held() wakes the ring's waiters when it moved one. */
	if (interruptible)
		ret = wait_event_interruptible_timeout(*wait, pvg_submit_left_held(last),
						       timeout);
	else
		ret = wait_event_timeout(*wait, pvg_submit_left_held(last), timeout);
	mutex_lock(&task->lock);
	dma_fence_put(fence);
	if (ret < 0)
		return ret;
	return ret ? 0 : -ETIMEDOUT;
}

/*
 * Puts the object's DELETE into the task's ring, the job the driver's, and
 * returns once it is in. The object stays as it is, retired, until
 * pvg_task_reap_deletes() finds the DELETE's stamp. One that could not go
 * in is said as a DELETE waited for is, and its object stays retired. Under
 * the task's lock, the task's held-back submits gone out. Returns 0,
 * -ENOMEM if there was no memory for the job, or what the ring said.
 */
int pvg_object_delete_queue(struct pvg_task *task, struct pvg_object *object,
			    u32 id, const u32 *payload, unsigned int words)
{
	struct pvg_device *pvg = task->pvg;
	unsigned long deadline = jiffies + PVG_TASK_TIMEOUT;
	u32 number = words == 2 ? RUXNPVG_CMD_DELETE_RESOURCE : RUXNPVG_CMD_DELETE_OBJECT;
	struct pvg_delete *del;
	int ret;

	lockdep_assert_held(&task->lock);
	del = kzalloc(sizeof(*del), GFP_KERNEL);
	if (!del)
		return -ENOMEM;
	INIT_LIST_HEAD(&del->job.link);
	del->id = id;
	/* For the line of a refused command: the task and the thread. */
	del->job.task = task->id;
	del->job.pid = task_pid_nr(current);
	pvg_current_comm(del->job.comm);
	for (;;) {
		ret = pvg_child_queue(pvg, task->child, number, payload, words, &del->job);
		if (ret != -EAGAIN)
			break;
		ret = pvg_child_wait_room(pvg, task->child, deadline, false);
		if (ret)
			break;
	}
	if (ret) {
		kfree(del);
		return ret;
	}
	object->retired = true;
	object->deleting = true;
	if (object->base)
		task->objects[object->base].views_going++;
	list_add_tail(&del->link, &task->deletes);
	atomic64_inc(&pvg->deletes_queued);
	return 0;
}
