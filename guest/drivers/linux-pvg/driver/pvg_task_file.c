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
 * The lock behind user space's choice of Kosmodrom: with 0 no file gets a
 * task any more, so no program can render through the device's own way (the
 * PVG Vulkan driver) by accident or by an old setting. A program that asks
 * is refused with EPERM where its task would be made, which is its first
 * buffer, object or question about its objects, and the kernel's log names
 * it. Tasks that exist go on. Kosmodrom's contexts, the display and its
 * buffers need no task and are not touched.
 */
static bool tasks = true;
module_param(tasks, bool, 0644);
MODULE_PARM_DESC(tasks,
		 "Give a program that asks a task on the device, the PVG way to the GPU (default on); 0 refuses new ones, so that programs render through Kosmodrom or not at all");

/* The file's task. It is made when the file first needs it. */
struct pvg_task *pvg_file_task(struct drm_file *file)
{
	struct pvg_device *pvg = to_pvg(file->minor->dev);
	struct pvg_file *priv = file->driver_priv;
	struct pvg_task *task;
	int idx;

	mutex_lock(&priv->lock);
	task = priv->task;
	if (!task && (!READ_ONCE(tasks) || pvg->kosm_only)) {
		mutex_unlock(&priv->lock);
		atomic64_inc(&pvg->tasks_refused);
		pvg_report(pvg, 0, PVG_TASK_NOT_MADE, -EPERM, 1, 0,
			   "no task for %s %d: the device's own way to the GPU is closed (pvg.tasks is 0, or the device has Kosmodrom alone)\n",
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
