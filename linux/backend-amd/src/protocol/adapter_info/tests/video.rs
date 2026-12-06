//! The adapter block's tests for a card that offers video and one that doesn't.

use super::*;

/// [`small_card`] with its video ring offered to the guest.
fn card_offering_video() -> DeviceInfo {
    let mut card = small_card();
    card.video_ring = true;
    card.engines.video = true;
    card
}

#[test]
fn a_card_that_offers_video_names_the_codec_node_and_fills_the_video_record() {
    let block = build(&card_offering_video());
    assert_eq!(&block[NODE_ENGINES..NODE_ENGINES + 5], &[0, 5, 4, 41, NO_ENGINE]);
    let at = NODE_IB_ALIGNMENT + 3 * NODE_IB_ALIGNMENT_STRIDE;
    assert_eq!((dword_at(&block, at), dword_at(&block, at + 4)), (256, 4));
    // small_card says no video version and no video firmware, so it gets VCN 4 and a zero.
    let [major, queried, instances] = adapter_video::PLACES;
    assert_eq!([major, queried, instances].map(|at| dword_at(&block, at)), [4, 0, 1]);
    assert!(KeyFields::read(&block).unwrap().checksum_holds);
}

/// The sum the block of [`small_card`] held before there was any video to offer. The sum is
/// over every dword of the block, so it stands for the whole of it.
const SUM_BEFORE_VIDEO: u32 = 0x4655_C071;

#[test]
fn a_card_that_offers_no_video_is_told_as_it_was_before() {
    let block = build(&small_card());
    assert_eq!(dword_at(&block, CHECKSUM), SUM_BEFORE_VIDEO);
    assert!(KeyFields::read(&block).unwrap().checksum_holds);
    assert!(adapter_video::PLACES.iter().all(|&at| dword_at(&block, at) == 0));
    // The ring being there changes nothing by itself: the guest hears of it only when it is offered.
    let with_a_ring = DeviceInfo { video_ring: true, ..small_card() };
    assert_eq!(build(&with_a_ring), block);
    // Offered, the block differs in the node's two places, the video record and the sum, and nowhere
    // else. small_card's record has a zero for its firmware, so that place doesn't change.
    let offered = build(&card_offering_video());
    let changed: Vec<usize> =
        (0..BLOCK_SIZE).step_by(4).filter(|&at| block[at..at + 4] != offered[at..at + 4]).collect();
    let node = NODE_IB_ALIGNMENT + 3 * NODE_IB_ALIGNMENT_STRIDE;
    let [major, _, instances] = adapter_video::PLACES;
    assert_eq!(changed, [NODE_ENGINES, CHECKSUM, node, node + 4, major, instances]);
}
