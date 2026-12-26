// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The checks of each call, and what is charged for its memory.

use super::*;

#[test]
fn object_tree_handles_caps_and_file_closure() {
    let mut o = Objects::new(4, 100, 60);
    assert_eq!(o.add_local(Info::default()), STATUS_INVALID_CLIENT);
    root(&mut o, 1, 7);
    assert_eq!(o.add_local(Info { client: 1, object: 1, ..Default::default() }), STATUS_DUPLICATE_HANDLE);
    for (kind, bytes, parent, object) in [(Memory::Video, 100, 1, 2), (Memory::System, 60, 2, 3)] {
        let charge = Charge::new(kind, bytes);
        assert!(o.claim(charge));
        o.add(charge, bytes, Info { client: 1, parent, object, file: 8, ..Default::default() });
        assert!(!o.claim(Charge::new(kind, 1)));
    }
    assert_eq!(o.add_local(Info { client: 1, parent: 3, object: 4, ..Default::default() }), 0);
    assert!(!o.claim(Charge::default()));
    o.file_closed(8);
    assert_eq!(o.count(), 4);
    o.remove(1, 2);
    assert_eq!((o.count(), o.bytes(Memory::Video), o.bytes(Memory::System)), (1, 0, 0));
    assert_eq!(o.add_local(Info { client: 1, parent: 999, object: 2, ..Default::default() }), 0);
    o.file_closed(7);
    assert_eq!(o.count(), 0)
}

#[test]
fn pinned_ranges_drop_on_free_and_guest_pins_follow_duplicates() {
    let ram = Ram::new(buffer(PAGE * 2), PAGE * 2, spans(), 1).unwrap();
    let list = run_list(0, &[(0, PAGE)]);
    let mut o = Objects::new(8, 0, 0);
    root(&mut o, 1, 7);
    root(&mut o, 2, 8);
    let pin = o.new_pin();
    let none = Charge::default();
    assert!(o.claim(none));
    o.add(
        none,
        0,
        Info {
            client: 1,
            parent: 1,
            object: 10,
            file: 7,
            pin,
            pages: ram.map(&list, 1),
            ..Default::default()
        },
    );
    assert!(ram.map(&list, 1).is_none());
    o.export(pin, 0, 9);
    assert!(o.claim(none));
    o.add(
        none,
        0,
        Info { client: 2, parent: 2, object: 20, file: 8, pin: o.exported(9), ..Default::default() },
    );
    o.file_closed(7);
    assert!(ram.map(&list, 1).is_some());
    o.remove(2, 20);
    assert!(o.held(pin.into()));
    o.file_closed(9);
    assert!(!o.held(pin.into()));
    assert_eq!(o.released, 1);
    assert!(o.held(0) && o.held(u64::MAX));
    let sticky = o.new_pin();
    o.stick(sticky);
    o.file_closed(8);
    assert!(o.held(sticky.into()));
}

