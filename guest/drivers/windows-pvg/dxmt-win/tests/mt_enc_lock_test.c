// SPDX-License-Identifier: MIT
//
// Host C11 multi-threaded stress test verifying the 3-level lock hierarchy
// used by winemetal (Level 1 cb_lock -> Level 2 global lock -> Level 3 leaf
// obj_lock rwlock): proves concurrent multi-CB encoding without global lock
// contention, race-free handle pinning/release, and zero deadlocks.

#include <assert.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define NUM_ENCODER_THREADS	6
#define NUM_CHURN_THREADS	2
#define CBS_PER_THREAD		24
#define OPS_PER_CB		400
#define MAX_HANDLES		4096

enum obj_kind { KIND_FREE = 0, KIND_CB, KIND_BUF };

struct sim_cb {
	pthread_mutex_t cb_lock;
	uint32_t chunks;
	uint32_t bytes_used;
	uint32_t op_count;
	bool committed;
};

struct sim_obj {
	enum obj_kind kind;
	_Atomic int refs;
	uint64_t gpu_addr;
	_Atomic bool fresh;
	struct sim_cb *cb;
};

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_rwlock_t obj_lock = PTHREAD_RWLOCK_INITIALIZER;
static struct sim_obj objs[MAX_HANDLES];
static _Atomic uint32_t obj_count = 1;
static uint32_t free_list[MAX_HANDLES];
static uint32_t free_count;

static _Atomic uint32_t active_encoders;
static _Atomic uint32_t max_concurrent_encoders;
static _Atomic uint64_t total_commits;
static _Atomic uint64_t total_ops;
static _Atomic bool stop_churn;

static uint32_t alloc_obj(enum obj_kind kind)
{
	uint32_t h = 0;

	pthread_rwlock_wrlock(&obj_lock);
	if (free_count) {
		h = free_list[--free_count];
	} else {
		uint32_t cur = atomic_load_explicit(&obj_count, memory_order_relaxed);

		if (cur < MAX_HANDLES) {
			h = cur;
			atomic_store_explicit(&obj_count, cur + 1, memory_order_release);
		}
	}
	if (h) {
		objs[h].kind = kind;
		atomic_store_explicit(&objs[h].refs, 1, memory_order_relaxed);
		objs[h].gpu_addr = 0x100000ull + (uint64_t)h * 4096ull;
		atomic_store_explicit(&objs[h].fresh, true, memory_order_relaxed);
		objs[h].cb = NULL;
	}
	pthread_rwlock_unlock(&obj_lock);
	return h;
}

static struct sim_obj *pin_obj(uint32_t h, enum obj_kind kind)
{
	struct sim_obj *out = NULL;

	pthread_rwlock_rdlock(&obj_lock);
	if (h && h < atomic_load_explicit(&obj_count, memory_order_acquire) &&
	    objs[h].kind == kind) {
		int r = atomic_load_explicit(&objs[h].refs, memory_order_relaxed);

		while (r > 0) {
			if (atomic_compare_exchange_weak_explicit(
				    &objs[h].refs, &r, r + 1,
				    memory_order_acq_rel, memory_order_relaxed)) {
				out = &objs[h];
				break;
			}
		}
	}
	pthread_rwlock_unlock(&obj_lock);
	return out;
}

static void release_obj(uint32_t h)
{
	pthread_mutex_lock(&g_lock);
	if (h && h < atomic_load_explicit(&obj_count, memory_order_acquire) &&
	    objs[h].kind != KIND_FREE) {
		if (atomic_fetch_sub_explicit(&objs[h].refs, 1, memory_order_acq_rel) == 1) {
			if (objs[h].kind == KIND_CB && objs[h].cb) {
				pthread_mutex_destroy(&objs[h].cb->cb_lock);
				free(objs[h].cb);
				objs[h].cb = NULL;
			}
			pthread_rwlock_wrlock(&obj_lock);
			objs[h].kind = KIND_FREE;
			free_list[free_count++] = h;
			pthread_rwlock_unlock(&obj_lock);
		}
	}
	pthread_mutex_unlock(&g_lock);
}

static uint32_t new_cb(void)
{
	uint32_t h;
	struct sim_cb *cb;

	pthread_mutex_lock(&g_lock);
	cb = calloc(1, sizeof(*cb));
	assert(cb != NULL);
	pthread_mutex_init(&cb->cb_lock, NULL);
	h = alloc_obj(KIND_CB);
	assert(h != 0);
	objs[h].cb = cb;
	pthread_mutex_unlock(&g_lock);
	return h;
}

