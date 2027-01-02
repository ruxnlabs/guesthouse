// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Passive guest Metal command-queue failure and timeout monitor over Kosmodrom shared memory.
//!
//! Reads the pinned Kosmodrom protocol fields (`kosm_protocol.h` at Mesa commit `d388e9dfe8df`)
//! directly from guest memory via [`Window`] atomic loads without requiring any changes to
//! `libkosm_host.dylib`.

use guesthouse_helper_mac::lens_log::LensEvent;
use guesthouse_helper_mac::ram::{GuestMemory, Window};
use std::sync::atomic::Ordering;

pub const KOSM_MAX_CONTEXTS: usize = 256;
pub const KOSM_MAGIC: u32 = 0x3152_4b4b;

/// Byte offset of `kosm_kernel_block.ctx[0]`.
pub const KBLOCK_CTX_OFFSET: usize = 1408;
/// Byte size of one `kosm_kernel_ctx` entry.
pub const KCTX_STRIDE: usize = 256;
/// Byte offset of `state: u32` inside `kosm_kernel_ctx`.
pub const KCTX_STATE_OFFSET: usize = 160;
/// Byte offset of `closed: u32` inside `kosm_kernel_ctx`.
pub const KCTX_CLOSED_OFFSET: usize = 164;

/// Minimum byte size of `kosm_ctx_header`.
pub const KOSM_CTX_HEADER_SIZE: usize = 640;
/// Byte offsets inside `kosm_ctx_header`.
pub const CTX_HDR_MAGIC_OFFSET: usize = 0;
pub const CTX_HDR_INDEX_OFFSET: usize = 8;
pub const CTX_HDR_STATE_OFFSET: usize = 272;
pub const CTX_HDR_ERROR_OFFSET: usize = 276;
pub const CTX_HDR_ERROR_DETAIL_OFFSET: usize = 292;

pub const KOSM_STATE_OK: u32 = 0;
#[allow(dead_code)]
pub const KOSM_STATE_REFUSED: u32 = 1;
pub const KOSM_STATE_LOST: u32 = 2;
pub const KOSM_STATE_CLOSED: u32 = 4;

#[allow(dead_code)]
pub const KOSM_ERR_NO_MEMORY: u32 = 7;
pub const KOSM_ERR_METAL: u32 = 8;
pub const KOSM_ERR_TIMEOUT: u32 = 10;

/// Metal 4 `enum mtl_command_queue_error` values stored by pinned Mesa (`d388e9dfe8df`:
/// `mtl_command_queue.m`, `mtl_types.h`, `kosm_host_ring.c`) in `kosm_ctx_header.error_detail`.
pub const MTL4_QUEUE_ERR_NONE: u32 = 0;
pub const MTL4_QUEUE_ERR_TIMEOUT: u32 = 1;
pub const MTL4_QUEUE_ERR_NOT_PERMITTED: u32 = 2;
pub const MTL4_QUEUE_ERR_OUT_OF_MEMORY: u32 = 3;
pub const MTL4_QUEUE_ERR_DEVICE_REMOVED: u32 = 4;
pub const MTL4_QUEUE_ERR_ACCESS_REVOKED: u32 = 5;
pub const MTL4_QUEUE_ERR_INTERNAL: u32 = 6;

#[derive(Default)]
struct CtxSlot {
    header: Option<Window>,
    last_kctx_state: u32,
    last_closed: u32,
    reported_lost: bool,
}

/// Tracks Kosmodrom kernel-block context states and mapped context headers to detect guest Metal
/// command-queue errors and guest fence timeouts once per open context.
pub(crate) struct KosmFaultMonitor {
    kernel_block: Option<Window>,
    slots: Box<[CtxSlot]>,
}

impl Default for KosmFaultMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl KosmFaultMonitor {
    pub(crate) fn new() -> Self {
        let slots = (0..KOSM_MAX_CONTEXTS).map(|_| CtxSlot::default()).collect::<Vec<_>>().into_boxed_slice();
        Self { kernel_block: None, slots }
    }

    /// Attaches a new Kosmodrom kernel block window, clearing any previous context state.
    /// Returns `true` when the window is valid and aligned.
    pub(crate) fn attach(&mut self, memory: &GuestMemory, gpa: u64, size: u64) -> bool {
        self.clear_slots();
        self.kernel_block = Window::new(memory, gpa, size).filter(is_word_aligned);
        self.kernel_block.is_some()
    }

