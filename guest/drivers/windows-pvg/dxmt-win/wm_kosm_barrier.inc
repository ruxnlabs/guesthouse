// SPDX-License-Identifier: MIT
//
// Pass-barrier policy and deferred-fence tracking for winemetal Kosmodrom
// command buffers. Included by wm_kosm_cb.c.
//
// RUXN_KOSM_PASS_BARRIERS modes:
//   "0"      - inter-encoder pass barriers disabled (diagnostic mode; initial
//              cross-CB entry barriers remain enabled).
//   "legacy" - unconditional KOSM_BARRIER_QUEUE_STAGES on every pass transition
//              (exact pre-optimization behavior for A/B comparison).
//   default  - ("1" / unset) guest-deferred consumer KOSM_BARRIER_QUEUE_STAGES,
//              narrowed producer stage masks, split dispatch vs blit consumer
//              tracking, empty-encoder elision, and WaitForFence/UpdateFence
//              elision. Never emits producer KOSM_BARRIER_STAGES.

static int pass_barriers_mode_cached = -1;

static bool barrier_mode_is_legacy(const char *v)
{
	static const char legacy[] = "legacy";

	for (unsigned i = 0; i < 6; i++)
		if (((unsigned char)v[i] | 0x20u) != (unsigned char)legacy[i])
			return false;
	return v[6] == '\0';
}

enum wm_kosm_barrier_mode wm_kosm_pass_barriers_mode(void)
{
	int m = __atomic_load_n(&pass_barriers_mode_cached, __ATOMIC_ACQUIRE);

	if (m < 0) {
		char v[16];
		DWORD n = GetEnvironmentVariableA("RUXN_KOSM_PASS_BARRIERS", v, sizeof(v));

		if (n == 1 && v[0] == '0')
			m = WM_BARRIER_MODE_OFF;
		else if (n == 6 && barrier_mode_is_legacy(v))
			m = WM_BARRIER_MODE_LEGACY;
		else
			m = WM_BARRIER_MODE_OPT;
		__atomic_store_n(&pass_barriers_mode_cached, m, __ATOMIC_RELEASE);
	}
	return (enum wm_kosm_barrier_mode)m;
}

static uint32_t render_stage_mask(void)
{
	return (wm_kosm_has_mesh() && wm_kosm_any_mesh_used())
		? (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT |
		   KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH)
		: (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static const uint32_t k_compute_stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;

static uint32_t *pending_slot(struct wm_kosm_cb *cb, uint8_t kind)
{
	if (kind == 0)
		return &cb->pending_for_render;
	if (kind == 1)
		return &cb->pending_for_blit;
	return &cb->pending_for_dispatch;
}

static uint32_t *fence_slot(struct wm_kosm_cb *cb, uint8_t kind)
{
	if (kind == 0)
		return &cb->fence_after_render;
	if (kind == 1)
		return &cb->fence_after_blit;
	return &cb->fence_after_dispatch;
}

static uint32_t consumer_stages(uint8_t kind)
{
	if (kind == 0)
		return render_stage_mask();
	if (kind == 1)
		return KOSM_MTL_STAGE_BLIT;
	return KOSM_MTL_STAGE_DISPATCH;
}

static void barrier_promote_deferred_fence(struct wm_kosm_cb *cb)
{
	cb->pending_for_render |= cb->fence_after_render;
	cb->pending_for_dispatch |= cb->fence_after_dispatch;
	cb->pending_for_blit |= cb->fence_after_blit;
	cb->fence_after_render = 0;
	cb->fence_after_dispatch = 0;
	cb->fence_after_blit = 0;
	cb->last_fence_id = 0;
}

static bool enc_waited_last_fence(const struct wm_kosm_enc *e)
{
	const struct wm_kosm_cb *cb = e->cb;

	if (cb->last_fence_id == 0 || e->waited_fence_id != cb->last_fence_id)
		return false;
	if (e->kind == 0) {
		uint32_t need = render_stage_mask() & ~KOSM_MTL_STAGE_FRAGMENT;

		return (e->waited_fence_stages & need) == need;
	}
	if (e->kind == 1)
		return (e->waited_fence_stages & KOSM_MTL_STAGE_BLIT) != 0;
	return (e->waited_fence_stages & KOSM_MTL_STAGE_DISPATCH) != 0;
}

static void barrier_begin_render(struct wm_kosm_cb *cb, struct wm_kosm_enc *e)
{
	if (cb->barrier_mode == WM_BARRIER_MODE_OPT) {
		// Emit entry barrier for Clear/Resolve or Load/Store passes, but keep
		// pending_for_render intact until a real GPU op (or clear/resolve end)
		// so an empty Load+Store pass cannot drop barriers for a later encoder.
		if ((e->has_clear_or_resolve || e->has_load_or_store) &&
		    cb->pending_for_render != 0) {
			uint32_t need = render_stage_mask();

			if ((need & ~e->flushed_pending_stages) != 0) {
				wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
						     cb->pending_for_render, need);
				e->flushed_pending_stages |= need;
				e->flushed_pending_after |= cb->pending_for_render;
			}
		}
		return;
	}
	uint32_t after = cb->pending_for_render;

	cb->pending_for_render = 0;
	if (after)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES, after, render_stage_mask());
}