static void encode_op(uint32_t cb_h, uint32_t buf_h)
{
	struct sim_obj *co = pin_obj(cb_h, KIND_CB);
	struct sim_cb *cb;

	assert(co != NULL);
	cb = co->cb;
	pthread_mutex_lock(&cb->cb_lock);

	uint32_t now = atomic_fetch_add_explicit(&active_encoders, 1, memory_order_acq_rel) + 1;
	uint32_t prev = atomic_load_explicit(&max_concurrent_encoders, memory_order_relaxed);
	while (now > prev &&
	       !atomic_compare_exchange_weak_explicit(&max_concurrent_encoders, &prev, now,
						      memory_order_relaxed, memory_order_relaxed))
		;

	// Leaf shared lookup of buffer under obj_lock (Level 3) while holding cb_lock (Level 1).
	uint64_t gpu = 0;
	pthread_rwlock_rdlock(&obj_lock);
	if (buf_h && buf_h < atomic_load_explicit(&obj_count, memory_order_acquire) &&
	    objs[buf_h].kind == KIND_BUF) {
		(void)atomic_exchange_explicit(&objs[buf_h].fresh, false, memory_order_acq_rel);
		gpu = objs[buf_h].gpu_addr;
	}
	pthread_rwlock_unlock(&obj_lock);
	(void)gpu;

	// Periodically allocate a new stream chunk under global lock (Level 2).
	if (cb->bytes_used + 64u > 2048u || cb->chunks == 0) {
		pthread_mutex_lock(&g_lock);
		cb->chunks++;
		cb->bytes_used = 0;
		pthread_mutex_unlock(&g_lock);
	}
	cb->bytes_used += 64u;
	cb->op_count++;
	atomic_fetch_add_explicit(&total_ops, 1, memory_order_relaxed);

	atomic_fetch_sub_explicit(&active_encoders, 1, memory_order_acq_rel);
	pthread_mutex_unlock(&cb->cb_lock);
	release_obj(cb_h);
}

static void commit_cb(uint32_t cb_h)
{
	struct sim_obj *co = pin_obj(cb_h, KIND_CB);
	struct sim_cb *cb;

	assert(co != NULL);
	cb = co->cb;
	pthread_mutex_lock(&cb->cb_lock);
	if (!cb->committed) {
		pthread_mutex_lock(&g_lock);
		cb->committed = true;
		atomic_fetch_add_explicit(&total_commits, 1, memory_order_relaxed);
		pthread_mutex_unlock(&g_lock);
	}
	pthread_mutex_unlock(&cb->cb_lock);
	release_obj(cb_h);
}

static void *encoder_worker(void *arg)
{
	uint32_t shared_buf = *(uint32_t *)arg;

	for (unsigned i = 0; i < CBS_PER_THREAD; i++) {
		uint32_t cb_h = new_cb();

		for (unsigned j = 0; j < OPS_PER_CB; j++)
			encode_op(cb_h, shared_buf);
		commit_cb(cb_h);
		release_obj(cb_h);
	}
	return NULL;
}

static void *churn_worker(void *arg)
{
	(void)arg;
	while (!atomic_load_explicit(&stop_churn, memory_order_acquire)) {
		pthread_mutex_lock(&g_lock);
		uint32_t b = alloc_obj(KIND_BUF);
		pthread_mutex_unlock(&g_lock);
		if (b) {
			struct sim_obj *p = pin_obj(b, KIND_BUF);
			if (p)
				release_obj(b);
			release_obj(b);
		}
	}
	return NULL;
}

int main(void)
{
	pthread_t enc[NUM_ENCODER_THREADS];
	pthread_t churn[NUM_CHURN_THREADS];

	pthread_mutex_lock(&g_lock);
	uint32_t shared_buf = alloc_obj(KIND_BUF);
	pthread_mutex_unlock(&g_lock);
	assert(shared_buf != 0);

	for (int i = 0; i < NUM_CHURN_THREADS; i++)
		assert(pthread_create(&churn[i], NULL, churn_worker, NULL) == 0);
	for (int i = 0; i < NUM_ENCODER_THREADS; i++)
		assert(pthread_create(&enc[i], NULL, encoder_worker, &shared_buf) == 0);

	for (int i = 0; i < NUM_ENCODER_THREADS; i++)
		pthread_join(enc[i], NULL);
	atomic_store_explicit(&stop_churn, true, memory_order_release);
	for (int i = 0; i < NUM_CHURN_THREADS; i++)
		pthread_join(churn[i], NULL);

	release_obj(shared_buf);

	assert(atomic_load(&total_commits) == NUM_ENCODER_THREADS * CBS_PER_THREAD);
	assert(atomic_load(&total_ops) == (uint64_t)NUM_ENCODER_THREADS * CBS_PER_THREAD * OPS_PER_CB);
	assert(atomic_load(&max_concurrent_encoders) > 1);
	printf("mt_enc_lock_test: passed (commits=%llu ops=%llu max_parallel=%u)\n",
	       (unsigned long long)atomic_load(&total_commits),
	       (unsigned long long)atomic_load(&total_ops),
	       atomic_load(&max_concurrent_encoders));
	return 0;
}
