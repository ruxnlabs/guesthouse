// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCG PC Client Platform TPM Profile (PTP) 2.0 FIFO MMIO device, the interface that was called TIS before
//! (`tcg,tpm-tis-mmio` at `0x090A_0000`, five localities of 4 KiB).
//!
//! It is for guests that find their devices in a device tree: Linux has a driver for the CRB
//! ([`TpmCrb`](super::TpmCrb)) only where ACPI describes it. The TPM behind the registers is the same.
//!
//! There is no interrupt line, and the device tree names none, so the guest's driver polls. The interrupt registers
//! still hold what a driver writes, and the status says what would have been signalled.
//!
//! Localities 0 to 3 are the guest's. The fourth belongs to a processor's own measured launch, which there is none of
//! here, so writes there do nothing: software that could use it could forge the PCRs of such a launch.

use std::sync::{Arc, Mutex, MutexGuard};

use super::tpm_crb::proto::{
    TPM_RC_COMMAND_SIZE, TPM_RC_FAILURE, TPM_RC_RETRY, TPM_RC_SIZE, TPM_RC_SUCCESS, TPM2_CC_SELF_TEST,
    TPM2_HEADER_SIZE, tpm2_simple_response,
};
use super::tpm_crb::{TpmBackend, TpmDevice, restart, shut_down};
use crate::layout::TPM_TIS_SIZE;
use crate::traits::MmioDevice;

/// Maximum command/response capacity for the TIS/FIFO interface (4 KiB, matching QEMU and `swtpm`).
/// Individual instances clamp to their backend's negotiated [`TpmBackend::max_buffer_size`].
pub const TPM_TIS_BUFFER_SIZE: usize = 4096;

const LOCALITY_SHIFT: u32 = 12;
const LOCALITIES: usize = (TPM_TIS_SIZE >> LOCALITY_SHIFT) as usize;
/// The one that only hardware may use.
const LOCALITY_OF_HARDWARE: usize = 4;

// ---------------------------------------------------------------------------
// Registers of each locality (Linux `include/linux/tpm_ptp.h`, QEMU `include/hw/acpi/tpm.h`)
// ---------------------------------------------------------------------------

const REG_ACCESS: u64 = 0x00;
const REG_INT_ENABLE: u64 = 0x08;
const REG_INT_VECTOR: u64 = 0x0C;
const REG_INT_STATUS: u64 = 0x10;
const REG_INTF_CAPS: u64 = 0x14;
const REG_STS: u64 = 0x18;
const REG_DATA_FIFO: u64 = 0x24;
const REG_DATA_FIFO_END: u64 = 0x28;
const REG_INTERFACE_ID: u64 = 0x30;
const REG_XDATA_FIFO: u64 = 0x80;
/// 4-byte FIFO window matching [`REG_DATA_FIFO`] and 32-bit transfer support in [`INTF_CAPS`].
const REG_XDATA_FIFO_END: u64 = 0x84;
const REG_DID_VID: u64 = 0xF00;
const REG_RID: u64 = 0xF04;

const ACCESS_VALID: u32 = 1 << 7;
/// Written, it gives the locality up.
const ACCESS_ACTIVE_LOCALITY: u32 = 1 << 5;
const ACCESS_BEEN_SEIZED: u32 = 1 << 4;
const ACCESS_SEIZE: u32 = 1 << 3;
const ACCESS_PENDING_REQUEST: u32 = 1 << 2;
const ACCESS_REQUEST_USE: u32 = 1 << 1;
/// Active-low: 1 as long as there was no measured launch.
const ACCESS_ESTABLISHMENT: u32 = 1 << 0;

const INT_GLOBAL_ENABLE: u32 = 1 << 31;
const INT_COMMAND_READY: u32 = 1 << 7;
const INT_POLARITY_MASK: u32 = 0b11 << 3;
const INT_LEVEL_LOW: u32 = 1 << 4;
const INT_LOCALITY_CHANGE: u32 = 1 << 2;
const INT_STS_VALID: u32 = 1 << 1;
const INT_DATA_AVAIL: u32 = 1 << 0;
const INT_ALL: u32 = INT_COMMAND_READY | INT_LOCALITY_CHANGE | INT_STS_VALID | INT_DATA_AVAIL;
/// `typePolarity` after a reset: low level.
const INT_ENABLE_AT_RESET: u32 = 0b01 << 3;

