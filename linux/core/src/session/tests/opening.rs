//! What another process may open: a resource shared by its global handle, or through a shared object.
//! Memory nothing else may open is, when it is made, its process's space's alone, which the backend
//! is told.

use super::*;

/// A resource made to be shared by a global handle, and its one allocation.
pub(super) fn shared_by_global_handle(session: &mut TestSession) -> (u32, u32) {
    const CREATE_SHARED: u32 = 0x2;
    let reply = send(session, &create_message(CREATE_SHARED, &[private(0x1000)]));
    assert_eq!(status_of(&reply), SUCCESS);
    (u32_at(&reply, 4).unwrap(), u32_at(&reply, 0x10).unwrap())
}

fn open(session: &mut TestSession, shared: u32) -> Option<u32> {
    let mut request = message(Command::OpenResource, 0x28);
    set_u32(&mut request, 0x20, shared);
    set_u32(&mut request, 0x24, 1);
    let reply = send(session, &request);
    u32_at(&reply, 8).ok().filter(|&handle| handle != 0)
}

#[test]
fn a_resource_shared_by_its_global_handle_opens_by_it() {
    let mut session = session();
    let (resource, handle) = shared_by_global_handle(&mut session);
    assert_eq!(open(&mut session, resource), Some(handle));
}

#[test]
fn a_resource_not_made_to_be_shared_does_not_open_by_its_handle() {
    let mut session = session();
    let (resource, _) = allocate(&mut session, private(0x1000));
    assert_eq!(open(&mut session, resource), None);
    assert!(!session.resource_users.contains_key(&resource));
}

#[test]
fn a_resource_opens_through_a_shared_object() {
    let mut session = session();
    let (resource, handle) = allocate(&mut session, private(0x1000));
    let mut share = message(Command::CreateSharedObject, 0x20);
    set_u32(&mut share, 0x18, resource);
    let shared = u32_at(&send(&mut session, &share), 0).unwrap();
    assert_eq!(open(&mut session, shared), Some(handle));
}

/// The space each video memory allocation was made for alone, by the backend's record.
fn made_for(session: &TestSession) -> Vec<Option<SpaceId>> {
    session.backend().allocated_for.clone()
}

#[test]
fn memory_only_its_process_can_reach_is_made_for_its_space_alone() {
    let mut session = session();
    // The process's first mapping makes its space.
    let (_, first) = allocate(&mut session, private(0x1000));
    map(&mut session, first, 0, 0, 0);
    let space = session.spaces[&PROCESS];
    allocate(&mut session, private(0x1000));
    assert_eq!(made_for(&session), [None, Some(space)]);
}

#[test]
fn memory_made_before_its_process_has_a_space_is_made_for_none() {
    let mut session = session();
    allocate(&mut session, private(0x1000));
    assert_eq!(made_for(&session), [None]);
    assert!(session.spaces.is_empty(), "making memory doesn't make a space");
}

#[test]
fn memory_shared_by_a_global_handle_is_made_for_no_space() {
    let mut session = session();
    let (_, first) = allocate(&mut session, private(0x1000));
    map(&mut session, first, 0, 0, 0);
    shared_by_global_handle(&mut session);
    assert_eq!(made_for(&session), [None, None]);
}

#[test]
fn a_primary_is_made_for_no_space() {
    let mut session = session();
    let (_, first) = allocate(&mut session, private(0x1000));
    map(&mut session, first, 0, 0, 0);
    allocate_primary(&mut session, private(0x1000));
    assert_eq!(made_for(&session), [None, None]);
}

const DEVICE_A: u32 = 0x4000_4980;
const DEVICE_B: u32 = 0x4000_4A00;

fn shared_two_by_global_handle(session: &mut TestSession) -> (u32, u32, u32) {
    const CREATE_SHARED: u32 = 0x2;
    let reply = send(session, &create_message(CREATE_SHARED, &[private(0x1000), private(0x1000)]));
    assert_eq!(status_of(&reply), SUCCESS);
    (u32_at(&reply, 4).unwrap(), u32_at(&reply, 0x10).unwrap(), u32_at(&reply, 0x10 + 0x48).unwrap())
}

