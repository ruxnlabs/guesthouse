/* SPDX-License-Identifier: GPL-2.0 */
/*
 * The driver's codes for what it notes: every refusal and fault it has a
 * reason for, and a few things that are no fault but tell what happened
 * around one. Each goes into the ring of events that debugfs' file `events`
 * shows, and those that are faults into the kernel's log too, with the same
 * code at the start of the line ("E10 submit-refused: ..."), both written by
 * pvg_report(), so that the two cannot drift apart. See the README.
 *
 * The numbers and names are stable: a script reads them. A new code gets a
 * new number; one that is no longer written keeps its number unused.
 *
 * Each line: the number, the name in C, the name in events and the log, how
 * the log gets it, and in the comment what the event's numbers a, b and c
 * are. The log: NONE only in events, ERR and WARN a line each time, ERR_RL
 * and WARN_RL as the kernel's ratelimit lets them, for a code that can come
 * in a storm; then the event is let through or held back with the line.
 */
#ifndef PVG_EVENTS_H
#define PVG_EVENTS_H

#define PVG_EVENT_LIST(X)							\
	/* A file's task was made: a its ring (0 the first), b tasks now */	\
	X(1, TASK_MADE, "task-made", NONE)					\
	/* A task ended: a its submits, b of them refused, c most objects */	\
	X(2, TASK_GONE, "task-gone", NONE)					\
	/* The display shows a mode: a width, b height */			\
	X(3, MODE_SET, "mode-set", NONE)					\
	/* The device refused a submit: a its number (0 for SUBMIT), b ring */	\
	X(10, SUBMIT_REFUSED, "submit-refused", ERR_RL)				\
	/* A submit ended without going through: a its number, b the error */	\
	X(11, SUBMIT_FAILED, "submit-failed", WARN_RL)				\
	/* A submit named too many: a resources, b command buffers, c limit */	\
	X(12, SUBMIT_TOO_BIG, "submit-too-big", WARN_RL)			\
	/* A submit named no resource of the task: a the number, b its place */	\
	X(13, SUBMIT_BAD_OBJECT, "submit-bad-object", WARN_RL)			\
	/* A command buffer of a submit is not the task's: a handle, b error */	\
	X(14, SUBMIT_BAD_BUFFER, "submit-bad-buffer", WARN_RL)			\
	/* An object was not made: a its number, b its kind, c the error */	\
	X(15, OBJECT_REFUSED, "object-refused", WARN_RL)			\
	/* The task holds every object number: a in use, b of */		\
	X(16, OBJECTS_FULL, "objects-full", WARN)				\
	/* The host did not delete an object: a its number, b the error, c 1 if not waited for */ \
	X(17, OBJECT_NOT_DELETED, "object-not-deleted", WARN_RL)		\
	/* A buffer object's place was not unmapped: a address, b bytes, c error */ \
	X(18, UNMAP_FAILED, "unmap-failed", WARN_RL)				\
	/* QUEUE found no room in time: a queued, b held back, c the error */	\
	X(19, QUEUE_TIMEOUT, "queue-timeout", WARN_RL)				\
	/* A task's work did not end: a its submits left */			\
	X(20, TASK_GIVEN_UP, "task-given-up", ERR)				\
	/* The device did not delete a task: a the error */			\
	X(21, TASK_NOT_DELETED, "task-not-deleted", ERR)			\
	/* The device did not take a task's lists */				\
	X(22, TASK_LISTS, "task-lists", ERR)					\
	/* No task for a file: a the error (-ENOSPC: no free task id) */	\
	X(23, TASK_NOT_MADE, "task-not-made", WARN_RL)				\
	/* A submit got no memory: a the place (pvg_task.c's PVG_MEM_*), b bytes asked (0 the kernel's own to size), c its resources */ \
	X(24, SUBMIT_MEMORY, "submit-memory", WARN_RL)				\
	/* The device refused a command of the first ring: a its place */	\
	X(30, RING_REFUSED, "ring-refused", ERR)				\
	/* The device refused a command of a task's ring: a place, b ring, c 1 if no job lies there */ \
	X(31, CHILD_REFUSED, "child-refused", ERR)				\
	/* The first ring had no room: a bytes asked, b bytes not read */	\
	X(32, RING_FULL, "ring-full", NONE)					\
	/* A task's ring had no room: a ring, b 0 by its bytes, 1 by its jobs, c jobs */ \
	X(33, CHILD_FULL, "child-full", NONE)					\
	/* No stamp in time on the first ring: a the stamp, b ms waited */	\
	X(34, RING_TIMEOUT, "ring-timeout", ERR_RL)				\
	/* No stamp in time on a task's ring: a ring, b the command */		\
	X(35, CHILD_TIMEOUT, "child-timeout", ERR_RL)				\
	/* A stamp was there with no interrupt for it: a the stamp */		\
	X(36, LATE_STAMP, "late-stamp", WARN_RL)				\
	/* A task's ring was not defined: a ring, b the error, c descriptor */	\
	X(37, CHILD_NOT_MADE, "ring-not-defined", WARN)				\
	/* A ring was given up with work in flight: a ring */			\
	X(38, CHILD_GIVEN_UP, "ring-given-up", ERR)				\
	/* The device did not delete a ring: a ring, b the error */		\
	X(39, CHILD_NOT_DELETED, "ring-not-deleted", ERR)			\
	/* The device's fault register went up: a what it read */		\
	X(40, DEVICE_FAULT, "device-fault", NONE)				\
	/* What E31 refused: a the command's number, b its bytes, c the submit (0 the driver's own); the log has its first words */ \
	X(41, REFUSED_COMMAND, "refused-command", ERR_RL)			\
	/* The mapper did not answer a command: a the command, b the id */	\
	X(50, MAPPER_TIMEOUT, "mapper-timeout", ERR)				\
	/* The mapper refused a mapping: a the id, b its answer, c width */	\
	X(51, MAP_REFUSED, "map-refused", ERR)					\
	/* The mapper refused an unmapping: a the id, b its answer */		\
	X(52, UNMAP_REFUSED, "unmap-refused", ERR)				\
	/* A mapping stays the device's: a the id, b bytes left to it */	\
	X(53, MAPPING_HELD, "mapping-held", WARN)				\
	/* Memory the device cannot name: a its page number, b 0 device, 1 task, 2 mapper */ \
	X(54, MEMORY_UNUSABLE, "memory-unusable", ERR)				\
	/* A mode was not set: a width, b height, c the error */		\
	X(60, MODE_NOT_SET, "mode-not-set", ERR)				\
	/* The device's mode list was not acknowledged: a its number, b the error */ \
	X(61, MODES_NOT_ACKED, "modes-not-acked", WARN)				\
	/* The display did not start: a 1 no kernel task, 2 no state page, 3 no mode, b the error */ \
	X(62, DISPLAY_FAILED, "display-failed", ERR)				\
	/* The display was not let go: a 1 its page, 2 its kernel task, b the error */ \
	X(63, DISPLAY_HELD, "display-held", WARN)				\
	/* No memory for a picture: a 0 a frame's copy, 1 a black one, 2 the cursor's */ \
	X(64, PICTURE_MEMORY, "picture-memory", ERR_RL)				\
	/* The probe failed: a 1 version, 2 MSI, 3 interrupt, 4 first command, 5 display, b the error */ \
	X(70, PROBE_FAILED, "probe-failed", ERR)				\
	/* The firmware's framebuffer stayed: a the error */			\
	X(71, FIRMWARE_STAYS, "firmware-stays", WARN)

