//! Bounded binary ring format for `<run_dir>/lens-gpu.bin` (Interface 2) and the `#[repr(C)]`
//! `kosm_host_lens_row` structure matching `kosm_host.h` (Interface 1).
//!
//! Every slot in the ring is 128 bytes with a leading `seq`, a trailing `commit_seq`, and a 64-bit
//! checksum covering bytes `0..120`, so a reader in another process can never mistake a torn or
//! cut-off write for a complete record.

pub const LENS_GPU_FILE: &str = "lens-gpu.bin";
pub const LENS_GPU_MAGIC: [u8; 8] = *b"GHLGPU01";
pub const LENS_GPU_VERSION: u32 = 1;
pub const LENS_GPU_RECORD_BYTES: usize = 128;
/// Default ring capacity: 524,288 records × 128 bytes = 64 MiB sparse (plus 128-byte header).
/// Holds ~40 s of deep WickedEngine (~13,000 rows/s) and ~10 minutes of light telemetry; the file
/// grows sparsely with written slots and is unlinked on the next fresh VM start to reclaim disk space.
pub const LENS_GPU_DEFAULT_CAPACITY: u64 = 524_288;
/// Upper bound accepted by readers so a malformed header cannot force an unbounded read (128 MiB).
pub const LENS_GPU_MAX_CAPACITY: u64 = 1_048_576;

/// `lens-gpu.bin` record kinds.
pub const GPU_RECORD_CLOCK: u32 = 1;
pub const GPU_RECORD_ROW: u32 = 2;

/// Clock-line flag indicating `counter_offset` was received from QEMU/VMM.
pub const CLOCK_FLAG_HAS_COUNTER_OFFSET: u32 = 1 << 0;

// Interface 1 constants from Mesa's `src/kosmickrisp/bridge/remote/host/kosm_host.h` (ABI 2).
pub const KOSM_HOST_LENS_OFF: u32 = 0;
pub const KOSM_HOST_LENS_LIGHT: u32 = 1;
pub const KOSM_HOST_LENS_DEEP: u32 = 2;

pub const KOSM_HOST_LENS_COMMIT: u32 = 1;
pub const KOSM_HOST_LENS_WAIT: u32 = 2;
pub const KOSM_HOST_LENS_SHOW: u32 = 3;
pub const KOSM_HOST_LENS_SHOWN: u32 = 4;
pub const KOSM_HOST_LENS_SKIP: u32 = 5;
pub const KOSM_HOST_LENS_PIPE: u32 = 6;
pub const KOSM_HOST_LENS_PASS: u32 = 7;
pub const KOSM_HOST_LENS_PART: u32 = 8;
pub const KOSM_HOST_LENS_SURF: u32 = 9;

pub const KOSM_HOST_LENS_SURF_WRITE: u32 = 1;
pub const KOSM_HOST_LENS_SURF_READ: u32 = 2;
pub const KOSM_HOST_LENS_SURF_IMPORTED: u32 = 1 << 0;
pub const KOSM_HOST_LENS_SURF_INFERRED: u32 = 1 << 1;

pub const KOSM_HOST_LENS_SKIP_PIPELINE: u32 = 1;
pub const KOSM_HOST_LENS_SKIP_LIBRARY: u32 = 2;
pub const KOSM_HOST_LENS_SKIP_GROUP: u32 = 3;
pub const KOSM_HOST_LENS_SKIP_RENDER: u32 = 4;
pub const KOSM_HOST_LENS_SKIP_MULTI: u32 = 5;
pub const KOSM_HOST_LENS_SKIP_INSTANCE: u32 = 6;

