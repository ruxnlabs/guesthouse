//! Binary lease table for `<run_dir>/lens-ask` (Interface 2).
//!
//! `guesthouse-pvg-host` opens `lens-ask` before Seatbelt and polls it cheaply with a single
//! 544-byte `pread`. Each `exec --lens` or `mcp-agent` command registers an expiring lease slot
//! under `flock`, renews it while running, and removes only its own slot on exit so concurrent
//! commands never disable each other and a killed CLI leaves nothing enabled permanently.

pub const LENS_ASK_FILE: &str = "lens-ask";
pub const LENS_ASK_MAGIC: [u8; 8] = *b"GHLASK01";
pub const LENS_ASK_VERSION: u32 = 1;
pub const LENS_ASK_HEADER_BYTES: usize = 32;
pub const LENS_ASK_SLOT_BYTES: usize = 32;
pub const LENS_ASK_SLOTS: usize = 16;
pub const LENS_ASK_BYTES: usize = LENS_ASK_HEADER_BYTES + LENS_ASK_SLOTS * LENS_ASK_SLOT_BYTES;

/// Header flag: set when the machine was started with `lens-events on` or `GUESTHOUSE_LENS_EVENTS=1`.
pub const LENS_ASK_FLAG_ALWAYS_ON: u32 = 1 << 0;

/// Default lease duration written by a CLI and renewed while its command runs.
pub const LENS_ASK_DEFAULT_TTL_NS: u64 = 5_000_000_000;
/// Maximum future expiry accepted by the helper so corrupted slots cannot pin Lens on forever.
pub const LENS_ASK_MAX_HORIZON_NS: u64 = 30_000_000_000;

/// Requested Lens depth stored in a lease slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum AskDepth {
    #[default]
    Off = 0,
    Light = 1,
    Deep = 2,
}

impl AskDepth {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Off),
            1 => Some(Self::Light),
            2 => Some(Self::Deep),
            _ => None,
        }
    }

    pub const fn as_kosm_level(self) -> u32 {
        self as u32
    }
}

/// One client's lease slot in `lens-ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AskSlot {
    pub lease_id: u64,
    /// Expiry timestamp on `CLOCK_MONOTONIC_RAW` in nanoseconds.
    pub until_mono_ns: u64,
    pub depth: AskDepth,
    /// Optional guest PID filter for deep mode (`0` means all guest processes).
    pub pid: u32,
    /// Host PID of the CLI holding this lease (informational).
    pub client_pid: u32,
}

/// Decoded contents of `<run_dir>/lens-ask`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskState {
    pub flags: u32,
    pub helper_pid: u32,
    pub seq: u64,
    pub slots: [Option<AskSlot>; LENS_ASK_SLOTS],
}

impl Default for AskState {
    fn default() -> Self {
        Self { flags: 0, helper_pid: 0, seq: 0, slots: [None; LENS_ASK_SLOTS] }
    }
}

/// Effective Lens state derived from `lens-ask` at a point in monotonic time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AskSummary {
    pub always_on: bool,
    pub depth: AskDepth,
    /// Effective guest PID filter for deep mode (`0` = all processes).
    pub pid: u32,
    pub active_leases: usize,
    /// Header sequence counter incremented on every lease change or explicit flush request.
    pub seq: u64,
}

