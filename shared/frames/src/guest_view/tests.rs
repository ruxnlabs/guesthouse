use super::*;
use crate::{Colour, Descriptor, Release, Ring};

const XRGB: Format = Format { fourcc: 0x3432_5258, modifier: 0 };

fn frame(generation: u32, slot: u32, sequence: u64) -> Frame {
    let descriptor =
        Descriptor { width: 1920, height: 1080, stride: 7680, offset: 0, format: XRGB, colour: Colour::SRGB };
    Frame { generation, slot, sequence, descriptor }
}

fn ring(generation: u32) -> Packet {
    Packet::Message(Message::Ring(Ring { generation, slots: 2, size: 7680 * 1080 }))
}

fn handles(generation: u32) -> Packet {
    Packet::Handles(Handles { generation, handles: vec![0x5f8, 0x604] })
}

fn releases(view: &mut GuestView) -> Vec<Release> {
    view.outgoing()
        .into_iter()
        .filter_map(|packet| match packet {
            Packet::Message(Message::Release(release)) => Some(release),
            _ => None,
        })
        .collect()
}

fn ready() -> GuestView {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    view.outgoing();
    view.take(ring(1)).unwrap();
    view.take(handles(1)).unwrap();
    view
}

#[test]
fn hello_and_wanting_the_cursor_go_first_then_the_windows_size() {
    let mode = Mode { width: 1920, height: 1080, refresh_millihertz: 60_000 };
    let mut view = GuestView::new(vec![XRGB], 60_000, Some(mode));
    let first = view.outgoing();
    assert!(matches!(first[0], Packet::Message(Message::Hello(_))));
    assert_eq!(first[1], Packet::Message(Message::CursorWanted));
    assert_eq!(first[2], Packet::Mode(mode));
    assert!(view.outgoing().is_empty());
}

#[test]
fn a_rings_handles_come_out_as_buffers_to_open() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    view.take(ring(1)).unwrap();
    assert_eq!(view.take(handles(1)), Ok(Change::Buffers { generation: 1, handles: vec![0x5f8, 0x604] }));
}

#[test]
fn handles_for_another_ring_or_twice_end_the_stream() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    assert_eq!(view.take(handles(1)), Err(Refused::StrayHandles));
    view.take(ring(2)).unwrap();
    assert_eq!(view.take(handles(1)), Err(Refused::StrayHandles));
    view.take(handles(2)).unwrap();
    assert_eq!(view.take(handles(2)), Err(Refused::StrayHandles));
}

#[test]
fn only_the_newest_frame_is_shown_and_the_one_passed_over_goes_back() {
    let mut view = ready();
    assert_eq!(view.take(Packet::Message(Message::Frame(frame(1, 0, 1)))), Ok(Change::Frame));
    view.take(Packet::Message(Message::Frame(frame(1, 1, 2)))).unwrap();
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 0 }]);
    assert_eq!(view.next_frame(), Some(frame(1, 1, 2)));
    assert_eq!(view.next_frame(), None);
}

#[test]
fn a_frame_before_its_handles_or_outside_its_ring_is_released_unshown() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    view.take(ring(1)).unwrap();
    assert_eq!(view.take(Packet::Message(Message::Frame(frame(1, 0, 1)))), Ok(Change::Nothing));
    view.take(handles(1)).unwrap();
    view.take(Packet::Message(Message::Frame(frame(1, 5, 2)))).unwrap();
    view.take(Packet::Message(Message::Frame(frame(0, 0, 3)))).unwrap();
    assert_eq!(
        releases(&mut view),
        vec![
            Release { generation: 1, slot: 0 },
            Release { generation: 1, slot: 5 },
            Release { generation: 0, slot: 0 }
        ]
    );
    assert_eq!(view.next_frame(), None);
}

#[test]
fn a_shown_frame_goes_back_even_after_a_new_ring() {
    let mut view = ready();
    view.take(Packet::Message(Message::Frame(frame(1, 0, 1)))).unwrap();
    let on_screen = view.next_frame().unwrap();
    view.take(ring(2)).unwrap();
    view.shown(on_screen);
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 0 }]);
}

#[test]
fn a_frame_not_yet_shown_goes_back_when_its_ring_is_replaced() {
    let mut view = ready();
    view.take(Packet::Message(Message::Frame(frame(1, 1, 1)))).unwrap();
    view.take(ring(2)).unwrap();
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 1 }]);
    assert_eq!(view.next_frame(), None);
}

#[test]
fn no_picture_gives_back_a_frame_not_yet_shown() {
    let mut view = ready();
    view.take(Packet::Message(Message::Frame(frame(1, 1, 1)))).unwrap();
    assert_eq!(view.take(Packet::NoPicture), Ok(Change::NoPicture));
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 1 }]);
    assert_eq!(view.next_frame(), None);
}