#define PVG_LOG_NONE		0
#define PVG_LOG_ERR		1
#define PVG_LOG_WARN		2
#define PVG_LOG_RL		4
#define PVG_LOG_ERR_RL		(PVG_LOG_ERR | PVG_LOG_RL)
#define PVG_LOG_WARN_RL		(PVG_LOG_WARN | PVG_LOG_RL)

enum pvg_code {
#define PVG_CODE_ENUM(number, id, name, log) PVG_##id = number,
	PVG_EVENT_LIST(PVG_CODE_ENUM)
#undef PVG_CODE_ENUM
};

/* Inline, so that a call with a constant code folds to the string. */
static inline const char *pvg_code_name(enum pvg_code code)
{
	switch (code) {
#define PVG_CODE_NAME(number, id, name, log) case PVG_##id: return name;
	PVG_EVENT_LIST(PVG_CODE_NAME)
#undef PVG_CODE_NAME
	}
	return "unknown";
}

static inline int pvg_code_log(enum pvg_code code)
{
	switch (code) {
#define PVG_CODE_LOG(number, id, name, log) case PVG_##id: return PVG_LOG_##log;
	PVG_EVENT_LIST(PVG_CODE_LOG)
#undef PVG_CODE_LOG
	}
	return PVG_LOG_NONE;
}

#endif
