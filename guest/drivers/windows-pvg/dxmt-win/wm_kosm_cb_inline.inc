// SPDX-License-Identifier: MIT
//
// Per-command-buffer 64 KiB inline upload arena for winemetal Kosmodrom
// command buffers (eliminates per-Set*Bytes global lock acquisitions and
// retires each chunk once on CB completion/destruction). Included by wm_kosm_cb.c.

static bool alloc_cb_slab(struct wm_kosm_cb *cb, uint32_t length, uint32_t *reg_out,
			  uint32_t *off_out, uint64_t *gpu_out, void **va_out)
{
	uint32_t len = length ? length : 16;
	struct wm_kosm_slab *slab = NULL;
	uint32_t reg = 0, off = 0, alloc_sz = 0;
	uint64_t gpu = 0;
	void *va = NULL;
	bool got;

	EnterCriticalSection(&lock);
	got = wm_kosm_shared_alloc(len, 256, false, &slab, &reg, &off, &alloc_sz, &gpu, &va);
	LeaveCriticalSection(&lock);
	if (!got) {
		wm_kosm_fail_cb(cb, "out of shared inline bytes");
		return false;
	}
	if (cb->inline_count == cb->inline_cap) {
		struct kosm_inline_rec *more = grow_records(cb->inlines, &cb->first_inline,
							    &cb->inline_cap, MAX_INLINE_RECS_INIT,
							    sizeof(*more));

		if (!more) {
			EnterCriticalSection(&lock);
			wm_kosm_shared_free_deferred(slab, off, alloc_sz, wm_kosm_last_commit());
			LeaveCriticalSection(&lock);
			wm_kosm_fail_cb(cb, "out of memory for inline list");
			return false;
		}
		cb->inlines = more;
	}
	cb->inlines[cb->inline_count].slab = slab;
	cb->inlines[cb->inline_count].offset = off;
	cb->inlines[cb->inline_count].alloc_size = alloc_sz;
	cb->inline_count++;
	if (reg_out)
		*reg_out = reg;
	if (off_out)
		*off_out = off;
	if (gpu_out)
		*gpu_out = gpu;
	if (va_out)
		*va_out = va;
	return true;
}

static bool alloc_cb_inline(struct wm_kosm_cb *cb, uint32_t length, uint32_t *reg_out,
			    uint32_t *off_out, uint64_t *gpu_out, void **va_out)
{
	uint32_t len = length ? length : 16u;
	uint32_t need;

	if (len > UINT32_MAX - 255u) {
		wm_kosm_fail_cb(cb, "inline allocation size overflow");
		return false;
	}
	need = (len + 255u) & ~255u;
	if (need > WM_KOSM_INLINE_CHUNK_BYTES)
		return alloc_cb_slab(cb, len, reg_out, off_out, gpu_out, va_out);
	if (need > cb->inline_cur_cap - cb->inline_cur_used) {
		uint32_t reg = 0, off = 0;
		uint64_t gpu = 0;
		void *va = NULL;

		if (!alloc_cb_slab(cb, WM_KOSM_INLINE_CHUNK_BYTES, &reg, &off, &gpu, &va))
			return false;
		cb->inline_cur_reg = reg;
		cb->inline_cur_off = off;
		cb->inline_cur_cap = WM_KOSM_INLINE_CHUNK_BYTES;
		cb->inline_cur_used = 0;
		cb->inline_cur_gpu = gpu;
		cb->inline_cur_va = (uint8_t *)va;
	}
	uint32_t cur = cb->inline_cur_used;

	cb->inline_cur_used += need;
	if (reg_out)
		*reg_out = cb->inline_cur_reg;
	if (off_out)
		*off_out = cb->inline_cur_off + cur;
	if (gpu_out)
		*gpu_out = cb->inline_cur_gpu + cur;
	if (va_out)
		*va_out = cb->inline_cur_va + cur;
	return true;
}

bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *bytes, uint64_t length,
				uint64_t *gpu_out)
{
	void *va = NULL;

	if ((!bytes && length) || length > UINT32_MAX - 255u)
		return false;
	if (!alloc_cb_inline(cb, (uint32_t)length, NULL, NULL, gpu_out, &va))
		return false;
	if (length)
		memcpy(va, bytes, (size_t)length);
	return true;
}

bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref_out)
{
	uint32_t reg = 0, off = 0;

	if (!alloc_cb_inline(cb, length, &reg, &off, NULL, NULL))
		return false;
	ref_out->region = reg;
	ref_out->offset = off;
	return true;
}
