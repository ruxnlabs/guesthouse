// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Memory is charged for as long as the driver has it, by whatever way it's still reached.

use super::*;
use accounting::UvmCall;

const CLIENT: u32 = 1;

/// One guest with a page of each kind to have, and a driver that does what it's asked.
struct Guest(Objects);
impl Guest {
    fn new() -> Self {
        let mut o = Objects::new(64, PAGE, PAGE);
        root(&mut o, CLIENT, 1);
        Self(o)
    }
    fn used(&self) -> (u128, u128) {
        (self.0.bytes(Memory::Video), self.0.bytes(Memory::System))
    }
    /// The status, and between the driver's answer and the books what another call does meanwhile.
    fn call_while(
        &mut self,
        nr: u32,
        words: &[(usize, u32)],
        file: u32,
        meanwhile: impl FnOnce(&mut Self),
    ) -> u32 {
        const SIZES: &[(u32, usize)] = &[
            (ESC_RM_ALLOC, 32),
            (ESC_RM_ALLOC_MEMORY, RM_MEMORY_BYTES),
            (ESC_RM_FREE, 16),
            (ESC_RM_DUP_OBJECT, RM_DUP_BYTES),
            (ESC_RM_CONTROL, 32),
        ];
        let mut data = vec![0; 160];
        for &(at, word) in words {
            put32(&mut data, at, word);
        }
        let size = SIZES.iter().find(|row| row.0 == nr).unwrap().1;
        let mut fixes = Vec::new();
        if nr == ESC_RM_CONTROL {
            put32(&mut data, RM_CONTROL_PARAMS_SIZE, 24);
            let fd = if u32_at(&data, RM_CONTROL_CMD) == 0x3d05 { 16 } else { 0 };
            fixes = vec![fix(NVFWD_FIX_PTR, 16, 64), fix(NVFWD_FIX_FD, 64 + fd, file)];
        } else if nr == ESC_RM_ALLOC {
            fixes = vec![fix(NVFWD_FIX_PTR, 16, 32)];
        }
        let call = Call::parse(cmd(nr, size), &data).unwrap();
        let fields = call.fields(&data, &fixes, Branch::V615).unwrap();
        let account = Account::new(call, &fields, 1);
        let claim = match account.before(&mut self.0, &data) {
            Ok(claim) => claim,
            Err(status) => return status,
        };
        meanwhile(self);
        put32(&mut data, call.status().unwrap(), STATUS_OK);
        account.note_holds(&mut self.0, &data, file);
        account.after(&mut self.0, &data, claim, 0, None);
        STATUS_OK
    }
    fn call(&mut self, nr: u32, words: &[(usize, u32)], file: u32) -> u32 {
        self.call_while(nr, words, file, |_| {})
    }
    fn alloc(&mut self, class: u32, object: u32) -> u32 {
        let size = 32 + RM_MEMORY_PARAMS_SIZE;
        self.call(ESC_RM_ALLOC, &[(0, CLIENT), (4, CLIENT), (8, object), (12, class), (size, PAGE as u32)], 1)
    }
    fn free(&mut self, object: u32) {
        self.call(ESC_RM_FREE, &[(0, CLIENT), (4, CLIENT), (8, object)], 1);
    }
    fn dup(&mut self, from: u32, to: u32) {
        let words = [(0, CLIENT), (4, CLIENT), (8, to), (12, CLIENT), (16, from)];
        assert_eq!(self.call(ESC_RM_DUP_OBJECT, &words, 1), STATUS_OK);
    }
    fn export(&mut self, object: u32, file: u32) {
        let words = [(0, CLIENT), (4, CLIENT), (8, 0x3d05), (64 + 12, object)];
        assert_eq!(self.call(ESC_RM_CONTROL, &words, file), STATUS_OK);
    }
    fn import(&mut self, file: u32, object: u32) {
        let words = [(0, CLIENT), (4, CLIENT), (8, 0x3d06), (64 + 12, CLIENT), (64 + 16, object)];
        assert_eq!(self.call(ESC_RM_CONTROL, &words, file), STATUS_OK);
    }
    fn uvm(&mut self, nr: u32, base: u64, object: u32, status: u32) -> Result<(), i32> {
        let mut data = vec![0; 9264];
        put64(&mut data, 0, base);
        if nr != 34 {
            put64(&mut data, 8, PAGE);
        }
        put32(&mut data, 9252, CLIENT);
        put32(&mut data, 9256, object);
        let call = UvmCall::before(&mut self.0, nr, 9, &data)?.unwrap();
        put32(
            &mut data,
            match nr {
                33 => 9260,
                34 => 8,
                68 => 9240,
                _ => 16,
            },
            status,
        );
        call.after(&mut self.0, &data, 0);
        Ok(())
    }
}

