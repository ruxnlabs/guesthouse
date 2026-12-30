// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for Intel HD Audio (`HdaPci`) routed through `PciBus`.
//!
//! Exercises concurrent guest RAM mutation against the background HDA playback/capture
//! worker thread (mutating sample buffers, BDL descriptors, CORB/RIRB, and position buffer)
//! alongside pauses, stream-length changes, and resets.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::gic::FakeIrqSink;
use guesthouse_vmm::layout::{INTID_PCIE_INTA, RAM_BASE};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::hda::{Format, HdaConfig, HdaPci, SoundEnd};
use guesthouse_vmm::pci::{PciBdf, PciDevice};

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, PciHarness, RAM_SIZE, RamMutator, Rng, WORKER_TIMEOUT,
    fill_half_random_ram, mutate_ram, setting,
};

#[derive(Default)]
struct CountingSound {
    played_bytes: AtomicUsize,
    recorded_bytes: AtomicUsize,
}

impl SoundEnd for CountingSound {
    fn play(&self, _format: Format, samples: &[u8]) {
        self.played_bytes.fetch_add(samples.len(), Ordering::Relaxed);
    }

    fn record(&self, _format: Format, samples: &mut [u8]) {
        samples.fill(0x2a);
        self.recorded_bytes.fetch_add(samples.len(), Ordering::Relaxed);
    }
}

const CORB: u64 = RAM_BASE + 0x1000;
const RIRB: u64 = RAM_BASE + 0x2000;
const BDL: u64 = RAM_BASE + 0x3000;
const POS: u64 = RAM_BASE + 0x4000;
const SAMPLES: u64 = RAM_BASE + 0x1_0000;
const FIRST_OUT: u64 = 0x100;

fn write_hda_templates(mem: &GuestMemory, rng: &mut Rng, valid_bdl: bool) {
    for i in 0..8u64 {
        let verb = if i == 0 { 0x000f_0000 } else { rng.next() as u32 };
        let _ = mem.write_u32_le(CORB + i * 4, verb);
    }
    for i in 0..8u64 {
        let addr = if valid_bdl || rng.bool() { SAMPLES + i * 1920 } else { rng.interesting_u64() };
        let len = if valid_bdl || rng.bool() { 1920 } else { (rng.next() as u32) & 0xffff };
        let ioc = u64::from(valid_bdl || rng.bool()) << 32;
        let _ = mem.write_u64_le(BDL + i * 16, addr);
        let _ = mem.write_u64_le(BDL + i * 16 + 8, u64::from(len) | ioc);
    }
}

fn send_hda_verb(harness: &PciHarness, mem: &GuestMemory, verb: u32) -> u32 {
    let next_wp = (harness.bar_read(0, 0x48, 2) + 1) & 0xff;
    let _ = mem.write_u32_le(CORB + next_wp * 4, verb);
    harness.bar_write(0, 0x48, 2, next_wp);
    let rirb_wp = harness.bar_read(0, 0x58, 2);
    mem.read_u32_le(RIRB + rirb_wp * 8).unwrap_or(0)
}

fn setup_active_hda(harness: &PciHarness, mem: &GuestMemory) {
    harness.bar_write(0, 0x08, 4, 1);
    harness.bar_write(0, 0x0e, 2, 1);
    harness.bar_write(0, 0x40, 4, CORB);
    harness.bar_write(0, 0x44, 4, CORB >> 32);
    harness.bar_write(0, 0x4a, 2, 0x8000);
    harness.bar_write(0, 0x4a, 2, 0);
    harness.bar_write(0, 0x4c, 1, 2);
    harness.bar_write(0, 0x50, 4, RIRB);
    harness.bar_write(0, 0x54, 4, RIRB >> 32);
    harness.bar_write(0, 0x58, 2, 0x8000);
    harness.bar_write(0, 0x5a, 2, 1);
    harness.bar_write(0, 0x5c, 1, 3);
    harness.bar_write(0, 0x70, 4, POS | 1);
    harness.bar_write(0, 0x74, 4, POS >> 32);
    // Bind DAC (node 2) and ADC (node 4) to stream tag 1, 48 kHz 16-bit stereo.
    for verb in [0x0022_0011u32, 0x0027_0610, 0x0042_0011, 0x0047_0610] {
        let _ = send_hda_verb(harness, mem, verb);
    }
    for stream in [0x80u64, FIRST_OUT] {
        harness.bar_write(0, stream + 0x18, 4, BDL);
        harness.bar_write(0, stream + 0x1c, 4, BDL >> 32);
        harness.bar_write(0, stream + 0x08, 4, 4 * 1920);
        harness.bar_write(0, stream + 0x0c, 2, 3);
        harness.bar_write(0, stream + 0x12, 2, 0x0011);
        harness.bar_write(0, stream + 0x02, 1, 0x10);
        harness.bar_write(0, stream, 1, 0x06);
    }
}

