use super::log::RECORD_SIZE;
use super::tally::{TAG_END, TAG_START};
use super::*;
use crate::profile::HOST_615;
use crate::rm::Handle;
use crate::rm::classes::{
    CONTROL_BIND_CONTEXT_SWITCHES, CONTROL_EVENT_BUFFER_ENABLE, CONTROL_GET_TIME, EVENT_BUFFER, MEMORY_SYSTEM,
};
use crate::rm::fake::{Call, FakeRm};

const GAME: SpaceId = SpaceId(7);
const NOW: u64 = 9_000_000_000;

fn device() -> Device<FakeRm> {
    let mut rm = FakeRm::new();
    rm.answer(CONTROL_GET_TIME, |params| {
        params.copy_from_slice(&NOW.to_le_bytes());
        0
    });
    // A card that gives its log. The fake refuses a control it has no answer for.
    rm.answer(CONTROL_BIND_CONTEXT_SWITCHES, |_| 0);
    rm.answer(CONTROL_EVENT_BUFFER_ENABLE, |_| 0);
    Device::open(rm, &HOST_615).unwrap()
}

fn word(params: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(params[at..at + 4].try_into().unwrap())
}

/// The handles of the system memory made so far, in order: the header's, then the records'.
fn memories(device: &Device<FakeRm>) -> Vec<Handle> {
    let made = device.rm.calls.iter().filter_map(|call| match call {
        Call::Alloc { handle, class: MEMORY_SYSTEM, .. } => Some(*handle),
        _ => None,
    });
    made.collect()
}

/// Writes the next record as the driver does: the record, then the put position.
fn write(device: &Device<FakeRm>, index: u32, tag: u8, context: u32, time: u64) {
    let [header, records] = memories(device)[..] else { panic!("the log's two memories") };
    let area = device.rm.mapped_memory(records).unwrap();
    let at = index as usize * RECORD_SIZE;
    area.store_words(
        at,
        &[2, 0, u32::from(tag) | index << 16, context, 0, 0, time as u32, (time >> 32) as u32],
    );
    device.rm.mapped_memory(header).unwrap().store(4, index + 1);
}

#[test]
fn the_first_question_binds_the_log_to_keep_the_newest_records() {
    let mut device = device();
    let mut time = EngineTime::default();
    assert_eq!(time.ran(&mut device, None, None, 0), Some(0));
    let [header, records] = memories(&device)[..] else { panic!("the log's two memories") };
    let buffer = device.rm.calls.iter().find_map(|call| match call {
        Call::Alloc { handle, class: EVENT_BUFFER, params, .. } => Some((*handle, params.clone())),
        _ => None,
    });
    let (buffer, params) = buffer.expect("an event buffer");
    assert_eq!(word(&params, 16), RECORD_SIZE as u32);
    assert_eq!(
        (word(&params, 52), word(&params, 60), word(&params, 64)),
        (device.subdevice, header, records)
    );
    let controls: Vec<_> = device
        .rm
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::Control { object, command, params } => Some((*object, *command, params.clone())),
            _ => None,
        })
        .collect();
    let bind = controls.iter().find(|control| control.1 == CONTROL_BIND_CONTEXT_SWITCHES).expect("a bind");
    assert_eq!((bind.0, word(&bind.2, 0), word(&bind.2, 4)), (device.subdevice, buffer, 24));
    let enable = controls.iter().find(|control| control.1 == CONTROL_EVENT_BUFFER_ENABLE).expect("an enable");
    assert_eq!((enable.0, enable.2[0], word(&enable.2, 4)), (buffer, 1, 2));

    // The second question makes nothing more.
    let calls = device.rm.calls.len();
    time.read_at = None;
    assert_eq!(time.ran(&mut device, None, None, 0), Some(0));
    let made = |call: &Call| matches!(call, Call::Alloc { .. });
    assert!(!device.rm.calls[calls..].iter().any(made));
}

#[test]
fn a_card_that_refuses_its_log_is_asked_once_and_keeps_nothing_made() {
    let mut device = Device::open(FakeRm::new(), &HOST_615).unwrap();
    let mut time = EngineTime::default();
    assert_eq!(time.ran(&mut device, None, None, 0), None);
    let made = memories(&device);
    let freed = |handle: &Handle| {
        device.rm.calls.iter().any(|call| matches!(call, Call::Free { handle: freed, .. } if freed == handle))
    };
    assert!(made.len() == 2 && made.iter().all(freed), "the log's memory is freed again");
    let calls = device.rm.calls.len();
    assert_eq!(time.ran(&mut device, None, Some(GAME), 0), None);
    assert_eq!(device.rm.calls.len(), calls);
}

#[test]
fn a_context_s_stays_are_its_space_s_time_on_its_node() {
    let mut device = device();
    let mut time = EngineTime::default();
    time.ran(&mut device, None, None, 0);
    time.tally.own(0x1e4, GAME, 0);
    write(&device, 0, TAG_START, 0x1e4, 1_000_000);
    write(&device, 1, TAG_END, 0x1e4, 4_000_000);
    write(&device, 2, TAG_START, 0xbe, 4_100_000);
    time.read_at = None;
    assert_eq!(time.ran(&mut device, None, Some(GAME), 0), Some(3_000_000));
    // Asked again at once, the same reading answers, for the node as for the space.
    write(&device, 3, TAG_END, 0xbe, 5_000_000);
    write(&device, 4, TAG_START, 0x1e4, 5_000_000);
    write(&device, 5, TAG_END, 0x1e4, 6_000_000);
    assert_eq!(time.ran(&mut device, None, None, 0), Some(3_000_000));
    assert_eq!(time.ran(&mut device, None, None, 3), Some(0));
    time.read_at = None;
    assert_eq!(time.ran(&mut device, None, None, 0), Some(4_000_000));
}

#[test]
fn a_stay_with_no_end_yet_counts_up_to_the_card_s_clock_less_the_driver_s_lag() {
    let mut device = device();
    let mut time = EngineTime::default();
    time.ran(&mut device, None, None, 0);
    time.tally.own(0x1e4, GAME, 0);
    write(&device, 0, TAG_START, 0x1e4, NOW - 1_000_000_000);
    time.read_at = None;
    assert_eq!(time.ran(&mut device, None, Some(GAME), 0), Some(1_000_000_000 - RECORD_LAG_NANOS));
}

#[test]
fn only_the_card_s_busy_part_of_a_stay_is_counted() {
    let mut device = device();
    let mut time = EngineTime::default();
    time.ran(&mut device, Some(40), None, 0);
    time.tally.own(0x1e4, GAME, 0);
    write(&device, 0, TAG_START, 0x1e4, 0);
    write(&device, 1, TAG_END, 0x1e4, 10_000_000);
    time.read_at = None;
    assert_eq!(time.ran(&mut device, Some(40), Some(GAME), 0), Some(4_000_000));
}

#[test]
fn a_closed_space_s_time_stays_in_the_node_s() {
    let mut device = device();
    let mut time = EngineTime::default();
    time.ran(&mut device, None, None, 0);
    time.tally.own(0x1e4, GAME, 0);
    write(&device, 0, TAG_START, 0x1e4, 0);
    write(&device, 1, TAG_END, 0x1e4, 10_000_000);
    time.read_at = None;
    time.ran(&mut device, None, None, 0);
    time.space_gone(GAME);
    assert_eq!(time.ran(&mut device, None, Some(GAME), 0), Some(0));
    assert_eq!(time.ran(&mut device, None, None, 0), Some(10_000_000));
}
