// SPDX-License-Identifier: GPL-2.0-or-later
//! The guard's early framebuffer: the block the firmware's display driver shows a picture from
//! before a guest has a driver of its own.

use super::*;

#[test]
fn a_driver_s_early_framebuffer_is_passed() {
    let mut play = Play::new();
    let early = play.profile.registers.early.clone();
    let bytes = 1280 * 800 * 4;
    assert_eq!(play.early(early.on, 1), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode_index, 3), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.page, page(EARLY_BLOCK)), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, bytes), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.depth, 32), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode, 800 << 16 | 1280), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.on, 0), Ok(Pass::AsItIs));
}

#[test]
fn an_early_framebuffer_has_to_be_on_and_lie_in_guest_memory() {
    let mut play = Play::new();
    let early = play.profile.registers.early.clone();
    // Off, the bank keeps nothing, so nothing is passed to it.
    assert_eq!(play.early(early.page, page(EARLY_BLOCK)), Err(Why::EarlyIsOff));
    assert_eq!(play.early(early.mode, 480 << 16 | 640), Err(Why::EarlyIsOff));
    assert_eq!(play.early(early.on, 2), Err(Why::UnknownRegister));
    assert_eq!(play.early(early.on, 1), Ok(Pass::AsItIs));

    assert_eq!(play.early(early.page, page(OUTSIDE)), Err(Why::EarlyBlock));
    assert_eq!(play.early(early.page, 0), Err(Why::EarlyBlock));
    assert_eq!(play.early(early.bytes, 0), Err(Why::EarlyBlock));
    assert_eq!(play.early(early.bytes, 0x4100), Err(Why::EarlyBlock));
    // A block that starts in the guest's memory and ends past it, said in either order.
    let last_page = page(OUTSIDE) - 1;
    assert_eq!(play.early(early.page, last_page), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, 0x8000), Err(Why::EarlyBlock));
    assert_eq!(play.early(early.bytes, 0x4000), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.page, page(EARLY_BLOCK)), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, 0x40_0000), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.page, last_page), Err(Why::EarlyBlock));
}

#[test]
fn an_early_picture_has_to_fit_its_block() {
    let mut play = Play::new();
    let early = play.profile.registers.early.clone();
    play.early(early.on, 1).expect("on");
    // No block yet.
    assert_eq!(play.early(early.mode, 480 << 16 | 640), Err(Why::EarlyMode));
    play.early(early.page, page(EARLY_BLOCK)).expect("the page");
    play.early(early.bytes, 0x12_C000).expect("640 by 480");
    assert_eq!(play.early(early.depth, 16), Err(Why::EarlyMode));
    assert_eq!(play.early(early.mode, 480 << 16 | 640), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode, 768 << 16 | 1024), Err(Why::EarlyMode));
    assert_eq!(play.early(early.mode, 0), Err(Why::EarlyMode));
    assert_eq!(play.early(early.mode, 480 << 16), Err(Why::EarlyMode));
    // Off forgets the block, and a reset does.
    play.early(early.on, 0).expect("off");
    play.early(early.on, 1).expect("on");
    assert_eq!(play.early(early.mode, 480 << 16 | 640), Err(Why::EarlyMode));
    play.early(early.page, page(EARLY_BLOCK)).expect("the page");
    play.early(early.bytes, 0x12_C000).expect("640 by 480");
    play.guard.reset().expect("a reset");
    assert_eq!(play.early(early.mode, 480 << 16 | 640), Err(Why::EarlyIsOff));
}