fn shape(number: u32, width: u32, height: u32) -> CursorShape {
    CursorShape {
        shape: number,
        width,
        height,
        pitch: width * 4,
        hot_x: 1,
        hot_y: 2,
        size: width * 4 * height,
    }
}

#[test]
fn a_cursor_shape_and_its_pixels_make_a_picture() {
    let mut view = ready();
    view.take(Packet::Message(Message::CursorShape(shape(3, 32, 32)))).unwrap();
    let pixels = vec![7; 32 * 32 * 4];
    let change = view.take(Packet::CursorImage(CursorImage { shape: 3, pixels: pixels.clone() }));
    assert_eq!(change, Ok(Change::Cursor(CursorPicture { shape: shape(3, 32, 32), pixels })));
}

#[test]
fn cursor_pixels_of_another_shape_or_length_end_the_stream() {
    let mut view = ready();
    let stray = Packet::CursorImage(CursorImage { shape: 3, pixels: vec![0; 16] });
    assert_eq!(view.take(stray.clone()), Err(Refused::StrayCursorImage));
    view.take(Packet::Message(Message::CursorShape(shape(3, 32, 32)))).unwrap();
    assert_eq!(view.take(stray), Err(Refused::StrayCursorImage));
}

#[test]
fn a_cursor_bigger_than_this_side_takes_is_dropped() {
    let mut view = ready();
    view.take(Packet::Message(Message::CursorShape(shape(4, 512, 512)))).unwrap();
    let pixels = vec![0; 512 * 512 * 4];
    assert_eq!(
        view.take(Packet::CursorImage(CursorImage { shape: 4, pixels })),
        Err(Refused::StrayCursorImage)
    );
}

#[test]
fn a_viewers_own_packets_from_the_guest_end_the_stream() {
    let mut view = ready();
    let mode = Mode { width: 1, height: 1, refresh_millihertz: 0 };
    assert_eq!(view.take(Packet::Mode(mode)), Err(Refused::ViewerPacket));
    assert_eq!(view.take(Packet::Message(Message::CursorWanted)), Err(Refused::ViewerPacket));
    let key = Input::Key { code: 30, down: true };
    assert_eq!(view.take(Packet::Input(key)), Err(Refused::ViewerPacket));
}

#[test]
fn a_resize_goes_out_as_a_mode() {
    let mut view = ready();
    let mode = Mode { width: 2560, height: 1440, refresh_millihertz: 144_000 };
    view.resize(mode);
    assert_eq!(view.outgoing(), vec![Packet::Mode(mode)]);
}

#[test]
fn input_goes_out_in_the_order_it_came() {
    let mut view = ready();
    let moved = Input::MoveTo { x: 10.0, y: 20.0 };
    let pressed = Input::Button { code: crate::input::BUTTON_LEFT, down: true };
    view.input(moved);
    view.input(pressed);
    assert_eq!(view.outgoing(), vec![Packet::Input(moved), Packet::Input(pressed)]);
}

fn wanted(generation: u32) -> SlotsWanted {
    SlotsWanted { generation, slots: 2, width: 1920, height: 1080, dxgi_format: 87, process_id: 1184 }
}

#[test]
fn a_windows_guests_ring_is_made_by_the_host_then_its_frames_show() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    view.outgoing();
    assert_eq!(view.take(Packet::SlotsWanted(wanted(1))), Ok(Change::MakeSlots(wanted(1))));
    // A frame before the slots exist can't be shown: it goes back at once.
    view.take(Packet::Message(Message::Frame(frame(1, 0, 1)))).unwrap();
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 0 }]);
    view.slots_made(wanted(1), vec![0x724, 0x728]);
    assert_eq!(
        view.outgoing(),
        vec![Packet::Handles(Handles { generation: 1, handles: vec![0x724, 0x728] })]
    );
    assert_eq!(view.take(Packet::Message(Message::Frame(frame(1, 1, 2)))), Ok(Change::Frame));
    assert_eq!(view.next_frame(), Some(frame(1, 1, 2)));
}

#[test]
fn a_new_ring_wanted_gives_back_the_frame_not_yet_shown() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    view.take(Packet::SlotsWanted(wanted(1))).unwrap();
    view.slots_made(wanted(1), vec![1, 2]);
    view.outgoing();
    view.take(Packet::Message(Message::Frame(frame(1, 0, 1)))).unwrap();
    view.take(Packet::SlotsWanted(wanted(2))).unwrap();
    assert_eq!(releases(&mut view), vec![Release { generation: 1, slot: 0 }]);
    assert_eq!(view.next_frame(), None);
}

#[test]
fn a_ring_too_big_to_make_ends_the_stream() {
    let mut view = GuestView::new(vec![XRGB], 60_000, None);
    let mut huge = wanted(1);
    huge.width = MOST_SIDE + 1;
    assert_eq!(view.take(Packet::SlotsWanted(huge)), Err(Refused::TooBig));
}