static void barrier_begin_compute_or_blit(struct wm_kosm_cb *cb, struct wm_kosm_enc *e)
{
	if (cb->barrier_mode == WM_BARRIER_MODE_OPT) {
		// Defer until wm_kosm_barrier_before_op() so empty compute/blit
		// encoders never consume pending_for_* or fence_after_*.
		(void)e;
		return;
	}
	uint32_t after = cb->pending_for_dispatch | cb->pending_for_blit;

	cb->pending_for_dispatch = 0;
	cb->pending_for_blit = 0;
	if (after)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES, after, k_compute_stages);
}

void wm_kosm_barrier_note_wait_fence(struct wm_kosm_enc *e, uint32_t fence_id, uint32_t stages)
{
	struct wm_kosm_cb *cb = e->cb;

	if (!fence_id || e->gpu_ops > 0 || cb->barrier_mode != WM_BARRIER_MODE_OPT)
		return;
	if (cb->last_fence_id == 0 || fence_id != cb->last_fence_id)
		return;
	if (e->waited_fence_id == fence_id) {
		e->waited_fence_stages |= stages;
	} else {
		e->waited_fence_id = fence_id;
		e->waited_fence_stages = stages;
	}
}

void wm_kosm_barrier_before_update_fence(struct wm_kosm_enc *e, uint32_t fence_id)
{
	struct wm_kosm_cb *cb = e->cb;

	if (!fence_id || cb->barrier_mode != WM_BARRIER_MODE_OPT)
		return;
	if (e->kind == 0 && !e->gpu_ops &&
	    (e->has_clear_or_resolve || e->has_load_or_store) &&
	    cb->last_fence_id != 0 && !enc_waited_last_fence(e) &&
	    cb->fence_after_render != 0) {
		uint32_t rs = render_stage_mask();

		if ((rs & ~e->flushed_fence_stages) != 0) {
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
					     cb->fence_after_render, rs);
			e->flushed_fence_stages |= rs;
			e->flushed_fence_after |= cb->fence_after_render;
		}
	}
	if (cb->last_fence_id != 0 && fence_id == cb->last_fence_id &&
	    !enc_waited_last_fence(e) && !(e->gpu_ops > 0 && e->flushed_fence_stages)) {
		barrier_promote_deferred_fence(cb);
		e->promoted_fence = true;
	}
}

void wm_kosm_barrier_note_update_fence(struct wm_kosm_enc *e, uint32_t fence_id, uint32_t stages)
{
	if (!fence_id)
		return;
	if (e->trailing_fence_id == fence_id) {
		e->trailing_fence_stages |= stages;
	} else {
		e->trailing_fence_id = fence_id;
		e->trailing_fence_stages = stages;
	}
}

void wm_kosm_barrier_before_op(struct wm_kosm_enc *e)
{
	struct wm_kosm_cb *cb = e->cb;

	if (cb->barrier_mode == WM_BARRIER_MODE_OPT) {
		if (e->gpu_ops == 0) {
			uint32_t *pslot = pending_slot(cb, e->kind);
			uint32_t *fslot = fence_slot(cb, e->kind);
			uint32_t need = consumer_stages(e->kind);
			uint32_t wait_after = 0;

			if (*pslot != 0) {
				e->flushed_pending_after |= *pslot;
				if ((need & ~e->flushed_pending_stages) != 0) {
					wait_after |= *pslot;
					e->flushed_pending_stages |= need;
				}
			}
			*pslot = 0;
			if (cb->last_fence_id != 0 && !enc_waited_last_fence(e) && *fslot != 0) {
				e->flushed_fence_after |= *fslot;
				if ((need & ~e->flushed_fence_stages) != 0) {
					wait_after |= *fslot;
					e->flushed_fence_stages |= need;
				}
			}
			if (wait_after)
				wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
						     wait_after, need);
		} else if (e->kind == 0) {
			// Handle mid-encoder mesh activation after an earlier non-mesh draw.
			uint32_t need = render_stage_mask();
			uint32_t wait_after = 0;

			if (e->flushed_pending_after != 0 &&
			    (need & ~e->flushed_pending_stages) != 0) {
				wait_after |= e->flushed_pending_after;
				e->flushed_pending_stages |= need;
			}
			if (e->flushed_fence_after != 0 && !enc_waited_last_fence(e) &&
			    (need & ~e->flushed_fence_stages) != 0) {
				wait_after |= e->flushed_fence_after;
				e->flushed_fence_stages |= need;
			}
			if (cb->last_fence_id != 0 && !enc_waited_last_fence(e) &&
			    cb->fence_after_render != 0 &&
			    (need & ~e->flushed_fence_stages) != 0) {
				wait_after |= cb->fence_after_render;
				e->flushed_fence_after |= cb->fence_after_render;
				e->flushed_fence_stages |= need;
			}
			if (wait_after)
				wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
						     wait_after, need);
		}
	}
	e->trailing_fence_id = 0;
	e->trailing_fence_stages = 0;
	e->gpu_ops++;
}