impl AskSummary {
    /// Whether `lens-events.jsonl` should record events right now.
    pub const fn wants_events(self) -> bool {
        self.always_on || !matches!(self.depth, AskDepth::Off)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskError {
    Truncated,
    BadMagic,
    WrongVersion(u32),
}

impl AskState {
    pub fn is_always_on(&self) -> bool {
        (self.flags & LENS_ASK_FLAG_ALWAYS_ON) != 0
    }

    pub fn set_always_on(&mut self, always_on: bool) {
        if always_on {
            self.flags |= LENS_ASK_FLAG_ALWAYS_ON;
        } else {
            self.flags &= !LENS_ASK_FLAG_ALWAYS_ON;
        }
    }

    /// Evaluates the effective requested depth and PID filter at `now_mono_ns`.
    pub fn effective(&self, now_mono_ns: u64) -> AskSummary {
        let mut depth = AskDepth::Off;
        let mut active_leases = 0usize;
        let mut deep_pid: Option<u32> = None;

        for slot in self.slots.iter().flatten() {
            if !slot_is_live(*slot, now_mono_ns) {
                continue;
            }
            active_leases += 1;
            if slot.depth > depth {
                depth = slot.depth;
            }
            if slot.depth == AskDepth::Deep {
                deep_pid = match deep_pid {
                    None => Some(slot.pid),
                    Some(prev) if prev == slot.pid => Some(prev),
                    Some(_) => Some(0),
                };
            }
        }

        let pid = if depth == AskDepth::Deep { deep_pid.unwrap_or(0) } else { 0 };
        AskSummary { always_on: self.is_always_on(), depth, pid, active_leases, seq: self.seq }
    }

    /// Bumps the header sequence number without removing any lease (used to request an immediate
    /// end-of-command flush while keeping the lease active).
    pub fn bump_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    /// Inserts or renews `slot`, evicting expired slots first. Returns `false` if all slots are
    /// held by other live leases.
    pub fn upsert_lease(&mut self, slot: AskSlot, now_mono_ns: u64) -> bool {
        if slot.lease_id == 0 || matches!(slot.depth, AskDepth::Off) {
            return false;
        }
        // Renew an existing slot with the same lease_id if present.
        for existing in &mut self.slots {
            if existing.is_some_and(|s| s.lease_id == slot.lease_id) {
                *existing = Some(slot);
                self.seq = self.seq.saturating_add(1);
                return true;
            }
        }
        // Otherwise take the first empty or expired slot.
        for existing in &mut self.slots {
            if existing.is_none_or(|s| !slot_is_live(s, now_mono_ns)) {
                *existing = Some(slot);
                self.seq = self.seq.saturating_add(1);
                return true;
            }
        }
        false
    }

    /// Removes the slot matching `lease_id` and sweeps expired slots. Returns `true` if removed.
    pub fn remove_lease(&mut self, lease_id: u64, now_mono_ns: u64) -> bool {
        let mut removed = false;
        for existing in &mut self.slots {
            if let Some(slot) = *existing {
                if slot.lease_id == lease_id {
                    *existing = None;
                    removed = true;
                } else if !slot_is_live(slot, now_mono_ns) {
                    *existing = None;
                }
            }
        }
        if removed {
            self.seq = self.seq.saturating_add(1);
        }
        removed
    }

    /// Drops any expired slots from the table.
    pub fn prune_expired(&mut self, now_mono_ns: u64) {
        for existing in &mut self.slots {
            if existing.is_some_and(|s| !slot_is_live(s, now_mono_ns)) {
                *existing = None;
            }
        }
    }
}

fn slot_is_live(slot: AskSlot, now_mono_ns: u64) -> bool {
    slot.lease_id != 0
        && !matches!(slot.depth, AskDepth::Off)
        && slot.until_mono_ns > now_mono_ns
        && slot.until_mono_ns.saturating_sub(now_mono_ns) <= LENS_ASK_MAX_HORIZON_NS
}

fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Encodes `state` into the fixed 544-byte on-disk representation.
pub fn encode_ask(state: &AskState) -> [u8; LENS_ASK_BYTES] {
    let mut buf = [0u8; LENS_ASK_BYTES];
    buf[0..8].copy_from_slice(&LENS_ASK_MAGIC);
    buf[8..12].copy_from_slice(&LENS_ASK_VERSION.to_le_bytes());
    buf[12..16].copy_from_slice(&state.flags.to_le_bytes());
    buf[16..20].copy_from_slice(&state.helper_pid.to_le_bytes());
    buf[24..32].copy_from_slice(&state.seq.to_le_bytes());

    for (idx, slot) in state.slots.iter().enumerate() {
        let Some(slot) = slot else { continue };
        let base = LENS_ASK_HEADER_BYTES + idx * LENS_ASK_SLOT_BYTES;
        let slice = &mut buf[base..base + LENS_ASK_SLOT_BYTES];
        slice[0..8].copy_from_slice(&slot.lease_id.to_le_bytes());
        slice[8..16].copy_from_slice(&slot.until_mono_ns.to_le_bytes());
        slice[16] = slot.depth as u8;
        slice[20..24].copy_from_slice(&slot.pid.to_le_bytes());
        slice[24..28].copy_from_slice(&slot.client_pid.to_le_bytes());
        let check = fnv1a32(&slice[0..28]);
        slice[28..32].copy_from_slice(&check.to_le_bytes());
    }
    buf
}

/// Decodes a `lens-ask` buffer. Torn or corrupted individual slots are skipped safely; header
/// magic/version mismatches return an explicit error.
pub fn decode_ask(bytes: &[u8]) -> Result<AskState, AskError> {
    if bytes.len() < LENS_ASK_HEADER_BYTES {
        return Err(AskError::Truncated);
    }
    if bytes[0..8] != LENS_ASK_MAGIC {
        return Err(AskError::BadMagic);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
    if version != LENS_ASK_VERSION {
        return Err(AskError::WrongVersion(version));
    }
    let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes"));
    let helper_pid = u32::from_le_bytes(bytes[16..20].try_into().expect("4 bytes"));
    let seq = u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes"));

    let mut slots = [None; LENS_ASK_SLOTS];
    for (idx, dst) in slots.iter_mut().enumerate() {
        let base = LENS_ASK_HEADER_BYTES + idx * LENS_ASK_SLOT_BYTES;
        let Some(slice) = bytes.get(base..base + LENS_ASK_SLOT_BYTES) else {
            break;
        };
        let lease_id = u64::from_le_bytes(slice[0..8].try_into().expect("8 bytes"));
        if lease_id == 0 {
            continue;
        }
        let stored_check = u32::from_le_bytes(slice[28..32].try_into().expect("4 bytes"));
        if fnv1a32(&slice[0..28]) != stored_check {
            continue;
        }
        let Some(depth) = AskDepth::from_u8(slice[16]) else {
            continue;
        };
        let until_mono_ns = u64::from_le_bytes(slice[8..16].try_into().expect("8 bytes"));
        let pid = u32::from_le_bytes(slice[20..24].try_into().expect("4 bytes"));
        let client_pid = u32::from_le_bytes(slice[24..28].try_into().expect("4 bytes"));
        *dst = Some(AskSlot { lease_id, until_mono_ns, depth, pid, client_pid });
    }
    Ok(AskState { flags, helper_pid, seq, slots })
}
