use super::*;

/// Each of gmmlib's swizzles puts every byte of a tile at its own offset inside the tile, and
/// the tiles follow each other along the pitch, then down.
#[test]
fn each_tile_layout_fills_its_tile_once_and_tiles_follow_along_the_pitch() {
    for tiling in [batch::Tiling::TileX, batch::Tiling::Tile4, batch::Tiling::Tile64] {
        let (width, rows) = (u64::from(tiling.width()), u64::from(tiling.rows()));
        let mut seen = vec![false; (width * rows) as usize];
        for y in 0..rows {
            for x in 0..width {
                let offset = surface_offset(tiling, 4 * width, x, y) as usize;
                assert!(!std::mem::replace(&mut seen[offset], true), "{tiling:?} ({x}, {y}) twice");
            }
        }
        assert!(seen.iter().all(|&hit| hit), "{tiling:?} leaves a byte out");
        let tile = width * rows;
        assert_eq!(surface_offset(tiling, 4 * width, width, 0), tile, "{tiling:?} the next tile across");
        assert_eq!(surface_offset(tiling, 4 * width, 0, rows), 4 * tile, "{tiling:?} the next row of tiles");
    }
    // Inside a tile an OWord of a row is in order, and Tile4's second row follows its first OWord.
    assert_eq!(surface_offset(batch::Tiling::Tile4, 128, 15, 0), 15);
    assert_eq!(surface_offset(batch::Tiling::Tile4, 128, 0, 1), 16);
    assert_eq!(surface_offset(batch::Tiling::Linear, 7680, 8, 3), 3 * 7680 + 8);
}
use crate::xe_query::Engine;

fn buffer() -> NewBuffer {
    NewBuffer { size: 0x1000, placement: 1, flags: 0, vm_id: 0, cpu_caching: abi::CPU_CACHING_WRITE_BACK }
}

fn map(buffer: u32, address: u64) -> BindOp {
    BindOp {
        op: abi::BIND_MAP,
        buffer,
        offset_or_host_address: 0,
        length: 0x1000,
        address,
        pat_index: pat::SHARED_WITH_CPU,
    }
}

/// A VM with a batch buffer at 0x10000 and a data buffer at 0x20000, and a queue in it.
fn rig() -> (FakeXe, u32, u32, CpuMap, CpuMap) {
    let mut xe = FakeXe::default();
    let vm = xe.create_vm(0).unwrap();
    let (batch, data) = (xe.create_buffer(&buffer()).unwrap(), xe.create_buffer(&buffer()).unwrap());
    xe.bind(vm, &map(batch, 0x1_0000), None).unwrap();
    xe.bind(vm, &map(data, 0x2_0000), None).unwrap();
    let engine = EngineInstance { class: 0, instance: 0, gt: 0 };
    let queue = xe.create_queue(vm, engine, Keying::BindingIndex).unwrap();
    let (batch_map, data_map) = (xe.map_buffer(batch, 0x1000).unwrap(), xe.map_buffer(data, 0x1000).unwrap());
    (xe, vm, queue, batch_map, data_map)
}

fn qword_at(map: &CpuMap, offset: u64) -> u64 {
    let mut bytes = [0; 8];
    assert!(map.read(offset, &mut bytes));
    u64::from_le_bytes(bytes)
}

#[test]
fn a_vm_lists_the_faults_of_its_runs_only_if_the_card_can_say_and_a_hang_adds_none() {
    let (mut xe, vm, queue, mut batch_map, _data) = rig();
    assert!(xe.vm_faults(99).is_err(), "no such VM");
    xe.set_names_faults(true);
    // A store to an address nothing is bound at.
    let store = batch::store_qword(0x9_0000_0123, 1);
    let words: Vec<u8> = store.iter().chain(&[batch::BATCH_END]).flat_map(|w| w.to_le_bytes()).collect();
    assert!(batch_map.write(0, &words));
    assert_eq!(xe.vm_faults(vm).unwrap(), [], "nothing has run");
    xe.exec(queue, 0x1_0000, &[]).unwrap();
    let listed = xe.vm_faults(vm).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].address, listed[0].precision), (0x9_0000_0000, 4096), "to the page");
    assert_eq!(listed[0].kind, abi::FAULT_TYPE_NOT_PRESENT);
    assert_eq!(xe.calls_named("vm_faults").len(), 3);
    // A run xe gave up on as a hang is a ban and adds nothing to the list.
    let (mut hung, vm, queue, mut batch_map, _data) = rig();
    hung.set_names_faults(true);
    assert!(batch_map.write(0, &words));
    hung.hold_runs();
    hung.exec(queue, 0x1_0000, &[]).unwrap();
    hung.lose_held_runs();
    assert!(hung.queue_banned(queue).unwrap());
    assert_eq!(hung.vm_faults(vm).unwrap(), []);
    // A card that can't say lists nothing for a fault either.
    let (mut mute, vm, queue, mut batch_map, _data) = rig();
    assert!(batch_map.write(0, &words));
    mute.exec(queue, 0x1_0000, &[]).unwrap();
    assert_eq!(mute.faults(), [0x9_0000_0123]);
    assert_eq!(mute.vm_faults(vm).unwrap(), []);
}

