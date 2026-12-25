// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The registers as Linux' `tpm_tis_core.c` uses them, and what no driver should do.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use super::*;
use crate::devices::BuiltinTpm2Backend;
use crate::devices::tpm_crb::Answer;
use crate::devices::tpm_crb::tests::{Held, build_tpm2_cmd};

const NO_SESSIONS: u16 = 0x8001;
const CC_STARTUP: u32 = 0x144;
const CC_GET_RANDOM: u32 = 0x17B;
const CC_GET_CAPABILITY: u32 = 0x17A;

const VALID: u64 = STS_VALID as u64;
const READY: u64 = (STS_VALID | STS_COMMAND_READY) as u64;
const EXPECT: u64 = (STS_VALID | STS_DATA_EXPECT) as u64;
const AVAIL: u64 = (STS_VALID | STS_DATA_AVAIL) as u64;

fn at(locality: u64, reg: u64) -> u64 {
    locality << LOCALITY_SHIFT | reg
}

fn builtin() -> TpmTis {
    TpmTis::new(Arc::new(BuiltinTpm2Backend::new()))
}

fn held() -> (Arc<Held>, TpmTis) {
    let held = Arc::new(Held::default());
    (Arc::clone(&held), TpmTis::new(held))
}

/// Takes the locality and has the TPM ready for a command.
fn ready(tis: &TpmTis) {
    tis.write(REG_ACCESS, 1, ACCESS_REQUEST_USE.into());
    tis.write(REG_STS, 1, STS_COMMAND_READY.into());
    assert_eq!(status(tis), READY);
}

fn status(tis: &TpmTis) -> u64 {
    tis.read(REG_STS, 1)
}

/// `get_burstcount`
fn burst(tis: &TpmTis) -> usize {
    (tis.read(REG_STS, 4) >> 8 & 0xFFFF) as usize
}

fn feed(tis: &TpmTis, bytes: &[u8]) {
    bytes.iter().for_each(|&byte| tis.write(REG_DATA_FIFO, 1, byte.into()));
}

fn go(tis: &TpmTis) {
    tis.write(REG_STS, 1, STS_GO.into());
}

/// `tpm_tis_send_data`, which gives up where it does.
fn linux_send(tis: &TpmTis, command: &[u8]) {
    if status(tis) & u64::from(STS_COMMAND_READY) == 0 {
        tis.write(REG_STS, 1, STS_COMMAND_READY.into());
        assert_ne!(status(tis) & u64::from(STS_COMMAND_READY), 0);
    }
    let (last, most) = command.split_last().unwrap();
    let mut sent = 0;
    while sent < most.len() {
        let count = burst(tis).min(most.len() - sent);
        assert_ne!(count, 0);
        feed(tis, &most[sent..sent + count]);
        sent += count;
        assert_eq!(status(tis) & EXPECT, EXPECT, "TPM_STS_DATA_EXPECT should be set");
    }
    feed(tis, &[*last]);
    assert_eq!(status(tis) & EXPECT, VALID, "TPM_STS_DATA_EXPECT should be unset");
}

/// `recv_data`
fn linux_recv_data(tis: &TpmTis, count: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < count {
        assert_eq!(status(tis) & AVAIL, AVAIL);
        let burst = burst(tis).min(count - got.len());
        assert_ne!(burst, 0);
        got.extend((0..burst).map(|_| tis.read(REG_DATA_FIFO, 1) as u8));
    }
    got
}

/// `tpm_tis_try_recv`
fn linux_recv(tis: &TpmTis) -> Vec<u8> {
    let mut response = linux_recv_data(tis, TPM2_HEADER_SIZE);
    let length = u32::from_be_bytes(response[2..6].try_into().unwrap()) as usize;
    response.extend(linux_recv_data(tis, length - TPM2_HEADER_SIZE));
    assert_eq!(status(tis) & AVAIL, VALID, "Error left over data");
    response
}

