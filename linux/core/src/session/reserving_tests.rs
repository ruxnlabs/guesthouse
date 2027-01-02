//! Tests for guest-placed GPU address reservations.

use super::*;
use crate::{AddressUse, MemoryLimits, Session};
use guesthouse_backend_standin::{SparseMemory, StandIn};
use guesthouse_messages::wire::{set_u32, set_u64, u32_at, u64_at};
use guesthouse_messages::{Command, HEADER_SIZE, Status};
use std::time::Duration;

const IO_SPACE: u64 = 1 << 40;
const WINDOW_END: u64 = IO_SPACE + (1 << 30);
pub(super) const PROCESS: u32 = 0x4000_2000;
pub(super) const SUCCESS: u32 = Status::SUCCESS.0;
const WANTED: u64 = 0x9f_2da3_0000;

pub(super) type TestSession = Session<StandIn, SparseMemory>;

pub(super) fn message(command: Command, size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size.max(HEADER_SIZE)];
    set_u32(&mut bytes, 8, PROCESS);
    set_u32(&mut bytes, 16, command.to_wire());
    bytes
}

pub(super) fn send(session: &mut TestSession, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let answer = session.handle_message(bytes, Some(ReplyTicket::default()), &mut out);
    assert_eq!(answer, Answer::Now);
    out
}

pub(super) fn session() -> TestSession {
    let backend = StandIn::new();
    let limits = MemoryLimits::new(backend.facts(), None, 16 << 30);
    let mut config = Config::new(limits);
    config.frame_wait = Duration::ZERO;
    let mut session = Session::new(backend, SparseMemory::new(WINDOW_END), config);
    let mut request = message(Command::SetIoSpace, HEADER_SIZE + 16);
    set_u64(&mut request, HEADER_SIZE, IO_SPACE);
    set_u64(&mut request, HEADER_SIZE + 8, 8 << 30);
    assert_eq!(send(&mut session, &request), SUCCESS.to_le_bytes());
    session
}

pub(super) fn reserve(session: &mut TestSession, base: u64, lowest: u64, limit: u64, size: u64) -> u64 {
    let mut bytes = message(Command::ReserveGpuAddresses, 0x40);
    set_u64(&mut bytes, 0x20, base);
    set_u64(&mut bytes, 0x28, lowest);
    set_u64(&mut bytes, 0x30, limit);
    set_u64(&mut bytes, 0x38, size);
    u64_at(&send(session, &bytes), 0).unwrap()
}

pub(super) fn allocate(session: &mut TestSession, size: u64) -> (u32, u32) {
    let mut data = size.to_le_bytes().to_vec();
    data.resize(17, 0);
    let mut request = message(Command::CreateAllocation, 0x40);
    set_u32(&mut request, 0x28, 1);
    request.extend_from_slice(&[0; 4]);
    request.extend_from_slice(&(data.len() as u32).to_le_bytes());
    request.extend_from_slice(&[0; 4]);
    request.extend_from_slice(&data);
    let reply = send(session, &request);
    assert_eq!(u32_at(&reply, 0), Ok(SUCCESS));
    (u32_at(&reply, 4).unwrap(), u32_at(&reply, 0x10).unwrap())
}

fn map_at(session: &mut TestSession, allocation: u32, address: u64) -> (u64, u32) {
    let mut request = message(Command::MapGpuAddresses, 0x50);
    set_u64(&mut request, 0x20, address);
    set_u32(&mut request, 0x38, allocation);
    let reply = send(session, &request);
    (u64_at(&reply, 0).unwrap(), u32_at(&reply, 16).unwrap())
}

pub(super) fn destroy(session: &mut TestSession, resource: u32) {
    let mut request = message(Command::DestroyAllocation, 0x28);
    set_u32(&mut request, 0x1C, resource);
    let reply = send(session, &request);
    assert_eq!(u32_at(&reply, 0), Ok(SUCCESS));
}

fn create_queue(session: &mut TestSession) -> (u32, u64) {
    let mut ctx = message(Command::CreateContext, 0x34);
    set_u32(&mut ctx, 0x20, 0);
    let context = u32_at(&send(session, &ctx), 0x18).unwrap();

    let mut q = message(Command::CreateHardwareQueue, 0x48);
    set_u32(&mut q, 0x38, context);
    set_u32(&mut q, 0x40, 4);
    let reply = send(session, &q);
    assert_eq!(u32_at(&reply, 0x18), Ok(SUCCESS));
    (u32_at(&reply, 0x1C).unwrap(), u64_at(&reply, 0x28).unwrap())
}

fn submit(session: &mut TestSession, queue: u32, value: u64) {
    let mut request = message(Command::SubmitToHardwareQueue, 0x50);
    set_u32(&mut request, 0x18, queue);
    set_u64(&mut request, 0x20, value);
    assert_eq!(send(session, &request), SUCCESS.to_le_bytes());
}

#[test]
fn placed_reservation_aligns_to_4k_and_allows_adjacent_reservation() {
    let mut session = session();
    let size = 0x32_1000;
    assert_eq!(reserve(&mut session, WANTED, 0x7b_0000_0000, 0xef_ffff_ffff, size), WANTED);
    assert_eq!(reserve(&mut session, WANTED + size, 0x7b_0000_0000, 0xef_ffff_ffff, size), WANTED + size);
}

