// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// A task's submits and syncs, through the task escapes (pvg_object.c
// dispatches them): command buffers handed to the device with command 67,
// counted for each process, and textures written back with command 53.
// Ported with the rest from ruxnpvg's task.c.

#include "pvg_task.h"

// The process's image file name as the kernel keeps it (15 characters);
// exported by the kernel, declared in no header the display headers mix
// with.
NTKERNELAPI PCHAR PsGetProcessImageFileName(PEPROCESS process);

// Counts a submit under the process that sent it, for the PVG_INFO escape:
// the run's proof of whose work reached the device.
static void count_submit(RUXNWDDM_PVG *pvg, NTSTATUS status)
{
	ULONG pid = (ULONG)(ULONG_PTR)PsGetCurrentProcessId();
	PCHAR image = PsGetProcessImageFileName(PsGetCurrentProcess());
	KIRQL irql;
	ULONG i, j;

	KeAcquireSpinLock(&pvg->submit_lock, &irql);
	for (i = 0; i < RUXNWDDM_SUBMIT_PROCESSES; i++) {
		if (pvg->submit_pid[i] == pid || !pvg->submit_pid[i]) {
			if (!pvg->submit_pid[i] && image)
				for (j = 0; j + 1 < RUXNWDDM_IMAGE_NAME && image[j]; j++)
					pvg->submit_image[i][j] = image[j];
			pvg->submit_pid[i] = pid;
			if (NT_SUCCESS(status))
				pvg->submit_done[i]++;
			else
				pvg->submit_refused[i]++;
			break;
		}
	}
	KeReleaseSpinLock(&pvg->submit_lock, irql);
}

// Builds the command buffer execution payload for Ring 0 or a child ring.
static NTSTATUS build_exec_payload(RUXNWDDM_CLIENT *client, ULONG resource_count, ULONG buffer_count,
				   const struct ruxnpvg_resource *resources,
				   const struct ruxnpvg_command_buffer *buffers,
				   struct pvg_task **task_out, ULONG **payload_out, ULONG *words_out)
{
	struct pvg_task *task;
	ULONG *payload, *word, words, i;
	NTSTATUS status;

	*task_out = NULL;
	*payload_out = NULL;
	words = 3 + 2 * resource_count + 4 * buffer_count;
	payload = ExAllocatePool2(POOL_FLAG_NON_PAGED, words * sizeof(ULONG), POOL_TAG_TEMP);
	if (!payload)
		return E_NOMEM;

	status = client_task(client, &task);
	if (!NT_SUCCESS(status))
		goto err;

	word = payload;
	*word++ = task->id;
	*word++ = resource_count;
	*word++ = buffer_count;
	status = E_INVAL;
	for (i = 0; i < resource_count; i++) {
		struct pvg_object *object = task_object(task, resources[i].id);

		if (!object || !kind_is_resource(object->kind) ||
		    (resources[i].flags & ~RUXNPVG_RESOURCE_WRITTEN))
			goto err;
		*word++ = resources[i].id;
		*word++ = resources[i].flags;
	}
	for (i = 0; i < buffer_count; i++) {
		struct pvg_bo *bo;
		ULONG64 address;

		if (buffers[i].pad) {
			status = E_INVAL;
			goto err;
		}
		status = task_memory(client, buffers[i].handle, buffers[i].offset, buffers[i].size,
				     &bo);
		if (!NT_SUCCESS(status))
			goto err;
		address = ((ULONG64)bo->first_page << RUXNWDDM_PAGE_SHIFT) + buffers[i].offset;
		*word++ = lower_32(address);
		*word++ = upper_32(address);
		*word++ = lower_32(buffers[i].size);
		*word++ = upper_32(buffers[i].size);
	}
	if (!task->defined) {
		status = E_NODEV;
		goto err;
	}
	*task_out = task;
	*payload_out = payload;
	*words_out = words;
	return STATUS_SUCCESS;

err:
	ExFreePoolWithTag(payload, POOL_TAG_TEMP);
	return status;
}

static void note_submit_stamp(RUXNWDDM_CLIENT *client, struct pvg_task *task,
			      ULONG resource_count, const struct ruxnpvg_resource *resources,
			      ULONG buffer_count, const struct ruxnpvg_command_buffer *buffers,
			      ULONG64 stamp)
{
	ULONG i;

	if (!stamp)
		return;
	for (i = 0; i < resource_count; i++) {
		struct pvg_object *object = task_object(task, resources[i].id);

		if (!object)
			continue;
		if (stamp > object->last_used_stamp)
			object->last_used_stamp = stamp;
		if (object->bo && stamp > object->bo->last_used_stamp)
			object->bo->last_used_stamp = stamp;
	}
	for (i = 0; i < buffer_count; i++) {
		struct pvg_bo *bo;

		if (!buffers[i].handle || buffers[i].handle > client->bo_count)
			continue;
		bo = client->bos[buffers[i].handle - 1];
		if (bo && stamp > bo->last_used_stamp)
			bo->last_used_stamp = stamp;
	}
}