#[test]
fn xfer_must_point_at_the_checked_header() {
    let mut d = [0; 64];
    put32(&mut d, 0, ESC_RM_ALLOC);
    put32(&mut d, 4, 48);
    assert!(Call::parse(cmd(ESC_XFER, 16) ^ 256, &d).is_err());
    assert!(Call::parse(cmd(ESC_XFER, 16), &d[..63]).is_err());
    assert!(fields(ESC_XFER, 16, &d, &[]).is_err());
    assert!(fields(ESC_XFER, 16, &d, &[fix(0, 8, 15)]).is_err());
    let f = fields(ESC_XFER, 16, &d, &[fix(0, 8, 16)]).unwrap();
    assert_eq!(f.list.len(), 3);
    put32(&mut d, 0, 0x100 | ESC_RM_ALLOC);
    assert!(fields(ESC_XFER, 16, &d, &[]).is_err());
}
#[test]
fn nested_count_fd_and_unused_fixes_are_checked() {
    let mut d = [0; 72];
    put32(&mut d, 8, 0x20801301);
    put32(&mut d, 24, 16);
    put32(&mut d, 32, 3);
    let f = [fix(0, 16, 32), fix(0, 40, 48)];
    assert!(fields(ESC_RM_CONTROL, 32, &d, &f).is_ok());
    put32(&mut d, 32, u32::MAX);
    assert!(fields(ESC_RM_CONTROL, 32, &d, &f).is_err());
    put32(&mut d, 8, 0x3d05);
    put32(&mut d, 24, 24);
    let fd = fix(1, 48, 3);
    assert!(fields(ESC_RM_CONTROL, 32, &d, &[f[0], fd]).is_ok());
    for wrong in [fix(0, 48, 3), fix(1, 49, 3), f[0]] {
        assert!(fields(ESC_RM_CONTROL, 32, &d, &[f[0], wrong]).is_err());
    }
    put32(&mut d, 12, CLASS_OS_DESCRIPTOR);
    assert!(fields(ESC_RM_ALLOC_MEMORY, 56, &d, &[fix(2, 24, 56), fd]).is_ok());
    assert!(fields(ESC_RM_ALLOC_MEMORY, 56, &d, &[fix(0, 24, 56), fd]).is_err());
}
#[test]
fn branch_class_sizes_events_and_heap_descriptor_refusal() {
    assert_eq!((CLASS_SIZES_615.len(), EMBEDDED.len(), UVM_CALLS.len(), FD_CONTROLS.len()), (170, 47, 65, 3));
    let mut d = [0; 184];
    put32(&mut d, 12, 0x9067);
    let f = [fix(0, 16, 32)];
    let c = Call::parse(cmd(ESC_RM_ALLOC, 32), &d).unwrap();
    assert!(c.fields(&d[..44], &f, Branch::V615).is_ok());
    assert!(c.fields(&d[..44], &f, Branch::V620).is_err());
    assert_eq!((Branch::V620.class_size(0x77cc), Branch::V620.class_size(0xa06c)), (8, 32));
    put32(&mut d, 12, CLASS_OS_EVENT);
    assert_eq!(c.fields(&d, &f, Branch::V615).unwrap_err(), -libc::EPERM);
    put32(&mut d, 40, CLASS_OS_EVENT);
    assert_eq!(c.fields(&d, &f, Branch::V615).unwrap().list[1].kind, NVFWD_FIX_FD);
    for function in [2, 3, 4, 5] {
        put32(&mut d, RM_VID_HEAP_FUNCTION, function);
        assert!(fields(ESC_RM_VID_HEAP_CONTROL, 184, &d, &[]).is_ok());
    }
    for function in [0, 1, 6, 14, 19, 27, u32::MAX] {
        put32(&mut d, RM_VID_HEAP_FUNCTION, function);
        assert_eq!(fields(ESC_RM_VID_HEAP_CONTROL, 184, &d, &[]).unwrap_err(), -libc::EPERM);
    }
}
#[test]
fn private_controls_are_rebuilt_from_known_questions() {
    for &(key, len) in PINNED_CONTROLS {
        assert!(rmargs::control_size_ok(key, len) && !rmargs::control_size_ok(key, len + 1));
    }
    let mut block = [0xa5; 532];
    assert!(!rmargs::own_request(0x2080a026, Some(&mut block)));
    for (off, value) in [(0, 0x400), (16, 2), (20, 1), (36, 16)] {
        put32(&mut block, off, value)
    }
    assert!(rmargs::own_request(0x2080a026, Some(&mut block)));
    assert_eq!(u32_at(&block, 0), 0x400);
    assert_eq!(&block[40..], &[0; 492]);
    assert!(rmargs::own_request(0x20809001, Some(&mut block[..8])));
    assert_eq!(block[..8], [0; 8]);
}
#[test]
fn uvm_layouts_and_client_ownership() {
    for &(nr, size, offset) in UVM_CALLS {
        let f = rmargs::uvm_fields(nr, size, &[]).unwrap();
        assert_eq!(f.list.first().map_or(-1, |f| f.at as i32), offset);
        if size != 0 {
            assert!(rmargs::uvm_fields(nr, size - 1, &[]).is_err())
        }
    }
    assert!(rmargs::uvm_fields(0xabcdef, 100, &[]).is_err());
    let mut o = Objects::new(3, 0, 0);
    root(&mut o, 3, 7);
    let mut d = [0; 96];
    put32(&mut d, 0, 3);
    put32(&mut d, 12, CLASS_DEVICE);
    put32(&mut d, 36, 9);
    let c = Call::parse(cmd(ESC_RM_ALLOC, 32), &d).unwrap();
    let f = c.fields(&d, &[fix(0, 16, 32)], Branch::V615).unwrap();
    assert!(!clients::known(&o, c, &f, &d));
    root(&mut o, 9, 8);
    assert!(clients::known(&o, c, &f, &d));
    put32(&mut d, 20, 10);
    assert!(!clients::uvm_known(&o, 25, &d));
    assert!(rmargs::uvm_fields(25, 32, &[fix(1, 16, 1)]).is_ok());
    assert!(rmargs::uvm_fields(25, 32, &[fix(1, 20, 1)]).is_err());
}
#[test]
fn account_before_refunds_failures_and_after_uses_actual_sizes() {
    let mut o = Objects::new(10, 4096, 4096);
    root(&mut o, 1, 1);
    let mut data = [0; 160];
    put32(&mut data, 0, 1);
    put32(&mut data, 4, 1);
    put32(&mut data, 8, 3);
    put32(&mut data, 12, CLASS_MEMORY_LOCAL);
    let call = Call::parse(cmd(ESC_RM_ALLOC, 32), &data).unwrap();
    let fields = call.fields(&data, &[fix(0, 16, 32)], Branch::V615).unwrap();
    let acc = Account::new(call, &fields, 1);
    assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_INVALID_ARGUMENT);
    put64(&mut data, 96, 3000);
    let claim = acc.before(&mut o, &data).unwrap();
    assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_NO_MEMORY);
    acc.after(&mut o, &data, claim, -1, None);
    assert_eq!(o.bytes(Memory::Video), 0);
    let claim = acc.before(&mut o, &data).unwrap();
    put64(&mut data, 96, 4096);
    acc.after(&mut o, &data, claim, 0, None);
    assert_eq!(o.bytes(Memory::Video), 4096);
    o.file_closed(1);
    assert_eq!(o.count(), 0);
}
#[test]
fn a_handle_for_the_cards_size_takes_none_of_the_guests_video_memory() {
    let mut objects = Objects::new(8, PAGE, 0);
    root(&mut objects, 42, 1);
    let mut data = allocation(CLASS_MEMORY_LOCAL, 17);
    let call = Call::parse(cmd(ESC_RM_ALLOC_MEMORY, RM_MEMORY_BYTES), &data).unwrap();
    let fields = call.fields(&data, &[], Branch::V615).unwrap();
    let acc = Account::new(call, &fields, 1);
    put64(&mut data, RM_MEMORY_LIMIT, u64::MAX);
    assert_eq!(acc.before(&mut objects, &data).unwrap_err(), STATUS_INVALID_ARGUMENT, "some to allocate");
    put64(&mut data, RM_MEMORY_LIMIT, PAGE);
    assert_eq!(acc.before(&mut objects, &data).unwrap_err(), STATUS_NO_MEMORY);
    put64(&mut data, RM_MEMORY_LIMIT, u64::MAX);
    put32(&mut data, 16, 1 << 16); // NVOS02_FLAGS_ALLOC_NONE
    let claim = acc.before(&mut objects, &data).unwrap();
    put32(&mut data, RM_MEMORY_STATUS, STATUS_OK);
    put64(&mut data, RM_MEMORY_LIMIT, (12 << 30) - 1);
    assert!(!acc.after(&mut objects, &data, claim, 0, None).over_limit);
    assert!(objects.has(42, 17));
    assert_eq!((objects.count(), objects.bytes(Memory::Video), objects.bytes(Memory::System)), (2, 0, 0));
}
#[test]
fn driver_growth_past_u64_stays_charged_until_each_free() {
    let mut o = Objects::new(4, u64::MAX, 0);
    let claim = Charge::new(Memory::Video, 1);
    assert!(o.claim(claim));
    assert!(o.claim(claim));
    for object in [2, 3] {
        assert!(o.add(claim, u64::MAX, Info { client: 1, object, ..Default::default() }).over_limit);
    }
    assert_eq!(o.bytes(Memory::Video), 2 * u128::from(u64::MAX));
    assert!(!o.claim(claim));
    o.remove(1, 2);
    assert_eq!(o.bytes(Memory::Video), u128::from(u64::MAX));
    assert!(!o.claim(claim));
    o.remove(1, 3);
    assert!(o.claim(claim));
}
#[test]
fn system_memory_limits_and_vid_heap_flags() {
    let mut o = Objects::new(10, 0, 4096);
    let mut data = [0; 184];
    let fields = Fields { list: vec![], params: None };
    let mut acc = Account::new(Call { at: 0, size: 56, nr: ESC_RM_ALLOC_MEMORY }, &fields, 1);
    put32(&mut data, 12, CLASS_MEMORY_SYSTEM);
    put64(&mut data, 32, u64::MAX);
    assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_INVALID_ARGUMENT);
    put64(&mut data, 32, 4095);
    let claim = acc.before(&mut o, &data).unwrap().unwrap();
    assert_eq!(claim.bytes, 4096);
    o.unclaim(claim);
    acc.call = Call { at: 0, size: 184, nr: ESC_RM_VID_HEAP_CONTROL };
    put32(&mut data, 8, 2);
    put64(&mut data, 88, 1024);
    for location in [0, 2, 3] {
        put32(&mut data, RM_VID_HEAP_ATTR, location << ATTR_LOCATION_SHIFT);
        assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_NO_MEMORY);
    }
    put32(&mut data, RM_VID_HEAP_ATTR, 1 << ATTR_LOCATION_SHIFT);
    assert_eq!(acc.before(&mut o, &data).unwrap().unwrap().kind, Memory::System);
    put32(&mut data, 52, ALLOC_FLAGS_VIRTUAL);
    assert_eq!(acc.before(&mut o, &data).unwrap().unwrap().kind, Memory::None);
}
#[test]
fn heap_any_charges_video_until_a_successful_free() {
    let mut o = Objects::new(2, PAGE, 0);
    root(&mut o, 42, 1);
    let mut data = [0; RM_VID_HEAP_BYTES];
    put32(&mut data, RM_VID_HEAP_ROOT, 42);
    put32(&mut data, RM_VID_HEAP_FUNCTION, VID_HEAP_ALLOC_SIZE);
    put32(&mut data, RM_VID_HEAP_ATTR, 3 << ATTR_LOCATION_SHIFT);
    put64(&mut data, RM_VID_HEAP_SIZE, PAGE);
    let call = Call::parse(cmd(ESC_RM_VID_HEAP_CONTROL, data.len()), &data).unwrap();
    let fields = call.fields(&data, &[], Branch::V615).unwrap();
    let acc = Account::new(call, &fields, 1);
    let claim = acc.before(&mut o, &data).unwrap();
    put32(&mut data, RM_VID_HEAP_MEMORY, 17);
    acc.after(&mut o, &data, claim, 0, None);
    put32(&mut data, RM_VID_HEAP_FUNCTION, 3);
    assert!(acc.before(&mut o, &data).unwrap().is_none());
    put32(&mut data, RM_VID_HEAP_STATUS, STATUS_INVALID_ARGUMENT);
    acc.after(&mut o, &data, None, 0, None);
    assert_eq!(o.bytes(Memory::Video), u128::from(PAGE));
    assert!(o.has(42, 17));
    put32(&mut data, RM_VID_HEAP_STATUS, STATUS_OK);
    acc.after(&mut o, &data, None, 0, None);
    assert_eq!(o.bytes(Memory::Video), 0);
    assert_eq!(o.count(), 1);
}
#[test]
fn import_reserves_before_ioctl_and_commits_with_or_without_a_pin() {
    let mut data = [0; RM_CONTROL_BYTES + 20];
    put32(&mut data, RM_CONTROL_CLIENT, 42);
    put32(&mut data, RM_CONTROL_CMD, 0x3d06);
    put32(&mut data, RM_CONTROL_BYTES + 12, 42);
    let call = Call::parse(cmd(ESC_RM_CONTROL, RM_CONTROL_BYTES), &data).unwrap();
    let fixes = [fix(NVFWD_FIX_PTR, 16, 32), fix(NVFWD_FIX_FD, 32, 7)];
    let mut o = Objects::new(2, 0, 0);
    root(&mut o, 42, 1);
    for (size, f) in [(0, &fixes[..0]), (19, &fixes[..])] {
        put32(&mut data, RM_CONTROL_PARAMS_SIZE, size);
        let fields = call.fields(&data, f, Branch::V615).unwrap();
        let acc = Account::new(call, &fields, 1);
        assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_INVALID_ARGUMENT);
    }
    put32(&mut data, RM_CONTROL_PARAMS_SIZE, 20);
    let fields = call.fields(&data, &fixes, Branch::V615).unwrap();
    let acc = Account::new(call, &fields, 1);
    for (rc, status) in [(-1, STATUS_OK), (0, STATUS_INVALID_ARGUMENT)] {
        let claim = acc.before(&mut o, &data).unwrap();
        assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_INSUFFICIENT_RESOURCES);
        put32(&mut data, RM_CONTROL_STATUS, status);
        acc.after(&mut o, &data, claim, rc, None);
        assert_eq!(o.count(), 1);
    }
    put32(&mut data, RM_CONTROL_STATUS, STATUS_OK);
    for pin in [0, o.new_pin()] {
        o.export(pin, 0, 7);
        let claim = acc.before(&mut o, &data).unwrap();
        put32(&mut data, RM_CONTROL_BYTES + 16, 99);
        acc.note_holds(&mut o, &data, 7);
        assert_eq!(acc.after(&mut o, &data, claim, 0, None).pin, pin);
        assert!(o.has(42, 99));
        assert_eq!(o.pin_of(42, 99), pin);
        assert_eq!(acc.before(&mut o, &data).unwrap_err(), STATUS_INSUFFICIENT_RESOURCES);
        o.remove(42, 99);
        assert_eq!(o.count(), 1);
    }
}
#[test]
fn selected_card_only_and_bar_flags() {
    let mut card = Card::default();
    card.gpu = 77;
    card.instance = 4;
    let mut d = [0; 192];
    put32(&mut d, 12, CLASS_DEVICE);
    let mut c = Call::parse(cmd(ESC_RM_ALLOC, 32), &d).unwrap();
    let f = c.fields(&d, &[fix(0, 16, 32)], Branch::V615).unwrap();
    assert!(card.allows(c, &f, &mut d));
    assert_eq!(u32_at(&d, 32), 4);
    card.fix_answer(c, &f, &mut d);
    assert_eq!(u32_at(&d, 32), 0);
    c.nr = ESC_RM_CONTROL;
    put32(&mut d, 8, 0x201);
    put32(&mut d, 24, 128);
    let f = c.fields(&d, &[fix(0, 16, 32)], Branch::V615).unwrap();
    put32(&mut d, 32, 999);
    put32(&mut d, 36, 77);
    card.fix_answer(c, &f, &mut d);
    assert_eq!((u32_at(&d, 32), u32_at(&d, 36)), (77, u32::MAX));
    put32(&mut d, 8, 0x205);
    put32(&mut d, 32, 999);
    assert!(!card.allows(c, &f, &mut d));
    let bars = Card::parse_bars(&format!("1000 2fff 2200\n{}", "0 0 0\n".repeat(5))).unwrap();
    assert_eq!(bars, [(4096, 12287, true)]);
    assert_eq!(card.caching(0x1234), NVFWD_MAP_UNCACHED);
}