pub const KOSM_HOST_LENS_RENDER: u32 = 1;
pub const KOSM_HOST_LENS_COMPUTE: u32 = 2;
pub const KOSM_HOST_LENS_MESH: u32 = 3;
pub const KOSM_HOST_LENS_PIPE_FAILED: u32 = 1 << 8;
pub const KOSM_HOST_LENS_PIPE_WAIT: u32 = 1 << 9;
/// Bit set in `COMMIT.what` and `PART.what` when GPU start time (`t[3]`) was estimated (e.g.
/// when Metal reported `GPUStartTime == 0` on ray-tracing acceleration-structure build commits).
/// Mask off before reading `COMMIT.what` as the `PART` count or `PART.what` as its ordinal.
pub const KOSM_HOST_LENS_START_ESTIMATED: u32 = 1 << 31;
/// `PASS.op` bit flags (`kosm_host.h`: bit 0 / `1` is unused).
/// `KOSM_HOST_LENS_PASS_MIXED` (`2`): a compute dispatch group between two barriers ran more than one shader.
pub const KOSM_HOST_LENS_PASS_MIXED: u32 = 1 << 1;
/// `PASS.op` flag (`4`): the group's time includes dispatches added by the helper (multi-draws, checks).
pub const KOSM_HOST_LENS_PASS_HELPER: u32 = 1 << 2;

/// `GpuRingHeader.flags` bit set while `libkosm_host`'s Lens row drainer is active in `pvg-host`.
/// When clear, the CLI knows no Kosmodrom drainer is running and does not wait on handshakes.
pub const GPU_HDR_FLAG_KOSM_READY: u32 = 1 << 0;
/// `GpuRingHeader.flags` bit set when the most recently acknowledged drain (`ack_ask_seq`) hit the
/// batch cap or a write error before emptying the host dylib queue.
pub const GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE: u32 = 1 << 1;

/// Exact C layout of `struct kosm_host_lens_row` in `kosm_host.h` (96 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KosmLensRow {
    pub kind: u32,
    pub pid: u32,
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
    pub t: [u64; 5],
    pub a: u64,
    pub b: u64,
    pub what: u32,
    pub op: u32,
    pub pad: [u32; 2],
}

const _: () = {
    assert!(std::mem::size_of::<KosmLensRow>() == 96);
    assert!(std::mem::align_of::<KosmLensRow>() == 8);
    assert!(std::mem::offset_of!(KosmLensRow, kind) == 0);
    assert!(std::mem::offset_of!(KosmLensRow, pid) == 4);
    assert!(std::mem::offset_of!(KosmLensRow, ctx) == 8);
    assert!(std::mem::offset_of!(KosmLensRow, queue) == 10);
    assert!(std::mem::offset_of!(KosmLensRow, open_serial) == 12);
    assert!(std::mem::offset_of!(KosmLensRow, commit_no) == 16);
    assert!(std::mem::offset_of!(KosmLensRow, t) == 24);
    assert!(std::mem::offset_of!(KosmLensRow, a) == 64);
    assert!(std::mem::offset_of!(KosmLensRow, b) == 72);
    assert!(std::mem::offset_of!(KosmLensRow, what) == 80);
    assert!(std::mem::offset_of!(KosmLensRow, op) == 84);
    assert!(std::mem::offset_of!(KosmLensRow, pad) == 88);
};

/// Clock calibration and status record written alongside row batches in `lens-gpu.bin`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockLine {
    /// `mach_absolute_time()` scaled to nanoseconds.
    pub mach_ns: u64,
    /// Host Unix wall-clock timestamp in nanoseconds read beside `mach_ns`.
    pub wall_ns: u64,
    /// `Mac counter - guest CNTVCT_EL0` in counter ticks (from QEMU/VMM `CLOCK`).
    pub counter_offset: i64,
    /// Cumulative rows reported overwritten inside `libkosm_host` for this helper epoch.
    pub lost_total: u64,
    pub helper_pid: u32,
    pub timebase_numer: u32,
    pub timebase_denom: u32,
    /// Active Lens level (`KOSM_HOST_LENS_*`).
    pub depth: u32,
    /// [`CLOCK_FLAG_HAS_COUNTER_OFFSET`] when `counter_offset` is known.
    pub flags: u32,
}

impl ClockLine {
    pub const fn has_counter_offset(&self) -> bool {
        (self.flags & CLOCK_FLAG_HAS_COUNTER_OFFSET) != 0
    }
}