fn open_on(session: &mut TestSession, device: u32, shared: u32, count: u32) -> Vec<u32> {
    let mut request = message(Command::OpenResource, 0x28);
    set_u32(&mut request, 0x18, device);
    set_u32(&mut request, 0x20, shared);
    set_u32(&mut request, 0x24, count);
    let reply = send(session, &request);
    if u32_at(&reply, 4) != Ok(SUCCESS) {
        return Vec::new();
    }
    (0..count as usize).map(|index| u32_at(&reply, 8 + index * 4).unwrap()).collect()
}

fn make_resident_on(session: &mut TestSession, device: u32, paging_queue: u32, allocation: u32) {
    let mut request = message(Command::MakeResident, 0x30);
    set_u32(&mut request, 0x18, device);
    set_u32(&mut request, 0x1C, paging_queue);
    set_u32(&mut request, 0x20, 3);
    set_u32(&mut request, 0x24, 1);
    set_u32(&mut request, 0x28, allocation);
    assert_eq!(send(session, &request), [0; 24]);
}

/// The map the guest's kernel sends by itself after opening a surface, as dwm sent it when a
/// program started Desktop Duplication. `named` sits at `0x38` and is not a host handle.
fn map_kernel_opened(session: &mut TestSession, device: u32, named: u32) -> (u64, u32) {
    let mut request = message(Command::MapGpuAddresses, 0x88);
    set_u32(&mut request, 0x38, named);
    set_u32(&mut request, 0x50, 1);
    set_u32(&mut request, 0x80, device);
    let reply = send(session, &request);
    (u64_at(&reply, 0).unwrap(), u32_at(&reply, 16).unwrap())
}

#[test]
fn kernel_map_after_open_and_make_resident_maps_the_opened_surface() {
    let mut session = session();
    let (resource, handle) = shared_by_global_handle(&mut session);
    assert_eq!(open_on(&mut session, DEVICE_A, resource, 1), vec![handle]);
    make_resident_on(&mut session, DEVICE_A, 0, handle);
    let (address, status) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_0c40);
    assert_eq!(status, SUCCESS);
    assert_ne!(address, 0);
    assert_eq!(session.allocations[&handle].mappings[0].address, address);
}

#[test]
fn kernel_map_colliding_with_an_existing_host_handle_still_maps_the_opened_surface() {
    let mut session = session();
    let (_, other) = allocate(&mut session, private(0x1000));
    let (others_address, other_status) = map(&mut session, other, 0, 0, 0);
    assert_eq!(other_status, SUCCESS);
    let (resource, handle) = shared_by_global_handle(&mut session);
    assert_eq!(open_on(&mut session, DEVICE_A, resource, 1), vec![handle]);
    make_resident_on(&mut session, DEVICE_A, 0, handle);
    let (address, status) = map_kernel_opened(&mut session, DEVICE_A, other);
    assert_eq!(status, SUCCESS);
    assert_ne!(address, others_address);
    assert_eq!(session.allocations[&handle].mappings[0].address, address);
}

#[test]
fn kernel_map_falls_back_to_single_opened_surface_without_make_resident() {
    let mut session = session();
    let (resource, handle) = shared_by_global_handle(&mut session);
    assert_eq!(open_on(&mut session, DEVICE_A, resource, 1), vec![handle]);
    let (address, status) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_4540);
    assert_eq!(status, SUCCESS);
    assert_ne!(address, 0);
    assert_eq!(session.allocations[&handle].mappings[0].address, address);
}