#[test]
fn hda_survives_random_mmio_config_concurrent_ram_pause_and_reset() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4844_4131;
    let mut rng = Rng::new(seed);

    let mem = Arc::new(GuestMemory::new(RAM_SIZE).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let sound = Arc::new(CountingSound::default());
    let card = Arc::new(HdaPci::new(
        &HdaConfig { bdf: PciBdf::new(0, 5, 0), intx_intid: INTID_PCIE_INTA + 1, has_microphone: true },
        Arc::clone(&mem),
        irq,
        Arc::clone(&sound) as Arc<dyn SoundEnd>,
    ));
    card.start_worker().unwrap();
    let harness = PciHarness::new(Arc::clone(&card) as Arc<dyn PciDevice>);
    let mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x4844_524d,
        vec![SAMPLES, SAMPLES + 0x1000, SAMPLES + 0x2000, POS],
        vec![CORB, RIRB, BDL],
    );

    fill_half_random_ram(&mem, &mut rng);

    let global_regs: &[u64] = &[
        0x00, 0x08, 0x0c, 0x0e, 0x20, 0x24, 0x30, 0x40, 0x44, 0x48, 0x4a, 0x4c, 0x4d, 0x50, 0x54, 0x58, 0x5a,
        0x5c, 0x5d, 0x60, 0x64, 0x68, 0x70, 0x74,
    ];
    let stream_offs: &[u64] = &[0x00, 0x02, 0x03, 0x04, 0x08, 0x0c, 0x10, 0x12, 0x18, 0x1c];

    let mut audio_waits = 0u64;
    let max_audio_waits = (rounds / 16_000).clamp(8, 24);
    for round in 0..rounds {
        if round % 2048 == 0 {
            mutator.pause();
            card.set_paused(false);
            harness.reset_and_enable();
            let chaos = ((round / 2048) % 2) == 1;
            write_hda_templates(&mem, &mut rng, !chaos);
            setup_active_hda(&harness, &mem);
            mutator.resume(chaos);
            // Allow at least one audio period in both playback and capture to pump real DMA
            // under concurrent RAM mutation across multiple quiet epochs (bounded wait count).
            if !chaos && audio_waits < max_audio_waits {
                let wait = Instant::now() + Duration::from_millis(30);
                let start_play = sound.played_bytes.load(Ordering::Relaxed);
                let start_rec = sound.recorded_bytes.load(Ordering::Relaxed);
                while (sound.played_bytes.load(Ordering::Relaxed) < start_play + 1920
                    || sound.recorded_bytes.load(Ordering::Relaxed) < start_rec + 1920)
                    && Instant::now() < wait
                {
                    thread::sleep(Duration::from_millis(2));
                }
                audio_waits += 1;
            }
        } else if round % 16 == 0 {
            harness.ensure_mapped_bars();
        }

        match rng.range(10) {
            0..=3 => {
                // Stream register write (including shortening CBL while running).
                let stream = 0x80 + (rng.range(8) as u64) * 0x20;
                let off = rng.pick(stream_offs);
                let size = rng.pick(&[1usize, 2, 4]);
                let rand_u64 = rng.next();
                let val = match off {
                    0x00 => rng.pick(&[0, 1, 2, 3, 6, 0x1c, rand_u64]),
                    0x08 => rng.pick(&[0, 1, 16, 128, 1920, 4 * 1920, u64::from(u32::MAX), rand_u64]),
                    0x0c => rng.pick(&[0, 1, 3, 7, 255, rand_u64]),
                    0x12 => rng.pick(&[0x0011, 0x4011, 0x0010, 0xffff, rand_u64]),
                    0x18 => BDL,
                    0x1c => BDL >> 32,
                    _ => rng.interesting_u64(),
                };
                harness.bar_write(0, stream + off, size, val);
            }
            4..=5 => {
                let off = if rng.bool() { rng.pick(global_regs) } else { rng.next() & 0x3ffc };
                let size = rng.pick(&[1usize, 2, 4]);
                harness.bar_write(0, off, size, rng.interesting_u64());
            }
            6 => {
                let off = if rng.bool() { rng.pick(global_regs) } else { rng.next() & 0x3ffc };
                let _ = harness.bar_read(0, off, rng.pick(&[1, 2, 4]));
            }
            7 => harness.fuzz_config_space(&mut rng, &[0x04, 0x54, 0x62, 0x64, 0x68, 0x6c]),
            8 => mutate_ram(&mem, &mut rng, 0x2_0000),
            _ => card.set_paused(rng.bool()),
        }
    }
    mutator.stop();
    let played = sound.played_bytes.load(Ordering::Relaxed);
    let recorded = sound.recorded_bytes.load(Ordering::Relaxed);
    let ram_mut_writes = mutator.writes();
    println!(
        "pci_device_fuzz[HDA](rounds={rounds}): played={played} recorded={recorded} ram_mut={ram_mut_writes}"
    );
    harness.assert_min_activity("HDA", rounds);
    let min_audio = 1920 * ((max_audio_waits as usize) / 2).max(4);
    assert!(played >= min_audio, "HDA worker played only {played} bytes during fuzzing (min {min_audio})");
    assert!(
        recorded >= min_audio,
        "HDA worker recorded only {recorded} bytes during fuzzing (min {min_audio})"
    );
    assert!(ram_mut_writes >= 100, "HDA concurrent RAM mutator wrote only {ram_mut_writes} times");

    // Post-reset verification through PciBus: BAR sizing, codec response, and output playback.
    card.set_paused(false);
    harness.reset_and_enable();
    harness.verify_bar_sizing();
    harness.bar_write(0, 0x08, 4, 1);
    assert_eq!((harness.bar_read(0, 0x08, 4), harness.bar_read(0, 0x0e, 2)), (1, 1));
    harness.bar_write(0, 0x0e, 2, 1);
    harness.bar_write(0, 0x40, 4, CORB);
    harness.bar_write(0, 0x44, 4, CORB >> 32);
    harness.bar_write(0, 0x4a, 2, 0x8000);
    harness.bar_write(0, 0x4a, 2, 0);
    harness.bar_write(0, 0x4c, 1, 2);
    harness.bar_write(0, 0x50, 4, RIRB);
    harness.bar_write(0, 0x54, 4, RIRB >> 32);
    harness.bar_write(0, 0x58, 2, 0x8000);
    harness.bar_write(0, 0x5a, 2, 1);
    harness.bar_write(0, 0x5c, 1, 3);

    let vendor = send_hda_verb(&harness, &mem, 0x000f_0000);
    assert_ne!(vendor, 0, "HDA codec did not answer after fuzz + reset");
    for verb in [0x0022_0011u32, 0x0027_0610, 0x0042_0011, 0x0047_0610] {
        let _ = send_hda_verb(&harness, &mem, verb);
    }

    for i in 0..4u64 {
        mem.write_u64_le(BDL + i * 16, SAMPLES + i * 1920).unwrap();
        mem.write_u64_le(BDL + i * 16 + 8, 1920 | (1u64 << 32)).unwrap();
    }
    let before_play = sound.played_bytes.load(Ordering::Relaxed);
    let before_rec = sound.recorded_bytes.load(Ordering::Relaxed);
    for stream in [0x80u64, FIRST_OUT] {
        harness.bar_write(0, stream + 0x18, 4, BDL);
        harness.bar_write(0, stream + 0x1c, 4, BDL >> 32);
        harness.bar_write(0, stream + 0x08, 4, 4 * 1920);
        harness.bar_write(0, stream + 0x0c, 2, 3);
        harness.bar_write(0, stream + 0x12, 2, 0x0011);
        harness.bar_write(0, stream + 0x02, 1, 0x10);
    }
    harness.bar_write(0, 0x20, 4, 0xc000_00ff);
    harness.bar_write(0, 0x80, 1, 0x02);
    harness.bar_write(0, FIRST_OUT, 1, 0x02);

    let deadline = Instant::now() + WORKER_TIMEOUT;
    while sound.played_bytes.load(Ordering::Relaxed) == before_play
        || sound.recorded_bytes.load(Ordering::Relaxed) == before_rec
    {
        assert!(Instant::now() < deadline, "HDA worker stopped playing/recording after fuzz + reset");
        thread::sleep(Duration::from_millis(2));
    }

    // Pausing the HDA device must freeze both playback/capture DMA and WALCLK immediately,
    // and resuming must restart audio pumping cleanly.
    card.set_paused(true);
    let paused_play = sound.played_bytes.load(Ordering::Relaxed);
    let paused_rec = sound.recorded_bytes.load(Ordering::Relaxed);
    let paused_walclk = harness.bar_read(0, 0x30, 4);
    thread::sleep(Duration::from_millis(60));
    assert_eq!(sound.played_bytes.load(Ordering::Relaxed), paused_play, "HDA kept playing while paused");
    assert_eq!(sound.recorded_bytes.load(Ordering::Relaxed), paused_rec, "HDA kept recording while paused");
    assert_eq!(harness.bar_read(0, 0x30, 4), paused_walclk, "HDA WALCLK advanced while paused");

    card.set_paused(false);
    let resume_deadline = Instant::now() + WORKER_TIMEOUT;
    while sound.played_bytes.load(Ordering::Relaxed) == paused_play
        || sound.recorded_bytes.load(Ordering::Relaxed) == paused_rec
    {
        assert!(Instant::now() < resume_deadline, "HDA did not resume playing/recording after unpause");
        thread::sleep(Duration::from_millis(2));
    }
}