/// Up to 32-bit (4-byte) FIFO transfers (`DataTransferSizeSupport = 0b10`), dynamic burst count.
const CAPS_DATA_TRANSFER_32: u32 = 0b10 << 9;
/// TIS 1.3 for a TPM 2.0, which is the FIFO interface of the PTP.
const CAPS_VERSION_TPM2: u32 = 0b011 << 28;
/// The low level is the one kind of interrupt that every TPM has to offer.
const INTF_CAPS: u32 = CAPS_VERSION_TPM2 | CAPS_DATA_TRANSFER_32 | INT_LEVEL_LOW | INT_ALL;

const STS_FAMILY_TPM2: u32 = 0b01 << 26;
const STS_COMMAND_CANCEL: u32 = 1 << 24;
const STS_BURST_COUNT_SHIFT: u32 = 8;
const STS_VALID: u32 = 1 << 7;
const STS_COMMAND_READY: u32 = 1 << 6;
const STS_GO: u32 = 1 << 5;
const STS_DATA_AVAIL: u32 = 1 << 4;
const STS_DATA_EXPECT: u32 = 1 << 3;
const STS_SELF_TEST_DONE: u32 = 1 << 2;
const STS_RESPONSE_RETRY: u32 = 1 << 1;

// TPM_INTERFACE_ID:
//   bits [3:0]   InterfaceType     = 0x0 (FIFO active)
//   bits [7:4]   InterfaceVersion  = 0x0 (FIFO of PTP 2.0)
//   bit  [8]     CapLocality       = 0x1 (five localities)
//   bit  [13]    CapTIS            = 0x1 (FIFO supported)
//   bit  [14]    CapCRB            = 0x0
//   bits [18:17] InterfaceSelector = 0x0 (FIFO selected)
const INTERFACE_ID: u32 = 1 << 8 | 1 << 13;
/// Device 1 of IBM, as QEMU has it.
const DID_VID: u32 = 0x0001_1014;
const RID: u32 = 0x0000_0001;
/// What a read finds where there is nothing, or nothing for this locality.
const NOTHING: u32 = 0xFFFF_FFFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// For the first byte of a command.
    Ready,
    /// A command comes in, or is there and waits for its start.
    Reception,
    Execution,
    /// The response is there.
    Completion,
}

/// What a command still lacks, by its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    Bytes,
    Nothing,
    /// It can't be of the length it says.
    Sense,
}

#[derive(Clone, Copy)]
struct Locality {
    requested: bool,
    been_seized: bool,
}

impl Locality {
    const AT_RESET: Self = Self { requested: false, been_seized: false };
}

struct TisState {
    localities: [Locality; LOCALITIES],
    /// Who has the TPM. The phase and the buffer are this one's.
    active: Option<usize>,
    /// Shared PTP interrupt registers (writable only by the active locality).
    int_enable: u32,
    int_vector: u32,
    int_status: u32,
    /// Maximum command/response capacity agreed with the backend.
    max_buffer_size: usize,
    phase: Phase,
    /// The command as far as it has come, or the response.
    buffer: Vec<u8>,
    /// How much of the response has been read.
    read: usize,
    self_test_done: bool,
    /// The command that the backend got last. A response to any other is from before a reset.
    command: u64,
    /// The backend is still at it.
    running: bool,
    /// The guest gave up on it.
    given_up: bool,
}

/// What is left to do with the backend once the registers are unlocked.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Cancel,
    Execute { number: u64, locality: u8, command: Vec<u8> },
}

impl TisState {
    fn new(command: u64, max_buffer_size: usize) -> Self {
        let max_buffer_size = max_buffer_size.clamp(TPM2_HEADER_SIZE, TPM_TIS_BUFFER_SIZE);
        Self {
            localities: [Locality::AT_RESET; LOCALITIES],
            active: None,
            int_enable: INT_ENABLE_AT_RESET,
            int_vector: 0,
            int_status: 0,
            max_buffer_size,
            phase: Phase::Idle,
            buffer: Vec::with_capacity(max_buffer_size),
            read: 0,
            self_test_done: false,
            command,
            running: false,
            given_up: false,
        }
    }

    fn signal(&mut self, what: u32) {
        if self.int_enable & INT_GLOBAL_ENABLE != 0 {
            self.int_status |= self.int_enable & what;
        }
    }

    fn signal_active(&mut self, what: u32) {
        if self.active.is_some() {
            self.signal(what);
        }
    }

    /// Leaves whatever is under way.
    fn enter(&mut self, phase: Phase) -> Option<Action> {
        self.phase = phase;
        self.buffer.clear();
        self.read = 0;
        (self.running && !std::mem::replace(&mut self.given_up, true)).then_some(Action::Cancel)
    }

