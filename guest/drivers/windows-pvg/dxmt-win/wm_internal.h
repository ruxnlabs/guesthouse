// SPDX-License-Identifier: MIT
//
// What the parts of winemetal over ruxnpvg share: the constants, the object
// table and its kinds, the task's memory, and the helpers each part calls
// in another. Not for anything outside winemetal.dll.

#ifndef WM_INTERNAL_H
#define WM_INTERNAL_H

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <winioctl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#define WINEMETAL_API __declspec(dllexport)
#define WIN_EXPORT
#include "winemetal.h"
#include "airconv_public.h"
#include "ruxnpvg_ioctl.h"
#include "pvg_wire.h"
#include "pvg_wire_more.h"
#include "translate.h"
#include "winemetal_pvg.h"
#include "pvg_kmt.h"
#include "wm_kosm.h"



#define PAGE RUXNPVG_DEVICE_PAGE_SIZE
#define CHUNK_BYTES (4u << 20)          // buffer objects are made this big, or bigger for one object
#define COMMAND_BYTES (64u * PAGE)      // a command buffer's room for its segments (1 MiB)
#define MOST_SEGMENTS 16
#define MOST_SIGNALS 16
#ifdef _WIN64
#define MOST_OBJECTS 262144
#else
#define MOST_OBJECTS 65536
#endif
// Handles only the work of a frame takes (command buffers, encoders, pools,
// strings): a resource or state is refused while fewer than this many are
// left, so a draw never finds the table full (run rn83: the table filled
// with textures and the next frame's command buffers had no handle, which
// drew nothing and read back a wrong colour).
#define HANDLES_KEPT_FOR_WORK 1024
// As many buffer objects as the kernel gives a process (RUXNPVG_MAX_BOS);
// a task's 1 GiB holds about 251 chunks of 4 MiB and their tails, and the
// kernel refuses the next cleanly (64 stopped memgrow at 256 MB, rn81).
// 1024 for a task of up to 4 GiB (Parameters\TaskMiB, pvg.h).
#define MOST_CHUNKS 2048
#define MOST_WAITS 64
#define TASK_NUMBERS_KEPT 32768	// as many as a task has (the driver's TASK_MAX_OBJECTS)


#define CALLED()                                         \
	do {                                             \
		static LONG once;                        \
		if (wm_first_call(&once))                \
			pvg_log("called: %s", __func__); \
	} while (0)

// ---------------------------------------------------------------------
// Objects. A handle is an index into this table; nothing is ever freed
// (the task and its memory go when the process closes its handle).

enum kind {
	K_FREE,
	K_DEVICE,
	K_ARRAY,
	K_STRING,
	K_POOL,
	K_ERROR,
	K_QUEUE,
	K_COMMAND_BUFFER,
	K_ENCODER,
	K_BUFFER,
	K_TEXTURE,
	K_DATA,
	K_LIBRARY,
	K_FUNCTION,
	K_RENDER_PIPELINE,
	K_COMPUTE_PIPELINE,
	K_DEPTH_STENCIL,
	K_SAMPLER,
	K_EVENT,
	K_FENCE,
	K_LISTENER,
	K_PLACEHOLDER,
	K_SHADER,
	K_HEAP,
	K_RESIDENCY_SET,
	K_COUNTER_HEAP,
	K_OTHER,
};

// A buffer object of the driver's, with one object of kind 1 over all of
// it: every buffer DXMT asks for is a range of a chunk, named by the
// chunk's object and an offset, as KosmicKrisp's memory is one buffer over
// a heap. Its GPU address is the host's, from the placement list
// (wm_place.c).
struct chunk {
	ULONG handle;
	UCHAR *user;
	ULONG64 task_address;
	ULONG64 size, used;
	uint32_t number;	// the kind 1 object over the whole chunk
	ULONG64 gpu_address;	// the host's address of its first byte
	unsigned live;		// ranges handed out and not given back
	bool whole;		// made for one object bigger than CHUNK_BYTES (wm_memory.c)
	bool small_buf;		// packed with BUFFER_ALIGN (<= PAGE/2 buffers)
};

// What a range is for, counted while it lives (wm_memory.c).
enum wm_use { WM_USE_BUFFER, WM_USE_TEXTURE, WM_USE_COMMANDS, WM_USE_LIBRARY, WM_USE_HELPER, WM_USE_HEAP, WM_USES };

