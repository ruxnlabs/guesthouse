//! Video memory moved off a real card and back, with what it holds checked word for word. Without an
//! AMD card each test says so and returns, so they are green on any machine and real only on one with
//! the card.

use crate::memory::{self, CpuAccess, DOMAIN_GTT};
use crate::space_vm::Origin;
use crate::{AmdBackend, Bo};
use guesthouse_backend::{Backend, MemoryId, MemoryKind, SpaceId};
use std::os::fd::AsRawFd;
use std::time::Instant;

const MIB: u64 = 1 << 20;
const BUFFER: u64 = 32 * MIB;
/// GFX10's 64 KiB render-target layout with XOR, as a guest's driver gives most of its surfaces.
const TILED: MemoryKind = MemoryKind(27);
const ALL_OF_IT: u64 = u64::MAX;

struct Rig {
    backend: AmdBackend,
    space: SpaceId,
    /// Host memory the DMA engine copies through, as a tiled buffer isn't the CPU's to reach.
    staging: Bo,
}

impl Rig {
    fn open() -> Option<Self> {
        let Ok(mut backend) = AmdBackend::open_card(None) else {
            eprintln!("no AMD render node; skipping");
            return None;
        };
        backend.make_always_valid();
        let space = backend.create_address_space(&[]).unwrap();
        let alignment = backend.device.info().va_alignment;
        let handle =
            memory::create(&backend.device, BUFFER, alignment, DOMAIN_GTT, CpuAccess::Required).unwrap();
        let staging = Bo { handle, origin: Origin::Made, vram_bytes: 0, exported: false };
        Some(Self { backend, space, staging })
    }

    fn staging_words(&mut self) -> &mut [u32] {
        let start = self.backend.cpu_reach(self.staging.handle, self.staging.origin, 0, BUFFER).unwrap();
        // SAFETY: the view is `BUFFER` bytes of this rig's own buffer, page aligned, and no run that
        // uses it is on the card: `move_with_dma` waits for its own.
        unsafe { std::slice::from_raw_parts_mut(start.cast(), BUFFER as usize / 4) }
    }

    fn write(&mut self, memory: MemoryId, seed: u32) {
        for (at, word) in self.staging_words().iter_mut().enumerate() {
            *word = pattern(seed, at);
        }
        let to = self.backend.memory[&memory];
        self.backend.move_with_dma(self.space, self.staging, to, BUFFER).unwrap();
    }

    fn check(&mut self, memory: MemoryId, seed: u32, when: &str) {
        self.staging_words().fill(0);
        let from = self.backend.memory[&memory];
        self.backend.move_with_dma(self.space, from, self.staging, BUFFER).unwrap();
        let words = self.staging_words();
        let wrong = words.iter().enumerate().find(|&(at, &word)| word != pattern(seed, at));
        assert_eq!(wrong, None, "buffer {} differs {when}", memory.0);
    }

    /// Video memory the first open and the space's hold now, by the kernel's count, in MiB.
    fn on_card(&self) -> (u64, u64) {
        let first = resident(self.backend.device.as_raw_fd(), "vram");
        (first / MIB, resident(self.backend.spaces[&self.space].vm.file().as_raw_fd(), "vram") / MIB)
    }

    fn close(mut self, buffers: &[MemoryId]) {
        buffers.iter().for_each(|&memory| self.backend.release_memory(memory));
        self.backend.cpu_views.remove(&self.staging.handle);
        self.backend.destroy_address_space(self.space);
        memory::close(&self.backend.device, self.staging.handle);
    }
}

/// A word no other place in any buffer here is likely to hold.
fn pattern(seed: u32, at: usize) -> u32 {
    (at as u32).wrapping_mul(0x9e37_79b1).rotate_left(seed % 31) ^ seed.wrapping_mul(0x85eb_ca6b)
}

/// What the kernel says an open of the card has in `region`, in bytes.
fn resident(fd: i32, region: &str) -> u64 {
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
    let key = format!("drm-resident-{region}:");
    let line = text.lines().find_map(|line| line.strip_prefix(&key)).unwrap_or("0");
    let mut words = line.split_whitespace();
    let count: u64 = words.next().unwrap().parse().unwrap();
    count
        * if words.next() == Some("KiB") {
            1024
        } else if line.contains("MiB") {
            MIB
        } else {
            1
        }
}

#[test]
fn a_pause_moves_every_kind_of_buffer_off_the_card_and_back_with_its_content() {
    let Some(mut rig) = Rig::open() else { return };
    let before = rig.on_card();
    let mut buffers = Vec::new();
    for kind in [MemoryKind::PLAIN, TILED] {
        buffers.push(rig.backend.allocate_video_memory(BUFFER, kind).unwrap().0);
        buffers.push(rig.backend.allocate_video_memory_in(BUFFER, kind, rig.space).unwrap().0);
    }
    for (seed, &memory) in buffers.iter().enumerate() {
        rig.write(memory, seed as u32 + 1);
    }
    let held = rig.on_card();
    let total = BUFFER * buffers.len() as u64;
    assert!(held.0 + held.1 >= before.0 + before.1 + total / MIB, "{before:?} then {held:?}");

    for round in 0..3 {
        let started = Instant::now();
        assert_eq!(rig.backend.release_video_memory(ALL_OF_IT), total);
        assert_eq!(rig.backend.release_video_memory(ALL_OF_IT), 0, "no buffer is taken up twice");
        let took = started.elapsed();
        let away = rig.on_card();
        eprintln!("round {round}: {} MiB off the card in {took:?}: {held:?} to {away:?} MiB", total / MIB);
        assert!(
            away.0 <= before.0 && away.1 <= before.1 + 1,
            "left on the card: {away:?}, {before:?} before"
        );
        for (seed, &memory) in buffers.iter().enumerate() {
            rig.check(memory, seed as u32 + 1, "while it was off the card");
        }
        rig.backend.restore_video_memory();
        for (seed, &memory) in buffers.iter().enumerate() {
            rig.check(memory, seed as u32 + 1, "after it was let back");
        }
        eprintln!("round {round}: let back, {:?} MiB after one copy of each", rig.on_card());
    }
    rig.close(&buffers);
}

#[test]
fn a_step_takes_no_more_than_host_ram_has_room_for_and_the_next_takes_the_rest() {
    let Some(mut rig) = Rig::open() else { return };
    let take = |rig: &mut Rig| rig.backend.allocate_video_memory(BUFFER, MemoryKind::PLAIN).unwrap().0;
    let buffers = [take(&mut rig), take(&mut rig), take(&mut rig)];
    for (seed, &memory) in buffers.iter().enumerate() {
        rig.write(memory, seed as u32 + 1);
    }
    assert_eq!(rig.backend.release_video_memory(BUFFER - 1), 0, "not one of them fits");
    assert_eq!(rig.backend.release_video_memory(2 * BUFFER), 2 * BUFFER);
    // Gone meanwhile, as by a message the guest sent just before it was held.
    rig.backend.release_memory(buffers[0]);
    let left = rig.backend.release_video_memory(ALL_OF_IT);
    assert!(left <= BUFFER, "{left:#x}");
    rig.backend.restore_video_memory();
    for (seed, &memory) in buffers.iter().enumerate().skip(1) {
        rig.check(memory, seed as u32 + 1, "after it was let back");
    }
    rig.close(&buffers[1..]);
}