    // -- TPM_ACCESS ---------------------------------------------------------

    fn access(&self, locality: usize) -> u32 {
        let own = &self.localities[locality];
        let others_wait =
            self.localities.iter().enumerate().any(|(l, other)| l != locality && other.requested);
        let mut access = ACCESS_VALID | ACCESS_ESTABLISHMENT;
        for (is_set, bit) in [
            (self.active == Some(locality), ACCESS_ACTIVE_LOCALITY),
            (own.been_seized, ACCESS_BEEN_SEIZED),
            (others_wait, ACCESS_PENDING_REQUEST),
            (own.requested, ACCESS_REQUEST_USE),
        ] {
            if is_set {
                access |= bit;
            }
        }
        access
    }

    fn give_to(&mut self, locality: Option<usize>, notify_change: bool) -> Option<Action> {
        let prev = self.active;
        self.active = locality;
        if let Some(loc) = locality {
            self.localities[loc].requested = false;
            if notify_change && prev != Some(loc) {
                self.signal(INT_LOCALITY_CHANGE);
            }
        }
        self.enter(Phase::Idle)
    }

    fn write_access(&mut self, locality: usize, value: u32) -> Option<Action> {
        if value & ACCESS_BEEN_SEIZED != 0 {
            self.localities[locality].been_seized = false;
        }
        if value & ACCESS_SEIZE != 0 {
            return match self.active {
                Some(active) if active >= locality => None,
                active => {
                    let seized = active.is_some();
                    if let Some(active) = active {
                        self.localities[active].been_seized = true;
                    }
                    self.give_to(Some(locality), seized)
                }
            };
        }
        if value & ACCESS_ACTIVE_LOCALITY != 0 {
            if self.active == Some(locality) {
                let next = self.localities.iter().rposition(|waits| waits.requested);
                return self.give_to(next, next.is_some());
            }
            self.localities[locality].requested = false;
            return None;
        }
        if value & ACCESS_REQUEST_USE != 0 {
            match self.active {
                None => return self.give_to(Some(locality), false),
                Some(active) if active != locality => self.localities[locality].requested = true,
                Some(_) => {}
            }
        }
        None
    }

    // -- TPM_STS ------------------------------------------------------------

    fn missing(&self) -> Missing {
        let Some(&[a, b, c, d]) = self.buffer.get(2..6) else { return Missing::Bytes };
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        if !(TPM2_HEADER_SIZE..=self.max_buffer_size).contains(&length) {
            Missing::Sense
        } else if self.buffer.len() < length {
            Missing::Bytes
        } else {
            Missing::Nothing
        }
    }

    /// How many bytes the guest may move at once.
    fn burst_count(&self) -> u32 {
        let count = match self.phase {
            Phase::Idle | Phase::Ready => self.max_buffer_size,
            Phase::Reception if self.missing() == Missing::Bytes => self.max_buffer_size - self.buffer.len(),
            Phase::Reception | Phase::Execution => 0,
            Phase::Completion => self.buffer.len() - self.read,
        };
        // A driver that reads only the lower byte must not take 256 for none. One less is always right as well.
        (if count != 0 && count.is_multiple_of(0x100) { count - 1 } else { count }) as u32
    }

    fn sts(&self) -> u32 {
        let flags = match self.phase {
            Phase::Idle => 0,
            Phase::Ready => STS_VALID | STS_COMMAND_READY,
            Phase::Reception if self.missing() == Missing::Bytes => STS_VALID | STS_DATA_EXPECT,
            Phase::Completion if self.read < self.buffer.len() => STS_VALID | STS_DATA_AVAIL,
            Phase::Reception | Phase::Execution | Phase::Completion => STS_VALID,
        };
        let self_test = if self.self_test_done { STS_SELF_TEST_DONE } else { 0 };
        STS_FAMILY_TPM2 | self.burst_count() << STS_BURST_COUNT_SHIFT | flags | self_test
    }