fn linux_transmit(tis: &TpmTis, command: &[u8]) -> Vec<u8> {
    linux_send(tis, command);
    go(tis);
    let response = linux_recv(tis);
    tis.write(REG_STS, 1, STS_COMMAND_READY.into());
    response
}

fn code(response: &[u8]) -> u32 {
    u32::from_be_bytes(response[6..10].try_into().unwrap())
}

/// `tpm_tis_core_init`, `tpm2_probe` and `tpm2_auto_startup`.
#[test]
fn linux_finds_a_tpm_2_and_talks_to_it() {
    let tis = builtin();
    assert_eq!(tis.name(), "tpm-tis");
    assert_eq!(tis.read(REG_DID_VID, 4), 0x0001_1014);
    assert_eq!(tis.read(REG_DID_VID, 2), 0x1014);
    assert_eq!(tis.read(REG_ACCESS, 1), 0x81, "`wait_startup` looks for the valid bit");
    let int_enable = tis.read(REG_INT_ENABLE, 4) as u32;
    assert_eq!(int_enable & INT_GLOBAL_ENABLE, 0);
    // `tcg,tpm-tis-mmio` version 3 is "TIS 1.3 for TPM 2.0", 32-bit transfers, dynamic burst count.
    assert_eq!(tis.read(REG_INTF_CAPS, 4), 0x3000_0400 | 0x080 | 0x010 | 0x004 | 0x002 | 0x001);

    tis.write(REG_ACCESS, 1, 0x02);
    assert_eq!(tis.read(REG_ACCESS, 1) & (0x20 | 0x80 | 0x02), 0x20 | 0x80, "`check_locality`");
    tis.write(REG_INT_ENABLE, 4, u64::from(int_enable | INT_ALL));
    assert_eq!(tis.read(REG_INT_ENABLE, 4), 0x8F);
    tis.write(REG_ACCESS, 1, 0x20);
    assert_eq!(tis.read(REG_ACCESS, 1), 0x81);

    let startup = build_tpm2_cmd(NO_SESSIONS, CC_STARTUP, &[0, 0]);
    let self_test = build_tpm2_cmd(NO_SESSIONS, TPM2_CC_SELF_TEST, &[1]);
    let family = [&6u32.to_be_bytes()[..], &0x100u32.to_be_bytes(), &1u32.to_be_bytes()].concat();
    let family = build_tpm2_cmd(NO_SESSIONS, CC_GET_CAPABILITY, &family);
    for (command, length) in [(startup, 10), (self_test, 10), (family, 27)] {
        tis.write(REG_ACCESS, 1, 0x02);
        assert_eq!(tis.read(REG_STS, 4) >> 26 & 0b11, 0b01, "the family of TPM 2.0");
        let response = linux_transmit(&tis, &command);
        assert_eq!((response.len(), code(&response)), (length, TPM_RC_SUCCESS));
        tis.write(REG_ACCESS, 1, 0x20);
    }
    assert_eq!(tis.read(REG_RID, 1), 1);
    tis.write(REG_ACCESS, 1, 0x02);
    assert_eq!(status(&tis) & 0x23, 0, "`TPM_STS_READ_ZERO`");
    assert_ne!(status(&tis) & u64::from(STS_SELF_TEST_DONE), 0);
    assert!(tis.shutdown());
}

#[test]
fn the_interface_is_the_fifo_of_the_ptp() {
    let tis = builtin();
    for locality in 0..5 {
        let id = tis.read(at(locality, REG_INTERFACE_ID), 4);
        assert_eq!((id & 0xF, id >> 4 & 0xF, id >> 17 & 0b11), (0, 0, 0));
        assert_eq!((id >> 8 & 1, id >> 13 & 1, id >> 14 & 1), (1, 1, 0));
        assert_eq!(tis.read(at(locality, REG_DID_VID), 8), 0x0000_0001_0001_1014);
    }
    // Neither is a register, and the second is no locality.
    assert_eq!(tis.read(0x40, 4), 0xFFFF_FFFF);
    assert_eq!(tis.read(TPM_TIS_SIZE, 4), 0);
    tis.write(TPM_TIS_SIZE, 4, 0xFFFF_FFFF);
}

