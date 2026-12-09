//! Tests for guest-placed GPU address reservations.

use super::*;
use crate::{MemoryLimits, Session};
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