    /// Detaches the kernel block and drops all retained context-header [`Window`] handles.
    pub(crate) fn detach(&mut self) {
        self.kernel_block = None;
        self.clear_slots();
    }

    /// Records a guest context-block header window when `libkosm_host` maps `region == 0` from
    /// guest RAM and the mapped memory begins with a valid `kosm_ctx_header` for `ctx`.
    /// Rejects cursor glyph mappings and non-header pieces cleanly.
    pub(crate) fn observe_ctx_map(&mut self, memory: &GuestMemory, ctx: u32, gpa: u64, size: u64) -> bool {
        let Ok(index) = usize::try_from(ctx) else {
            return false;
        };
        if index >= KOSM_MAX_CONTEXTS || size < KOSM_CTX_HEADER_SIZE as u64 {
            return false;
        }
        let Some(window) = Window::new(memory, gpa, size).filter(is_word_aligned) else {
            return false;
        };
        let (Some(magic_word), Some(index_word), Some(state_word)) = (
            window.word(CTX_HDR_MAGIC_OFFSET),
            window.word(CTX_HDR_INDEX_OFFSET),
            window.word(CTX_HDR_STATE_OFFSET),
        ) else {
            return false;
        };
        if magic_word.load(Ordering::Acquire) != KOSM_MAGIC || index_word.load(Ordering::Acquire) != ctx {
            return false;
        }
        let slot = &mut self.slots[index];
        if state_word.load(Ordering::Acquire) == KOSM_STATE_OK {
            slot.last_kctx_state = KOSM_STATE_OK;
            slot.last_closed = 0;
            slot.reported_lost = false;
        }
        slot.header = Some(window);
        true
    }

    /// Absorbs any pre-existing lost/timeout context state into the monitor's baseline without
    /// emitting events, so on-demand Lens activation never reports faults from before the lease.
    pub(crate) fn sync_baseline(&mut self) {
        self.poll(|_| {});
    }

    /// Scans all `kosm_kernel_ctx` entries in the attached kernel block and mapped context headers,
    /// invoking `emit` at most once per open context on loss or guest fence timeout.
    pub(crate) fn poll(&mut self, mut emit: impl FnMut(LensEvent)) {
        let Some(kb) = &self.kernel_block else {
            return;
        };
        for (ctx, slot) in self.slots.iter_mut().enumerate() {
            let base = KBLOCK_CTX_OFFSET + ctx * KCTX_STRIDE;
            let Some(state_word) = kb.word(base + KCTX_STATE_OFFSET) else {
                break;
            };
            let state = state_word.load(Ordering::Acquire);
            let closed = kb.word(base + KCTX_CLOSED_OFFSET).map_or(0, |w| w.load(Ordering::Acquire));
            let prev_state = slot.last_kctx_state;
            slot.last_kctx_state = state;

            if state == KOSM_STATE_CLOSED {
                slot.header = None;
                slot.reported_lost = false;
                slot.last_closed = closed;
                continue;
            }
            if state == KOSM_STATE_OK
                && (prev_state != KOSM_STATE_OK || (closed == 0 && slot.last_closed != 0))
            {
                slot.header = None;
                slot.reported_lost = false;
                slot.last_closed = 0;
            }

            if state == KOSM_STATE_LOST {
                if !slot.reported_lost {
                    slot.reported_lost = true;
                    emit(classify_context_loss(ctx as u32, slot.header.as_ref()));
                }
            } else if !slot.reported_lost
                && slot.header.as_ref().is_some_and(|hdr| header_reports_kosm_timeout(ctx as u32, hdr))
            {
                slot.reported_lost = true;
                emit(LensEvent::GpuQueueStall {
                    space: Some(ctx as u64),
                    queue: None,
                    fence_value: None,
                    reason: "guest_kosm_timeout",
                    slot: None,
                    timeout_ms: None,
                });
            }

            // Retire the mapped header after the final close-ack inspection so released guest
            // pages are not sampled after ordinary closure, while keeping loss deduplication.
            if closed != 0 && closed != slot.last_closed {
                slot.last_closed = closed;
                slot.header = None;
            }
        }
    }

    fn clear_slots(&mut self) {
        for slot in &mut self.slots {
            *slot = CtxSlot::default();
        }
    }
}