#[test]
fn placed_reservation_succeeds_over_a_deferred_free_and_map_clears_it() {
    let mut session = session();
    session.backend_mut().run_work = true;
    let (queue, fence) = create_queue(&mut session);
    let (old_res, old_alloc) = allocate(&mut session, 0x32_1000);
    assert_eq!(map_at(&mut session, old_alloc, WANTED), (WANTED, SUCCESS));
    submit(&mut session, queue, 1);
    destroy(&mut session, old_res);
    assert!(!session.deferred.is_empty(), "free waits on the GPU");

    assert_eq!(reserve(&mut session, WANTED, 0x7b_0000_0000, 0xef_ffff_ffff, 0x32_1000), WANTED);
    let (_, new_alloc) = allocate(&mut session, 0x32_1000);
    assert_eq!(map_at(&mut session, new_alloc, WANTED), (WANTED, SUCCESS));
    assert!(session.deferred.is_empty(), "mapping at the placed address cleared the deferred free");
    session.memory_mut().write_u64(fence, 1).unwrap();
}

#[test]
fn placed_reservation_still_refuses_live_conflicts_and_bad_bounds() {
    let mut session = session();
    let (_, alloc) = allocate(&mut session, 0x2_0000);
    assert_eq!(map_at(&mut session, alloc, WANTED), (WANTED, SUCCESS));
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), 0, "overlaps live mapping");

    let next = WANTED + 0x10_0000;
    assert_eq!(reserve(&mut session, next, 0, 0, 0x1_0000), next);
    assert_eq!(reserve(&mut session, next + 0x1000, 0, 0, 0x1_0000), 0, "overlaps live reservation");

    assert_eq!(reserve(&mut session, 0x1_0000_0000, 0, 0, 0x1000), 0, "in hole");
    assert_eq!(reserve(&mut session, crate::GPU_RANGES[1].end - 0x1000, 0, 0, 0x2000), 0, "past end");
}

#[test]
fn size_overflow_is_refused_for_both_placed_and_unplaced() {
    let mut session = session();
    assert_eq!(reserve(&mut session, WANTED, 0, 0, u64::MAX), 0);
    assert_eq!(reserve(&mut session, 0, 0, 0, u64::MAX), 0);
}

fn give_back(session: &mut TestSession, address: u64, size: u64) {
    let mut bytes = message(Command::FreeGpuAddresses, 0x30);
    set_u64(&mut bytes, 0x20, address);
    set_u64(&mut bytes, 0x28, size);
    assert_eq!(u32_at(&send(session, &bytes), 0), Ok(SUCCESS));
}

/// A quarter of all addresses, of which a process may have just under three.
const RUNTIME_RANGE: u64 = 0x40_0000_0000;
const RUNTIME_BASE: u64 = 0x4_0000_0000;

/// A session on a backend that lets a process have one range for every adapter.
fn session_of_several_adapters() -> TestSession {
    let mut session = session();
    session.backend_mut().one_range_for_every_adapter = Some(0);
    session
}

#[test]
fn a_compute_runtime_gets_its_range_on_every_adapter_where_the_backend_allows_it() {
    let mut session = session_of_several_adapters();
    for adapter in 0..4 {
        assert_eq!(reserve(&mut session, RUNTIME_BASE, 0, 0, RUNTIME_RANGE), RUNTIME_BASE, "{adapter}");
    }
    // It stays the process's until the last adapter has given it back.
    for _ in 0..3 {
        give_back(&mut session, RUNTIME_BASE, RUNTIME_RANGE);
        assert_eq!(reserve(&mut session, RUNTIME_BASE + 0x1_0000, 0, 0, 0x1_0000), 0, "still held");
    }
    give_back(&mut session, RUNTIME_BASE, RUNTIME_RANGE);
    assert_eq!(reserve(&mut session, RUNTIME_BASE + 0x1_0000, 0, 0, 0x1_0000), RUNTIME_BASE + 0x1_0000);
}

#[test]
fn a_shared_range_keeps_its_zero_pages_until_the_last_adapters_work_ends() {
    use guesthouse_messages::address::PROTECTION_ZERO;

    let mut session = session_of_several_adapters();
    session.backend_mut().run_work = true;
    let (queue, fence) = create_queue(&mut session);
    let size = 0x1_0000;
    for _ in 0..2 {
        assert_eq!(reserve(&mut session, WANTED, 0, 0, size), WANTED);
    }
    let space = session.spaces[&PROCESS];
    assert!(session.map_no_allocation(WANTED, size, PROTECTION_ZERO, space));
    for value in 1..=2 {
        submit(&mut session, queue, value);
        give_back(&mut session, WANTED, size);
    }
    session.memory_mut().write_u64(fence, 1).unwrap();
    session.run_deferred();
    assert_eq!(session.deferred.len(), 1);
    assert_eq!(session.backend().zero_pieces(space), [(WANTED, WANTED + size)]);
    session.memory_mut().write_u64(fence, 2).unwrap();
    session.run_deferred();
    assert!(session.deferred.is_empty());
    assert!(session.backend().zero_pieces(space).is_empty());
}