#[test]
fn only_a_render_queue_is_keyed_by_binding_table_and_its_context_reads_so() {
    let (mut xe, vm, plain, mut batch_map, data_map) = rig();
    let engine = |class| EngineInstance { class, instance: 0, gt: 0 };
    let keyed = xe.create_queue(vm, engine(Engine::RENDER), Keying::BindingTableAndIndex).unwrap();
    for class in [Engine::COPY, Engine::COMPUTE, Engine::VIDEO_DECODE, Engine::VIDEO_ENHANCE] {
        let refused = xe.create_queue(vm, engine(class), Keying::BindingTableAndIndex).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EOPNOTSUPP), "{class}");
    }
    xe.reach_registers(&[COMMON_SLICE_CHICKEN3]);
    let read = batch::store_register(COMMON_SLICE_CHICKEN3, 0x2_0000);
    let words: Vec<u8> = read.iter().chain(&[batch::BATCH_END]).flat_map(|w| w.to_le_bytes()).collect();
    assert!(batch_map.write(0, &words));
    for (queue, bit) in [(keyed, STATE_CACHE_PERF_FIX_OFF), (plain, 0), (keyed, STATE_CACHE_PERF_FIX_OFF)] {
        xe.exec(queue, 0x1_0000, &[]).unwrap();
        assert_eq!(qword_at(&data_map, 0) as u32 & STATE_CACHE_PERF_FIX_OFF, bit, "queue {queue}");
    }
    assert!(xe.calls().contains(&Call::CreateQueue {
        vm,
        engine: engine(Engine::RENDER),
        keying: Keying::BindingTableAndIndex
    }));
}

#[test]
fn a_kernel_without_the_keying_or_one_that_refuses_it_still_makes_plain_queues() {
    let (mut xe, vm, _queue, _batch, _data) = rig();
    let render = EngineInstance { class: Engine::RENDER, instance: 0, gt: 0 };
    xe.without_keying();
    let refused = xe.create_queue(vm, render, Keying::BindingTableAndIndex).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EINVAL), "a property it doesn't know");
    xe.refuse_keying(libc::ENOMEM);
    let refused = xe.create_queue(vm, render, Keying::BindingTableAndIndex).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::ENOMEM));
    assert!(xe.create_queue(vm, render, Keying::BindingIndex).is_ok());
}

#[test]
fn a_map_an_export_and_a_binding_reach_the_same_bytes_and_outlive_the_buffer() {
    let (mut xe, vm, _queue, mut batch_map, data_map) = rig();
    assert!(batch_map.write(8, &0x1234_5678_u64.to_le_bytes()));
    let exported = std::fs::File::from(xe.export_buffer(2).unwrap());
    let mut read = [0; 8];
    std::os::unix::fs::FileExt::read_exact_at(&exported, &mut read, 8).unwrap();
    assert_eq!(u64::from_le_bytes(read), 0x1234_5678, "the export is the buffer's own memfd");
    let state = xe.state();
    assert_eq!(State::read_qword(&state.vms[&vm], 0x1_0008), Ok(0x1234_5678));
    drop(state);
    xe.close_buffer(2).unwrap();
    assert_eq!(qword_at(&batch_map, 8), 0x1234_5678, "a map keeps the bytes of a closed buffer");
    assert_eq!(qword_at(&data_map, 0), 0);
}

