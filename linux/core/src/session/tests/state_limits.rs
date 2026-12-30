//! How much of the session's state a guest, and one process in it, may hold.

use super::*;
use crate::session::limits::{
    MOST_ALLOCATIONS, MOST_CONTEXTS, MOST_DEVICES, MOST_PROCESSES, MOST_RESOURCES, MOST_SHARED_OBJECTS,
    MOST_SPACES, PROCESS_FENCE_SHARE,
};

fn from_process(mut request: Vec<u8>, process: u32) -> Vec<u8> {
    set_u32(&mut request, 8, process);
    request
}

#[test]
fn address_spaces_stop_at_a_limit() {
    let mut session = session();
    for process in 1..=MOST_SPACES as u32 + 8 {
        let free = from_process(message(Command::FreeGpuAddresses, 0x30), process);
        let mut out = Vec::new();
        let _ = session.handle_message(&free, Some(ReplyTicket::default()), &mut out);
    }
    assert_eq!(session.spaces.len(), MOST_SPACES);
}

#[test]
fn processes_stop_at_a_limit_and_an_end_makes_room() {
    let mut session = session();
    let mut last = 0;
    for _ in 0..MOST_PROCESSES + 8 {
        let mut out = Vec::new();
        let request = message(Command::CreateProcess, 0x233);
        let _ = session.handle_message(&request, Some(ReplyTicket::default()), &mut out);
        if session.guest_pids.len() < MOST_PROCESSES {
            last = u32_at(&out, 0).unwrap();
        }
    }
    assert_eq!(session.guest_pids.len(), MOST_PROCESSES);
    send(&mut session, &from_process(message(Command::DestroyProcess, HEADER_SIZE), last));
    send(&mut session, &message(Command::CreateProcess, 0x233));
    assert_eq!(session.guest_pids.len(), MOST_PROCESSES);
}

#[test]
fn contexts_stop_at_a_limit() {
    let mut session = session();
    for _ in 0..MOST_CONTEXTS {
        assert_ne!(create_context(&mut session, 0), 0);
    }
    assert_eq!(create_context(&mut session, 0), 0);
}

#[test]
fn one_process_holds_at_most_its_share_of_fence_pages() {
    const GREEDY: u32 = 0x40;
    let mut session = session();
    let mut fence = message(Command::CreateSyncObject, 0x30);
    set_u32(&mut fence, 0x20, 5);
    let fence = from_process(fence, GREEDY);
    for _ in 0..PROCESS_FENCE_SHARE {
        send(&mut session, &fence);
    }
    assert_eq!(session.sync_objects.handles(), PROCESS_FENCE_SHARE);
    let mut out = Vec::new();
    let _ = session.handle_message(&fence, Some(ReplyTicket::default()), &mut out);
    assert_eq!(session.sync_objects.handles(), PROCESS_FENCE_SHARE, "no more for that process");
    create_fence(&mut session, 0);
    assert_eq!(session.sync_objects.handles(), PROCESS_FENCE_SHARE + 1, "another process still gets one");
}

#[test]
fn one_process_reserves_at_most_its_share_of_addresses() {
    let mut session = session();
    let reserve = |session: &mut TestSession, process: u32, size: u64| {
        let mut request = from_process(message(Command::ReserveGpuAddresses, 0x40), process);
        set_u64(&mut request, 0x38, size);
        u64_at(&send(session, &request), 0).unwrap()
    };
    let share = session.process_address_share();
    assert_eq!(share, session.gpu_addresses.guest_reach() / 4 * 3, "from what the backend gives the guest");
    assert!(share > 512 << 30, "a driver's great range still fits");
    assert_eq!(reserve(&mut session, 1, share + (64 << 10)), 0);
    assert_ne!(reserve(&mut session, 1, 512 << 30), 0);
    assert_eq!(reserve(&mut session, 1, share - (512 << 30) + (64 << 10)), 0, "past its share");
    assert_ne!(reserve(&mut session, 2, 1 << 30), 0, "another process still gets some");
}