#[test]
fn a_duplicate_keeps_the_memory_charged_and_isnt_charged_again() {
    for (class, used) in [(CLASS_MEMORY_LOCAL, (PAGE.into(), 0)), (CLASS_MEMORY_SYSTEM, (0, PAGE.into()))] {
        let mut g = Guest::new();
        assert_eq!(g.alloc(class, 10), STATUS_OK);
        g.dup(10, 11);
        g.free(10);
        g.dup(11, 12);
        g.free(11);
        assert_eq!(g.used(), used);
        assert_eq!(g.alloc(class, 13), STATUS_NO_MEMORY);
        g.free(12);
        assert_eq!(g.used(), (0, 0));
        assert_eq!(g.alloc(class, 13), STATUS_OK);
    }
}

#[test]
fn a_file_with_exported_memory_keeps_it_charged() {
    let mut g = Guest::new();
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    g.export(10, 7);
    g.free(10);
    assert_eq!(g.alloc(CLASS_MEMORY_LOCAL, 11), STATUS_NO_MEMORY);
    g.import(7, 12);
    g.0.file_closed(7);
    assert_eq!(g.used(), (PAGE.into(), 0), "the import has it now");
    g.free(12);
    assert_eq!(g.used(), (0, 0));
    g.import(7, 13);
    g.free(13);
    assert_eq!((g.used(), g.0.count()), ((0, 0), 1), "a file with nothing of the guest's in it");
}

#[test]
fn memory_in_a_range_of_uvms_is_charged_until_the_range_is_freed() {
    let mut g = Guest::new();
    let base = 1 << 33;
    for _ in 0..3 {
        assert_eq!(g.alloc(CLASS_MEMORY_LOCAL, 10), STATUS_OK, "what a program does over and over");
        g.uvm(73, base, 0, STATUS_OK).unwrap();
        g.uvm(33, base, 10, STATUS_OK).unwrap();
        g.uvm(33, base, 10, STATUS_OK).unwrap();
        g.free(10);
        assert_eq!(g.used(), (PAGE.into(), 0));
        g.uvm(34, base, 0, STATUS_NOT_SUPPORTED).unwrap();
        assert_eq!(g.used(), (PAGE.into(), 0), "it wasn't freed");
        g.uvm(34, base, 0, STATUS_OK).unwrap();
        assert_eq!(g.used(), (0, 0));
    }
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    g.uvm(33, base, 10, STATUS_NOT_SUPPORTED).unwrap();
    g.free(10);
    assert_eq!(g.used(), (0, 0), "nothing was mapped");
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    g.uvm(33, base, 10, STATUS_OK).unwrap();
    g.free(10);
    g.uvm(34, u64::MAX, 0, STATUS_OK).unwrap();
    assert_eq!(g.used(), (PAGE.into(), 0), "in no range that was made: until the file closes");
    g.0.file_closed(9);
    assert_eq!(g.used(), (0, 0));
    // The driver takes memory of its own for a pool.
    g.uvm(68, base, 0, STATUS_OK).unwrap();
    assert_eq!((g.used(), g.uvm(68, base * 2, 0, STATUS_OK)), ((0, PAGE.into()), Err(-libc::ENOMEM)));
    g.uvm(34, base, 0, STATUS_OK).unwrap();
    assert_eq!(g.used(), (0, 0));
}

#[test]
fn ranges_of_uvms_are_counted_too() {
    let mut g = Guest::new();
    let made = (0..100).take_while(|i| g.uvm(73, (1 << 33) + i * PAGE, 0, STATUS_OK).is_ok()).count();
    assert_eq!(made, 64);
    g.0.file_closed(9);
    assert!(g.uvm(73, 1 << 33, 0, STATUS_OK).is_ok());
}

