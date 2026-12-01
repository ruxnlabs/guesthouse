//! A user queue on each engine, on a real card: one word written by a job sent the way Mesa
//! sends one, and the kernel's completion signal for it. A test skips itself where the kernel
//! offers no user queue for its engine, or where `GUESTHOUSE_USERQ_SKIP` names the engine
//! (`dma`, `compute`, `gfx`, comma-separated).
//!
//! A queue the kernel thinks hung is reset, and that can take the whole card with it. Save your
//! work, and run one engine at a time.
#![cfg(target_os = "linux")]

use guesthouse_backend_amd::{
    ComputeUserq, CpuAccess, DOMAIN_DOORBELL, DOMAIN_GTT, DOMAIN_VRAM, Device, GemHandle, GfxUserq,
    HW_IP_COMPUTE, HW_IP_DMA, HW_IP_GFX, MapFlags, MemoryType, SdmaUserq, Syncobj, close_buffer,
    create_buffer, map_buffer_fenced, pm4_pad, pm4_write_ib, query_userq_compute_eop,
    query_userq_gfx_shadow_csa, query_userq_sdma_csa, sdma_write_ib, unmap_buffer, wait_eventfd,
};
use std::io;

const PAGE: u64 = 4096;
/// Mesa's ring size.
const RING: u64 = 0x1_0000;
const MAGIC: u32 = 0x75E8_90D0;
const WAIT_MS: i32 = 2000;
/// `AMDGPU_FAMILY_GC_12_0_0`.
const FAMILY_GFX12: u32 = 152;
const PM4_IB_ALIGNMENT_DWORDS: usize = 8;

/// The card and the buffers every engine's queue needs, mapped one after another.
struct Rig {
    device: Device,
    align: u64,
    gfx12: bool,
    next_va: u64,
    mapped: Vec<(GemHandle, u64, u64)>,
    unmapped: Vec<GemHandle>,
    /// Holds the fence of the last mapping's page-table update.
    tables: Syncobj,
}

impl Rig {
    /// The card, unless the engine is skipped or has no user queue here.
    fn open(name: &str, ip: u32, base: u64) -> Option<Self> {
        let skipped = std::env::var("GUESTHOUSE_USERQ_SKIP")
            .ok()
            .is_some_and(|list| list.split(',').any(|engine| engine.trim().eq_ignore_ascii_case(name)));
        if skipped {
            eprintln!("GUESTHOUSE_USERQ_SKIP names {name}; skipping the user queue proof");
            return None;
        }
        let Ok(device) = Device::open(None) else {
            eprintln!("no AMD render node; skipping the user queue proof");
            return None;
        };
        let info = device.info().clone();
        if info.userq_ip_mask & (1 << ip) == 0 {
            eprintln!(
                "this card's kernel offers no {name} user queue (mask {:#x}); skipping the proof",
                info.userq_ip_mask
            );
            return None;
        }
        eprintln!(
            "{name}: user queue mask {:#x}, family {}, address alignment {:#x}",
            info.userq_ip_mask, info.family, info.va_alignment
        );
        let tables = Syncobj::create(&device).unwrap();
        Some(Self {
            align: info.va_alignment.max(PAGE),
            gfx12: info.family == FAMILY_GFX12,
            next_va: info.va_start + base,
            mapped: Vec::new(),
            unmapped: Vec::new(),
            tables,
            device,
        })
    }

    /// A buffer of at least `bytes`, mapped on the card. Returns it and its address.
    fn buffer(&mut self, bytes: u64, domain: u64, cpu: CpuAccess) -> (GemHandle, u64) {
        let bytes = bytes.max(1).next_multiple_of(self.align);
        let flags =
            MapFlags { readable: true, writable: true, executable: true, memory_type: MemoryType::Uncached };
        let buffer = create_buffer(&self.device, bytes, self.align, domain, cpu).unwrap();
        let address = self.next_va;
        map_buffer_fenced(&self.device, buffer, address, 0, bytes, flags, self.tables.handle()).unwrap();
        self.next_va += bytes;
        self.mapped.push((buffer, address, bytes));
        (buffer, address)
    }

