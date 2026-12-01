//! What goes on a user queue's ring for one job.
//!
//! A `DRM_AMDGPU_CS` submission hands the kernel a command buffer and the kernel wraps it: the
//! call into the buffer, a fence write, and the interrupt that tells it the job is done. A user
//! queue has no kernel in the path, so the wrapping is ours, and the kernel learns a job is done
//! only from one packet: the protected fence signal. It makes the card write the ring position
//! reached into fence memory the kernel owns (named in the queue's MQD, read-only to us), and the
//! kernel signals `DRM_AMDGPU_USERQ_SIGNAL`'s sync objects when that value reaches the write
//! pointer it sampled. A ring without it runs its job and is then reset as hung.
//!
//! The order and every bit here follow radeonsi's winsys, the one production user of this uAPI:
//! `amdgpu_cs_add_userq_packets` in Mesa's `src/gallium/winsys/amdgpu/drm/amdgpu_cs.cpp`, with the
//! field positions from `src/amd/packets/cp_pm4_table_data_gfx11.json` and `_gfx12.json`. Left
//! out, as a job with no dependencies and no drawing needs neither: the `FENCE_WAIT_MULTI` packets
//! for fences `DRM_AMDGPU_USERQ_WAIT` returns, the GFX 11.5 `COND_EXEC` skip, and the GFX queue's
//! register-shadow command buffer.

const PM4_HDP_FLUSH: u32 = 0x95;
const PM4_INDIRECT_BUFFER: u32 = 0x3F;
const PM4_RELEASE_MEM: u32 = 0x49;
const PM4_PROTECTED_FENCE_SIGNAL: u32 = 0xD0;

/// A type-3 PM4 header: `count` is the packet's dwords after the header, less one.
const fn pm4(opcode: u32, count: u32) -> u32 {
    (3 << 30) | ((count & 0x3FFF) << 16) | ((opcode & 0xFF) << 8)
}

// INDIRECT_BUFFER's last dword: the size in dwords, and whose address space the buffer is read
// in. The GFX queue's front end and the COMPUTE queue's take the queue's own from different bits.
const IB_INHERIT_VMID_PFP: u32 = 1 << 22;
const IB_VALID: u32 = 1 << 23;
const IB_INHERIT_VMID_MEC: u32 = 1 << 30;

// RELEASE_MEM's event dword and data dword.
const EVENT_CACHE_FLUSH_AND_INV_TS: u32 = 0x14;
const EVENT_INDEX_EOP: u32 = 5 << 8;
const GCR_GLM_WB: u32 = 1 << 12;
const GCR_GLM_INV: u32 = 1 << 13;
const GCR_GL2_WB: u32 = 1 << 21;
const GCR_SEQ: u32 = 1 << 22;
const CACHE_POLICY_BYPASS: u32 = 3 << 25;
const DATA_SEL_64BIT: u32 = 2 << 29;

/// A PM4 no-op that is its header alone, which GFX11 and later take on both PM4 engines.
const PM4_NOP_ONE_DWORD: u32 = 0xFFFF_1000;

/// Pads a PM4 command buffer with no-ops to a multiple of `dwords`.
pub fn pm4_pad(ib: &mut Vec<u32>, dwords: usize) {
    while !ib.len().is_multiple_of(dwords) {
        ib.push(PM4_NOP_ONE_DWORD);
    }
}

/// The dwords [`gfx_job`] puts on the ring.
pub const GFX_JOB_DWORDS: u64 = 2 + 4 + 8 + 2;

/// The engine a PM4 queue is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pm4Engine {
    Gfx,
    Compute,
}

/// One job on a GFX or COMPUTE queue whose ring position is `wptr` dwords: the call into the
/// command buffer at `ib_va`, the queue's own fence word at `fence_va` set to the returned value,
/// and the protected fence signal. The value is the ring position after the job, so the fence
/// word reads as "done up to here", as Mesa's does.
pub fn gfx_job(
    engine: Pm4Engine,
    gfx12: bool,
    ib_va: u64,
    ib_dwords: u32,
    fence_va: u64,
    wptr: u64,
) -> (Vec<u32>, u64) {
    let done = wptr + GFX_JOB_DWORDS;
    let whose = match engine {
        Pm4Engine::Gfx => IB_INHERIT_VMID_PFP,
        Pm4Engine::Compute => IB_VALID | IB_INHERIT_VMID_MEC,
    };
    // GFX12 has no metadata cache to write back and invalidate; the two bits mean nothing there.
    let metadata = if gfx12 { 0 } else { GCR_GLM_WB | GCR_GLM_INV };
    let ring = vec![
        pm4(PM4_HDP_FLUSH, 0),
        0,
        pm4(PM4_INDIRECT_BUFFER, 2),
        ib_va as u32,
        (ib_va >> 32) as u32,
        ib_dwords | whose,
        pm4(PM4_RELEASE_MEM, 6),
        EVENT_CACHE_FLUSH_AND_INV_TS
            | EVENT_INDEX_EOP
            | metadata
            | GCR_GL2_WB
            | GCR_SEQ
            | CACHE_POLICY_BYPASS,
        DATA_SEL_64BIT,
        fence_va as u32,
        (fence_va >> 32) as u32,
        done as u32,
        (done >> 32) as u32,
        0,
        // Last, so the kernel's value and ours name the same ring position.
        pm4(PM4_PROTECTED_FENCE_SIGNAL, 0),
        0,
    ];
    debug_assert_eq!(ring.len() as u64, GFX_JOB_DWORDS);
    (ring, done)
}

