use super::*;
use crate::{Colour, Descriptor, Format};

const XRGB: Format = Format { fourcc: 0x3432_5258, modifier: 0 };

fn frame(generation: u32, slot: u32, sequence: u64) -> Frame {
    let descriptor =
        Descriptor { width: 1920, height: 1080, stride: 7680, offset: 0, format: XRGB, colour: Colour::SRGB };
    Frame { generation, slot, sequence, descriptor }
}

fn ring() -> RingCheck {
    RingCheck::new(&Ring { generation: 4, slots: 3, size: 7680 * 1080 })
}

#[test]
fn a_newer_frame_gives_the_unshown_older_one_back() {
    let mut newest = Newest::default();
    assert_eq!(newest.arrived(frame(4, 0, 1)), None);
    assert_eq!(newest.arrived(frame(4, 1, 2)), Some(Release { generation: 4, slot: 0 }));
    assert_eq!(newest.take(), Some(frame(4, 1, 2)));
    assert_eq!(newest.take(), None);
}

#[test]
fn a_new_ring_gives_back_the_held_frame_unshown() {
    let mut newest = Newest::default();
    newest.arrived(frame(4, 2, 7));
    assert_eq!(newest.new_ring(), Some(Release { generation: 4, slot: 2 }));
    assert_eq!(newest.take(), None);
    assert_eq!(newest.arrived(frame(5, 0, 8)), None);
}

#[test]
fn a_frame_of_this_ring_in_a_slot_it_has_is_shown() {
    assert_eq!(ring().slot(&frame(4, 2, 1)), Some(2));
}

#[test]
fn a_frame_of_another_generation_is_refused() {
    assert_eq!(ring().slot(&frame(3, 0, 1)), None);
}

#[test]
fn a_slot_past_the_rings_end_is_refused() {
    assert_eq!(ring().slot(&frame(4, 3, 1)), None);
}

#[test]
fn a_picture_bigger_than_its_slot_is_refused() {
    let mut big = frame(4, 0, 1);
    big.descriptor.height = 1081;
    assert_eq!(ring().slot(&big), None);
    let mut shifted = frame(4, 0, 1);
    shifted.descriptor.offset = 1;
    assert_eq!(ring().slot(&shifted), None);
}

#[test]
fn handles_are_taken_only_for_this_ring_and_one_a_slot() {
    assert!(ring().takes(&Handles { generation: 4, handles: vec![1, 2, 3] }));
    assert!(!ring().takes(&Handles { generation: 3, handles: vec![1, 2, 3] }));
    assert!(!ring().takes(&Handles { generation: 4, handles: vec![1, 2] }));
}
