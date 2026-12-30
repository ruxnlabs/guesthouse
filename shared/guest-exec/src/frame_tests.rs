use super::*;
use FrameType::{Cancel, Credit, Data, Open, Stderr, Stdout};

const HELLO: Hello =
    Hello { version: HELLO_VERSION, magic: HELLO_MAGIC, session_id: 0x0123_4567_89AB_CDEF, max_streams: 32 };

fn frame(kind: FrameType, stream_id: u32, payload: &[u8]) -> Frame {
    Frame { kind, stream_id, payload: payload.to_vec() }
}

fn hello_frame() -> Frame {
    frame(FrameType::Hello, 0, &HELLO.encode())
}

fn encoded(frame: &Frame) -> Vec<u8> {
    encode_frame(frame.kind, frame.stream_id, &frame.payload).unwrap()
}

/// Every frame in `pieces`, each given in a call of its own.
fn decoded(decoder: &mut FrameDecoder, pieces: &[&[u8]]) -> Result<Vec<Frame>, DecodeError> {
    let mut frames = Vec::new();
    for piece in pieces {
        let mut rest = *piece;
        while let Some(frame) = decoder.next_frame(&mut rest)? {
            frames.push(frame);
        }
        assert!(rest.is_empty(), "everything is taken once there is no frame left");
    }
    Ok(frames)
}

#[test]
fn a_header_is_laid_out_as_agreed() {
    let bytes = encode_frame(Stderr, 0x0403_0201, b"abc").unwrap();
    assert_eq!(bytes, [3, 0, 0, 0, 4, 1, 2, 3, 4, b'a', b'b', b'c']);
    let kinds = [FrameType::Hello, Open, Stdout, Stderr, Data, Credit, FrameType::Result, Cancel];
    assert_eq!(kinds.map(|kind| kind as u8), [1, 2, 3, 4, 5, 6, 7, 8]);
    for kind in kinds {
        assert_eq!(FrameType::from_byte(kind as u8), Some(kind));
    }
    assert_eq!(encode_hello(&HELLO)[..], encoded(&hello_frame())[..]);
}

#[test]
fn a_frame_may_be_split_at_every_byte() {
    let frames =
        [hello_frame(), frame(Stdout, 1, b"some output"), frame(Data, 2, b""), frame(Cancel, 1, b"")];
    let bytes: Vec<u8> = frames.iter().flat_map(encoded).collect();
    for first in 0..=bytes.len() {
        let (start, end) = bytes.split_at(first);
        assert_eq!(decoded(&mut FrameDecoder::new(), &[start, end]).unwrap(), frames, "split at {first}");
    }
    let single: Vec<&[u8]> = bytes.chunks(1).collect();
    assert_eq!(decoded(&mut FrameDecoder::new(), &single).unwrap(), frames);
}

#[test]
fn many_frames_may_come_in_one_read() {
    let frames: Vec<Frame> = (1..200).map(|id| frame(Stdout, id, &vec![7; id as usize])).collect();
    let bytes: Vec<u8> = frames.iter().flat_map(encoded).collect();
    assert_eq!(decoded(&mut FrameDecoder::at_frame_start(), &[&bytes]).unwrap(), frames);
}

#[test]
fn a_payload_may_be_64_kib_and_not_a_byte_more() {
    let full = frame(Data, 1, &vec![0x5A; MAX_PAYLOAD_LEN]);
    assert_eq!(decoded(&mut FrameDecoder::at_frame_start(), &[&encoded(&full)]).unwrap(), [full]);

    let length = MAX_PAYLOAD_LEN + 1;
    assert_eq!(encode_frame(Data, 1, &vec![0; length]), Err(EncodeError::PayloadTooLarge { length }));

    for length in [MAX_PAYLOAD_LEN as u32 + 1, u32::MAX] {
        let mut header = encode_frame(Data, 1, b"").unwrap();
        header[..4].copy_from_slice(&length.to_le_bytes());
        let mut decoder = FrameDecoder::at_frame_start();
        assert_eq!(decoded(&mut decoder, &[&header]), Err(DecodeError::FrameTooLarge { length }));
        assert!(decoder.held.capacity() < 100, "no room is made for a length that isn't allowed");
    }
}

#[test]
fn an_error_stays_until_a_reset_and_then_the_next_hello_counts() {
    for (byte, error) in [
        (0, DecodeError::UnknownType { byte: 0 }),
        (9, DecodeError::UnknownType { byte: 9 }),
        (0xFF, DecodeError::UnknownType { byte: 0xFF }),
        (1, DecodeError::NotAHello),
    ] {
        let mut bad = encode_frame(Stdout, 1, b"").unwrap();
        bad[TYPE_AT] = byte;
        let mut decoder = FrameDecoder::at_frame_start();
        assert_eq!(decoded(&mut decoder, &[&bad]), Err(error));
        assert_eq!(decoded(&mut decoder, &[&encoded(&hello_frame())]), Err(error));

        decoder.reset();
        let more = [encoded(&frame(Stdout, 1, b"late")), encoded(&hello_frame())].concat();
        assert_eq!(decoded(&mut decoder, &[&more]).unwrap(), [hello_frame()]);
    }
}

