//! Reusable `memfd` + `wl_shm` pool for overlays, software/QEMU frames, cursors, and 1x1 black
//! parent surfaces (when `wp_single_pixel_buffer_v1` is absent).

use crate::bar_paint::rgba_to_wl_argb8888;
use crate::frames::guest_cursor::CursorPicture;
use memmap2::MmapMut;
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tiny_skia::Pixmap;
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, QueueHandle};

/// Tracks whether a `wl_shm` buffer is still in use by the compositor.
#[derive(Clone, Default)]
pub struct ShmBufferTag {
    pub busy: Arc<AtomicBool>,
}

struct Slot {
    fd: OwnedFd,
    mmap: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    buffer: Option<(wl_buffer::WlBuffer, ShmBufferTag)>,
    capacity: usize,
    width: i32,
    height: i32,
    format: wl_shm::Format,
}

impl Slot {
    fn new<D>(shm: &wl_shm::WlShm, qh: &QueueHandle<D>, min_bytes: usize) -> Option<Self>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + 'static,
    {
        let cap = min_bytes.max(4096).next_power_of_two();
        let fd = memfd_create("gh-shm", MemfdFlags::CLOEXEC).ok()?;
        ftruncate(&fd, cap as u64).ok()?;
        // SAFETY: `fd` is a newly created private memfd truncated to `cap` bytes.
        let mmap = unsafe { MmapMut::map_mut(&fd).ok()? };
        let pool = shm.create_pool(fd.as_fd(), cap as i32, qh, ());
        Some(Self {
            fd,
            mmap,
            pool,
            buffer: None,
            capacity: cap,
            width: 0,
            height: 0,
            format: wl_shm::Format::Argb8888,
        })
    }

    fn is_busy(&self) -> bool {
        self.buffer.as_ref().is_some_and(|(_, tag)| tag.busy.load(Ordering::Acquire))
    }

    fn ensure_buffer<D>(
        &mut self,
        qh: &QueueHandle<D>,
        width: i32,
        height: i32,
        format: wl_shm::Format,
    ) -> Option<(&mut [u8], wl_buffer::WlBuffer)>
    where
        D: Dispatch<wl_buffer::WlBuffer, ShmBufferTag> + 'static,
    {
        let stride = width.checked_mul(4)?;
        let needed = (stride as usize).checked_mul(height as usize)?;
        if needed == 0 {
            return None;
        }
        let resized_pool = needed > self.capacity;
        if resized_pool {
            let cap = needed.next_power_of_two();
            ftruncate(&self.fd, cap as u64).ok()?;
            // SAFETY: `self.fd` is our private memfd just resized to `cap` bytes.
            self.mmap = unsafe { MmapMut::map_mut(&self.fd).ok()? };
            self.pool.resize(cap as i32);
            self.capacity = cap;
        }
        let recreate = resized_pool
            || self.buffer.is_none()
            || self.width != width
            || self.height != height
            || self.format != format;
        if recreate {
            if let Some((old, _)) = self.buffer.take() {
                old.destroy();
            }
            let tag = ShmBufferTag { busy: Arc::new(AtomicBool::new(false)) };
            let buf = self.pool.create_buffer(0, width, height, stride, format, qh, tag.clone());
            self.buffer = Some((buf, tag));
            self.width = width;
            self.height = height;
            self.format = format;
        }
        let (buf, tag) = self.buffer.as_ref()?;
        tag.busy.store(true, Ordering::Release);
        Some((&mut self.mmap[..needed], buf.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some((buf, _)) = self.buffer.take() {
            buf.destroy();
        }
        self.pool.destroy();
    }
}

/// Double-buffered `wl_shm` uploader so we never overwrite pixels the compositor is still reading.
pub struct ShmPool {
    slots: Vec<Slot>,
}

impl ShmPool {
    pub fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn pick_slot<D>(&mut self, shm: &wl_shm::WlShm, qh: &QueueHandle<D>, needed: usize) -> Option<&mut Slot>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + 'static,
    {
        if let Some(idx) = self.slots.iter().position(|s| !s.is_busy()) {
            return Some(&mut self.slots[idx]);
        }
        if self.slots.len() < 3 {
            let slot = Slot::new(shm, qh, needed)?;
            self.slots.push(slot);
            return self.slots.last_mut();
        }
        Some(&mut self.slots[0])
    }

    /// Uploads a `tiny_skia::Pixmap` (premultiplied RGBA8888) as `wl_shm::Format::Argb8888`.
    pub fn upload_pixmap<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        pm: &Pixmap,
    ) -> Option<wl_buffer::WlBuffer>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ShmBufferTag> + 'static,
    {
        let w = pm.width() as i32;
        let h = pm.height() as i32;
        let needed = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let slot = self.pick_slot(shm, qh, needed)?;
        let (dst, buf) = slot.ensure_buffer(qh, w, h, wl_shm::Format::Argb8888)?;
        rgba_to_wl_argb8888(pm.data(), dst);
        Some(buf)
    }

    /// Uploads BGRA/BGRX pixels (e.g. from QEMU D-Bus display or guest cursor) directly.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_bgra<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        stride: u32,
        bgra: &[u8],
        format: wl_shm::Format,
    ) -> Option<wl_buffer::WlBuffer>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ShmBufferTag> + 'static,
    {
        let w = i32::try_from(width).ok()?;
        let h = i32::try_from(height).ok()?;
        let row_bytes = (width as usize).checked_mul(4)?;
        let needed = row_bytes.checked_mul(height as usize)?;
        if (stride as usize) < row_bytes || bgra.len() < (stride as usize) * (height as usize) {
            return None;
        }
        let slot = self.pick_slot(shm, qh, needed)?;
        let (dst, buf) = slot.ensure_buffer(qh, w, h, format)?;
        if stride as usize == row_bytes {
            dst.copy_from_slice(&bgra[..needed]);
        } else {
            for y in 0..height as usize {
                let src_off = y * stride as usize;
                let dst_off = y * row_bytes;
                dst[dst_off..dst_off + row_bytes].copy_from_slice(&bgra[src_off..src_off + row_bytes]);
            }
        }
        Some(buf)
    }

    /// Uploads a straight-alpha BGRA guest cursor as premultiplied `wl_shm::Format::Argb8888`.
    pub fn upload_cursor<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        pic: &CursorPicture,
    ) -> Option<wl_buffer::WlBuffer>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ShmBufferTag> + 'static,
    {
        let w = i32::try_from(pic.width).ok()?;
        let h = i32::try_from(pic.height).ok()?;
        let needed = (pic.width as usize).checked_mul(pic.height as usize)?.checked_mul(4)?;
        let slot = self.pick_slot(shm, qh, needed)?;
        let (dst, buf) = slot.ensure_buffer(qh, w, h, wl_shm::Format::Argb8888)?;
        pic.write_premul_argb8888(dst);
        Some(buf)
    }

    /// Creates a 1x1 opaque black `wl_shm` buffer (fallback when `wp_single_pixel_buffer_v1` is absent).
    pub fn upload_1x1_black<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
    ) -> Option<wl_buffer::WlBuffer>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ShmBufferTag> + 'static,
    {
        self.upload_bgra(shm, qh, 1, 1, 4, &[0, 0, 0, 255], wl_shm::Format::Xrgb8888)
    }
}

impl Default for ShmPool {
    fn default() -> Self {
        Self::new()
    }
}