#[test]
fn the_status_is_read_at_any_width() {
    let (_, tis) = held();
    assert_eq!(status(&tis), 0xFF, "nobody has the locality");
    tis.write(REG_ACCESS, 1, 0x02);
    assert_eq!(status(&tis), 0, "idle");
    ready(&tis);
    feed(&tis, &[0x80, 1]);
    let free = (locked(&tis.state).max_buffer_size - 2) as u64;
    assert_eq!(tis.read(REG_STS, 4), 1 << 26 | free << 8 | EXPECT);
    assert_eq!(tis.read(REG_STS + 1, 2), free);
    assert_eq!(tis.read(REG_STS + 1, 1) | tis.read(REG_STS + 2, 1) << 8, free);
    assert_eq!(tis.read(REG_STS + 3, 1), 0b01 << 2, "`TPM_STS3`");
}

#[test]
fn a_command_and_its_response_pass_at_any_width_and_through_either_fifo() {
    let command = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 1, 2, 3, 4, 5, 6]);
    let expected = tpm2_simple_response(7);
    for fifo in [REG_DATA_FIFO, REG_XDATA_FIFO] {
        for width in [1, 2, 4] {
            let (held, tis) = held();
            ready(&tis);
            for chunk in command.chunks(width) {
                let mut value = [0; 8];
                value[..chunk.len()].copy_from_slice(chunk);
                // The last one is wider than what is left of the command. The rest is lost.
                tis.write(fifo, width, u64::from_le_bytes(value));
            }
            assert_eq!(status(&tis), VALID);
            tis.write(REG_STS, 4, STS_GO.into());
            assert_eq!(held.answer(7), command);
            assert_eq!((status(&tis), burst(&tis)), (AVAIL, 10));
            let read: Vec<u8> = (0..expected.len().div_ceil(width))
                .flat_map(|_| tis.read(fifo, width).to_le_bytes().into_iter().take(width))
                .collect();
            assert_eq!(read[..10], expected);
            assert!(read[10..].iter().all(|&byte| byte == 0xFF));
            assert_eq!((status(&tis), burst(&tis)), (VALID, 0));
            assert_eq!(tis.read(fifo, 1), 0xFF);
        }
    }
    // An access over the end of the FIFO moves only what is in it.
    let (_, tis) = held();
    ready(&tis);
    tis.write(REG_DATA_FIFO + 2, 4, 0x4433_2211);
    assert_eq!(locked(&tis.state).buffer, [0x11, 0x22]);

    // Reserved offsets `0x84..0xC0` past the 4-byte XDATA window must return 0xFF and not consume response data.
    let (held, tis) = held();
    ready(&tis);
    feed(&tis, &command);
    go(&tis);
    held.answer(7);
    assert_eq!(tis.read(0x84, 4), 0xFFFF_FFFF);
    assert_eq!(tis.read(0xBC, 4), 0xFFFF_FFFF);
    assert_eq!(linux_recv(&tis), expected);
}

#[test]
fn a_response_can_be_read_again() {
    let (held, tis) = held();
    ready(&tis);
    feed(&tis, &build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]));
    go(&tis);
    held.answer(7);
    for read in [3, 10] {
        for _ in 0..read {
            tis.read(REG_DATA_FIFO, 1);
        }
        tis.write(REG_STS, 1, STS_RESPONSE_RETRY.into());
        assert_eq!((status(&tis), burst(&tis)), (AVAIL, 10));
    }
    assert_eq!(linux_recv(&tis), tpm2_simple_response(7));
    ready(&tis);
    tis.write(REG_STS, 1, STS_RESPONSE_RETRY.into());
    assert_eq!(status(&tis), READY, "there is none any more");
}