#[test]
fn interleaved_opens_are_disambiguated_by_make_resident() {
    let mut session = session();
    let (res_a, handle_a) = shared_by_global_handle(&mut session);
    let (res_b, handle_b) = shared_by_global_handle(&mut session);

    // Open A, open B, then MakeResident(A) -> maps A.
    assert_eq!(open_on(&mut session, DEVICE_A, res_a, 1), vec![handle_a]);
    assert_eq!(open_on(&mut session, DEVICE_A, res_b, 1), vec![handle_b]);
    make_resident_on(&mut session, DEVICE_A, 0, handle_a);
    let (addr_a, status_a) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_1140);
    assert_eq!(status_a, SUCCESS);
    assert_eq!(session.allocations[&handle_a].mappings[0].address, addr_a);
    assert!(session.allocations[&handle_b].mappings.is_empty());

    // Open A, MakeResident(A), open B -> still maps A (resident is not clobbered).
    assert_eq!(open_on(&mut session, DEVICE_A, res_a, 1), vec![handle_a]);
    make_resident_on(&mut session, DEVICE_A, 0, handle_a);
    assert_eq!(open_on(&mut session, DEVICE_A, res_b, 1), vec![handle_b]);
    let (addr_a2, status_a2) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_2240);
    assert_eq!(status_a2, SUCCESS);
    assert_eq!(addr_a2, addr_a);
    assert!(session.allocations[&handle_b].mappings.is_empty());
}

#[test]
fn multi_allocation_open_maps_each_allocation_selected_by_make_resident() {
    let mut session = session();
    let (resource, first, second) = shared_two_by_global_handle(&mut session);
    assert_eq!(open_on(&mut session, DEVICE_A, resource, 2), vec![first, second]);

    make_resident_on(&mut session, DEVICE_A, 0, first);
    let (addr_first, status_first) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_3340);
    assert_eq!(status_first, SUCCESS);
    assert_eq!(session.allocations[&first].mappings[0].address, addr_first);

    make_resident_on(&mut session, DEVICE_A, 0, second);
    let (addr_second, status_second) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_3380);
    assert_eq!(status_second, SUCCESS);
    assert_ne!(addr_second, addr_first);
    assert_eq!(session.allocations[&second].mappings[0].address, addr_second);
}

#[test]
fn opened_surface_is_device_scoped_one_shot_and_cleared_on_cleanup() {
    let mut session = session();
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4540).1, SUCCESS, "nothing opened");

    let (resource, handle) = shared_by_global_handle(&mut session);
    open_on(&mut session, DEVICE_A, resource, 1);
    assert_ne!(map_kernel_opened(&mut session, DEVICE_B, 0x8000_4540).1, SUCCESS, "wrong device");
    assert_eq!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4540).1, SUCCESS);
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4540).1, SUCCESS, "consumed once");

    // Unrelated MakeResident must not pollute pending state.
    let (_, unrelated) = allocate(&mut session, private(0x1000));
    open_on(&mut session, DEVICE_A, resource, 1);
    make_resident_on(&mut session, DEVICE_A, 0, unrelated);
    let (addr, status) = map_kernel_opened(&mut session, DEVICE_A, 0x8000_4580);
    assert_eq!(status, SUCCESS);
    assert_eq!(session.allocations[&handle].mappings[0].address, addr);
    assert!(session.allocations[&unrelated].mappings.is_empty());

    // Normal user-mode map clears the opened surface.
    open_on(&mut session, DEVICE_A, resource, 1);
    assert_eq!(map(&mut session, handle, 0, 0, 0).1, SUCCESS);
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_45c0).1, SUCCESS, "already mapped");

    // DestroyDevice clears pending state.
    open_on(&mut session, DEVICE_A, resource, 1);
    let mut destroy_dev = message(Command::DestroyDevice, 0x20);
    set_u32(&mut destroy_dev, 0x18, DEVICE_A);
    send(&mut session, &destroy_dev);
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4600).1, SUCCESS, "device gone");

    // DestroyProcess clears pending state.
    open_on(&mut session, DEVICE_A, resource, 1);
    send(&mut session, &message(Command::DestroyProcess, HEADER_SIZE));
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4640).1, SUCCESS, "process gone");

    // Destroying the allocation clears pending state.
    let (res2, handle2) = shared_by_global_handle(&mut session);
    open_on(&mut session, DEVICE_A, res2, 1);
    destroy(&mut session, res2, &[handle2]);
    destroy(&mut session, res2, &[handle2]);
    assert_ne!(map_kernel_opened(&mut session, DEVICE_A, 0x8000_4680).1, SUCCESS, "allocation gone");
}
