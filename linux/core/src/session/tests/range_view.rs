//! Surface kinds kept on reserved GPU address ranges for later mappings.

use super::mappings::{protected, update};
use super::*;

/// Private data for an allocation whose memory has a kind of its own, as a depth surface's has.
fn of_kind(size: u64, kind: u32) -> Vec<u8> {
    let mut data = private(size);
    data.resize(36, 0);
    set_u32(&mut data, 32, kind);
    data
}

fn reserve(session: &mut TestSession, size: u64) -> u64 {
    let mut request = message(Command::ReserveGpuAddresses, 0x40);
    set_u64(&mut request, 0x38, size);
    u64_at(&send(session, &request), 0).unwrap()
}

fn free_range(session: &mut TestSession, address: u64) {
    let mut request = message(Command::FreeGpuAddresses, 0x30);
    set_u64(&mut request, 0x20, address);
    assert_eq!(status_of(&send(session, &request)), SUCCESS);
}

/// The driver protection the backend was given for the last map at an address.
fn mapped_with(session: &mut TestSession, address: u64) -> Option<u64> {
    let mapped = &session.backend().mapped_protections;
    mapped.iter().rev().find(|map| map.0 == address).map(|map| map.1)
}

#[test]
fn a_heap_mapped_into_a_described_surfaces_range_is_mapped_as_that_surface() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    // The driver says what the image is, sets a range aside for it, then maps the heap there.
    allocate(&mut session, of_kind(0x1_0000, 5));
    let image = reserve(&mut session, 0x3_0000);
    let next = reserve(&mut session, 0x2_0000);
    allocate(&mut session, private(0x1_0000));
    let other = reserve(&mut session, 0x4_0000);
    update(&mut session, sync, 0, &[protected(image, 0x1_0000, heap, 0, 1)]);
    update(&mut session, sync, 1, &[protected(image + 0x1_0000, 0x1_0000, heap, 0x1_0000, 1)]);
    update(&mut session, sync, 2, &[protected(next, 0x1_0000, heap, 0x2_0000, 1)]);
    update(&mut session, sync, 3, &[protected(other, 0x1_0000, heap, 0x3_0000, 1)]);
    assert_eq!(mapped_with(&mut session, image), Some(0x0501));
    assert_eq!(mapped_with(&mut session, image + 0x1_0000), Some(0x0501), "every piece of it");
    assert_eq!(mapped_with(&mut session, next), Some(0x0501), "ranges up to the next allocation");
    assert_eq!(mapped_with(&mut session, other), Some(1), "a range after another allocation");
}

#[test]
fn a_description_destroyed_before_its_range_still_describes_it() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let (resource, description) = allocate(&mut session, of_kind(0x1_0000, 5));
    destroy(&mut session, resource, &[description]);
    let image = reserve(&mut session, 0x3_0000);
    update(&mut session, sync, 0, &[protected(image, 0x1_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, image), Some(0x0501));
}

#[test]
fn a_description_from_another_process_describes_the_next_range() {
    const DESCRIBING_PROCESS: u32 = 0x4000_3000;
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let mut request = create_message(0, &[of_kind(0x1_0000, 5)]);
    set_u32(&mut request, 8, DESCRIBING_PROCESS);
    assert_eq!(status_of(&send(&mut session, &request)), SUCCESS);
    let image = reserve(&mut session, 0x3_0000);
    update(&mut session, sync, 0, &[protected(image, 0x1_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, image), Some(0x0501));
}

#[test]
fn a_later_range_of_a_described_ones_size_is_for_the_same_kind_of_surface() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    allocate(&mut session, of_kind(0x1_0000, 5));
    reserve(&mut session, 0x13_0000);
    allocate(&mut session, of_kind(0x1_0000, 5));
    reserve(&mut session, 0x3_0000);
    allocate(&mut session, private(0x1_0000));
    let second = reserve(&mut session, 0x13_0000);
    let small = reserve(&mut session, 0x3_0000);
    update(&mut session, sync, 0, &[protected(second, 0x1_0000, heap, 0, 1)]);
    update(&mut session, sync, 1, &[protected(small, 0x1_0000, heap, 0x1_0000, 1)]);
    assert_eq!(mapped_with(&mut session, second), Some(0x0501));
    assert_eq!(
        mapped_with(&mut session, small),
        Some(0x0501),
        "smaller described ranges keep their kind too"
    );
}

#[test]
fn a_ranges_own_driver_protection_reaches_the_maps_made_in_it() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let mut request = message(Command::ReserveGpuAddresses, 0x50);
    set_u64(&mut request, 0x38, 0x2_0000);
    set_u64(&mut request, 0x48, 0x0300);
    let range = u64_at(&send(&mut session, &request), 0).unwrap();
    update(&mut session, sync, 0, &[protected(range, 0x1_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, range), Some(0x0301));
}