#[test]
fn everything_before_a_hello_is_dropped() {
    let hello = encoded(&hello_frame());
    let after = frame(Stdout, 1, b"after");
    let half = &hello[..HELLO_FRAME_LEN / 2];
    let noise: [&[u8]; 8] = [
        b"",
        b"\0",
        b"boot messages\r\n",
        &[0xFF; 100],
        half,
        &[half, half, &hello[..HELLO_FIXED_LEN - 1]].concat(),
        &hello[..1],
        &encoded(&frame(Stdout, 9, &[HELLO_PAYLOAD_LEN as u8; 300])),
    ];
    for before in noise {
        let bytes = [before, &hello, &encoded(&after)].concat();
        let pieces: Vec<&[u8]> = bytes.chunks(1).collect();
        for pieces in [&[&bytes[..]][..], &pieces] {
            let frames = decoded(&mut FrameDecoder::new(), pieces).unwrap();
            assert_eq!(frames, [hello_frame(), after.clone()], "after {before:?}");
        }
    }
}

#[test]
fn a_hello_with_another_version_or_magic_is_noise() {
    for at in HEADER_LEN..HELLO_FIXED_LEN {
        let mut other = encoded(&hello_frame());
        other[at] ^= 1;
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoded(&mut decoder, &[&other]).unwrap(), []);
        assert_eq!(decoded(&mut decoder, &[&encoded(&hello_frame())]).unwrap(), [hello_frame()]);
    }
}

/// The program at the other end died while it wrote its HELLO, and the next one wrote its own right
/// behind it. The cut one can look whole with the start of the next as its numbers. No reset is needed
/// for that, whatever sizes the bytes come in.
#[test]
fn a_hello_right_after_a_cut_one_needs_no_reset() {
    let stale = encode_hello(&Hello::new(7, 32));
    let hello = encoded(&hello_frame());
    let after = frame(Stdout, 1, b"after");
    // The same HELLO said again by the next program, and one with another number.
    for (cut, first) in (0..hello.len()).flat_map(|cut| [(cut, &stale[..]), (cut, &hello)]) {
        let bytes = [&first[..cut], &hello, &encoded(&after)].concat();
        for size in [1, 7, cut.max(1), bytes.len()] {
            let pieces: Vec<&[u8]> = bytes.chunks(size).collect();
            let frames = decoded(&mut FrameDecoder::new(), &pieces).unwrap();
            assert!(frames.ends_with(&[hello_frame(), after.clone()]), "cut at {cut}: {frames:?}");
            let looked_whole = cut >= HELLO_FIXED_LEN;
            assert_eq!(frames.len(), 2 + usize::from(looked_whole), "cut at {cut}");
        }
    }
}

/// What isn't the start of a HELLO is still an error, right after a HELLO too.
#[test]
fn nonsense_right_after_a_hello_is_an_error() {
    let bytes = [&encoded(&hello_frame())[..], &[0xFF; HEADER_LEN]].concat();
    let error = DecodeError::FrameTooLarge { length: u32::MAX };
    assert_eq!(decoded(&mut FrameDecoder::new(), &[&bytes]), Err(error));
}

/// A HELLO cut anywhere, also behind one that began a session. The rest takes the reset that an error
/// in a session asks for.
#[test]
fn a_hello_right_after_a_cut_one_is_found_in_a_session_too() {
    let hello = encoded(&hello_frame());
    let after = frame(Stdout, 1, b"after");
    // Both when it is the first, and when a session is there already.
    for (cut, before) in (0..=hello.len()).flat_map(|cut| [(cut, &hello[..0]), (cut, &hello)]) {
        let bytes = [before, &hello[..cut], &hello, &encoded(&after)].concat();
        let mut decoder = FrameDecoder::new();
        let mut rest = &bytes[..];
        let mut frames = Vec::new();
        loop {
            match decoder.next_frame(&mut rest) {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => break,
                Err(_) => decoder.reset(),
            }
        }
        assert!(frames.ends_with(&[hello_frame(), after.clone()]), "cut at {cut}: {frames:?}");
    }
}

/// The other end started over in the middle of a frame, so its HELLO was read as that frame's payload.
#[test]
fn a_hello_inside_a_frame_that_never_ended_is_found_by_a_reset() {
    let long = encoded(&frame(Stdout, 1, &[1; 5000]));
    let (first, second) = (frame(Stdout, 1, b"one"), frame(Stdout, 1, b"two"));
    let bytes =
        [&encoded(&hello_frame())[..], &long[..40], &encoded(&hello_frame()), &encoded(&first)].concat();
    let mut decoder = FrameDecoder::new();
    assert_eq!(decoded(&mut decoder, &[&bytes]).unwrap(), [hello_frame()]);
    decoder.reset();
    // What was held comes before what is new.
    let frames = decoded(&mut decoder, &[&encoded(&second)]).unwrap();
    assert_eq!(frames, [hello_frame(), first, second]);
    assert_eq!(decoder.held_len(), 0);
}

#[test]
fn debug_shows_no_payload() {
    let shown = format!("{:?}", frame(Open, 3, b"TOKEN=hunter2"));
    assert_eq!(shown, "Frame { kind: Open, stream_id: 3, payload_len: 13 }");
    let mut decoder = FrameDecoder::at_frame_start();
    let bytes = encoded(&frame(Open, 3, b"hunter2"));
    decoded(&mut decoder, &[&bytes[..bytes.len() - 1]]).unwrap();
    let shown = format!("{decoder:?}");
    assert!(shown.contains("held_len: 6") && !shown.contains("104"), "{shown}");
}
