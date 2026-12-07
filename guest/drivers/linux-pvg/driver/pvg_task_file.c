// SPDX-License-Identifier: GPL-2.0
/*
 * A file's task, the PVG way to the GPU: when a file gets one, and when it
 * is refused one. pvg_task.c has what a task is and does.
 */

#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/sched.h>

#include <drm/drm_drv.h>
#include <drm/drm_file.h>

#include "pvg_task.h"

/*
 * The lock behind user space's choice of Kosmodrom: a file that is refused
 * a task cannot render through the device's own way (the PVG Vulkan driver)
 * by accident or by an old setting. A program that asks is refused with
 * EPERM where its task would be made, which is its first buffer, object or
 * question about its objects, and the kernel's log names it. Tasks that
 * exist go on. Kosmodrom's contexts, the display and its buffers need no
 * task and are not touched.
 *
 *   0  no file gets a task.
 *   1  every file that asks gets one, as before there was Kosmodrom.
 *   2  the default: none while Kosmodrom is up, when every program has
 *      that way to the GPU and the package's programs take no other. With
 *      no Kosmodrom (a graphics process that offers none, kosm=0) or with
 *      its helper gone a file gets its task as with 1, so a guest on a Mac
 *      without Kosmodrom is as it was.
 */
#define PVG_TASKS_NEVER		0
#define PVG_TASKS_ALWAYS	1
#define PVG_TASKS_NO_KOSM	2
static unsigned int tasks = PVG_TASKS_NO_KOSM;

static int tasks_set(const char *val, const struct kernel_param *kp)
{
	/* The switch was a bool: its words still mean what they did. */
	if (val && (val[0] == 'y' || val[0] == 'Y'))
		val = "1";
	else if (val && (val[0] == 'n' || val[0] == 'N'))
		val = "0";
	return param_set_uint_minmax(val, kp, PVG_TASKS_NEVER, PVG_TASKS_NO_KOSM);
}

static const struct kernel_param_ops tasks_ops = {
	.set = tasks_set,
	.get = param_get_uint,
};
module_param_cb(tasks, &tasks_ops, &tasks, 0644);
MODULE_PARM_DESC(tasks,
		 "Give a program that asks a task on the device, the PVG way to the GPU: 0 never, 1 always, 2 only while Kosmodrom is not up (default), so that programs render through Kosmodrom where there is one");

/* Whether a file that has no task yet may not have one now. */
static bool pvg_tasks_closed(struct pvg_device *pvg)
{
	unsigned int level = READ_ONCE(tasks);

	if (pvg->kosm_only || level == PVG_TASKS_NEVER)
		return true;
	return level == PVG_TASKS_NO_KOSM && pvg_kosm_up(pvg);
}

/* The file's task. It is made when the file first needs it. */
struct pvg_task *pvg_file_task(struct drm_file *file)
{
	struct pvg_device *pvg = to_pvg(file->minor->dev);
	struct pvg_file *priv = file->driver_priv;
	struct pvg_task *task;
	int idx;

	mutex_lock(&priv->lock);
	task = priv->task;
	if (!task && pvg_tasks_closed(pvg)) {
		mutex_unlock(&priv->lock);
		atomic64_inc(&pvg->tasks_refused);
		pvg_report(pvg, 0, PVG_TASK_NOT_MADE, -EPERM, 1, 0,
			   "no task for %s %d: the device's own way to the GPU is closed (Kosmodrom is up and pvg.tasks is not 1, pvg.tasks is 0, or the device has Kosmodrom alone)\n",
			   current->comm, task_tgid_nr(current));
		return ERR_PTR(-EPERM);
	}
	if (!task) {
		if (!drm_dev_enter(&pvg->drm, &idx)) {
			mutex_unlock(&priv->lock);
			return ERR_PTR(-ENODEV);
		}
		task = pvg_task_create(pvg);
		drm_dev_exit(idx);
		if (IS_ERR(task))
			pvg_report(pvg, 0, PVG_TASK_NOT_MADE, PTR_ERR(task), 0, 0,
				   "no task for %s %d: %ld\n", current->comm,
				   task_tgid_nr(current), PTR_ERR(task));
		if (!IS_ERR(task)) {
			priv->task = task;
			dev_dbg(&pvg->pdev->dev, "task %u for %s\n", task->id,
				current->comm);
		}
	}
	mutex_unlock(&priv->lock);
	return task;
}