    fn write_sts(&mut self, locality: usize, value: u32) -> Option<Action> {
        if value & STS_COMMAND_CANCEL != 0 && self.phase == Phase::Execution {
            // The response still comes, and says whether the command was cancelled.
            return Some(Action::Cancel);
        }
        // More than one at once means nothing.
        match value & (STS_COMMAND_READY | STS_GO | STS_RESPONSE_RETRY) {
            STS_COMMAND_READY => {
                let prev = self.phase;
                let left = self.enter(Phase::Ready);
                if prev != Phase::Ready {
                    self.signal(INT_COMMAND_READY);
                }
                return left;
            }
            STS_GO if self.phase == Phase::Reception => match self.missing() {
                Missing::Bytes => {}
                Missing::Sense => self.complete(tpm2_simple_response(TPM_RC_COMMAND_SIZE)),
                Missing::Nothing => return self.start(locality),
            },
            STS_RESPONSE_RETRY if self.phase == Phase::Completion => self.read = 0,
            _ => {}
        }
        None
    }

    fn start(&mut self, locality: usize) -> Option<Action> {
        let command = std::mem::take(&mut self.buffer);
        if self.running {
            // An abandoned backend operation is still in flight; answer immediately with
            // TPM_RC_RETRY instead of stalling the successor until the old command times out.
            self.complete(tpm2_simple_response(TPM_RC_RETRY));
            return None;
        }
        self.phase = Phase::Execution;
        self.running = true;
        self.given_up = false;
        self.command += 1;
        Some(Action::Execute { number: self.command, locality: locality as u8, command })
    }

    fn take_response(&mut self, number: u64, is_self_test: bool, response: Vec<u8>) {
        if self.command != number {
            return; // The machine was reset after that one.
        }
        self.running = false;
        let given_up = std::mem::take(&mut self.given_up);
        if is_self_test && response.get(6..10) == Some(&TPM_RC_SUCCESS.to_be_bytes()[..]) {
            self.self_test_done = true;
        }
        if given_up || self.phase != Phase::Execution {
            return;
        }
        self.complete(response);
    }

    fn complete(&mut self, response: Vec<u8>) {
        self.buffer = match response.len() {
            n if (TPM2_HEADER_SIZE..=self.max_buffer_size).contains(&n) => response,
            0..TPM2_HEADER_SIZE => tpm2_simple_response(TPM_RC_FAILURE),
            _ => tpm2_simple_response(TPM_RC_SIZE),
        };
        self.read = 0;
        self.phase = Phase::Completion;
        self.signal_active(INT_DATA_AVAIL | INT_STS_VALID);
    }

    // -- TPM_DATA_FIFO ------------------------------------------------------

    fn push(&mut self, bytes: &[u8]) {
        if self.phase == Phase::Ready {
            self.phase = Phase::Reception;
        }
        for &byte in bytes {
            // What comes after the end of the command is lost, and so the buffer stays within its size.
            if self.phase != Phase::Reception || self.missing() != Missing::Bytes {
                return;
            }
            self.buffer.push(byte);
            if self.missing() != Missing::Bytes {
                self.signal_active(INT_STS_VALID);
            }
        }
    }

    fn pull(&mut self) -> u8 {
        if self.phase != Phase::Completion {
            return NOTHING as u8;
        }
        let Some(&byte) = self.buffer.get(self.read) else { return NOTHING as u8 };
        self.read += 1;
        if self.read == self.buffer.len() {
            self.signal_active(INT_STS_VALID);
        }
        byte
    }

    // -- Registers ----------------------------------------------------------

    fn read_reg32(&self, locality: usize, reg: u64) -> u32 {
        match reg {
            REG_ACCESS => self.access(locality),
            REG_INT_ENABLE => self.int_enable,
            REG_INT_VECTOR => self.int_vector,
            REG_INT_STATUS => self.int_status,
            REG_INTF_CAPS => INTF_CAPS,
            REG_STS if self.active == Some(locality) => self.sts(),
            REG_INTERFACE_ID => INTERFACE_ID,
            REG_DID_VID => DID_VID,
            REG_RID => RID,
            _ => NOTHING,
        }
    }

    /// `mask` has the bits of the bytes that are written, and `value` none beside them.
    fn write_reg32(&mut self, locality: usize, reg: u64, value: u32, mask: u32) -> Option<Action> {
        match reg {
            REG_ACCESS => return self.write_access(locality, value),
            REG_INT_ENABLE if self.active == Some(locality) => {
                // Only active-low level polarity (`INT_ENABLE_AT_RESET`) is advertised in `INTF_CAPS`.
                let writable = INT_GLOBAL_ENABLE | INT_ALL;
                let updated = (self.int_enable & !mask) | (value & writable);
                self.int_enable = (updated & !INT_POLARITY_MASK) | INT_ENABLE_AT_RESET;
            }
            REG_INT_VECTOR if self.active == Some(locality) => {
                self.int_vector = (self.int_vector & !mask | value) & 0xFF;
            }
            REG_INT_STATUS if self.active == Some(locality) => {
                self.int_status &= !value;
            }
            REG_STS if self.active == Some(locality) => return self.write_sts(locality, value),
            _ => {}
        }
        None
    }
}