const SDMA_NOP: u32 = 0x0;
const SDMA_INDIRECT_BUFFER: u32 = 0x4;
const SDMA_FENCE: u32 = 0x5;
/// The fence packet's memory type, uncached, in the header's top half.
const SDMA_FENCE_UNCACHED: u32 = 3 << 16;
/// The fence packet's sub-opcode for the kernel's own fence memory: a header and nothing else.
const SDMA_FENCE_PROTECTED: u32 = 3 << 8;
const SDMA_IB_PACKET_DWORDS: u64 = 6;
const SDMA_ALIGNMENT_DWORDS: u64 = 8;

/// One job on an SDMA queue whose ring position is `wptr` dwords: the call into the command
/// buffer at `ib_va` (its size a multiple of eight dwords, as [`crate::sdma_write_ib`] pads it),
/// the queue's own 64-bit fence word at `fence_va` set to the returned value in two halves, and
/// the protected fence. `csa_va` is the queue's context-save area, which the call names again.
pub fn sdma_job(ib_va: u64, ib_dwords: u32, csa_va: u64, fence_va: u64, wptr: u64) -> (Vec<u32>, u64) {
    debug_assert_eq!(fence_va & 3, 0, "the fence word is dword-aligned");
    // The call must end on an eight-dword boundary of the ring.
    let pad = (SDMA_ALIGNMENT_DWORDS - (wptr + SDMA_IB_PACKET_DWORDS) % SDMA_ALIGNMENT_DWORDS)
        % SDMA_ALIGNMENT_DWORDS;
    let done = wptr + pad + SDMA_IB_PACKET_DWORDS + 4 + 4 + 1;
    let mut ring = vec![SDMA_NOP; pad as usize];
    ring.extend([
        SDMA_INDIRECT_BUFFER,
        ib_va as u32,
        (ib_va >> 32) as u32,
        ib_dwords,
        csa_va as u32,
        (csa_va >> 32) as u32,
        SDMA_FENCE | SDMA_FENCE_UNCACHED,
        fence_va as u32,
        (fence_va >> 32) as u32,
        done as u32,
        SDMA_FENCE | SDMA_FENCE_UNCACHED,
        (fence_va + 4) as u32,
        ((fence_va + 4) >> 32) as u32,
        (done >> 32) as u32,
        SDMA_FENCE | SDMA_FENCE_PROTECTED,
    ]);
    (ring, done)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IB: u64 = 0x1_2345_6000;
    const FENCE: u64 = 0x2_0000_1000;

    #[test]
    fn a_gfx_job_is_flush_call_fence_then_the_protected_signal() {
        let (ring, done) = gfx_job(Pm4Engine::Gfx, false, IB, 5, FENCE, 0x100);
        assert_eq!(done, 0x110);
        assert_eq!(
            ring,
            [
                0xC000_9500,
                0,
                0xC002_3F00,
                0x2345_6000,
                0x1,
                5 | 1 << 22,
                0xC006_4900,
                0x0660_3514,
                0x4000_0000,
                0x0000_1000,
                0x2,
                0x110,
                0,
                0,
                0xC000_D000,
                0,
            ]
        );
    }

    #[test]
    fn a_gfx12_job_leaves_the_metadata_cache_bits_out() {
        let (ring, _) = gfx_job(Pm4Engine::Gfx, true, IB, 5, FENCE, 0);
        assert_eq!(ring[7], 0x0660_0514);
    }

    #[test]
    fn a_compute_job_reads_its_buffer_through_the_compute_front_end() {
        let (ring, _) = gfx_job(Pm4Engine::Compute, true, IB, 5, FENCE, 0);
        assert_eq!(ring[5], 5 | 1 << 23 | 1 << 30);
    }

    #[test]
    fn the_fence_value_carries_past_32_bits() {
        let (ring, done) = gfx_job(Pm4Engine::Gfx, true, IB, 5, FENCE, 0xFFFF_FFFF);
        assert_eq!(done, 0x1_0000_000F);
        assert_eq!((ring[11], ring[12]), (0xF, 1));
    }

    #[test]
    fn an_sdma_call_ends_on_eight_dwords_wherever_the_ring_stands() {
        for wptr in 0..32u64 {
            let (ring, done) = sdma_job(IB, 8, 0x3_0000_0000, FENCE, wptr);
            let pad = ring.iter().take_while(|&&dword| dword == SDMA_NOP).count() as u64;
            assert!(pad < 8);
            assert_eq!((wptr + pad + 6) % 8, 0, "from ring position {wptr}");
            assert_eq!(done, wptr + ring.len() as u64);
        }
    }

    #[test]
    fn an_sdma_job_is_call_two_fence_halves_then_the_protected_fence() {
        let (ring, done) = sdma_job(IB, 8, 0x3_0000_4000, FENCE, 2);
        assert_eq!(done, 2 + 15);
        assert_eq!(
            ring,
            [
                0x4,
                0x2345_6000,
                0x1,
                8,
                0x0000_4000,
                0x3,
                0x0003_0005,
                0x0000_1000,
                0x2,
                17,
                0x0003_0005,
                0x0000_1004,
                0x2,
                0,
                0x0000_0305,
            ]
        );
    }
}
