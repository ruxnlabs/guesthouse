// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Controlled concurrent guest RAM mutator for VirtIO PCI fuzzing.
//!
//! Mirrors the `vmbus_fuzz` mutator pattern: a background thread continuously writes
//! arbitrary values into guest RAM while VirtIO device workers process queues, provoking
//! TOCTOU / double-fetch races. Callers pause the mutator across clean reset / verification
//! boundaries so deterministic assertions never race with random writes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use guesthouse_vmm::mem::GuestMemory;

use crate::Rng;

struct MutatorInner {
    stop: AtomicBool,
    paused: AtomicBool,
    corrupt_rings: AtomicBool,
    gate: Mutex<()>,
    writes: AtomicU64,
}

pub(crate) struct RamMutator {
    inner: Arc<MutatorInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl RamMutator {
    /// Spawns a paused background mutator thread targeting `data_pages` (and `ring_pages`
    /// whenever `resume(true)` is active).
    pub(crate) fn spawn(
        mem: Arc<GuestMemory>,
        seed: u64,
        data_pages: Vec<u64>,
        ring_pages: Vec<u64>,
    ) -> Self {
        let inner = Arc::new(MutatorInner {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            corrupt_rings: AtomicBool::new(false),
            gate: Mutex::new(()),
            writes: AtomicU64::new(0),
        });
        let shared = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("virtio-ram-mut".into())
            .spawn(move || {
                let mut rng = Rng::new(seed);
                while !shared.stop.load(Ordering::Acquire) {
                    if shared.paused.load(Ordering::Acquire) {
                        thread::yield_now();
                        continue;
                    }
                    let _guard = shared.gate.lock().unwrap();
                    if shared.paused.load(Ordering::Acquire) || shared.stop.load(Ordering::Acquire) {
                        continue;
                    }
                    let corrupt_rings =
                        shared.corrupt_rings.load(Ordering::Acquire) && !ring_pages.is_empty();
                    for _ in 0..16 {
                        let pages = if corrupt_rings && rng.bool() { &ring_pages } else { &data_pages };
                        if pages.is_empty() {
                            break;
                        }
                        let page = pages[rng.range(pages.len())];
                        let off = if rng.bool() {
                            rng.pick(&[0u64, 2, 4, 8, 12, 16, 24, 32, 64, 128])
                        } else {
                            rng.next() & 0xffc
                        };
                        let rand_u32 = rng.next() as u32;
                        let val = rng.pick(&[
                            0u32,
                            1,
                            2,
                            8,
                            16,
                            512,
                            4096,
                            0xffff,
                            0x0001_ffff,
                            u32::MAX,
                            rand_u32,
                        ]);
                        if mem.write_u32_le(page + off, val).is_some() {
                            shared.writes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    drop(_guard);
                    if rng.range(4) == 0 {
                        thread::yield_now();
                    }
                }
            })
            .unwrap();
        Self { inner, handle: Mutex::new(Some(handle)) }
    }

    pub(crate) fn pause(&self) {
        self.inner.paused.store(true, Ordering::Release);
        let _guard = self.inner.gate.lock().unwrap();
    }

    pub(crate) fn resume(&self, corrupt_rings: bool) {
        self.inner.corrupt_rings.store(corrupt_rings, Ordering::Release);
        self.inner.paused.store(false, Ordering::Release);
    }

    pub(crate) fn writes(&self) -> u64 {
        self.inner.writes.load(Ordering::Relaxed)
    }

    pub(crate) fn stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.paused.store(false, Ordering::Release);
        if let Some(h) = self.handle.lock().unwrap().take()
            && let Err(err) = h.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(err);
        }
    }
}

impl Drop for RamMutator {
    fn drop(&mut self) {
        self.stop();
    }
}