/// How AMD's OpenCL driver goes about it with two adapters: a range for the memory of each, on both.
/// The second comes with the first as its window.
#[test]
fn a_range_for_each_adapter_s_memory_on_every_adapter_counts_once_and_keeps_to_the_share() {
    let mut session = session_of_several_adapters();
    let second = RUNTIME_BASE + RUNTIME_RANGE;
    for _ in 0..2 {
        assert_eq!(reserve(&mut session, RUNTIME_BASE, 0, 0, RUNTIME_RANGE), RUNTIME_BASE);
    }
    for _ in 0..2 {
        assert_eq!(reserve(&mut session, second, RUNTIME_BASE, second, RUNTIME_RANGE), second);
    }
    let third = second + RUNTIME_RANGE;
    // So with three adapters one has no shared memory: three ranges would pass the share.
    assert_eq!(reserve(&mut session, third, 0, 0, RUNTIME_RANGE), 0, "past the share, as for anyone");
    // With one adapter less the range still counts.
    give_back(&mut session, second, RUNTIME_RANGE);
    assert_eq!(reserve(&mut session, third, 0, 0, RUNTIME_RANGE), 0);
    give_back(&mut session, second, RUNTIME_RANGE);
    assert_eq!(reserve(&mut session, third, 0, 0, RUNTIME_RANGE), third);
}

#[test]
fn only_the_very_same_range_is_had_again_and_only_when_no_other_place_would_do() {
    let mut session = session_of_several_adapters();
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x2_0000), WANTED);
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), 0, "a part of it");
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x3_0000), 0, "more than it");
    assert_eq!(reserve(&mut session, WANTED + 0x1_0000, 0, 0, 0x2_0000), 0, "beside it");
    // As Direct3D's drivers ask, which go on without it.
    assert_eq!(reserve(&mut session, WANTED, WANTED, WANTED + 0x10_0000, 0x2_0000), 0, "in its window");
}

#[test]
fn the_same_range_again_is_refused_where_the_backend_does_not_allow_it() {
    let mut session = session();
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), WANTED);
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), 0);
}

#[test]
fn only_a_range_the_backend_knows_as_a_runtime_s_is_had_again() {
    let mut session = session();
    session.backend_mut().one_range_for_every_adapter = Some(RUNTIME_RANGE);
    for _ in 0..2 {
        assert_eq!(reserve(&mut session, RUNTIME_BASE, 0, 0, RUNTIME_RANGE), RUNTIME_BASE);
    }
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), WANTED);
    assert_eq!(reserve(&mut session, WANTED, 0, 0, 0x1_0000), 0, "a resource's range, asked for twice");
}

/// A runtime's range stands in the way of new addresses while its program runs. Once it has ended the
/// host's own surfaces and other programs' memory can lie there, and not before.
#[test]
fn an_ended_runtime_s_range_has_room_for_others_once_no_new_addresses_are_left() {
    let mut session = session_of_several_adapters();
    session.backend_mut().run_work = true;
    let (queue, fence) = create_queue(&mut session);
    for _ in 0..2 {
        assert_eq!(reserve(&mut session, RUNTIME_BASE, 0, 0, 2 * RUNTIME_RANGE), RUNTIME_BASE);
    }
    let runtimes = RUNTIME_BASE..RUNTIME_BASE + 2 * RUNTIME_RANGE;
    // New addresses go past it, up to the last there are, and then whatever it leaves free is used up.
    let size = 1 << 30;
    let over = session.take_addresses(RUNTIME_RANGE, AddressUse::Host);
    assert_eq!(over, Ok(runtimes.end));
    while let Ok(address) = session.take_addresses(size, AddressUse::Host) {
        assert!(!runtimes.contains(&address), "{address:#x}");
    }

    for value in 1..=2 {
        assert!(session.take_addresses(size, AddressUse::Host).is_err(), "{value}: it is still held");
        submit(&mut session, queue, value);
        give_back(&mut session, RUNTIME_BASE, 2 * RUNTIME_RANGE);
        assert!(session.take_addresses(size, AddressUse::Host).is_err(), "{value}: its work still runs");
        session.memory_mut().write_u64(fence, value).unwrap();
        session.run_deferred();
    }

    // The guest has pages of its own there by now, outside any reservation.
    let (_, page) = allocate(&mut session, 0x1_0000);
    assert_eq!(map_at(&mut session, page, RUNTIME_BASE), (RUNTIME_BASE, SUCCESS));
    let own = session.take_addresses(size, AddressUse::Host).unwrap();
    assert!(runtimes.contains(&own) && own > RUNTIME_BASE, "{own:#x}");
    assert_eq!(reserve(&mut session, own, 0, 0, 0x1_0000), 0, "the host's own now");
    let (_, theirs) = allocate(&mut session, size);
    let (address, status) = map_at(&mut session, theirs, 0);
    assert_eq!(status, SUCCESS);
    assert!(runtimes.contains(&address) && address >= own + size, "{address:#x}");
}