fn is_word_aligned(window: &Window) -> bool {
    (window.base() as usize).is_multiple_of(4)
}

fn header_reports_kosm_timeout(ctx: u32, hdr: &Window) -> bool {
    let (Some(magic_word), Some(index_word), Some(state_word), Some(err_word)) = (
        hdr.word(CTX_HDR_MAGIC_OFFSET),
        hdr.word(CTX_HDR_INDEX_OFFSET),
        hdr.word(CTX_HDR_STATE_OFFSET),
        hdr.word(CTX_HDR_ERROR_OFFSET),
    ) else {
        return false;
    };
    if magic_word.load(Ordering::Acquire) != KOSM_MAGIC || index_word.load(Ordering::Acquire) != ctx {
        return false;
    }
    let hdr_state = state_word.load(Ordering::Acquire);
    matches!(hdr_state, KOSM_STATE_LOST | KOSM_STATE_CLOSED)
        && err_word.load(Ordering::Acquire) == KOSM_ERR_TIMEOUT
}

fn classify_context_loss(ctx: u32, header: Option<&Window>) -> LensEvent {
    let fallback = LensEvent::GpuFault {
        space: Some(u64::from(ctx)),
        stopped: false,
        reason: "guest_context_lost",
        code: None,
    };
    let Some(hdr) = header else {
        return fallback;
    };
    let (Some(magic_word), Some(index_word), Some(state_word), Some(err_word), Some(detail_word)) = (
        hdr.word(CTX_HDR_MAGIC_OFFSET),
        hdr.word(CTX_HDR_INDEX_OFFSET),
        hdr.word(CTX_HDR_STATE_OFFSET),
        hdr.word(CTX_HDR_ERROR_OFFSET),
        hdr.word(CTX_HDR_ERROR_DETAIL_OFFSET),
    ) else {
        return fallback;
    };
    if magic_word.load(Ordering::Acquire) != KOSM_MAGIC || index_word.load(Ordering::Acquire) != ctx {
        return fallback;
    }
    let hdr_state = state_word.load(Ordering::Acquire);
    let err = err_word.load(Ordering::Acquire);
    let detail = detail_word.load(Ordering::Acquire);
    if hdr_state != KOSM_STATE_LOST && !(hdr_state == KOSM_STATE_CLOSED && err != 0) {
        return fallback;
    }

    match err {
        KOSM_ERR_METAL => classify_guest_metal_error(ctx, detail),
        KOSM_ERR_TIMEOUT => LensEvent::GpuQueueStall {
            space: Some(u64::from(ctx)),
            queue: None,
            fence_value: None,
            reason: "guest_kosm_timeout",
            slot: None,
            timeout_ms: None,
        },
        _ => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_context_lost",
            code: (detail != 0).then_some(i64::from(detail)),
        },
    }
}

fn classify_guest_metal_error(ctx: u32, detail: u32) -> LensEvent {
    match detail {
        MTL4_QUEUE_ERR_TIMEOUT => LensEvent::GpuQueueStall {
            space: Some(u64::from(ctx)),
            queue: None,
            fence_value: None,
            reason: "guest_metal_timeout",
            slot: None,
            timeout_ms: None,
        },
        MTL4_QUEUE_ERR_NOT_PERMITTED => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_metal_not_permitted",
            code: Some(i64::from(detail)),
        },
        MTL4_QUEUE_ERR_OUT_OF_MEMORY => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_metal_out_of_memory",
            code: Some(i64::from(detail)),
        },
        MTL4_QUEUE_ERR_DEVICE_REMOVED => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: true,
            reason: "guest_metal_device_removed",
            code: Some(i64::from(detail)),
        },
        MTL4_QUEUE_ERR_ACCESS_REVOKED => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: true,
            reason: "guest_metal_access_revoked",
            code: Some(i64::from(detail)),
        },
        MTL4_QUEUE_ERR_INTERNAL => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_metal_internal",
            code: Some(i64::from(detail)),
        },
        MTL4_QUEUE_ERR_NONE => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_metal_command_queue_error",
            code: None,
        },
        _ => LensEvent::GpuFault {
            space: Some(u64::from(ctx)),
            stopped: false,
            reason: "guest_metal_command_queue_error",
            code: Some(i64::from(detail)),
        },
    }
}