#[test]
fn the_lab_card_ends_a_batch_unrun_writes_the_fence_and_records_nothing() {
    let (xe, vm, queue, mut batch_map, data_map) = rig();
    xe.state().lab = Some(Lab::default());
    xe.stop_running();
    // A store that would change the data if it ran, and the fence beside it.
    let store = batch::store_qword(0x2_0010, 7);
    let words: Vec<u8> = store.iter().chain(&[batch::BATCH_END]).flat_map(|w| w.to_le_bytes()).collect();
    assert!(batch_map.write(0, &words));
    let calls = xe.calls().len();
    let mut runner = xe.clone();
    runner.exec(queue, 0x1_0000, &[Sync::UserFence { address: 0x2_0000, value: 5 }]).unwrap();
    assert_eq!(qword_at(&data_map, 0), 5, "the user fence is written");
    assert_eq!(qword_at(&data_map, 0x10), 0, "the batch did not run");
    assert_eq!(xe.calls().len(), calls, "the lab card records no calls");
    assert_eq!(xe.unbound(), (0, 0));
    runner.exec(queue, 0x9_0000, &[Sync::UserFence { address: 0x9_0000, value: 6 }]).unwrap();
    assert_eq!(xe.unbound(), (1, 1), "both would fault on a card and are counted");
    assert!(!runner.queue_banned(queue).unwrap(), "and the queue goes on");
    let _ = vm;
}

#[test]
fn the_lab_card_leaves_a_ring_parked() {
    let mut xe = FakeXe::lab();
    xe.stop_running();
    let vm = xe.create_vm(abi::VM_LONG_RUNNING).unwrap();
    let ring = xe.create_buffer(&buffer()).unwrap();
    xe.bind(vm, &map(ring, 0x1_0000), None).unwrap();
    let queue =
        xe.create_queue(vm, EngineInstance { class: 0, instance: 0, gt: 0 }, Keying::BindingIndex).unwrap();
    xe.exec(queue, 0x1_0000, &[]).unwrap();
    assert!(!xe.queue_banned(queue).unwrap());
    assert_eq!(xe.unbound(), (0, 0));
    xe.exec(queue, 0x9_0000, &[]).unwrap();
    assert_eq!(xe.unbound(), (1, 0), "a ring at an unbound address is counted too");
}

#[test]
fn a_batch_of_stores_runs_and_the_fence_is_written_after_it() {
    let (mut xe, _, queue, mut batch_map, data_map) = rig();
    let mut dwords = batch::store_qword(0x2_0010, 0xAABB).to_vec();
    dwords.push(batch::BATCH_END);
    batch_map.write(0, &batch::bytes(&dwords));
    let done = xe.create_syncobj().unwrap();
    let syncs = [Sync::UserFence { address: 0x2_0100, value: 7 }, Sync::Signal { timeline: done, point: 1 }];
    xe.exec(queue, 0x1_0000, &syncs).unwrap();
    assert_eq!((qword_at(&data_map, 0x10), qword_at(&data_map, 0x100)), (0xAABB, 7));
    assert!(xe.point_reached(done, 1, Duration::ZERO).unwrap());
    assert!(!xe.queue_banned(queue).unwrap());
}

#[test]
fn a_store_to_an_unbound_address_bans_the_queue_and_leaves_the_fence() {
    let (mut xe, _, queue, mut batch_map, data_map) = rig();
    let mut dwords = batch::store_qword(0x9_0000, 1).to_vec();
    dwords.push(batch::BATCH_END);
    batch_map.write(0, &batch::bytes(&dwords));
    let done = xe.create_syncobj().unwrap();
    let syncs = [Sync::UserFence { address: 0x2_0100, value: 7 }, Sync::Signal { timeline: done, point: 1 }];
    xe.exec(queue, 0x1_0000, &syncs).unwrap();
    assert_eq!(qword_at(&data_map, 0x100), 0, "the fence was never written");
    assert!(xe.point_reached(done, 1, Duration::ZERO).unwrap(), "the run still ended");
    assert!(xe.queue_banned(queue).unwrap());
    assert_eq!(xe.faults(), [0x9_0000]);
    let refused = xe.exec(queue, 0x1_0000, &syncs[1..]).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::ECANCELED));
}

#[test]
fn a_batch_that_jumps_to_itself_is_a_hang() {
    let (mut xe, _, queue, mut batch_map, _) = rig();
    batch_map.write(0, &batch::bytes(&batch::batch_start(0x1_0000)));
    let done = xe.create_syncobj().unwrap();
    xe.exec(queue, 0x1_0000, &[Sync::Signal { timeline: done, point: 1 }]).unwrap();
    assert!(xe.queue_banned(queue).unwrap());
    assert!(xe.faults().is_empty());
}