#[test]
fn a_command_of_an_impossible_length_reaches_no_backend() {
    let max_buf = held().1.backend.max_buffer_size();
    for length in [0, 9, max_buf as u32 + 1, u32::MAX] {
        let (_, tis) = held(); // Its backend would keep a command, and the response would be missing.
        ready(&tis);
        feed(&tis, &[0x80, 1]);
        feed(&tis, &length.to_be_bytes());
        assert_eq!((status(&tis), burst(&tis)), (VALID, 0), "{length}: nothing more is expected");
        feed(&tis, &[0; 5000]);
        assert_eq!(locked(&tis.state).buffer.len(), 6);
        go(&tis);
        assert_eq!(code(&linux_recv(&tis)), TPM_RC_COMMAND_SIZE);
    }

    // The longest there can be, by the driver's own steps.
    let (held, tis) = held();
    ready(&tis);
    let longest = build_tpm2_cmd(
        NO_SESSIONS,
        CC_GET_RANDOM,
        &[5; crate::devices::TPM_CRB_DATA_BUFFER_SIZE - TPM2_HEADER_SIZE],
    );
    linux_send(&tis, &longest);
    go(&tis);
    assert_eq!(held.answer(0), longest);
}

#[test]
fn only_a_whole_command_starts() {
    let (held, tis) = held();
    let command = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]);
    tis.write(REG_ACCESS, 1, 0x02);
    feed(&tis, &command);
    go(&tis);
    assert_eq!(status(&tis), 0, "idle, it takes nothing");
    ready(&tis);
    go(&tis);
    assert_eq!(status(&tis), READY);
    feed(&tis, &command[..11]);
    go(&tis);
    assert_eq!(status(&tis), EXPECT);
    feed(&tis, &command[11..]);
    tis.write(REG_STS, 1, u64::from(STS_GO | STS_COMMAND_READY));
    assert_eq!(status(&tis), VALID, "two orders at once are none");
    go(&tis);
    assert_eq!(held.answer(0), command);
}

#[test]
fn the_guest_goes_on_while_a_command_runs() {
    let (held, tis) = held();
    ready(&tis);
    let command = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]);
    feed(&tis, &command);
    go(&tis);
    assert_eq!((status(&tis), burst(&tis)), (VALID, 0));
    assert_eq!(tis.read(REG_DATA_FIFO, 4), 0xFFFF_FFFF);
    feed(&tis, &[1, 2, 3]);
    go(&tis);
    assert_eq!(status(&tis), VALID);
    // As if from the thread that waits for the TPM.
    std::thread::scope(|scope| scope.spawn(|| held.answer(0)).join().unwrap());
    assert_eq!((status(&tis), burst(&tis)), (AVAIL, 10));
}

/// The guest gave up on the first command, and is anywhere in its next one when the answer comes.
#[test]
fn a_late_answer_is_never_the_next_commands_and_leaves_that_one_whole() {
    let first = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]);
    let next = build_tpm2_cmd(NO_SESSIONS, CC_STARTUP, &[0, 1, 2, 3, 4]);
    for written in 0..=next.len() {
        let (held, tis) = held();
        ready(&tis);
        feed(&tis, &first);
        go(&tis);
        ready(&tis);
        feed(&tis, &next[..written]);
        assert_eq!(held.answer(7), first);
        feed(&tis, &next[written..]);
        go(&tis);
        assert_eq!(held.answer(8), next, "{written} bytes of it were there");
        assert_eq!(code(&linux_recv(&tis)), 8);
    }

    // The next command hits GO while the abandoned backend operation is still withheld:
    // it receives TPM_RC_RETRY immediately without stalling on the old command's timeout.
    let (held, tis) = held();
    ready(&tis);
    feed(&tis, &first);
    go(&tis);
    ready(&tis);
    for _ in 0..2 {
        feed(&tis, &next);
        go(&tis);
        assert_eq!(status(&tis), AVAIL, "retry must arrive immediately while old backend runs");
        assert_eq!(code(&linux_recv(&tis)), TPM_RC_RETRY);
        ready(&tis);
    }
    // Once the abandoned command eventually finishes, its stale reply is discarded and the next runs.
    assert_eq!(held.answer(7), first);
    assert_eq!(status(&tis), READY);
    feed(&tis, &next);
    go(&tis);
    assert_eq!(held.answer(8), next);
    assert_eq!(code(&linux_recv(&tis)), 8);
}