struct memory {
	struct chunk *chunk;
	ULONG64 offset;   // in the buffer object
	ULONG64 length;
	bool zeroed;	// handed out for the first time, so all zero (wm_memory.c)
	unsigned char use;	// an enum wm_use
};

struct command_buffer {
	obj_handle_t queue;
	char why[192];	// why it was not submitted, when an encoder of ours failed
	struct memory memory;
	struct pvg_wire wire;
	struct pvgx_resources resources;
	// The names its segments have declared since the last submit, each
	// one's flags the usage declared (wm_residency.c). Cleared with the list.
	struct pvgx_resources names;
	uint32_t last_pipeline;		// of the pass encoded last (wm_passprof.c)
	int last_kind;			// its kind (enum encoder_kind)
	ULONG64 segment_offset[MOST_SEGMENTS], segment_size[MOST_SEGMENTS];
	unsigned segments;
	obj_handle_t signal_event[MOST_SIGNALS];
	uint64_t signal_value[MOST_SIGNALS];
	unsigned signals;
	obj_handle_t open_encoder;
	bool failed, committed;
	bool in_flight;
	bool needs_global_residency;
	uint64_t stamp;
	uint64_t inline_low;	// bytes commands carry lie from here to the end (translate.c)
	enum WMTCommandBufferStatus status;
	// The buffers and textures its commands name, held until it is
	// done, as a Metal command buffer holds them: their memory must not
	// serve another object before the device has read it (wm_memory.c).
	obj_handle_t *held;
	unsigned held_count, held_room;
};

enum encoder_kind { E_RENDER, E_BLIT, E_COMPUTE };

struct encoder {
	obj_handle_t command_buffer;
	enum encoder_kind kind;
	struct pvgx_encoder x;
	struct pvg_wire before;   // the writer as it was before the segment began
	ULONG64 segment;
	bool ended;
	bool residency_done;
};

struct object {
	enum kind kind;
	LONG references;
	union {
		struct { char *text; } string;
		struct { obj_handle_t first; uint64_t count; } array;
		struct { obj_handle_t *held; unsigned count, room; obj_handle_t outer; } pool;
		struct { struct memory memory; uint32_t number; LONG fresh; obj_handle_t over; } buffer;
		struct {
			struct memory memory;
			uint32_t number;
			uint32_t view_number;	// over a surface: the view that has its resource id
			uint32_t listed;	// over a buffer or a level view: what command 67 lists
			uint32_t base, base_level;	// a view: the texture it views, and its first level
			uint32_t base_slice;		// and its first slice (a face of a cube)
			uint16_t device_levels;		// the levels the device has (wm_resources.c, compressed)
			uint64_t resource_id;	// the host's, from the placement list
			bool view;		// another texture's handle: its number is that one's
			bool own_view;		// a kind 8 object of its own (a view): deleted with it
			bool on_heap;		// a kind 2 texture placed on a K_HEAP
			obj_handle_t over;	// the buffer or heap it lies over, held, as Metal holds it
			// Depth32Float_Stencil8 is made as two textures the device
			// takes, depth and stencil: the stencil's number and memory.
			uint32_t stencil_number;
			struct memory stencil_memory;
			struct WMTTextureInfo info;
			bool surface;
			ULONG surface_handle;	// over a surface: the driver's handle of it
			bool named_once;	// a pass has declared it (wm_residency.c)
			// The submit that carries the last command that wrote it
			// (a copy into it); UINT64_MAX until that submit has a stamp.
			uint64_t written_stamp;
		} texture;
		struct {
			struct memory memory;	// the heap, from its aligned start
			struct memory given;	// what was allocated, given back
			uint32_t number;
			ULONG64 gpu_address;
			obj_handle_t *children;
			unsigned child_count, child_room;
		} heap;
		struct { obj_handle_t *items; unsigned count, room; bool dirty; } residency;
		struct { obj_handle_t *sets; unsigned set_count, set_room; } queue;
		struct { const void *data; uint64_t length; } data;
		struct { struct memory memory; bool placeholder; bool persistent_compute; uint32_t function; uint64_t name; } library;	// name: wm_passprof.c
		// A function has a number (made at creation, or a helper), or under
		// lazy pipelines only the library it is made from when needed.
		struct {
			uint32_t number;
			bool placeholder;
			bool persistent_compute;
			char placeholder_name[48];
			obj_handle_t library;	// held (wm_lazy.c)
		} function;
		struct {
			uint32_t number;	// 0 while it waits for its first use (wm_lazy.c)
			bool blending;
			bool used;
			bool persistent_compute;
			uint32_t functions[2];
			struct wm_lazy *lazy;	// the description kept until then
		} pipeline;
		char placeholder_name[48];
		struct { uint32_t number; } state;
		struct { uint64_t value; } event;
		struct { int which; } shader;   // 0 vertex, 1 pixel
		struct command_buffer *command_buffer;
		struct encoder *encoder;
		struct wm_kosm_obj kosm;
		struct wm_kosm_cb *kosm_cb;
		struct wm_kosm_enc *kosm_enc;
	} u;
};


