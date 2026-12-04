// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: function objects deleted when nothing needs them
// any more, so that a game's thousands of shader conversions do not use up
// the task's object numbers (r141, r142: every number taken after about
// 3,500 pipelines, then every pipeline refused). Before, a function's
// number and its library's memory were kept for the life of the process.
//
// What the device allows (harness tess scenes fdelafter, fdelwipe,
// fdelzero, 2026-12-01): a render pipeline keeps drawing after its
// functions are deleted and their library memory is wiped, but only once
// the pipeline has been used; the device makes a pipeline from its entry
// in the object list when a command buffer first names it, and with the
// function's entry gone by then the command buffer is refused.
//
// So each function number counts the pipelines made from it that no
// completed command buffer has named yet. A pipeline counts down when a
// command buffer that named it completes (the device has taken it), or when
// it is destroyed unused. A function is deleted when DXMT holds no handle
// to it and that count is zero; its library's memory is given back then,
// or when the library goes, whichever is later. Helper functions (made
// once, by name) are never deleted. RUXN_FUNCTION_DELETE=0 turns it off.
// Everything here runs under winemetal's lock.

#include "wm_internal.h"

struct function_state {
	uint32_t pending;	// pipelines made from it, not yet used or destroyed
	uint32_t handles;	// winemetal handles DXMT holds for it
	obj_handle_t library;	// the library it was made from, while it lives
	struct memory library_memory;	// the library's memory, once the library went
	bool live;		// a function of ours on the device
	bool owns_memory;	// library_memory is to be given back with it
};

static struct function_state states[TASK_NUMBERS_KEPT];

static bool deleting(void)
{
	static int on = -1;
	char value[4];

	if (on < 0)
		on = !(GetEnvironmentVariableA("RUXN_FUNCTION_DELETE", value, sizeof(value)) == 1 && value[0] == '0');
	return on != 0;
}

static struct function_state *state(uint32_t number)
{
	return number && number < TASK_NUMBERS_KEPT && states[number].live ? &states[number] : NULL;
}

static void maybe_delete(uint32_t number)
{
	struct function_state *s = state(number);
	struct object *l;

	if (!s || s->pending || s->handles || !deleting())
		return;
	if (!wm_destroy_task_object(number))
		return;
	s->live = false;
	// A library that lives on makes the function again when asked.
	l = s->library ? get(s->library, K_LIBRARY) : NULL;
	if (l && l->u.library.function == number)
		l->u.library.function = 0;
	if (s->owns_memory)
		wm_give_back(&s->library_memory);
	s->owns_memory = false;
	s->library = 0;
}

void wm_fn_made(uint32_t number, obj_handle_t library)
{
	if (!number || number >= TASK_NUMBERS_KEPT)
		return;
	memset(&states[number], 0, sizeof(states[number]));
	states[number].live = true;
	states[number].library = library;
}

void wm_fn_handle_added(uint32_t number)
{
	struct function_state *s = state(number);

	if (s)
		s->handles++;
}

void wm_fn_handle_gone(uint32_t number)
{
	struct function_state *s = state(number);

	if (s && s->handles) {
		s->handles--;
		maybe_delete(number);
	}
}

void wm_fn_pipeline_made(const uint32_t functions[2])
{
	unsigned i;

	for (i = 0; i < 2; i++) {
		struct function_state *s = state(functions[i]);

		if (s)
			s->pending++;
	}
}

void wm_fn_pipeline_done(const uint32_t functions[2])
{
	unsigned i;

	for (i = 0; i < 2; i++) {
		struct function_state *s = state(functions[i]);

		if (s && s->pending) {
			s->pending--;
			maybe_delete(functions[i]);
		}
	}
}

// A library's last handle went: its memory goes now, unless its function
// still needs it on the device.
void wm_fn_library_gone(obj_handle_t library, struct memory *memory, uint32_t function)
{
	struct function_state *s = state(function);

	if (s && s->library == library) {
		s->library = 0;
		s->library_memory = *memory;
		s->owns_memory = true;
		memory->chunk = NULL;
		maybe_delete(function);
		return;
	}
	wm_give_back(memory);
}
