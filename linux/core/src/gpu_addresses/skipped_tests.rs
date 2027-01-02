//! What new addresses stepped over: when it is handed out, and what keeps it back.

use super::*;

const GIB: u64 = 1 << 30;
const PLACED: (u64, u64) = (0x4_0000_0000, 512 * GIB);
const AN_HOUR: Duration = Duration::from_secs(3600);
const HOST: AddressUse = AddressUse::Host;

/// Hands out 1 GiB at a time for as long as there is any, with nothing mapped.
fn take_all(addresses: &mut GpuAddresses) -> Vec<u64> {
    let take = || addresses.take_clear_of(GIB, ALLOCATION_ALIGN, AddressUse::Mapped, Window::ANYWHERE, &[]);
    std::iter::from_fn(take).collect()
}

/// A guest has placed a great range, and everything around it has been handed out.
fn used_up_around_a_placed_range(hold: Option<Duration>) -> GpuAddresses {
    let mut addresses = GpuAddresses::new().holding_freed(hold);
    addresses.place(PLACED.0, PLACED.1);
    for base in take_all(&mut addresses) {
        assert!(!overlaps((PLACED.0, PLACED.0 + PLACED.1), base, GIB), "{base:#x} is placed");
    }
    addresses
}

#[test]
fn a_placed_range_is_handed_out_once_it_is_let_go_and_nothing_is_new() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.unplace(PLACED.0, PLACED.1);
    let found = take_all(&mut addresses);
    let expected: Vec<u64> = (0..512).map(|index| PLACED.0 + index * GIB).collect();
    assert_eq!(found, expected, "all of it, each part once");
}

#[test]
fn new_addresses_go_before_what_was_stepped_over() {
    let mut addresses = GpuAddresses::new();
    addresses.place(PLACED.0, PLACED.1);
    let end = PLACED.0 + PLACED.1;
    assert_eq!(addresses.take(PLACED.1 / 2, ALLOCATION_ALIGN, AddressUse::Mapped), Ok(end));
    addresses.unplace(PLACED.0, PLACED.1);
    let next = addresses.take_clear_of(GIB, ALLOCATION_ALIGN, AddressUse::Mapped, Window::ANYWHERE, &[]);
    assert_eq!(next, Some(end + PLACED.1 / 2));
}

#[test]
fn a_range_two_spaces_hold_is_kept_back_until_both_let_go() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.place(PLACED.0, PLACED.1);
    addresses.unplace(PLACED.0, PLACED.1);
    assert!(take_all(&mut addresses).is_empty());
    addresses.unplace(PLACED.0, PLACED.1);
    assert_eq!(take_all(&mut addresses).len(), 512);
}

#[test]
fn what_is_mapped_or_placed_again_in_it_is_stepped_over() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.unplace(PLACED.0, PLACED.1);
    let page = (PLACED.0 + GIB, PLACED.0 + GIB + 0x1000);
    addresses.place(PLACED.0 + 3 * GIB, GIB);
    let mut take =
        |mapped: &[(u64, u64)]| addresses.take_skipped(GIB, ALLOCATION_ALIGN, HOST, mapped).unwrap();
    assert_eq!(take(&[page]), PLACED.0);
    let after_the_page = take(&[page]);
    assert_eq!(after_the_page, PLACED.0 + GIB + 0x1_0000);
    assert_eq!(take(&[page]), PLACED.0 + 4 * GIB, "past the one placed again");
}

#[test]
fn a_caller_that_does_not_say_what_is_mapped_gets_none_of_it() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.unplace(PLACED.0, PLACED.1);
    assert!(addresses.take(GIB, ALLOCATION_ALIGN, HOST).is_err());
}

#[test]
fn a_window_gets_none_of_it_as_the_caller_looks_there_itself() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.unplace(PLACED.0, PLACED.1);
    let window = Window { from: PLACED.0, to: PLACED.0 + PLACED.1 };
    assert_eq!(addresses.take_clear_of(GIB, ALLOCATION_ALIGN, AddressUse::Mapped, window, &[]), None);
    assert_eq!(addresses.find_gap(window, GIB, ALLOCATION_ALIGN, &[]), Some(PLACED.0));
}