#[test]
fn a_surface_with_an_address_of_its_own_describes_no_range() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let (_, depth) = allocate(&mut session, of_kind(0x1_0000, 5));
    map(&mut session, depth, 0, 0, 16);
    let range = reserve(&mut session, 0x2_0000);
    update(&mut session, sync, 0, &[protected(range, 0x1_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, range), Some(1));
}

#[test]
fn only_the_newest_allocation_describes_the_range_asked_for_next() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    allocate(&mut session, of_kind(0x1_0000, 5));
    allocate(&mut session, private(0x1_0000));
    let range = reserve(&mut session, 0x2_0000);
    update(&mut session, sync, 0, &[protected(range, 0x1_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, range), Some(1));
}

#[test]
fn a_remade_image_range_keeps_its_kind_with_no_new_description() {
    let mut session = session();
    session.backend_mut().protections_differ = true;
    let (_, heap1) = allocate(&mut session, private(0x200_0000));
    let (_, heap2) = allocate(&mut session, private(0x100_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let (resource, description) = allocate(&mut session, of_kind(0x1_0000, 5));
    destroy(&mut session, resource, &[description]);
    let r1 = reserve(&mut session, 0x12_0000);
    let r2 = reserve(&mut session, 0x6_0000);
    let r3 = reserve(&mut session, 0x12_0000);
    let r4 = reserve(&mut session, 0x6_0000);
    update(&mut session, sync, 0, &[protected(r1, 0x11_0000, heap1, 0x89_0000, 1)]);
    update(&mut session, sync, 1, &[protected(r2, 0x5_0000, heap2, 0x61_0000, 1)]);
    update(&mut session, sync, 2, &[protected(r3, 0x11_0000, heap1, 0xa9_0000, 1)]);
    update(&mut session, sync, 3, &[protected(r4, 0x5_0000, heap2, 0x69_0000, 1)]);
    assert_eq!([r1, r2, r3, r4].map(|r| mapped_with(&mut session, r)), [Some(0x0501); 4]);

    for _ in 0..5 {
        allocate(&mut session, private(0x1_0000));
    }
    for range in [r1, r2, r3, r4] {
        free_range(&mut session, range);
    }

    let before_second = session.backend().mapped_protections.len();
    let r5 = reserve(&mut session, 0x12_0000);
    let r6 = reserve(&mut session, 0x6_0000);
    let r7 = reserve(&mut session, 0x12_0000);
    let r8 = reserve(&mut session, 0x6_0000);
    assert_eq!((r5, r6), (r3, r4));
    update(&mut session, sync, 4, &[protected(r5, 0x11_0000, heap1, 0xa9_0000, 1)]);
    update(&mut session, sync, 5, &[protected(r6, 0x5_0000, heap2, 0x69_0000, 1)]);
    update(&mut session, sync, 6, &[protected(r7, 0x11_0000, heap1, 0xf9_0000, 1)]);
    update(&mut session, sync, 7, &[protected(r8, 0x5_0000, heap2, 0x79_0000, 1)]);
    assert_eq!(session.backend().mapped_protections[before_second..], [(r7, 0x0501), (r8, 0x0501)]);
    assert_eq!([r5, r6, r7, r8].map(|r| mapped_with(&mut session, r)), [Some(0x0501); 4]);
}

#[test]
fn a_range_no_description_covered_stays_plain() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x200_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let sizes = [0x1_0000_u64, 0x2_0000, 0x4_0000, 0x8_0000, 0x10_0000];
    for (step, size) in sizes.into_iter().enumerate() {
        let range = reserve(&mut session, size);
        update(&mut session, sync, step as u64, &[protected(range, 0x1_0000, heap, 0, 1)]);
        assert_eq!(mapped_with(&mut session, range), Some(1));
    }
    allocate(&mut session, of_kind(0x1_0000, 5));
    reserve(&mut session, 0x12_0000);
    allocate(&mut session, private(0x1_0000));
    let other = reserve(&mut session, 0x7_0000);
    update(&mut session, sync, sizes.len() as u64, &[protected(other, 0x6_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, other), Some(1));
}

#[test]
fn a_new_description_replaces_the_kind_for_its_size() {
    let mut session = session();
    let (_, heap) = allocate(&mut session, private(0x20_0000));
    let (sync, _, _) = create_fence(&mut session, 0);
    allocate(&mut session, of_kind(0x1_0000, 3));
    reserve(&mut session, 0x6_0000);
    allocate(&mut session, private(0x1_0000));
    allocate(&mut session, of_kind(0x1_0000, 5));
    reserve(&mut session, 0x6_0000);
    allocate(&mut session, private(0x1_0000));
    let reused = reserve(&mut session, 0x6_0000);
    update(&mut session, sync, 0, &[protected(reused, 0x5_0000, heap, 0, 1)]);
    assert_eq!(mapped_with(&mut session, reused), Some(0x0501));
}