#[test]
fn allocations_stop_at_a_limit_and_a_destroy_makes_room() {
    const AT_ONCE: usize = 1 << 10;
    let mut session = session();
    let many = create_message(0, &vec![private(0x1000); AT_ONCE]);
    let mut resource = 0;
    for _ in 0..MOST_ALLOCATIONS / AT_ONCE {
        let reply = send(&mut session, &many);
        assert_eq!(status_of(&reply), SUCCESS);
        resource = u32_at(&reply, 4).unwrap();
    }
    let one = create_message(0, &[private(0x1000)]);
    assert_eq!(status_of(&send(&mut session, &one)), Status::NO_MEMORY.0);
    assert_eq!(session.allocations.len(), MOST_ALLOCATIONS);
    destroy(&mut session, resource, &[]);
    assert_eq!(status_of(&send(&mut session, &one)), SUCCESS);
}

#[test]
fn resources_stop_at_a_limit_and_a_restart_makes_room() {
    let mut session = session();
    let empty = create_message(0, &[]);
    for _ in 0..MOST_RESOURCES {
        assert_eq!(status_of(&send(&mut session, &empty)), SUCCESS);
    }
    assert_eq!(status_of(&send(&mut session, &empty)), Status::NO_MEMORY.0);
    assert_eq!(session.resources.len(), MOST_RESOURCES);
    session.guest_reset();
    assert_eq!(status_of(&send(&mut session, &empty)), SUCCESS);
}

#[test]
fn devices_stop_at_a_limit_and_a_destroy_makes_room() {
    let mut session = session();
    let create = message(Command::CreateDevice, HEADER_SIZE);
    let device = |session: &mut TestSession| u32_at(&send(session, &create), 0).unwrap();
    let first = device(&mut session);
    for _ in 1..MOST_DEVICES {
        assert_ne!(device(&mut session), 0);
    }
    assert_eq!(device(&mut session), 0);
    let mut gone = message(Command::DestroyDevice, 0x20);
    set_u32(&mut gone, 0x18, first);
    send(&mut session, &gone);
    assert_ne!(device(&mut session), 0);
}

#[test]
fn shared_objects_stop_at_a_limit_and_a_restart_makes_room() {
    let mut session = session();
    let mut create = message(Command::CreateSharedObject, 0x20);
    set_u32(&mut create, 0x18, 0x1234);
    let share = |session: &mut TestSession| u32_at(&send(session, &create), 0).unwrap();
    for _ in 0..MOST_SHARED_OBJECTS {
        assert_ne!(share(&mut session), 0);
    }
    assert_eq!(share(&mut session), 0);
    session.guest_reset();
    assert_ne!(share(&mut session), 0);
}

/// The guest gives whole pages, and each waits here for its number.
#[test]
fn guest_memory_yet_to_be_listed_counts_by_whole_pages() {
    const PAGES: usize = 4;
    let mut limits = MemoryLimits::new(StandIn::new().facts(), None, 16 << 30);
    limits.system_budget = PAGES as u64 * 4096;
    let mut session = session_of(limits);
    let mut small = b"GPVS".to_vec();
    small.resize(32, 0);
    set_u32(&mut small, 8, 1);
    set_u32(&mut small, 12, 1);
    set_u32(&mut small, 20, 1);
    let one = create_message(0x20020, &[small.clone()]);
    assert_eq!(status_of(&send(&mut session, &one)), SUCCESS);
    assert_eq!(session.allocations.values().next().unwrap().size, 1, "the guest still hears its size");
    let rest = create_message(0x20020, &vec![small.clone(); PAGES - 1]);
    assert_eq!(status_of(&send(&mut session, &rest)), SUCCESS);
    assert_eq!(status_of(&send(&mut session, &one)), Status::NO_MEMORY.0);
}

#[test]
fn the_most_the_guest_had_is_kept_after_it_has_gone() {
    let mut session = session();
    let (resource, allocation) = allocate(&mut session, private(0x1000));
    destroy(&mut session, resource, &[allocation]);
    assert!(session.allocations.is_empty());
    session.say_most_held();
    let said = session.most_said;
    assert_ne!(said, Default::default());
    allocate(&mut session, private(0x1000));
    session.say_most_held();
    assert_eq!(session.most_said, said, "no more than before, so the log says nothing new");
}
