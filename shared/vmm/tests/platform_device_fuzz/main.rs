// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress tests for the platform devices (`TpmCrb` + `BuiltinTpm2Backend`,
//! `X86PFlash` + `SmmCoordinator`/Q35/ICH9, `FwCfg`, and `RamFb`).
//!
//! Each device exercises random register/wire accesses, malformed inputs, concurrent state
//! mutations (async backend cancellation, concurrent NVRAM flushing, or a live guest RAM
//! mutator), and mid-flight resets, enforces minimum counts of real processed work, and ends
//! with a clean post-reset verification.
//!
//! `FUZZ_ROUNDS` controls how many steps each device executes, and `FUZZ_SEED` picks the
//! PRNG starting state.

#[path = "../common/panic_guard.rs"]
pub mod panic_guard;

mod fw_cfg;
mod pflash_smm;
mod ramfb;
mod tpm_crb;

use std::env;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use guesthouse_vmm::mem::GuestMemory;

pub const DEFAULT_ROUNDS: u64 = 20_000;
pub const DEFAULT_SEED: u64 = 0x517c_c1b7_2722_0a95;
pub const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

pub fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }

    pub fn bool(&mut self) -> bool {
        (self.next() & 1) != 0
    }

    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

struct MutatorInner {
    stop: AtomicBool,
    paused: AtomicBool,
    gate: Mutex<()>,
    writes: AtomicU64,
}

/// Controlled background guest-RAM mutator that provokes concurrent TOCTOU/double-fetch
/// races against DMA and framebuffer readers while pausing cleanly across verification.
pub struct RamMutator {
    inner: Arc<MutatorInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl RamMutator {
    pub fn spawn(mem: Arc<GuestMemory>, seed: u64, pages: Vec<u64>) -> Self {
        let inner = Arc::new(MutatorInner {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            gate: Mutex::new(()),
            writes: AtomicU64::new(0),
        });
        let shared = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("platform-ram-mut".into())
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
                    for _ in 0..16 {
                        if pages.is_empty() {
                            break;
                        }
                        let page = pages[rng.range(pages.len())];
                        // Bias toward 16-byte descriptor fields (especially +4 big-endian length
                        // words) so concurrent TOCTOU checks hit live descriptors reliably.
                        let off = if rng.range(4) != 0 {
                            rng.pick(&[0u64, 4, 8, 12, 16, 20, 24, 28, 32, 36, 48, 52, 64, 128])
                        } else {
                            rng.next() & 0xffc
                        };
                        let r = rng.next() as u32;
                        let val = rng.pick(&[
                            0u32,
                            1,
                            2,
                            0x10,
                            0xff,
                            0xffff,
                            0x0400_0000, // BE 4
                            0x4000_0000, // BE 64
                            0x0001_0000, // BE 256
                            0x0010_0000, // BE 4096
                            u32::MAX,
                            r,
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

    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::Release);
        let _guard = self.inner.gate.lock().unwrap();
    }

    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::Release);
    }

    pub fn writes(&self) -> u64 {
        self.inner.writes.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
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

#[test]
fn tpm_crb_survives_random_mmio_commands_cancel_and_reset() {
    let _guard = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x5450_4d32;
    tpm_crb::run(rounds, seed);
}

#[test]
fn x86_pflash_and_smm_survive_random_cfi_lock_and_flush_races() {
    let _guard = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x534d_4d46;
    pflash_smm::run(rounds, seed);
}

#[test]
fn fw_cfg_survives_random_mmio_pio_and_dma_with_ram_mutator() {
    let _guard = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4657_4347;
    fw_cfg::run(rounds, seed);
}

#[test]
fn ramfb_survives_random_configs_ram_mutator_pause_and_reset() {
    let _guard = panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x5241_4d46;
    ramfb::run(rounds, seed);
}