#[test]
fn what_the_host_takes_of_it_is_the_host_s_for_good() {
    let mut addresses = used_up_around_a_placed_range(None);
    addresses.unplace(PLACED.0, PLACED.1);
    let own = addresses.take_skipped(GIB, ALLOCATION_ALIGN, HOST, &[]).unwrap();
    assert_eq!(addresses.host_ranges(), [(own, own + GIB)]);
    addresses.give_back(own, GIB, ALLOCATION_ALIGN, HOST);
    assert!(!take_all(&mut addresses).contains(&own), "given back, and for the host alone");
    assert_eq!(addresses.take(GIB, ALLOCATION_ALIGN, HOST), Ok(own));
}

#[test]
fn a_range_let_go_rests_first_where_there_is_a_hold() {
    let mut addresses = used_up_around_a_placed_range(Some(AN_HOUR));
    addresses.unplace(PLACED.0, PLACED.1);
    assert!(take_all(&mut addresses).is_empty());

    let hold = Duration::from_millis(20);
    let mut addresses = used_up_around_a_placed_range(Some(hold));
    addresses.unplace(PLACED.0, PLACED.1);
    std::thread::sleep(hold + Duration::from_millis(10));
    assert_eq!(take_all(&mut addresses).len(), 512);
    assert!(addresses.unplaced_at.is_empty());
}

#[test]
fn what_a_backend_keeps_for_the_guest_is_never_stepped_over_into() {
    let kept = GpuRange { start: PLACED.0, end: PLACED.0 + PLACED.1 };
    let mut addresses = GpuAddresses::keeping_clear(&[kept]);
    assert!(take_all(&mut addresses).iter().all(|&base| !overlaps((kept.start, kept.end), base, GIB)));
}

#[test]
fn the_gaps_alignment_leaves_are_not_kept() {
    let mut addresses = GpuAddresses::new();
    for _ in 0..1000 {
        addresses.take(0x1000, ALLOCATION_ALIGN, HOST).unwrap();
        addresses.take(0x1000, LARGE_ALIGN, HOST).unwrap();
    }
    assert!(addresses.skipped.is_empty());
}

/// Nothing is handed out that somebody has, whatever the order things come and go in.
#[test]
fn no_address_has_two_owners_however_things_come_and_go() {
    let mut seed = 7_u64;
    let mut random = |below: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % below
    };
    let from_skipped: u32 = (0..200).map(|_| come_and_go(&mut random)).sum();
    assert!(from_skipped > 200, "{from_skipped} came from what was stepped over");
}

/// Few addresses, soon all used, and how many times some came from what was stepped over.
fn come_and_go(random: &mut impl FnMut(u64) -> u64) -> u32 {
    const USAGE: AddressUse = AddressUse::Mapped;
    let room = GpuRange { start: GPU_RANGES[1].end - 16 * GIB, end: GPU_RANGES[1].end };
    let mut addresses = GpuAddresses::keeping_clear(&[GpuRange { start: 0, end: room.start }]);
    let remembered = |addresses: &GpuAddresses| -> u64 {
        addresses.skipped.iter().map(|range| range.end - range.start).sum()
    };
    // What was handed out, what a guest placed, and what it mapped without a word before.
    let (mut held, mut placed, mut mapped) = (Vec::new(), Vec::new(), Vec::new());
    let mut from_skipped = 0;
    for _ in 0..200 {
        let size = (1 + random(64)) * (16 << 20);
        let taken = |base: u64| {
            [&held, &placed, &mapped].into_iter().flatten().any(|&range| overlaps(range, base, size))
        };
        match random(8) {
            0..=2 => {
                let before = remembered(&addresses);
                let found = addresses.take_clear_of(size, LARGE_ALIGN, USAGE, Window::ANYWHERE, &mapped);
                let Some(base) = found else { continue };
                from_skipped += u32::from(remembered(&addresses) < before);
                assert!(base >= room.start && base + size <= room.end, "{base:#x}");
                assert!(!taken(base), "{base:#x}");
                held.push((base, base + size));
            }
            kind @ (3 | 4) => {
                let base = room.start + random(16 * GIB / LARGE_ALIGN) * LARGE_ALIGN;
                if base + size > room.end || taken(base) {
                    continue;
                }
                if kind == 3 {
                    addresses.place(base, size);
                    placed.push((base, base + size));
                } else {
                    mapped.push((base, base + size));
                }
            }
            5 if !held.is_empty() => {
                let (base, end) = held.swap_remove(random(held.len() as u64) as usize);
                addresses.give_back(base, end - base, LARGE_ALIGN, USAGE);
            }
            6 if !placed.is_empty() => {
                let (base, end) = placed.swap_remove(random(placed.len() as u64) as usize);
                addresses.unplace(base, end - base);
            }
            _ => drop(mapped.pop()),
        }
    }
    from_skipped
}