static uint32_t render_producer_stages(const struct wm_kosm_enc *e)
{
	if (e->gpu_ops == 0)
		return e->has_clear_or_resolve ? KOSM_MTL_STAGE_FRAGMENT : 0u;
	if (e->has_exact_use) {
		uint32_t after = KOSM_MTL_STAGE_FRAGMENT;

		if (e->has_write_vs)
			after |= KOSM_MTL_STAGE_VERTEX;
		if (e->used_mesh_ops && (e->has_write_vs || e->has_write_om))
			after |= KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH;
		return after;
	}
	uint32_t after = KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT;

	if (e->used_mesh_ops)
		after |= KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH;
	return after;
}

static void barrier_end_enc(struct wm_kosm_cb *cb, struct wm_kosm_enc *e)
{
	enum wm_kosm_barrier_mode mode = (enum wm_kosm_barrier_mode)cb->barrier_mode;

	if (mode == WM_BARRIER_MODE_OFF)
		return;
	if (mode == WM_BARRIER_MODE_LEGACY) {
		if (e->kind == 0) {
			uint32_t rs = render_stage_mask();

			cb->pending_for_render |= rs;
			cb->pending_for_dispatch |= rs;
			cb->pending_for_blit |= rs;
		} else if (e->sub_ops > 0) {
			cb->pending_for_render |= k_compute_stages;
			cb->pending_for_dispatch |= k_compute_stages;
			cb->pending_for_blit |= k_compute_stages;
		}
		return;
	}
	uint32_t after = 0;

	if (e->kind == 0)
		after = render_producer_stages(e);
	else if (e->kind == 1)
		after = e->gpu_ops > 0 ? KOSM_MTL_STAGE_BLIT : 0u;
	else
		after = (e->gpu_ops > 0 ? KOSM_MTL_STAGE_DISPATCH : 0u) |
			(e->as_barrier ? KOSM_MTL_STAGE_AS : 0u);

	if (!after) {
		if (e->kind == 0 && e->has_load_or_store) {
			// Preserve pending_for_render and fence_after_render in case a
			// no-op pass is elided, while ordering against prior deferred
			// writes and publishing FRAGMENT for subsequent passes.
			if (cb->last_fence_id != 0 && !enc_waited_last_fence(e) &&
			    cb->fence_after_render != 0) {
				uint32_t rs = render_stage_mask();

				if ((rs & ~e->flushed_fence_stages) != 0) {
					wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
							     cb->fence_after_render, rs);
					e->flushed_fence_stages |= rs;
					e->flushed_fence_after |= cb->fence_after_render;
				}
			}
			if (e->trailing_fence_id != 0 &&
			    e->trailing_fence_id == cb->last_fence_id &&
			    !enc_waited_last_fence(e)) {
				barrier_promote_deferred_fence(cb);
				e->promoted_fence = true;
			}
			if (e->trailing_fence_id != 0 &&
			    e->trailing_fence_id == cb->last_fence_id &&
			    (e->trailing_fence_stages & KOSM_MTL_STAGE_FRAGMENT) &&
			    enc_waited_last_fence(e)) {
				cb->fence_after_render |= KOSM_MTL_STAGE_FRAGMENT;
				cb->fence_after_dispatch |= KOSM_MTL_STAGE_FRAGMENT;
				cb->fence_after_blit |= KOSM_MTL_STAGE_FRAGMENT;
			} else {
				cb->pending_for_render |= KOSM_MTL_STAGE_FRAGMENT;
				cb->pending_for_dispatch |= KOSM_MTL_STAGE_FRAGMENT;
				cb->pending_for_blit |= KOSM_MTL_STAGE_FRAGMENT;
			}
			return;
		}
		// Re-signaling last_fence_id from an empty encoder that neither waited
		// nor flushed would make later WaitForFence callers skip prior writes.
		if (e->trailing_fence_id != 0 && e->trailing_fence_id == cb->last_fence_id &&
		    !enc_waited_last_fence(e) && !(e->gpu_ops > 0 && e->flushed_fence_stages)) {
			barrier_promote_deferred_fence(cb);
			e->promoted_fence = true;
		}
		return;
	}

	if (e->kind == 0 && !e->gpu_ops) {
		uint32_t rs = render_stage_mask();

		if (!e->promoted_fence && (rs & ~e->flushed_pending_stages) == 0)
			cb->pending_for_render = 0;
		if (cb->last_fence_id != 0 && !enc_waited_last_fence(e) &&
		    (rs & ~e->flushed_fence_stages) != 0 && cb->fence_after_render != 0) {
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
					     cb->fence_after_render, rs);
			e->flushed_fence_stages |= rs;
			e->flushed_fence_after |= cb->fence_after_render;
		}
	}

	// Metal 4 chains barriers transitively when real work in the intermediate
	// stage ran between them. Once a compute or blit encoder executes real
	// stage work after waiting on pending_for_* or last_fence_id, clear the
	// waited bits so later encoders wait only on this encoder's stage.
	if ((e->kind == 1 || e->kind == 2) && e->has_stage_work) {
		if (e->flushed_pending_after) {
			cb->pending_for_render &= ~e->flushed_pending_after;
			cb->pending_for_dispatch &= ~e->flushed_pending_after;
			cb->pending_for_blit &= ~e->flushed_pending_after;
		}
		if (cb->last_fence_id != 0) {
			uint32_t waited_fence_bits = enc_waited_last_fence(e)
				? (cb->fence_after_render | cb->fence_after_dispatch |
				   cb->fence_after_blit)
				: e->flushed_fence_after;

			if (waited_fence_bits) {
				cb->fence_after_render &= ~waited_fence_bits;
				cb->fence_after_dispatch &= ~waited_fence_bits;
				cb->fence_after_blit &= ~waited_fence_bits;
				if (!cb->fence_after_render && !cb->fence_after_dispatch &&
				    !cb->fence_after_blit)
					cb->last_fence_id = 0;
			}
		}
	}

	if (cb->last_fence_id != 0) {
		bool chained = enc_waited_last_fence(e) ||
			       (e->gpu_ops > 0 && e->flushed_fence_stages != 0);

		if (e->trailing_fence_id == cb->last_fence_id && chained) {
			cb->fence_after_render = 0;
			cb->fence_after_dispatch = 0;
			cb->fence_after_blit = 0;
			cb->last_fence_id = 0;
		} else if (e->trailing_fence_id != 0 &&
			   e->trailing_fence_id != cb->last_fence_id) {
			if (chained)
				*fence_slot(cb, e->kind) = 0;
			barrier_promote_deferred_fence(cb);
		} else if (e->trailing_fence_id == cb->last_fence_id) {
			barrier_promote_deferred_fence(cb);
		} else if (chained) {
			*fence_slot(cb, e->kind) = 0;
			if (!cb->fence_after_render && !cb->fence_after_dispatch &&
			    !cb->fence_after_blit)
				cb->last_fence_id = 0;
		}
	}

	uint32_t covered = e->trailing_fence_id ? (after & e->trailing_fence_stages) : 0u;
	uint32_t uncovered = after & ~covered;

	if (covered) {
		cb->last_fence_id = e->trailing_fence_id;
		cb->fence_after_render |= covered;
		cb->fence_after_dispatch |= covered;
		cb->fence_after_blit |= covered;
	}
	if (uncovered) {
		cb->pending_for_render |= uncovered;
		cb->pending_for_dispatch |= uncovered;
		cb->pending_for_blit |= uncovered;
	}
}

void wm_kosm_barrier_split_blit(struct wm_kosm_enc *e, bool for_resolve)
{
	struct wm_kosm_cb *cb = e->cb;

	if (for_resolve && e->gpu_ops == 0 &&
	    cb->barrier_mode == WM_BARRIER_MODE_OPT) {
		uint32_t wait_after = cb->pending_for_blit;

		if (cb->last_fence_id != 0 && !enc_waited_last_fence(e))
			wait_after |= cb->fence_after_blit;
		if (wait_after)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
					     wait_after, KOSM_MTL_STAGE_BLIT);
	}
	barrier_end_enc(cb, e);
}
