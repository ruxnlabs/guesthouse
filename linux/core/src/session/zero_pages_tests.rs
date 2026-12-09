//! Tests for maps with no allocation: a tiled resource's tiles with no memory read zero.

use super::reserving_tests::{
    PROCESS, SUCCESS, TestSession, allocate, destroy, message, reserve, send, session,
};
use guesthouse_backend::SpaceId;
use guesthouse_messages::Command;
use guesthouse_messages::address::{PAGE_SIZE, PROTECTION_NO_ACCESS, PROTECTION_ZERO};
use guesthouse_messages::wire::{set_u32, set_u64, u32_at, u64_at};

const LOWEST: u64 = 0x7b_0000_0000;
const LIMIT: u64 = 0xef_ffff_ffff;
const TILE: u64 = 0x1_0000;

/// A map with no allocation, as Direct3D 12 sends for a reserved resource: (address, status).
fn map_nothing(session: &mut TestSession, address: u64, length: u64, protection: u64) -> (u64, u32) {
    let mut request = message(Command::MapGpuAddresses, 0x60);
    set_u64(&mut request, 0x20, address);
    set_u64(&mut request, 0x48, length / PAGE_SIZE);
    set_u64(&mut request, 0x50, protection);
    let reply = send(session, &request);
    (u64_at(&reply, 0).unwrap(), u32_at(&reply, 16).unwrap())
}

fn operation(kind: u32, address: u64, size: u64, third: u64, offset: u64) -> Vec<u8> {
    let mut bytes = vec![0; 64];
    set_u32(&mut bytes, 0, kind);
    set_u64(&mut bytes, 8, address);
    set_u64(&mut bytes, 16, size);
    set_u64(&mut bytes, 24, third);
    set_u64(&mut bytes, 32, offset);
    bytes
}

fn tile_map(address: u64, size: u64, allocation: u32, offset: u64) -> Vec<u8> {
    operation(0, address, size, u64::from(allocation), offset)
}

fn tile_unmap(address: u64, size: u64, protection: u64) -> Vec<u8> {
    operation(1, address, size, protection, 0)
}

/// Sends an address update that runs at once.
fn update(session: &mut TestSession, operations: &[Vec<u8>]) {
    let mut request = message(Command::UpdateGpuAddresses, 0x38);
    set_u32(&mut request, 0x2C, operations.len() as u32);
    set_u32(&mut request, 0x30, 1);
    operations.iter().for_each(|operation| request.extend_from_slice(operation));
    assert_eq!(u32_at(&send(session, &request), 0), Ok(SUCCESS));
}

fn space(session: &TestSession) -> SpaceId {
    session.spaces[&PROCESS]
}

fn zero(session: &TestSession) -> Vec<(u64, u64)> {
    session.backend().zero_pieces(space(session))
}

fn mapped(session: &TestSession, address: u64) -> Option<u64> {
    session.backend().mapped_length(space(session), address)
}

#[test]
fn a_reserved_resources_empty_tiles_read_zero_around_its_mapped_ones() {
    // What Marathon sent before it hung: a reserved range made zero, then tiles mapped into it.
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0xc_0000);
    assert_ne!(base, 0);
    assert_eq!(map_nothing(&mut session, base, 0xc_0000, PROTECTION_ZERO), (base, SUCCESS));
    assert_eq!(zero(&session), [(base, base + 0xc_0000)]);

    let (_, pool) = allocate(&mut session, 0x8_0000);
    update(
        &mut session,
        &[tile_map(base + TILE, 2 * TILE, pool, 0), tile_map(base + 4 * TILE, 2 * TILE, pool, 0)],
    );
    assert_eq!(mapped(&session, base + TILE), Some(2 * TILE));
    assert_eq!(mapped(&session, base + 4 * TILE), Some(2 * TILE));
    let holes = [(base, base + TILE), (base + 3 * TILE, base + 4 * TILE), (base + 6 * TILE, base + 0xc_0000)];
    assert_eq!(zero(&session), holes, "the tiles between the mapped ones stay zero");
}