#[test]
fn the_kernels_rules_for_syncs_are_kept() {
    let (mut xe, _, queue, mut batch_map, _) = rig();
    batch_map.write(0, &batch::bytes(&[batch::BATCH_END]));
    let done = xe.create_syncobj().unwrap();
    let signal = Sync::Signal { timeline: done, point: 1 };
    let invalid = |result: io::Result<()>| result.unwrap_err().raw_os_error() == Some(libc::EINVAL);
    let fence = |address| Sync::UserFence { address, value: 1 };
    assert!(invalid(xe.exec(queue, 0x1_0000, &[fence(0x2_0004), signal])), "not 8-byte aligned");
    assert!(invalid(xe.exec(queue, 0x1_0000, &[fence(0x2_0000), fence(0x2_0008), signal])), "two");
    let binds = xe.create_syncobj().unwrap();
    let after = Sync::After { timeline: binds, point: 1 };
    assert!(invalid(xe.exec(queue, 0x1_0000, &[after, signal])), "nothing attached to wait for");
    assert!(xe.exec(queue, 0x1_0000, &[signal]).is_ok());
}

/// xe binds a write-back buffer or host pages only with a page-table entry coherent with the
/// CPU, and a write-combined buffer with any.
#[test]
fn a_write_back_buffer_or_host_pages_need_a_coherent_entry() {
    let mut xe = FakeXe::default();
    let vm = xe.create_vm(0).unwrap();
    let invalid = |result: io::Result<()>| result.unwrap_err().raw_os_error() == Some(libc::EINVAL);
    let write_back = xe.create_buffer(&buffer()).unwrap();
    let card = BindOp { pat_index: pat::CARD, ..map(write_back, 0x1_0000) };
    assert!(invalid(xe.bind(vm, &card, None)), "no coherency on a write-back buffer");
    xe.bind(vm, &map(write_back, 0x1_0000), None).unwrap();
    let combined = NewBuffer { cpu_caching: abi::CPU_CACHING_WRITE_COMBINED, ..buffer() };
    let combined = xe.create_buffer(&combined).unwrap();
    xe.bind(vm, &BindOp { pat_index: pat::CARD, ..map(combined, 0x2_0000) }, None).unwrap();
    let pages = Box::new([0u8; 0x1000]);
    let host = BindOp {
        op: abi::BIND_MAP_USERPTR,
        buffer: 0,
        offset_or_host_address: pages.as_ptr() as u64,
        pat_index: pat::CARD,
        ..map(0, 0x3_0000)
    };
    assert!(invalid(xe.bind(vm, &host, None)), "no coherency on host pages");
    xe.bind(vm, &BindOp { pat_index: pat::SHARED_WITH_CPU, ..host }, None).unwrap();
}

#[test]
fn a_long_running_vm_takes_no_signals_and_lets_a_parked_batch_be() {
    let mut xe = FakeXe::default();
    let vm = xe.create_vm(abi::VM_LONG_RUNNING).unwrap();
    let handle = xe.create_buffer(&buffer()).unwrap();
    let timeline = xe.create_syncobj().unwrap();
    let signal = Sync::Signal { timeline, point: 1 };
    let unsupported = |result: io::Result<()>| result.unwrap_err().raw_os_error() == Some(libc::EOPNOTSUPP);
    assert!(unsupported(xe.bind(vm, &map(handle, 0x1_0000), Some(signal))));
    let bound = Box::new(0u64);
    let fence = Sync::UserFence { address: std::ptr::from_ref(&*bound) as u64, value: 3 };
    xe.bind(vm, &map(handle, 0x1_0000), Some(fence)).unwrap();
    // SAFETY: the box is alive, and the stand-in wrote through the same address.
    assert_eq!(
        unsafe { std::ptr::from_ref(&*bound).read_volatile() },
        3,
        "written once the bind is in place"
    );
    let queue =
        xe.create_queue(vm, EngineInstance { class: 4, instance: 0, gt: 0 }, Keying::BindingIndex).unwrap();
    let mut batch_map = xe.map_buffer(handle, 0x1000).unwrap();
    batch_map.write(0, &batch::bytes(&[batch::SEMAPHORE_WAIT_HEADER, 1, 0x1_0800, 0, 0]));
    assert!(unsupported(xe.exec(queue, 0x1_0000, &[signal])));
    xe.exec(queue, 0x1_0000, &[]).unwrap();
    assert!(!xe.queue_banned(queue).unwrap(), "a ring may park for as long as it likes here");
    assert_eq!(xe.vm_flags(vm), Some(abi::VM_LONG_RUNNING));
    xe.ban(queue);
    assert!(xe.queue_banned(queue).unwrap());
}