NTSTATUS pvg_task_submit(RUXNWDDM_CLIENT *client, const struct ruxnpvg_submit *args,
		       const struct ruxnpvg_resource *resources,
		       const struct ruxnpvg_command_buffer *buffers)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_task *task;
	ULONG *payload, words;
	NTSTATUS status;

	status = build_exec_payload(client, args->resource_count, args->buffer_count, resources,
				    buffers, &task, &payload, &words);
	if (!NT_SUCCESS(status))
		return status;

	if (task->child && task->child->defined) {
		RUXNWDDM_CHILD_RING *child = task->child;
		LONG gen = child->generation;
		ULONG64 stamp = 0;

		status = ruxnwddm_child_queue(pvg->adapter, child, RUXNPVG_CMD_TASK_EXEC, payload,
					      words, &stamp);
		ExFreePoolWithTag(payload, POOL_TAG_TEMP);
		if (NT_SUCCESS(status)) {
			note_submit_stamp(client, task, args->resource_count, resources,
					  args->buffer_count, buffers, stamp);
			ruxnwddm_unlock(&client->lock);
			status = ruxnwddm_child_wait(pvg->adapter, child, gen, stamp, TASK_TIMEOUT_MS);
			ruxnwddm_lock(&client->lock);
		}
	} else {
		status = ruxnwddm_ring_send(pvg->adapter, RUXNPVG_CMD_TASK_EXEC, payload, words,
					    TASK_TIMEOUT_MS);
		ExFreePoolWithTag(payload, POOL_TAG_TEMP);
	}

	InterlockedIncrement64(&pvg->tasks.submits);
	count_submit(pvg, status);
	if (status == E_IO)
		InterlockedIncrement64(&pvg->tasks.refused);
	return status;
}

NTSTATUS pvg_task_queue(RUXNWDDM_CLIENT *client, const struct ruxnpvg_queue *args,
			const struct ruxnpvg_resource *resources,
			const struct ruxnpvg_command_buffer *buffers,
			struct ruxnpvg_queue_out *out)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_task *task;
	ULONG *payload, words;
	ULONG64 stamp = 0;
	NTSTATUS status;

	status = build_exec_payload(client, args->resource_count, args->buffer_count, resources,
				    buffers, &task, &payload, &words);
	if (!NT_SUCCESS(status))
		return status;

	if (task->child && task->child->defined) {
		status = ruxnwddm_child_queue(pvg->adapter, task->child, RUXNPVG_CMD_TASK_EXEC,
					      payload, words, &stamp);
		ExFreePoolWithTag(payload, POOL_TAG_TEMP);
		if (NT_SUCCESS(status)) {
			note_submit_stamp(client, task, args->resource_count, resources,
					  args->buffer_count, buffers, stamp);
		}
	} else {
		status = ruxnwddm_ring_send(pvg->adapter, RUXNPVG_CMD_TASK_EXEC, payload, words,
					    TASK_TIMEOUT_MS);
		ExFreePoolWithTag(payload, POOL_TAG_TEMP);
		if (NT_SUCCESS(status))
			stamp = ++task->sync_stamp;
	}

	InterlockedIncrement64(&pvg->tasks.submits);
	count_submit(pvg, status);
	if (status == E_IO)
		InterlockedIncrement64(&pvg->tasks.refused);
	out->stamp = stamp;
	return status;
}

NTSTATUS pvg_task_wait(RUXNWDDM_CLIENT *client, const struct ruxnpvg_wait *args)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_task *task = client->task;
	RUXNWDDM_CHILD_RING *child;
	LONG generation;
	ULONG timeout_ms;
	NTSTATUS status;

	if (!task || !task->child || !args->stamp)
		return STATUS_SUCCESS;
	child = task->child;
	generation = child->generation;
	if (args->timeout_ns == 0) {
		timeout_ms = 0;
	} else {
		ULONG64 ms = args->timeout_ns / 1000000ULL;

		if (ms == 0)
			ms = 1;
		if (ms > 60000ULL)
			ms = 60000ULL;
		timeout_ms = (ULONG)ms;
	}
	ruxnwddm_unlock(&client->lock);
	status = ruxnwddm_child_wait_counted(pvg->adapter, child, generation, args->stamp, timeout_ms);
	ruxnwddm_lock(&client->lock);
	return status;
}

// Has the host write textures back into the memory they name.
NTSTATUS pvg_task_sync(RUXNWDDM_CLIENT *client, const struct ruxnpvg_sync *args, const ULONG *ids)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_task *task = client->task;
	ULONG *payload, i;
	NTSTATUS status;

	if (!task)
		return E_NOENT;

	payload = ExAllocatePool2(POOL_FLAG_NON_PAGED, (args->count + 2) * sizeof(ULONG),
				  POOL_TAG_TEMP);
	if (!payload)
		return E_NOMEM;
	RtlCopyMemory(payload + 2, ids, args->count * sizeof(ULONG));
	payload[0] = task->id;
	payload[1] = args->count;
	status = E_INVAL;
	for (i = 0; i < args->count; i++) {
		struct pvg_object *object = task_object(task, payload[2 + i]);

		if (!object || !kind_is_resource(object->kind))
			goto out;
	}
	if (!task->defined) {
		status = E_NODEV;
		goto out;
	}
	if (task->child && task->child->defined) {
		RUXNWDDM_CHILD_RING *child = task->child;
		LONG gen = child->generation;
		ULONG64 stamp = 0;

		status = ruxnwddm_child_queue(pvg->adapter, child, RUXNPVG_CMD_TASK_SYNC, payload,
					      args->count + 2, &stamp);
		if (NT_SUCCESS(status)) {
			ruxnwddm_unlock(&client->lock);
			status = ruxnwddm_child_wait(pvg->adapter, child, gen, stamp, TASK_TIMEOUT_MS);
			ruxnwddm_lock(&client->lock);
		}
	} else {
		status = ruxnwddm_ring_send(pvg->adapter, RUXNPVG_CMD_TASK_SYNC, payload,
					    args->count + 2, TASK_TIMEOUT_MS);
	}
out:
	ExFreePoolWithTag(payload, POOL_TAG_TEMP);
	return status;
}