/// The locality and its register at `offset`.
fn split(offset: u64) -> Option<(usize, u64)> {
    let locality = (offset >> LOCALITY_SHIFT) as usize;
    (locality < LOCALITIES).then_some((locality, offset & ((1 << LOCALITY_SHIFT) - 1)))
}

/// How many of `size` bytes from `reg` on are in the FIFO, if it is there.
fn in_fifo(reg: u64, size: usize) -> Option<usize> {
    [REG_DATA_FIFO..REG_DATA_FIFO_END, REG_XDATA_FIFO..REG_XDATA_FIFO_END]
        .into_iter()
        .find(|fifo| fifo.contains(&reg))
        .map(|fifo| size.min((fifo.end - reg) as usize))
}

/// The TPM's FIFO registers (`tcg,tpm-tis-mmio`).
pub struct TpmTis {
    backend: Arc<dyn TpmBackend>,
    state: Arc<Mutex<TisState>>,
}

fn locked(state: &Mutex<TisState>) -> MutexGuard<'_, TisState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl TpmTis {
    pub fn new(backend: Arc<dyn TpmBackend>) -> Self {
        let max_buf = backend.max_buffer_size();
        Self { backend, state: Arc::new(Mutex::new(TisState::new(0, max_buf))) }
    }

    /// Without the lock, as the response may come before this returns.
    fn run(&self, action: Action) {
        match action {
            Action::Cancel => self.backend.cancel(),
            Action::Execute { number, locality, command } => {
                let is_self_test = command.get(6..10) == Some(&TPM2_CC_SELF_TEST.to_be_bytes()[..]);
                let state = Arc::clone(&self.state);
                self.backend.set_locality(locality);
                self.backend.execute_then(
                    &command,
                    Box::new(move |response| locked(&state).take_response(number, is_self_test, response)),
                );
            }
        }
    }
}

impl MmioDevice for TpmTis {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let size = size.min(8);
        let mut bytes = [0u8; 8];
        let Some((locality, reg)) = split(offset) else { return 0 };
        let mut st = locked(&self.state);
        if let Some(count) = in_fifo(reg, size) {
            bytes[..size].fill(NOTHING as u8);
            if st.active == Some(locality) {
                bytes[..count].fill_with(|| st.pull());
            }
        } else {
            for (at, byte) in (reg..).zip(&mut bytes[..size]) {
                *byte = st.read_reg32(locality, at & !3).to_le_bytes()[(at & 3) as usize];
            }
        }
        u64::from_le_bytes(bytes)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let bytes = value.to_le_bytes();
        let bytes = &bytes[..size.min(8)];
        let Some((locality, reg)) = split(offset) else { return };
        if locality == LOCALITY_OF_HARDWARE {
            return;
        }
        let mut actions = Vec::new();
        let mut st = locked(&self.state);
        if let Some(count) = in_fifo(reg, bytes.len()) {
            if st.active == Some(locality) {
                st.push(&bytes[..count]);
            }
        } else {
            let end = reg + bytes.len() as u64;
            for start in (reg & !3..end).step_by(4) {
                let (mut value, mut mask) = ([0u8; 4], [0u8; 4]);
                for (at, &byte) in (reg..).zip(bytes).filter(|(at, _)| at & !3 == start) {
                    value[(at & 3) as usize] = byte;
                    mask[(at & 3) as usize] = 0xFF;
                }
                let (value, mask) = (u32::from_le_bytes(value), u32::from_le_bytes(mask));
                actions.extend(st.write_reg32(locality, start, value, mask));
            }
        }
        drop(st);
        for action in actions {
            self.run(action);
        }
    }

    // A command may still run in a backend that answers later. With a new number its response comes to nobody.
    fn reset(&self) {
        let mut state = locked(&self.state);
        *state = TisState::new(state.command + 1, state.max_buffer_size);
        drop(state);
        restart(self.backend.as_ref());
    }

    fn name(&self) -> &'static str {
        "tpm-tis"
    }
}

impl TpmDevice for TpmTis {
    fn shutdown(&self) -> bool {
        shut_down(self.backend.as_ref())
    }

    fn start_up(&self) {
        super::tpm_crb::start_up_backend(self.backend.as_ref());
    }
}

#[cfg(test)]
mod tests;
