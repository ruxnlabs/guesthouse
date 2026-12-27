// SPDX-License-Identifier: MIT
// The guest's kernel driver and the Mac's helper, as far as winemetal sees
// them. It answers creates as soon as it reads them, builds pipelines in ring
// order beside that, and runs a commit when all before it is done. What it is
// told in a wrong order, or finds overwritten before it was done with it, is a
// fault.
#ifndef STAND_IN_MAC_H
#define STAND_IN_MAC_H
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

extern _Atomic unsigned mac_build_ms;	// how long the next pipelines take
extern _Atomic unsigned mac_map_ms;	// how long it maps 8 MiB or more. It sleeps meanwhile
extern _Atomic uint64_t mac_blocked;	// reads nothing until this time, as in a slow library
extern _Atomic bool mac_hangs;		// for ever
extern _Atomic bool mac_forgets;	// to answer for new memory, and sleeps
extern _Atomic bool mac_gpu_hangs;	// no commit ends, but the Mac reads on
extern _Atomic unsigned mac_faults, mac_commits, mac_pipelines, mac_libraries;
extern _Atomic unsigned mac_textures, mac_heaps, mac_destroyed;	// made so far
extern _Atomic unsigned mac_ring_waits;	// how often a thread slept until the ring is read
extern _Atomic unsigned mac_region_asks;	// and asked for so far
extern _Atomic unsigned mac_regions;	// of the guest's memory, now
extern _Atomic unsigned log_failed;	// lines with FAILED
extern _Atomic bool process_ends;	// Windows has begun to end it
void mac_start(void);
unsigned mac_large_regions(void);	// that are not slabs or the staging ring
void mac_check_quiet(void);	// everything written was read, and all of it was done
#endif