#define MOST_POOLED_COMMAND_MEMORY 64

struct wait {
	obj_handle_t event;
	HANDLE handle;
	uint64_t value;
};

extern ULONG64 max_objects, max_resources, max_buffers, wm_task_bytes;
extern bool wm_own_ring;
extern CRITICAL_SECTION lock;
extern CONDITION_VARIABLE retire_cv;
extern volatile LONG fresh_buffer_count;
bool wm_in_flight_active(void);
uint64_t wm_last_submitted_stamp(void);
bool wm_on_retire_thread(void);
bool wm_defer_destroy(obj_handle_t h);
void wm_retire_deferred(uint64_t up_to_stamp);
bool wm_has_deferred_destroys(void);
void wm_drain_in_flight(void);
void wm_destroy_object(obj_handle_t h);
bool wm_process_ending(void);	// the process is shutting down its DLLs
void note_once(const char *what);
void note_first(const char *what);
void wm_note_refused(const char *kind, const char *why);
void wm_umd_line(const char *line);
// wm_trace.c: the driver's frame trace (every drop and refusal of the frame).
bool wm_tracing(void);
void wm_trace_place(const char *where);
void wm_trace_say(const char *kind, const char *what);
bool allocate(ULONG64 length, enum wm_use use, struct memory *out);
bool allocate_alone(ULONG64 length, enum wm_use use, struct memory *out);
bool allocate_aligned(ULONG64 length, enum wm_use use, ULONG64 align, struct memory *out);
void *address(const struct memory *m);
void wm_give_back(struct memory *m);
void wm_hold(struct command_buffer *cb, obj_handle_t h);
void wm_let_go(struct command_buffer *cb);
uint32_t wm_depth_format(uint32_t format);
uint32_t wm_stencil_format(uint32_t format);
uint64_t wm_allocated_bytes(void);
void wm_memory_say_live(void);
bool wm_destroy_task_object(uint32_t number);
// wm_census.c: live task objects by kind.
void wm_census_made(uint32_t number, ULONG kind, const void *tail, ULONG tail_size);
void wm_census_deleted(uint32_t number);
void wm_census(char *out, size_t size);
const char *wm_census_not_resource(uint32_t number);
// wm_statecache.c: one task object per distinct sampler or depth-stencil state.
uint32_t wm_state_shared(unsigned kind, const void *descriptor, size_t size, uint64_t *resource_id);
void wm_state_made(unsigned kind, const void *descriptor, size_t size, uint32_t number, uint64_t resource_id);
bool wm_state_release(uint32_t number);
// wm_lazy.c: pipelines and functions put on the device at first use.
struct wm_lazy;
bool wm_lazy_on(void);
unsigned wm_lazy_waiting(void);
obj_handle_t wm_lazy_function(obj_handle_t library);
obj_handle_t wm_lazy_render(const struct WMTRenderPipelineInfo *info, const struct pvg_wire_render_pipeline *pipeline,
			    bool blending, obj_handle_t *err_out);
obj_handle_t wm_lazy_compute(obj_handle_t function);
obj_handle_t wm_no_attachment_target(void *context, uint32_t width, uint32_t height, const char **why);
bool wm_lazy_make(obj_handle_t h);
void wm_lazy_destroyed(struct object *o);
void wm_release(obj_handle_t h);	// NSObject_release under the lock
// wm_fndelete.c: function objects deleted once no pipeline needs them.
void wm_fn_made(uint32_t number, obj_handle_t library);
void wm_fn_handle_added(uint32_t number);
void wm_fn_handle_gone(uint32_t number);
void wm_fn_pipeline_made(const uint32_t functions[2]);
void wm_fn_pipeline_done(const uint32_t functions[2]);
void wm_fn_library_gone(obj_handle_t library, struct memory *memory, uint32_t function);
uint32_t wm_numbers_taken(void);	// the highest number handed out so far
unsigned wm_chunk_index(const struct chunk *c);
void wm_memory_report(void);
bool create_object(uint32_t number, ULONG kind, const struct memory *m, ULONG flags, const void *tail,
			  ULONG tail_size);