/// Of a control call with the list that comes with the app, which gets as far as a driver that has only
/// errors to give.
fn answered(cmd_nr: u32) -> (Result<i32, i32>, u32) {
    let dir = tempdir().unwrap();
    let config = cfg(dir.path());
    let list = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest/linux/allow.txt");
    fs::copy(list, &config.allow).unwrap();
    let engine = test_engine(config);
    let (stream, _peer) = UnixStream::pair().unwrap();
    let proxy = Proxy::new(stream);
    let file = File::from(buffer(NVFWD_SLOTS_BAR_SIZE));
    let slots = Slots::new(&file).unwrap();
    let mut b = Bounce::new().unwrap();
    let id = engine.fds.open(&engine.cfg, NVFWD_DEV_CTL.into(), false).unwrap() as u32;
    root(&mut engine.fds.objects.lock().unwrap(), 1, id);
    let mut data = [0; 64];
    put32(&mut data, RM_CONTROL_CLIENT, 1);
    put32(&mut data, RM_CONTROL_CMD, cmd_nr);
    put32(&mut data, RM_CONTROL_PARAMS_SIZE, 4);
    let mut r = NvfwdReq { cmd: cmd(ESC_RM_CONTROL, 32), nfix: 1, len: 64, ..request(NVFWD_OP_IOCTL, id) };
    r.fix[0] = fix(NVFWD_FIX_PTR, RM_CONTROL_PARAMS as u32, 32);
    file.write_all_at(&r.encode(), 0).unwrap();
    file.write_all_at(&data, NVFWD_HDR_SIZE as u64).unwrap();
    let lease = slots.enter(0).unwrap();
    let mut r = lease.take(&mut b).ok().unwrap();
    let rc = engine.handle(&proxy, &mut r, &mut b);
    (rc, u32_at(b.data(), RM_CONTROL_STATUS))
}
#[test]
fn a_program_that_waits_for_the_card_is_not_told_that_it_cant() {
    // CUDA asks after a second of waiting, and takes a refusal for the end of the work.
    assert_eq!(answered(0x2080_1702), (Ok(0), STATUS_OK));
    assert_eq!(answered(0x2080_1703), (Ok(0), STATUS_NOT_SUPPORTED), "its neighbour isn't on the list");
}