/// 128-byte header at offset 0 of `lens-gpu.bin`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuRingHeader {
    pub capacity: u64,
    pub write_seq: u64,
    pub helper_epoch: u32,
    pub helper_pid: u32,
    pub lost_total: u64,
    /// Highest `lens-ask` sequence counter acknowledged after flushing both logs and GPU rows.
    pub ack_ask_seq: u64,
    /// `mach_ns` of the latest `ClockLine` written to `lens-gpu.bin`.
    pub last_clock_mach_ns: u64,
    /// `KOSM_HOST_LENS_*` depth of the latest `ClockLine`.
    pub last_clock_depth: u32,
    /// [`GPU_HDR_FLAG_KOSM_READY`] while Kosmodrom's row drainer is attached.
    pub flags: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRingBody {
    Clock(ClockLine),
    Row(KosmLensRow),
}

/// One validated 128-byte record from `lens-gpu.bin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuRingRecord {
    pub seq: u64,
    pub helper_epoch: u32,
    pub body: GpuRingBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRingError {
    Empty,
    TruncatedHeader,
    BadMagic,
    WrongVersion(u32),
    BadChecksum,
    BadGeometry,
}

/// Result of reading and validating an entire `lens-gpu.bin` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGpuRing {
    pub header: GpuRingHeader,
    /// Valid records within the published header sequence window, sorted by ascending `seq`.
    pub records: Vec<GpuRingRecord>,
    /// Records lost due to ring wrap-around before the surviving window plus [`Self::in_ring_missing`].
    pub ring_overwritten: u64,
    /// Missing sequences inside the published ring window `[first_expected, header.write_seq]`
    /// (covering torn slots, truncated tail slots, and concurrent overwrites — counted once).
    pub in_ring_missing: u64,
    /// Inclusive missing sequence ranges `(lo, hi)` inside `[first_expected, header.write_seq]`,
    /// excluding slots that decoded as forward-compatible unknown record kinds.
    pub missing_seq_ranges: Vec<(u64, u64)>,
    /// Informational count of slots present in the file that failed checksum/geometry checks.
    pub torn_slots: u64,
    /// Trailing partial bytes past the last full 128-byte slot.
    pub truncated_tail_bytes: usize,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn encode_header(header: &GpuRingHeader) -> [u8; LENS_GPU_RECORD_BYTES] {
    let mut buf = [0u8; LENS_GPU_RECORD_BYTES];
    buf[0..8].copy_from_slice(&LENS_GPU_MAGIC);
    buf[8..12].copy_from_slice(&LENS_GPU_VERSION.to_le_bytes());
    buf[12..16].copy_from_slice(&(LENS_GPU_RECORD_BYTES as u32).to_le_bytes());
    buf[16..24].copy_from_slice(&header.capacity.to_le_bytes());
    buf[24..32].copy_from_slice(&header.write_seq.to_le_bytes());
    buf[32..36].copy_from_slice(&header.helper_epoch.to_le_bytes());
    buf[36..40].copy_from_slice(&header.helper_pid.to_le_bytes());
    buf[40..48].copy_from_slice(&header.lost_total.to_le_bytes());
    buf[48..56].copy_from_slice(&header.ack_ask_seq.to_le_bytes());
    buf[56..64].copy_from_slice(&header.last_clock_mach_ns.to_le_bytes());
    buf[64..68].copy_from_slice(&header.last_clock_depth.to_le_bytes());
    buf[68..72].copy_from_slice(&header.flags.to_le_bytes());
    let check = fnv1a64(&buf[0..120]);
    buf[120..128].copy_from_slice(&check.to_le_bytes());
    buf
}