#[test]
fn calls_that_overlap_neither_lose_a_charge_nor_drop_anothers() {
    let mut g = Guest::new();
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    let dup = [(0, CLIENT), (4, CLIENT), (8, 11), (12, CLIENT), (16, 10)];
    g.call_while(ESC_RM_DUP_OBJECT, &dup, 1, |g| g.free(10));
    assert_eq!(g.used(), (PAGE.into(), 0), "the source went while it was duplicated");
    let free = [(0, CLIENT), (4, CLIENT), (8, 11)];
    g.call_while(ESC_RM_FREE, &free, 1, |g| {
        g.free(11);
        assert_eq!(g.alloc(CLASS_MEMORY_LOCAL, 11), STATUS_OK);
    });
    assert_eq!(g.used(), (PAGE.into(), 0), "the handle was another object's by then");
    let export = [(0, CLIENT), (4, CLIENT), (8, 0x3d05), (64 + 12, 11)];
    g.call_while(ESC_RM_CONTROL, &export, 7, |g| g.free(11));
    assert_eq!(g.used(), (PAGE.into(), 0));
    g.0.file_closed(7);
    assert_eq!(g.used(), (0, 0));
}

#[test]
fn a_picture_of_the_viewers_is_charged_until_another_takes_its_place() {
    let mut g = Guest::new();
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    g.export(10, 7);
    let memory = g.0.hold_exported(7);
    g.0.show((true, 3), memory);
    g.free(10);
    g.0.file_closed(7);
    assert_eq!(g.used(), (PAGE.into(), 0));
    g.0.show((true, 3), 0);
    assert_eq!(g.used(), (0, 0));
}

#[test]
fn a_new_ring_of_pictures_ends_the_charge_of_all_of_the_last_ones() {
    let mut g = Guest::new();
    g.alloc(CLASS_MEMORY_LOCAL, 10);
    g.export(10, 7);
    g.free(10);
    let objects = Mutex::new(g.0);
    let dir = tempdir().unwrap();
    let config = Config { show: Some(dir.path().join("show")), ..cfg(dir.path()) };
    let show = show::Show::prepare(&config).unwrap().unwrap();
    let engine = test_engine(cfg(dir.path()));
    let id = engine.fds.open(&engine.cfg, NVFWD_DEV_CTL.into(), false).unwrap() as u32;
    let file = engine.fds.hold(id).unwrap();
    let picture = |a0, exported| {
        let mut r =
            NvfwdReq { a0, a1: 16 | 16 << 32, a2: 64, a3: PAGE, ..request(NVFWD_OP_SHOW_BUFFER, exported) };
        assert_eq!(show.handle(&mut r, Some(&file), &objects), Ok(0));
        objects.lock().unwrap().bytes(Memory::Video)
    };
    assert_eq!(picture(1, 7), PAGE.into());
    objects.lock().unwrap().file_closed(7);
    assert_eq!(picture(2, 8), PAGE.into(), "the viewer still has the first");
    assert_eq!(picture(0, 8), 0);
}

#[test]
fn a_range_of_no_length_is_freed_like_any_other() {
    let mut o = Objects::new(8, PAGE, PAGE);
    o.uvm_created(3, 0x1000, 0, Charge::default());
    assert!(o.uvm_take(3, 0x1000).is_some());
    assert!(o.uvm_take(3, u64::MAX).is_none());
}

#[test]
fn pins_of_objects_long_gone_are_only_so_many() {
    let mut o = Objects::new(4, 0, 0);
    let pins: Vec<_> = (0..10)
        .map(|_| {
            let pin = o.new_pin();
            o.hold_file(pin, 5);
            pin
        })
        .collect();
    assert_eq!(pins.iter().filter(|pin| **pin != 0).count(), 4);
    assert!(o.held(0), "the guest keeps the pages of one that has none");
    o.file_closed(5);
    assert_ne!(o.new_pin(), 0);
}

#[test]
fn a_picture_that_cant_be_shown_pins_nothing() {
    let dir = tempdir().unwrap();
    let config = Config { nogpu: false, show: Some(dir.path().join("show")), ..cfg(dir.path()) };
    let show = show::Show::prepare(&config).unwrap().unwrap();
    let engine = test_engine(cfg(dir.path()));
    let id = engine.fds.open(&engine.cfg, NVFWD_DEV_CTL.into(), false).unwrap() as u32;
    let pin = {
        let mut o = engine.fds.objects.lock().unwrap();
        let pin = o.new_pin();
        o.export(pin, 0, id);
        pin
    };
    let mut r = NvfwdReq { a1: 16 | 16 << 32, a2: 64, a3: PAGE, ..request(NVFWD_OP_SHOW_BUFFER, id) };
    let file = engine.fds.hold(id).unwrap();
    assert_eq!(show.handle(&mut r, Some(&file), &engine.fds.objects), Err(-libc::EIO), "no render node");
    drop(file);
    engine.fds.close(id);
    assert!(!engine.fds.objects.lock().unwrap().held(pin.into()));
}