#[test]
fn the_firmware_driver_s_change_of_mode_is_passed_in_either_order_with_no_refusal() {
    let mut play = Play::new();
    let early = play.profile.registers.early.clone();
    let (large, small) = (1502 << 16 | 2248, 800 << 16 | 1280);
    let (large_bytes, small_bytes) = (2248 * 1502 * 4, 1280 * 800 * 4);
    // The driver rounds each length up to its page of 16 KiB.
    let round = |bytes: u32| bytes.next_multiple_of(0x4000);
    let block = page(MEMORY_AT);
    // First, with the block's page: length, depth, mode.
    assert_eq!(play.early(early.on, 1), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.page, block), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, round(large_bytes)), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.depth, 32), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode, large), Ok(Pass::AsItIs));
    // A smaller mode: depth, mode, and the shorter length after it. Length first is what the
    // guard refuses, as the firmware driver once did at every start.
    assert_eq!(play.early(early.bytes, round(small_bytes)), Err(Why::EarlyBlockShorterThanPicture));
    assert_eq!(play.early(early.depth, 32), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode, small), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, round(small_bytes)), Ok(Pass::AsItIs));
    // And back to the larger: length, depth, mode.
    assert_eq!(play.early(early.bytes, round(large_bytes)), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.depth, 32), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.mode, large), Ok(Pass::AsItIs));
}

#[test]
fn an_early_block_never_gets_shorter_than_the_picture_shown_from_it() {
    let mut play = Play::new();
    let early = play.profile.registers.early.clone();
    let (big, small) = (800 << 16 | 1280, 480 << 16 | 640);
    let (big_bytes, small_bytes) = (0x3E_8000, 0x12_C000);
    play.early(early.on, 1).expect("on");
    play.early(early.page, page(EARLY_BLOCK)).expect("the page");
    play.early(early.bytes, big_bytes).expect("1280 by 800");
    assert_eq!(play.early(early.mode, big), Ok(Pass::AsItIs));
    // The block as long as a smaller picture, with the larger still shown.
    assert_eq!(play.early(early.bytes, small_bytes), Err(Why::EarlyBlockShorterThanPicture));
    assert_eq!(play.early(early.bytes, PAGE_BYTES as u32), Err(Why::EarlyBlockShorterThanPicture));
    // On again while on keeps the picture, as the device may.
    play.early(early.on, 1).expect("on");
    assert_eq!(play.early(early.bytes, small_bytes), Err(Why::EarlyBlockShorterThanPicture));
    // Another page holds the block as long as it was.
    let last_page = page(MEMORY_AT + MEMORY_BYTES) - 1;
    assert_eq!(play.early(early.page, last_page), Err(Why::EarlyBlock));
    assert_eq!(play.early(early.page, page(EARLY_BLOCK + PAGE_BYTES)), Ok(Pass::AsItIs));

    // A driver's change to the smaller picture, in its order: on, page, bytes, depth, mode. The
    // shorter block waits for the smaller picture, and the picture changes all the same.
    play.early(early.on, 1).expect("on");
    play.early(early.page, page(EARLY_BLOCK)).expect("the page");
    assert_eq!(play.early(early.bytes, small_bytes), Err(Why::EarlyBlockShorterThanPicture));
    play.early(early.depth, 32).expect("the depth");
    assert_eq!(play.early(early.mode, small), Ok(Pass::AsItIs));
    assert_eq!(play.early(early.bytes, small_bytes), Ok(Pass::AsItIs));
    // And back to the larger one.
    play.early(early.on, 1).expect("on");
    play.early(early.page, page(EARLY_BLOCK)).expect("the page");
    assert_eq!(play.early(early.bytes, big_bytes), Ok(Pass::AsItIs));
    play.early(early.depth, 32).expect("the depth");
    assert_eq!(play.early(early.mode, big), Ok(Pass::AsItIs));

    // Off forgets the picture. Writes while off are not kept either.
    play.early(early.on, 0).expect("off");
    assert_eq!(play.early(early.page, page(EARLY_BLOCK)), Err(Why::EarlyIsOff));
    play.early(early.on, 1).expect("on");
    assert_eq!(play.early(early.mode, small), Err(Why::EarlyMode));
    assert_eq!(play.early(early.bytes, PAGE_BYTES as u32), Ok(Pass::AsItIs));
}

// A program's work: user tasks and the commands that name them.