#[test]
fn a_reset_forgets_the_guest_and_the_command_that_runs() {
    let (held, tis) = held();
    ready(&tis);
    feed(&tis, &build_tpm2_cmd(NO_SESSIONS, TPM2_CC_SELF_TEST, &[1]));
    go(&tis);
    tis.write(at(2, REG_ACCESS), 1, ACCESS_REQUEST_USE.into());
    tis.write(REG_INT_ENABLE, 4, 0x8000_0087);
    tis.reset();
    held.answer(TPM_RC_SUCCESS);
    assert_eq!(tis.read(REG_ACCESS, 1), 0x81);
    assert_eq!(tis.read(REG_INT_ENABLE, 4), u64::from(INT_ENABLE_AT_RESET));
    ready(&tis);
    let command = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]);
    feed(&tis, &command);
    go(&tis);
    assert_eq!(held.answer(7), command);
    assert_eq!(code(&linux_recv(&tis)), 7);

    // The TPM behind it starts anew as well.
    let tis = builtin();
    let startup = build_tpm2_cmd(NO_SESSIONS, CC_STARTUP, &[0, 0]);
    for _ in 0..2 {
        tis.write(REG_ACCESS, 1, 0x02);
        assert_eq!(code(&linux_transmit(&tis, &startup)), TPM_RC_SUCCESS);
        assert_ne!(code(&linux_transmit(&tis, &startup)), TPM_RC_SUCCESS);
        tis.reset();
    }
}

#[test]
fn localities_wait_for_each_other_and_a_higher_one_can_seize() {
    let (_, tis) = held();
    let access = |locality| tis.read(at(locality, REG_ACCESS), 1) as u32;
    let write = |locality, value: u32| tis.write(at(locality, REG_ACCESS), 1, value.into());
    let base = ACCESS_VALID | ACCESS_ESTABLISHMENT;

    write(0, ACCESS_REQUEST_USE);
    write(1, ACCESS_REQUEST_USE);
    write(2, ACCESS_REQUEST_USE);
    assert_eq!(access(0), base | ACCESS_ACTIVE_LOCALITY | ACCESS_PENDING_REQUEST);
    assert_eq!(access(1), base | ACCESS_REQUEST_USE | ACCESS_PENDING_REQUEST);
    // Only the active one has the status and the FIFO.
    ready(&tis);
    tis.write(at(1, REG_STS), 1, 0);
    tis.write(at(1, REG_DATA_FIFO), 1, 0x80);
    assert_eq!((status(&tis), tis.read(at(1, REG_STS), 4)), (READY, 0xFFFF_FFFF));
    assert_eq!(tis.read(at(1, REG_DATA_FIFO), 4), 0xFFFF_FFFF);
    // A request can be taken back, and the highest that is left is next.
    write(2, ACCESS_ACTIVE_LOCALITY);
    write(0, ACCESS_ACTIVE_LOCALITY);
    assert_eq!((access(0), access(1)), (base, base | ACCESS_ACTIVE_LOCALITY));
    assert_eq!(tis.read(at(1, REG_STS), 1), 0, "it starts idle");

    write(0, ACCESS_SEIZE);
    write(1, ACCESS_SEIZE);
    assert_eq!(access(1), base | ACCESS_ACTIVE_LOCALITY, "neither is higher");
    write(3, ACCESS_SEIZE);
    assert_eq!((access(1), access(3)), (base | ACCESS_BEEN_SEIZED, base | ACCESS_ACTIVE_LOCALITY));
    write(1, ACCESS_BEEN_SEIZED);
    assert_eq!(access(1), base);
    // Not for software.
    write(4, ACCESS_SEIZE);
    write(4, ACCESS_REQUEST_USE);
    assert_eq!((access(3), access(4)), (base | ACCESS_ACTIVE_LOCALITY, base));
    write(3, ACCESS_ACTIVE_LOCALITY);
    write(4, ACCESS_REQUEST_USE);
    assert_eq!(access(4), base);
}