#[test]
fn held_runs_do_nothing_until_they_are_let_through_or_lost() {
    let (mut xe, _, queue, mut batch_map, data_map) = rig();
    batch_map.write(0, &batch::bytes(&[batch::BATCH_END]));
    let done = xe.create_syncobj().unwrap();
    let syncs =
        |point| [Sync::UserFence { address: 0x2_0000, value: point }, Sync::Signal { timeline: done, point }];
    xe.hold_runs();
    xe.exec(queue, 0x1_0000, &syncs(1)).unwrap();
    assert!(!xe.point_reached(done, 1, Duration::ZERO).unwrap());
    xe.release_runs();
    assert!(xe.point_reached(done, 1, Duration::ZERO).unwrap());
    assert_eq!(qword_at(&data_map, 0), 1);
    xe.hold_runs();
    xe.exec(queue, 0x1_0000, &syncs(2)).unwrap();
    xe.lose_held_runs();
    assert!(xe.point_reached(done, 2, Duration::ZERO).unwrap());
    assert_eq!(qword_at(&data_map, 0), 1, "a lost run writes no fence");
    assert!(xe.queue_banned(queue).unwrap());
}

#[test]
fn an_unbind_takes_only_its_own_range() {
    let mut xe = FakeXe::default();
    let vm = xe.create_vm(0).unwrap();
    let big = NewBuffer { size: 0x3000, ..buffer() };
    let handle = xe.create_buffer(&big).unwrap();
    xe.bind(vm, &BindOp { length: 0x3000, ..map(handle, 0x1_0000) }, None).unwrap();
    let unbind = BindOp { op: abi::BIND_UNMAP, buffer: 0, ..map(0, 0x1_1000) };
    xe.bind(vm, &unbind, None).unwrap();
    assert!(xe.is_bound(vm, 0x1_0000) && !xe.is_bound(vm, 0x1_1000) && xe.is_bound(vm, 0x1_2000));
}

#[test]
fn any_call_can_be_failed_and_everything_made_is_counted() {
    let mut xe = FakeXe::default();
    xe.fail_call(1, libc::ENOMEM);
    let vm = xe.create_vm(0).unwrap();
    assert_eq!(xe.create_buffer(&buffer()).unwrap_err().raw_os_error(), Some(libc::ENOMEM));
    let handle = xe.create_buffer(&buffer()).unwrap();
    assert_eq!(xe.live(), 2);
    xe.fail("close_buffer", libc::EBUSY);
    assert!(xe.close_buffer(handle).is_err());
    xe.heal();
    xe.close_buffer(handle).unwrap();
    xe.destroy_vm(vm).unwrap();
    assert_eq!(xe.live(), 0);
    assert_eq!(xe.calls_named("create_buffer").len(), 2);
}

#[test]
fn a_vm_private_buffer_binds_only_to_its_vm_cannot_export_and_maps_for_cpu() {
    let mut xe = FakeXe::default();
    let missing = NewBuffer { vm_id: 99, ..buffer() };
    assert_eq!(xe.create_buffer(&missing).unwrap_err().raw_os_error(), Some(libc::ENOENT));
    let owner = xe.create_vm(0).unwrap();
    let other = xe.create_vm(0).unwrap();
    let private = xe.create_buffer(&NewBuffer { vm_id: owner, ..buffer() }).unwrap();
    xe.bind(owner, &map(private, 0x1_0000), None).unwrap();
    assert_eq!(xe.bind(other, &map(private, 0x2_0000), None).unwrap_err().raw_os_error(), Some(libc::EINVAL));
    assert_eq!(xe.export_buffer(private).unwrap_err().raw_os_error(), Some(libc::EINVAL));
    let mut view = xe.map_buffer(private, 0x1000).unwrap();
    assert!(view.write(0, &[0x11, 0x22, 0x33, 0x44]));
    let mut read = [0u8; 4];
    assert!(view.read(0, &mut read));
    assert_eq!(read, [0x11, 0x22, 0x33, 0x44]);
    drop(view);
    xe.close_buffer(private).unwrap();
    xe.destroy_vm(owner).unwrap();
    xe.destroy_vm(other).unwrap();
    assert_eq!(xe.live(), 0);
}