pub fn decode_header(bytes: &[u8]) -> Result<GpuRingHeader, GpuRingError> {
    if bytes.is_empty() {
        return Err(GpuRingError::Empty);
    }
    if bytes.len() < LENS_GPU_RECORD_BYTES {
        return Err(GpuRingError::TruncatedHeader);
    }
    if bytes[0..8] != LENS_GPU_MAGIC {
        return Err(GpuRingError::BadMagic);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
    if version != LENS_GPU_VERSION {
        return Err(GpuRingError::WrongVersion(version));
    }
    let stored_check = u64::from_le_bytes(bytes[120..128].try_into().expect("8 bytes"));
    if fnv1a64(&bytes[0..120]) != stored_check {
        return Err(GpuRingError::BadChecksum);
    }
    let record_bytes = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes"));
    let capacity = u64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes"));
    if record_bytes as usize != LENS_GPU_RECORD_BYTES || capacity == 0 || capacity > LENS_GPU_MAX_CAPACITY {
        return Err(GpuRingError::BadGeometry);
    }
    Ok(GpuRingHeader {
        capacity,
        write_seq: u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes")),
        helper_epoch: u32::from_le_bytes(bytes[32..36].try_into().expect("4 bytes")),
        helper_pid: u32::from_le_bytes(bytes[36..40].try_into().expect("4 bytes")),
        lost_total: u64::from_le_bytes(bytes[40..48].try_into().expect("8 bytes")),
        ack_ask_seq: u64::from_le_bytes(bytes[48..56].try_into().expect("8 bytes")),
        last_clock_mach_ns: u64::from_le_bytes(bytes[56..64].try_into().expect("8 bytes")),
        last_clock_depth: u32::from_le_bytes(bytes[64..68].try_into().expect("4 bytes")),
        flags: u32::from_le_bytes(bytes[68..72].try_into().expect("4 bytes")),
    })
}

fn encode_clock_payload(clock: &ClockLine, out: &mut [u8; 96]) {
    out.fill(0);
    out[0..8].copy_from_slice(&clock.mach_ns.to_le_bytes());
    out[8..16].copy_from_slice(&clock.wall_ns.to_le_bytes());
    out[16..24].copy_from_slice(&clock.counter_offset.to_le_bytes());
    out[24..32].copy_from_slice(&clock.lost_total.to_le_bytes());
    out[32..36].copy_from_slice(&clock.helper_pid.to_le_bytes());
    out[36..40].copy_from_slice(&clock.timebase_numer.to_le_bytes());
    out[40..44].copy_from_slice(&clock.timebase_denom.to_le_bytes());
    out[44..48].copy_from_slice(&clock.depth.to_le_bytes());
    out[48..52].copy_from_slice(&clock.flags.to_le_bytes());
}

fn decode_clock_payload(bytes: &[u8]) -> ClockLine {
    ClockLine {
        mach_ns: u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
        wall_ns: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
        counter_offset: i64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes")),
        lost_total: u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes")),
        helper_pid: u32::from_le_bytes(bytes[32..36].try_into().expect("4 bytes")),
        timebase_numer: u32::from_le_bytes(bytes[36..40].try_into().expect("4 bytes")),
        timebase_denom: u32::from_le_bytes(bytes[40..44].try_into().expect("4 bytes")),
        depth: u32::from_le_bytes(bytes[44..48].try_into().expect("4 bytes")),
        flags: u32::from_le_bytes(bytes[48..52].try_into().expect("4 bytes")),
    }
}

fn encode_row_payload(row: &KosmLensRow, out: &mut [u8; 96]) {
    out[0..4].copy_from_slice(&row.kind.to_le_bytes());
    out[4..8].copy_from_slice(&row.pid.to_le_bytes());
    out[8..10].copy_from_slice(&row.ctx.to_le_bytes());
    out[10..12].copy_from_slice(&row.queue.to_le_bytes());
    out[12..16].copy_from_slice(&row.open_serial.to_le_bytes());
    out[16..24].copy_from_slice(&row.commit_no.to_le_bytes());
    for (i, &ts) in row.t.iter().enumerate() {
        let base = 24 + i * 8;
        out[base..base + 8].copy_from_slice(&ts.to_le_bytes());
    }
    out[64..72].copy_from_slice(&row.a.to_le_bytes());
    out[72..80].copy_from_slice(&row.b.to_le_bytes());
    out[80..84].copy_from_slice(&row.what.to_le_bytes());
    out[84..88].copy_from_slice(&row.op.to_le_bytes());
    out[88..92].copy_from_slice(&row.pad[0].to_le_bytes());
    out[92..96].copy_from_slice(&row.pad[1].to_le_bytes());
}

fn decode_row_payload(bytes: &[u8]) -> KosmLensRow {
    let mut t = [0u64; 5];
    for (i, dst) in t.iter_mut().enumerate() {
        let base = 24 + i * 8;
        *dst = u64::from_le_bytes(bytes[base..base + 8].try_into().expect("8 bytes"));
    }
    KosmLensRow {
        kind: u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes")),
        pid: u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")),
        ctx: u16::from_le_bytes(bytes[8..10].try_into().expect("2 bytes")),
        queue: u16::from_le_bytes(bytes[10..12].try_into().expect("2 bytes")),
        open_serial: u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")),
        commit_no: u64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes")),
        t,
        a: u64::from_le_bytes(bytes[64..72].try_into().expect("8 bytes")),
        b: u64::from_le_bytes(bytes[72..80].try_into().expect("8 bytes")),
        what: u32::from_le_bytes(bytes[80..84].try_into().expect("4 bytes")),
        op: u32::from_le_bytes(bytes[84..88].try_into().expect("4 bytes")),
        pad: [
            u32::from_le_bytes(bytes[88..92].try_into().expect("4 bytes")),
            u32::from_le_bytes(bytes[92..96].try_into().expect("4 bytes")),
        ],
    }
}

pub fn encode_record(record: &GpuRingRecord) -> [u8; LENS_GPU_RECORD_BYTES] {
    let mut buf = [0u8; LENS_GPU_RECORD_BYTES];
    buf[0..8].copy_from_slice(&record.seq.to_le_bytes());
    let (kind, payload): (u32, [u8; 96]) = match &record.body {
        GpuRingBody::Clock(clock) => {
            let mut p = [0u8; 96];
            encode_clock_payload(clock, &mut p);
            (GPU_RECORD_CLOCK, p)
        }
        GpuRingBody::Row(row) => {
            let mut p = [0u8; 96];
            encode_row_payload(row, &mut p);
            (GPU_RECORD_ROW, p)
        }
    };
    buf[8..12].copy_from_slice(&kind.to_le_bytes());
    buf[12..16].copy_from_slice(&record.helper_epoch.to_le_bytes());
    buf[16..112].copy_from_slice(&payload);
    buf[112..120].copy_from_slice(&record.seq.to_le_bytes());
    let check = fnv1a64(&buf[0..120]);
    buf[120..128].copy_from_slice(&check.to_le_bytes());
    buf
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotDecode {
    Empty,
    Torn,
    UnknownKind(u64),
    Valid(GpuRingRecord),
}

fn decode_slot(slot_bytes: &[u8], slot_index: u64, capacity: u64) -> SlotDecode {
    if slot_bytes.len() != LENS_GPU_RECORD_BYTES {
        return SlotDecode::Torn;
    }
    if slot_bytes.iter().all(|&b| b == 0) {
        return SlotDecode::Empty;
    }
    let seq = u64::from_le_bytes(slot_bytes[0..8].try_into().expect("8 bytes"));
    let commit_seq = u64::from_le_bytes(slot_bytes[112..120].try_into().expect("8 bytes"));
    if seq == 0 || seq != commit_seq || (seq - 1) % capacity != slot_index {
        return SlotDecode::Torn;
    }
    let stored_check = u64::from_le_bytes(slot_bytes[120..128].try_into().expect("8 bytes"));
    if fnv1a64(&slot_bytes[0..120]) != stored_check {
        return SlotDecode::Torn;
    }
    let record_kind = u32::from_le_bytes(slot_bytes[8..12].try_into().expect("4 bytes"));
    let helper_epoch = u32::from_le_bytes(slot_bytes[12..16].try_into().expect("4 bytes"));
    let payload = &slot_bytes[16..112];
    let body = match record_kind {
        GPU_RECORD_CLOCK => GpuRingBody::Clock(decode_clock_payload(payload)),
        GPU_RECORD_ROW => GpuRingBody::Row(decode_row_payload(payload)),
        // Unknown record kind from a newer helper: skip without erroring or counting as missing.
        _ => return SlotDecode::UnknownKind(seq),
    };
    SlotDecode::Valid(GpuRingRecord { seq, helper_epoch, body })
}

/// Decodes an entire `lens-gpu.bin` byte snapshot safely, accepting only records inside the
/// published header sequence window `[first_expected, header.write_seq]` and counting every
/// missing sequence (torn slot, truncated tail, or concurrent overwrite) exactly once.
pub fn parse_ring_bytes(bytes: &[u8]) -> Result<ParsedGpuRing, GpuRingError> {
    let header = decode_header(bytes)?;
    let body = &bytes[LENS_GPU_RECORD_BYTES..];
    let max_slots = header.capacity as usize;
    let present_slots = (body.len() / LENS_GPU_RECORD_BYTES).min(max_slots);
    let truncated_tail_bytes =
        if body.len() / LENS_GPU_RECORD_BYTES < max_slots { body.len() % LENS_GPU_RECORD_BYTES } else { 0 };

    if header.write_seq == 0 {
        return Ok(ParsedGpuRing {
            header,
            records: Vec::new(),
            ring_overwritten: 0,
            in_ring_missing: 0,
            missing_seq_ranges: Vec::new(),
            torn_slots: 0,
            truncated_tail_bytes,
        });
    }

    let first_expected = header.write_seq.saturating_sub(header.capacity).saturating_add(1);
    let expected_in_ring = header.write_seq - first_expected + 1;
    let overwritten_prefix = first_expected.saturating_sub(1);
    // Before the ring wraps, slots at or beyond `header.write_seq` are unpublished in-flight writes.
    let active_slots = if header.write_seq < header.capacity {
        present_slots.min(header.write_seq as usize)
    } else {
        present_slots
    };

    let mut records = Vec::with_capacity(active_slots.min(expected_in_ring as usize));
    let mut torn_slots = 0u64;
    let mut unknown_seqs = Vec::new();
    for slot_index in 0..active_slots {
        let base = slot_index * LENS_GPU_RECORD_BYTES;
        let slice = &body[base..base + LENS_GPU_RECORD_BYTES];
        match decode_slot(slice, slot_index as u64, header.capacity) {
            SlotDecode::Empty => {}
            SlotDecode::Torn => torn_slots = torn_slots.saturating_add(1),
            SlotDecode::UnknownKind(seq) => {
                if seq >= first_expected && seq <= header.write_seq {
                    unknown_seqs.push(seq);
                }
            }
            SlotDecode::Valid(rec) => {
                // Only accept slots within the published header sequence range; ignore in-flight
                // slots written ahead of `header.write_seq` or stale slots before `first_expected`.
                if rec.seq >= first_expected && rec.seq <= header.write_seq {
                    records.push(rec);
                }
            }
        }
    }
    records.sort_by_key(|r| r.seq);
    records.dedup_by_key(|r| r.seq);
    unknown_seqs.sort_unstable();
    unknown_seqs.dedup();

    let in_ring_missing = expected_in_ring.saturating_sub(records.len() as u64 + unknown_seqs.len() as u64);
    let missing_seq_ranges = if in_ring_missing == 0 {
        Vec::new()
    } else {
        let mut present: Vec<u64> = records.iter().map(|r| r.seq).chain(unknown_seqs).collect();
        present.sort_unstable();
        present.dedup();
        let mut ranges = Vec::new();
        let mut cursor = first_expected;
        for seq in present {
            if seq > cursor {
                ranges.push((cursor, seq - 1));
            }
            cursor = seq.saturating_add(1);
        }
        if cursor <= header.write_seq {
            ranges.push((cursor, header.write_seq));
        }
        ranges
    };
    let ring_overwritten = overwritten_prefix.saturating_add(in_ring_missing);

    Ok(ParsedGpuRing {
        header,
        records,
        ring_overwritten,
        in_ring_missing,
        missing_seq_ranges,
        torn_slots,
        truncated_tail_bytes,
    })
}