/// Says what it is told.
#[derive(Default)]
struct Told {
    held: Held,
    locality: AtomicU8,
    cancelled: AtomicU32,
}

impl TpmBackend for Told {
    fn execute(&self, cmd: &[u8]) -> Vec<u8> {
        self.held.execute(cmd)
    }

    fn execute_then(&self, cmd: &[u8], answer: Answer) {
        self.held.execute_then(cmd, answer);
    }

    fn cancel(&self) {
        self.cancelled.fetch_add(1, Ordering::Relaxed);
    }

    fn set_locality(&self, locality: u8) {
        self.locality.store(locality, Ordering::Relaxed);
    }

    fn saved(&self) -> bool {
        false
    }

    fn backend_name(&self) -> &'static str {
        "told"
    }
}

#[test]
fn the_backend_hears_of_the_locality_and_once_that_a_command_is_not_wanted() {
    let told = Arc::new(Told::default());
    let tis = TpmTis::new(Arc::clone(&told) as Arc<dyn TpmBackend>);
    let cancelled = || told.cancelled.load(Ordering::Relaxed);
    let command = build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]);
    tis.write(at(2, REG_ACCESS), 1, ACCESS_REQUEST_USE.into());
    tis.write(at(2, REG_STS), 1, STS_COMMAND_READY.into());
    command.iter().for_each(|&byte| tis.write(at(2, REG_DATA_FIFO), 1, byte.into()));
    tis.write(at(2, REG_STS), 1, STS_GO.into());
    assert_eq!(told.locality.load(Ordering::Relaxed), 2);
    assert_eq!(cancelled(), 0);
    // This leaves the command, whose answer then says how it ended.
    tis.write(at(2, REG_STS), 4, STS_COMMAND_CANCEL.into());
    assert_eq!((cancelled(), tis.read(at(2, REG_STS), 1)), (1, VALID));
    tis.write(at(2, REG_ACCESS), 1, ACCESS_ACTIVE_LOCALITY.into());
    assert_eq!(cancelled(), 2);
    ready(&tis);
    assert_eq!(cancelled(), 2);
    told.held.answer(7);
    assert_eq!(status(&tis), READY);
    assert!(!tis.shutdown(), "what the backend could not save is not hidden");
}