    /// The doorbell page, which the card never reads through an address of this open.
    fn doorbell(&mut self) -> GemHandle {
        let doorbell =
            create_buffer(&self.device, PAGE, self.align, DOMAIN_DOORBELL, CpuAccess::NotNeeded).unwrap();
        self.unmapped.push(doorbell);
        doorbell
    }

    /// Waits until every mapping so far is in the card's page tables, as Mesa does before it
    /// makes a queue. A kernel that hands back no fence leaves nothing to wait on but time.
    fn settle(&self) {
        let reached = self
            .tables
            .arm_eventfd(&self.device)
            .and_then(|event| wait_eventfd(&event, WAIT_MS))
            .unwrap_or(false);
        if !reached {
            eprintln!("no page-table fence from this kernel; pausing instead");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// Sends one job with `submit` and checks all three signs of it: the word it wrote, the
    /// queue's own fence word, and the kernel's signal.
    fn prove(
        &self,
        target: GemHandle,
        fence: GemHandle,
        submit: impl FnOnce(&Device, &Syncobj) -> io::Result<u64>,
    ) {
        let target = self.device.map_cpu(target, PAGE as usize).unwrap();
        let fence = self.device.map_cpu(fence, PAGE as usize).unwrap();
        let signal = Syncobj::create(&self.device).unwrap();
        let done = submit(&self.device, &signal).expect("sending the job");
        let event = signal.arm_eventfd(&self.device).unwrap();
        let signalled = wait_eventfd(&event, WAIT_MS);
        let fence_now = u64::from(fence.read_u32(0)) | u64::from(fence.read_u32(4)) << 32;
        eprintln!(
            "signalled: {signalled:?}, target word {:#x} (want {MAGIC:#x}), fence word {fence_now:#x} (want {done:#x})",
            target.read_u32(0)
        );
        assert_eq!(target.read_u32(0), MAGIC, "the job's write did not land");
        assert_eq!(fence_now, done, "the queue's own fence word was not written");
        assert_eq!(signalled.ok(), Some(true), "the kernel never signalled the job as done");
        signal.destroy(&self.device);
    }

    fn close(self) {
        for &(buffer, address, bytes) in &self.mapped {
            unmap_buffer(&self.device, buffer, address, bytes).unwrap();
        }
        for buffer in self.mapped.iter().map(|&(buffer, ..)| buffer).chain(self.unmapped.iter().copied()) {
            close_buffer(&self.device, buffer);
        }
        self.tables.destroy(&self.device);
    }
}

/// A command buffer holding `dwords`, mapped and written. Returns its address.
fn job(rig: &mut Rig, dwords: &[u32]) -> u64 {
    let (buffer, address) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    rig.device.map_cpu(buffer, PAGE as usize).unwrap().write_dwords(dwords);
    address
}

#[test]
fn a_dma_user_queue_writes_through_a_card_whose_kernel_supports_it() {
    let Some(mut rig) = Rig::open("dma", HW_IP_DMA, 0x8_0000_0000) else { return };
    let (csa_size, csa_alignment) = query_userq_sdma_csa(&rig.device).unwrap();
    eprintln!("dma: context-save area {csa_size} bytes, aligned to {csa_alignment}");
    assert_ne!(csa_size, 0, "a card offering DMA user queues names a context-save area size");

    let (ring, ring_va) = rig.buffer(RING, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, rptr_va) = rig.buffer(PAGE, DOMAIN_VRAM, CpuAccess::Required);
    let (wptr, wptr_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, csa_va) = rig.buffer(u64::from(csa_size), DOMAIN_VRAM, CpuAccess::NotNeeded);
    let (target, target_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let (fence, fence_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let commands = sdma_write_ib(target_va, &[MAGIC]);
    let job_va = job(&mut rig, &commands);
    let doorbell = rig.doorbell();
    rig.settle();

    let mut queue = SdmaUserq::create(
        rig.device.file(),
        ring,
        ring_va,
        RING,
        rptr_va,
        wptr,
        wptr_va,
        doorbell,
        csa_va,
        fence_va,
    )
    .unwrap();
    rig.prove(target, fence, |device, signal| queue.submit(device, job_va, commands.len() as u32, signal));
    queue.destroy(&rig.device);
    rig.close();
}

#[test]
fn a_compute_user_queue_writes_through_a_card_whose_kernel_supports_it() {
    let Some(mut rig) = Rig::open("compute", HW_IP_COMPUTE, 0x9_0000_0000) else { return };
    let (eop_size, eop_alignment) = query_userq_compute_eop(&rig.device).unwrap();
    eprintln!("compute: end-of-pipe buffer {eop_size} bytes, aligned to {eop_alignment}");
    assert_ne!(eop_size, 0, "a card offering COMPUTE user queues names an end-of-pipe buffer size");

    let (ring, ring_va) = rig.buffer(RING, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, rptr_va) = rig.buffer(PAGE, DOMAIN_VRAM, CpuAccess::Required);
    let (wptr, wptr_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, eop_va) = rig.buffer(u64::from(eop_size), DOMAIN_VRAM, CpuAccess::NotNeeded);
    let (target, target_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let (fence, fence_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let mut commands = pm4_write_ib(target_va, &[MAGIC]);
    pm4_pad(&mut commands, PM4_IB_ALIGNMENT_DWORDS);
    let job_va = job(&mut rig, &commands);
    let doorbell = rig.doorbell();
    rig.settle();

    let mut queue = ComputeUserq::create(
        rig.device.file(),
        ring,
        ring_va,
        RING,
        rptr_va,
        wptr,
        wptr_va,
        doorbell,
        eop_va,
        fence_va,
        rig.gfx12,
    )
    .unwrap();
    rig.prove(target, fence, |device, signal| queue.submit(device, job_va, commands.len() as u32, signal));
    queue.destroy(&rig.device);
    rig.close();
}

#[test]
fn a_gfx_user_queue_writes_through_a_card_whose_kernel_supports_it() {
    let Some(mut rig) = Rig::open("gfx", HW_IP_GFX, 0xA_0000_0000) else { return };
    let (shadow_size, shadow_alignment, csa_size, csa_alignment) =
        query_userq_gfx_shadow_csa(&rig.device).unwrap();
    eprintln!(
        "gfx: shadow {shadow_size} bytes aligned to {shadow_alignment}, context-save area {csa_size} bytes \
         aligned to {csa_alignment}"
    );
    assert_ne!(shadow_size, 0, "a card offering GFX user queues names a shadow buffer size");
    assert_ne!(csa_size, 0, "a card offering GFX user queues names a context-save area size");

    let (ring, ring_va) = rig.buffer(RING, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, rptr_va) = rig.buffer(PAGE, DOMAIN_VRAM, CpuAccess::Required);
    let (wptr, wptr_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::NotNeeded);
    let (_, shadow_va) = rig.buffer(u64::from(shadow_size), DOMAIN_VRAM, CpuAccess::NotNeeded);
    let (_, csa_va) = rig.buffer(u64::from(csa_size), DOMAIN_VRAM, CpuAccess::NotNeeded);
    let (target, target_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let (fence, fence_va) = rig.buffer(PAGE, DOMAIN_GTT, CpuAccess::Required);
    let mut commands = pm4_write_ib(target_va, &[MAGIC]);
    pm4_pad(&mut commands, PM4_IB_ALIGNMENT_DWORDS);
    let job_va = job(&mut rig, &commands);
    let doorbell = rig.doorbell();
    rig.settle();

    let mut queue = GfxUserq::create(
        rig.device.file(),
        ring,
        ring_va,
        RING,
        rptr_va,
        wptr,
        wptr_va,
        doorbell,
        shadow_va,
        csa_va,
        fence_va,
        rig.gfx12,
    )
    .unwrap();
    rig.prove(target, fence, |device, signal| queue.submit(device, job_va, commands.len() as u32, signal));
    queue.destroy(&rig.device);
    rig.close();
}