#[test]
fn an_unmapped_tile_goes_back_to_zero() {
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO);
    let (_, pool) = allocate(&mut session, 0x4_0000);
    update(&mut session, &[tile_map(base + TILE, 2 * TILE, pool, 0)]);

    // An unmap with no state named puts back what was there before the memory.
    update(&mut session, &[tile_unmap(base + TILE, TILE, 0)]);
    assert_eq!(mapped(&session, base + 2 * TILE), Some(TILE), "the rest of the mapping stays");
    assert_eq!(zero(&session), [(base, base + 2 * TILE), (base + 3 * TILE, base + 4 * TILE)]);

    // One that says no access leaves nothing.
    update(&mut session, &[tile_unmap(base + 2 * TILE, TILE, PROTECTION_NO_ACCESS)]);
    assert_eq!(mapped(&session, base + 2 * TILE), None);
    assert_eq!(zero(&session), [(base, base + 2 * TILE), (base + 3 * TILE, base + 4 * TILE)]);

    // And one that says zero makes it zero.
    update(&mut session, &[tile_unmap(base + 2 * TILE, TILE, PROTECTION_ZERO)]);
    assert_eq!(zero(&session), [(base, base + 4 * TILE)]);
}

#[test]
fn moving_a_tile_leaves_zero_where_it_was() {
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO);
    let (_, pool) = allocate(&mut session, 0x4_0000);
    update(&mut session, &[tile_map(base, 2 * TILE, pool, 0)]);
    // The same pages again, at another tile: what was mapped at the first one is cut.
    update(&mut session, &[tile_map(base + TILE, TILE, pool, 2 * TILE)]);
    assert_eq!(mapped(&session, base), Some(TILE));
    assert_eq!(mapped(&session, base + TILE), Some(TILE));
    assert_eq!(zero(&session), [(base + 2 * TILE, base + 4 * TILE)]);
}

#[test]
fn freeing_the_tiles_memory_leaves_zero_under_it() {
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO);
    let (resource, pool) = allocate(&mut session, 0x4_0000);
    update(&mut session, &[tile_map(base, 2 * TILE, pool, 0)]);
    destroy(&mut session, resource);
    assert_eq!(mapped(&session, base), None);
    assert_eq!(zero(&session), [(base, base + 4 * TILE)]);
}

#[test]
fn giving_the_range_back_takes_its_zero_pages_away() {
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO);
    let mut request = message(Command::FreeGpuAddresses, 0x30);
    set_u64(&mut request, 0x20, base);
    send(&mut session, &request);
    assert!(zero(&session).is_empty());
    assert!(session.zero_ranges.is_empty());
}

#[test]
fn no_access_maps_nothing() {
    let mut session = session();
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    assert_eq!(map_nothing(&mut session, base, 0x4_0000, PROTECTION_NO_ACCESS), (base, SUCCESS));
    assert!(zero(&session).is_empty());
    map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO);
    assert_eq!(map_nothing(&mut session, base, TILE, PROTECTION_NO_ACCESS), (base, SUCCESS));
    assert_eq!(zero(&session), [(base + TILE, base + 4 * TILE)]);
}

#[test]
fn a_backend_without_zero_pages_maps_nothing() {
    let mut session = session();
    session.backend_mut().zero_pages = false;
    let base = reserve(&mut session, 0, LOWEST, LIMIT, 0x4_0000);
    assert_eq!(map_nothing(&mut session, base, 0x4_0000, PROTECTION_ZERO), (base, SUCCESS));
    assert!(zero(&session).is_empty());
    let (_, pool) = allocate(&mut session, 0x4_0000);
    update(&mut session, &[tile_map(base, TILE, pool, 0), tile_unmap(base, TILE, PROTECTION_ZERO)]);
    assert!(session.zero_ranges.is_empty());
}

#[test]
fn zero_pages_do_not_go_over_the_hosts_own_addresses() {
    // A guest may name any address in the ranges. Zero pages over what the host mapped for itself,
    // such as a queue's fences, would take that out of the space.
    use crate::gpu_addresses::{ALLOCATION_ALIGN, AddressUse};
    let mut session = session();
    let own = session.gpu_addresses.take(TILE, ALLOCATION_ALIGN, AddressUse::Host).unwrap();
    map_nothing(&mut session, own, TILE, PROTECTION_ZERO);
    assert_eq!(zero(&session), []);
    update(&mut session, &[tile_unmap(own, TILE, PROTECTION_ZERO)]);
    assert_eq!(zero(&session), []);
}