#[test]
fn the_interrupt_registers_keep_what_is_written_and_a_1_clears_the_status() {
    let (held, tis) = held();
    // Inactive locality cannot modify interrupt settings.
    tis.write(REG_INT_ENABLE, 4, 0xFFFF_FFFF);
    assert_eq!(tis.read(REG_INT_ENABLE, 4), u64::from(INT_ENABLE_AT_RESET));

    tis.write(REG_ACCESS, 1, ACCESS_REQUEST_USE.into());
    // Active locality writes shared interrupt registers; unsupported polarity stays active-low.
    tis.write(REG_INT_ENABLE, 4, 0xFFFF_FFFF);
    assert_eq!(tis.read(REG_INT_ENABLE, 4), 0x8000_008F);
    assert_eq!(tis.read(at(1, REG_INT_ENABLE), 4), 0x8000_008F, "shared across localities");
    // Inactive locality 1 still cannot modify them.
    tis.write(at(1, REG_INT_ENABLE), 4, 0);
    assert_eq!(tis.read(REG_INT_ENABLE, 4), 0x8000_008F);
    tis.write(REG_INT_ENABLE, 1, 0);
    assert_eq!(tis.read(REG_INT_ENABLE, 4), 0x8000_0008, "polarity stays low-level");
    tis.write(REG_INT_VECTOR, 1, 9);
    assert_eq!(tis.read(REG_INT_VECTOR, 1), 9);
    tis.write(REG_INT_ENABLE, 1, INT_COMMAND_READY.into());
    // First transition into Ready signals COMMAND_READY; repeated write without transition does not.
    tis.write(REG_STS, 1, STS_COMMAND_READY.into());
    assert_eq!(tis.read(REG_INT_STATUS, 4), u64::from(INT_COMMAND_READY));
    tis.write(REG_INT_STATUS, 4, INT_COMMAND_READY.into());
    tis.write(REG_STS, 1, STS_COMMAND_READY.into());
    assert_eq!(tis.read(REG_INT_STATUS, 4), 0, "no transition, no repeat interrupt");

    tis.write(REG_INT_ENABLE, 1, INT_DATA_AVAIL.into());
    feed(&tis, &build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]));
    go(&tis);
    held.answer(0);
    assert_eq!(tis.read(REG_INT_STATUS, 4), u64::from(INT_DATA_AVAIL));
    tis.write(REG_INT_STATUS, 4, INT_STS_VALID.into());
    assert_eq!(tis.read(REG_INT_STATUS, 4), u64::from(INT_DATA_AVAIL));
    tis.write(REG_INT_STATUS, 4, INT_DATA_AVAIL.into());
    assert_eq!(tis.read(REG_INT_STATUS, 4), 0);
}

#[test]
fn a_burst_count_never_looks_like_none_in_its_lower_byte() {
    let (held, tis) = held();
    ready(&tis);
    feed(&tis, &build_tpm2_cmd(NO_SESSIONS, CC_GET_RANDOM, &[0, 8]));
    go(&tis);
    held.answer(0);
    let response = build_tpm2_cmd(NO_SESSIONS, 0, &[3; 0x300 - TPM2_HEADER_SIZE]);
    locked(&tis.state).complete(response.clone());
    assert_eq!(burst(&tis), 0x2FF);
    for left in (1..=0x300usize).rev() {
        assert!((left - 1..=left).contains(&burst(&tis)));
        assert_ne!(tis.read(REG_STS + 1, 1), 0, "{left}");
        tis.read(REG_DATA_FIFO, 1);
    }
    tis.write(REG_STS, 1, STS_RESPONSE_RETRY.into());
    assert_eq!(linux_recv(&tis), response);
}

#[test]
fn a_backends_nonsense_is_a_response_all_the_same() {
    for (length, expected) in
        [(0, TPM_RC_FAILURE), (9, TPM_RC_FAILURE), (TPM_TIS_BUFFER_SIZE + 1, TPM_RC_SIZE)]
    {
        let mut state = TisState::new(0, TPM_TIS_BUFFER_SIZE);
        state.complete(vec![0; length]);
        assert_eq!(code(&state.buffer), expected);
    }
}

/// Any access, also in the middle of registers and over their ends.
#[test]
fn no_access_can_upset_it() {
    let tis = builtin();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..200_000 {
        let (offset, value, size) = (random(), random(), (random() % 10) as usize);
        // Mostly where there is something.
        let offset = if offset & 0x300 == 0 { offset >> 16 & 0x7FFF } else { offset >> 16 & 0x702F };
        if value & 1 == 0 {
            tis.read(offset, size);
        } else {
            tis.write(offset, size, value >> 1 & if value & 6 == 0 { u64::MAX } else { 0x6E });
        }
        assert!(locked(&tis.state).buffer.len() <= TPM_TIS_BUFFER_SIZE);
    }
    tis.reset();
    ready(&tis);
    assert_eq!(
        code(&linux_transmit(&tis, &build_tpm2_cmd(NO_SESSIONS, CC_STARTUP, &[0, 0]))),
        TPM_RC_SUCCESS
    );
}
