// SPDX-License-Identifier: GPL-2.0-or-later
//! Kosmodrom's display (Mesa's `bridge/remote/PROTOCOL.md` section 7): a swapchain image is a texture
//! over a guest surface, which the IOSurface mapper in this process already shows as an
//! `IOSurface` over the guest's own pages. The dylib (`host/kosm_host_surface.h`) asks for that
//! IOSurface by the surface's mapping id when the guest kernel announces the region; this module is
//! the answer: a callback and its `user` pointer for the dylib's config
//! (`kosm_host_surface_retain_fn`).
//!
//! The callback hands out the IOSurface retained once (+1); the dylib releases it at the region's
//! free. Nothing here holds a surface itself.

use guesthouse_pvg_sys::FrameSource;
use std::ffi::c_void;

/// The way from a mapping id to the mapper's IOSurface, for as long as the dylib may ask.
pub struct Surfaces {
    // Boxed so the pointer handed to the dylib stays put when `Surfaces` moves.
    source: Box<FrameSource>,
}

impl Surfaces {
    /// Over the device's frame source (`Device::frame_source`), which holds the mapper.
    pub fn new(source: FrameSource) -> Self {
        Self { source: Box::new(source) }
    }

    /// The pair for the dylib's config: the callback and its `user`. Valid while `self` lives; the
    /// dylib must be stopped (`kosm_host_stop`) before `self` is dropped.
    pub fn callback(&self) -> (RetainFn, *mut c_void) {
        (retain, std::ptr::from_ref::<FrameSource>(&self.source).cast_mut().cast())
    }
}

/// `kosm_host_surface_retain_fn`: (user, mapping id) -> `IOSurfaceRef` retained for the caller, or
/// null.
pub type RetainFn = extern "C" fn(user: *mut c_void, mapping_id: u32) -> *mut c_void;

extern "C" fn retain(user: *mut c_void, mapping_id: u32) -> *mut c_void {
    if user.is_null() || mapping_id == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: `user` is the boxed `FrameSource` of a live `Surfaces` (`Surfaces::callback`), and a
    // frame source may be used from any thread.
    let source = unsafe { &*user.cast::<FrameSource>() };
    source.retain_surface(mapping_id)
}