extern uint32_t free_numbers[TASK_NUMBERS_KEPT];
extern unsigned free_number_count;
extern struct object objects[MOST_OBJECTS];
extern unsigned object_count;
obj_handle_t new_object(enum kind kind);
struct object *get(obj_handle_t handle, enum kind kind);
obj_handle_t new_string(const char *text);
void set_error(obj_handle_t *out, const char *text);
// wm_pipelog.c: refused pipelines described and kept (RUXNUMD_SHADER_DUMP).
extern LONG wm_last_status;	// the status of the last control that failed
struct WMTRenderPipelineInfo;
void wm_pipelog_library(uint32_t number, const void *library, size_t length);
void wm_pipelog_refused(obj_handle_t *err_out, const char *why, const struct WMTRenderPipelineInfo *info,
			uint32_t vertex, uint32_t fragment, const void *description, size_t length);
extern struct memory command_memory[MOST_POOLED_COMMAND_MEMORY];
extern unsigned command_memory_count;
void give_back_command_memory(struct command_buffer *cb);
void autorelease(obj_handle_t h);
extern struct wait waits[MOST_WAITS];
void set_event_value(obj_handle_t event, uint64_t value);
bool submit(struct command_buffer *cb);
extern ULONG64 committed;
extern ULONG64 objects_destroyed;
unsigned wm_free_handle_count(void);
void wm_say_live_now_and_then(void);

// wm_helpers.c: DXMT's helper functions this build has, by name.
uint32_t wm_helper_function(const char *name);

// wm_resources.c + wm_heap.c + wm_residency.c helpers (under lock).
bool wm_device_texture(const struct WMTTextureInfo *info, struct pvg_wire_texture *texture);
size_t wm_texture_describe(UCHAR *description, size_t size, uint32_t number, const struct pvg_wire_texture *texture,
			   uint32_t format, uint64_t *bytes);
bool wm_texture_memory_zero(const struct memory *m);
bool wm_stencil_half(const struct pvg_wire_texture *depth, uint32_t *number, struct memory *m);
uint32_t wm_cube_array_view(uint32_t base_number, const struct pvg_wire_texture *texture, uint64_t *id_inout);
void wm_heap_detach(obj_handle_t heap_h, obj_handle_t child_h);
void wm_heap_destroy(struct object *o);
void wm_residency_destroy(struct object *o);
void wm_queue_destroy(struct object *o);
void wm_residency_apply(struct command_buffer *cb);
void wm_residency_submitted(uint64_t stamp);
void wm_residency_retired(uint64_t stamp);
void wm_residency_say(void);
// wm_passprof.c: the device's time by pipeline (RUXN_PASS_PROFILE=FILE).
void wm_passprof_compiled(const void *library, size_t length, uint64_t dxbc1, uint64_t dxbc2);
uint64_t wm_passprof_name(const void *library, size_t length);
void wm_passprof_function(uint32_t number, uint64_t library_name);
void wm_passprof_pipeline(uint32_t number, uint32_t function0, uint32_t function1);
uint64_t wm_passprof_shader(uint32_t number);
// wm_capture.c: one dispatch of a compute shader kept as files (RUXN_CAPTURE_CS).
bool wm_capture_compute(struct encoder *e, const struct wmtcmd_base *head);
// wm_commands.c, for it: what is encoded goes to the device and is waited for; a new compute segment begins.
void wm_commands_cut(struct encoder *e);
UCHAR *wm_memory_at(ULONG64 gpu_address, ULONG64 *room);
struct encoder;
uint32_t wm_passprof_pass(const struct encoder *e);
void wm_passprof_queued(uint64_t stamp, uint32_t pipeline);
void wm_passprof_retired(uint64_t stamp);
void wm_passprof_say(void);
bool wm_passprof_alone(void);
unsigned wm_residency_passes_a_submit(void);
bool wm_submit_is_full(const struct command_buffer *cb, int next);	// next: enum encoder_kind
void wm_residency_encode_pass(struct command_buffer *cb, struct encoder *e,
			      const struct wmtcmd_base *cmd_head);
void wm_say_before_sending(const struct command_buffer *cb);
void wm_say_listed_non_resources(const struct command_buffer *cb);
uint32_t wm_persistent_max_groups(void);

#endif
