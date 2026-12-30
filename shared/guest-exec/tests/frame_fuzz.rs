//! No bytes from the other end may cause a panic, or make this end hold more than it said it would.
//!
//! This sends random bytes and damaged frames through the decoder, both when it reads frames and when
//! it looks for a HELLO, and what comes out of it into both ends' sessions. Version 2's decoder and its
//! guest's session get the same treatment.
//!
//! `FUZZ_ROUNDS` runs it for longer, and `FUZZ_SEED` picks where it starts.

use guesthouse_guest_exec::frame::{HEADER_LEN, encode_hello};
use guesthouse_guest_exec::messages::{HELLO_PAYLOAD_LEN, ResultPayload, decode_open};
use guesthouse_guest_exec::v2::{
    HelloV2, V2FrameDecoder, V2GuestEvent, V2GuestSession, decode_cp_result_v2, decode_exec_result_v2,
    decode_open_v2, encode_cp_result_v2, encode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    BoundedStream, BrokerEvent, BrokerSession, ClientEvent, ClientSession, CpOpen, CpPutOpen, CreditPayload,
    DecodeError, ExecOpen, Frame, FrameDecoder, FrameType, Hello, MAX_PAYLOAD_LEN, OpenKind, SessionError,
    encode_frame, encode_open,
};
use std::collections::BTreeSet;
use std::env;

const DEFAULT_ROUNDS: u64 = 50_000;
const DEFAULT_SEED: u64 = 1;
/// A fresh pair of sessions now and then, so a run is not just one session's late state.
const ROUNDS_PER_SESSION: u64 = 500;
const MAX_STREAMS: u32 = 4;
/// One frame and a HELLO.
const MOST_HELD: usize = HEADER_LEN + MAX_PAYLOAD_LEN + HEADER_LEN + HELLO_PAYLOAD_LEN;

fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|text| text.parse().ok()).unwrap_or(default)
}

/// A tiny deterministic xorshift, so a failure can be reproduced from the seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn bytes(&mut self, most: u64) -> Vec<u8> {
        (0..self.below(most + 1)).map(|_| self.next() as u8).collect()
    }
}

const KINDS: [FrameType; 8] = [
    FrameType::Hello,
    FrameType::Open,
    FrameType::Stdout,
    FrameType::Stderr,
    FrameType::Data,
    FrameType::Credit,
    FrameType::Result,
    FrameType::Cancel,
];

/// A payload that suits the type, most of the time.
fn payload(rng: &mut Rng, kind: FrameType) -> Vec<u8> {
    match kind {
        _ if rng.below(16) == 0 => rng.bytes(64),
        FrameType::Hello => Hello::new(rng.below(3), MAX_STREAMS).encode().to_vec(),
        FrameType::Open => encode_open(&OpenKind::Exec(ExecOpen {
            command: "a".into(),
            args: vec!["b".repeat(rng.below(40) as usize)],
            cwd: None,
            env: vec![("NAME".into(), "value".into())],
            admin: false,
            unprivileged: false,
            desktop: false,
            stdin: false,
            timeout_ms: Some(rng.next()),
            lens: None,
        }))
        .unwrap(),
        FrameType::Credit => CreditPayload(rng.next() as u32 >> rng.below(32)).encode().to_vec(),
        FrameType::Result => {
            ResultPayload::failed_exec(guesthouse_guest_exec::ExecError::Busy, "no").encode().unwrap()
        }
        FrameType::Cancel => Vec::new(),
        _ if rng.below(200) == 0 => vec![1; rng.below(MAX_PAYLOAD_LEN as u64 + 1) as usize],
        _ => rng.bytes(64),
    }
}

/// The bytes of one round: a frame, sometimes damaged, cut short or with noise around it.
fn message(rng: &mut Rng) -> Vec<u8> {
    if rng.below(12) == 0 {
        return rng.bytes(200);
    }
    if rng.below(12) == 0 {
        return encode_hello(&Hello::new(rng.below(3), MAX_STREAMS)).to_vec();
    }
    let kind = KINDS[rng.below(8) as usize];
    let stream_id = if kind == FrameType::Hello { 0 } else { rng.below(7) as u32 };
    let mut bytes = encode_frame(kind, stream_id, &payload(rng, kind)).unwrap();
    match rng.below(24) {
        0 => {
            let at = rng.below(bytes.len() as u64) as usize;
            bytes[at] = rng.next() as u8;
        }
        1 => {
            let at = rng.below(HEADER_LEN as u64) as usize;
            bytes[at] ^= 1 << rng.below(8);
        }
        2 => bytes.truncate(rng.below(bytes.len() as u64) as usize),
        _ => {}
    }
    bytes
}

/// Everything in `bytes`, in pieces of any size. An error resets the decoder, as its user would.
fn frames_of(rng: &mut Rng, decoder: &mut FrameDecoder, bytes: &[u8]) -> (Vec<Frame>, bool) {
    let (mut frames, mut errors) = (Vec::new(), false);
    let mut left = bytes;
    while !left.is_empty() {
        let (mut piece, rest) = left.split_at(1 + rng.below(left.len() as u64) as usize);
        left = rest;
        loop {
            let before = piece.len();
            match decoder.next_frame(&mut piece) {
                Ok(Some(frame)) => {
                    assert!(frame.payload.len() <= MAX_PAYLOAD_LEN);
                    frames.push(frame);
                }
                Ok(None) => break,
                Err(_) => {
                    errors = true;
                    decoder.reset();
                }
            }
            assert!(piece.len() <= before);
        }
        assert!(piece.is_empty());
        assert!(decoder.held_len() <= MOST_HELD, "{} bytes are held", decoder.held_len());
    }
    (frames, errors)
}

struct Ends {
    client: ClientSession,
    broker: BrokerSession,
    output: BoundedStream,
}

impl Ends {
    fn new() -> Self {
        let client = ClientSession::new(Hello::new(1, MAX_STREAMS));
        let broker = BrokerSession::new(MAX_STREAMS);
        Self { client, broker, output: BoundedStream::new(1000) }
    }

    fn receive(&mut self, rng: &mut Rng, frame: Frame) {
        let _ = decode_open(&frame.payload);
        let _ = ResultPayload::decode(&frame.payload);
        match self.client.receive(frame.clone()) {
            Ok(ClientEvent::Stdout { stream_id, bytes }) => {
                self.output.push(&bytes);
                let _ = self.client.grant(stream_id, bytes.len() as u32);
            }
            Ok(ClientEvent::Restarted { .. }) => {
                assert_eq!((self.client.peer(), self.client.active_streams()), (None, 0));
                self.client.propose(Hello::new(rng.below(3), MAX_STREAMS));
            }
            Ok(_) => {}
            Err(_) => {
                assert!(self.client.receive(frame.clone()).is_err(), "an error lasts until a reset");
                self.client.disconnect();
            }
        }
        match self.broker.receive(frame) {
            Ok(BrokerEvent::Cancel { stream_id }) => assert!(self.broker.finish(stream_id)),
            Ok(BrokerEvent::Refused { stream_id, .. }) => assert!(!self.broker.finish(stream_id)),
            Ok(_) => {}
            Err(_) => {
                self.broker.disconnect();
            }
        }
        self.act(rng);
        assert!(self.client.active_streams() <= MAX_STREAMS as usize);
        assert!(self.broker.active_streams() <= MAX_STREAMS as usize);
        assert!(self.output.kept() <= 1000);
    }

    /// What this side does on its own meanwhile.
    fn act(&mut self, rng: &mut Rng) {
        let (stream_id, length) = (rng.below(7) as u32, rng.below(5000) as usize);
        match rng.below(10) {
            0 | 1 => {
                if let Ok(opened) = self.client.open() {
                    self.client.open_sent(opened);
                }
            }
            2 => drop(self.client.send_data(stream_id, length)),
            3 => drop(self.broker.send_output(stream_id, length)),
            4 => drop(self.client.cancel(stream_id)),
            5 => drop(self.client.forget(stream_id)),
            6 => drop(self.broker.finish(stream_id)),
            7 => drop(self.broker.grant(stream_id, length as u32)),
            _ => {}
        }
    }
}

#[test]
fn no_bytes_from_the_other_end_cause_a_panic() {
    let seed = setting("FUZZ_SEED", DEFAULT_SEED).max(1);
    let mut rng = Rng(seed);
    let mut ends = Ends::new();
    let mut decoders = [FrameDecoder::new(), FrameDecoder::at_frame_start()];
    let (mut frames_seen, mut resets, mut connected) = (0u64, 0u64, 0u64);
    for round in 0..setting("FUZZ_ROUNDS", DEFAULT_ROUNDS) {
        if round % ROUNDS_PER_SESSION == 0 {
            ends = Ends::new();
            decoders = [FrameDecoder::new(), FrameDecoder::at_frame_start()];
        }
        let bytes = message(&mut rng);
        let decoder = &mut decoders[(round / ROUNDS_PER_SESSION % 2) as usize];
        let (frames, errors) = frames_of(&mut rng, decoder, &bytes);
        resets += u64::from(errors);
        for frame in frames {
            frames_seen += 1;
            ends.receive(&mut rng, frame);
        }
        connected += u64::from(ends.client.peer().is_some());
    }
    // A run that never got past the HELLO would prove nothing.
    println!("seed {seed}: {frames_seen} frames, {resets} resets, {connected} rounds connected");
    assert!(frames_seen > 0 && resets > 0 && connected > 0);
}

/// Whatever came before, a HELLO is found, if at most by the reset after an error. The noise holds
/// cut HELLOs, which are hard to tell from one, but only the last may be cut behind its magic: with
/// other bytes for its numbers that one would be a HELLO by all a reader can tell. Such a one is
/// caught by the session, as what follows it makes no sense there.
#[test]
fn no_noise_hides_a_hello() {
    let mut rng = Rng(setting("FUZZ_SEED", DEFAULT_SEED).max(1));
    let hello = Hello::new(0xABCD, MAX_STREAMS);
    let whole = encode_hello(&hello);
    let up_to_the_magic = (HEADER_LEN + HELLO_PAYLOAD_LEN - 12) as u64;
    for _ in 0..setting("FUZZ_ROUNDS", DEFAULT_ROUNDS) {
        let mut noise = rng.bytes(60);
        for _ in 0..rng.below(4) {
            noise.extend_from_slice(&whole[..rng.below(up_to_the_magic) as usize]);
            noise.extend(rng.bytes(3));
        }
        noise.extend_from_slice(&whole[..rng.below(whole.len() as u64) as usize]);
        // No header has 0xFF for its length, so this is an error wherever a false start left off.
        let bytes = [&noise[..], &whole, &[0xFF; HEADER_LEN]].concat();
        let (frames, _) = frames_of(&mut rng, &mut FrameDecoder::new(), &bytes);
        let last = frames.last().map(|frame| (frame.kind, Hello::decode(&frame.payload)));
        assert_eq!(last, Some((FrameType::Hello, Ok(hello))), "after {noise:?}");
    }
}

/// How long the next payload is: mostly short, and now and then one of the longest there may be.
fn v2_length(rng: &mut Rng) -> usize {
    match rng.below(200) {
        0 => MAX_PAYLOAD_LEN - rng.below(3) as usize,
        1 => rng.below(MAX_PAYLOAD_LEN as u64 + 1) as usize,
        _ => rng.below(65) as usize,
    }
}

/// Reads `bytes` in pieces of any size, up to the first error.
fn v2_frames_of(
    rng: &mut Rng,
    decoder: &mut V2FrameDecoder,
    bytes: &[u8],
) -> (Vec<Frame>, Option<DecodeError>) {
    let (mut frames, mut left) = (Vec::new(), bytes);
    while !left.is_empty() {
        let (mut piece, rest) = left.split_at(1 + rng.below(left.len() as u64) as usize);
        left = rest;
        loop {
            match decoder.next_frame(&mut piece) {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => break,
                Err(error) => {
                    assert_eq!(decoder.next_frame(&mut &[0; 64][..]), Err(error), "it lasts until a reset");
                    assert_eq!(decoder.held_len(), 0);
                    return (frames, Some(error));
                }
            }
        }
        assert!(piece.is_empty());
        assert!(decoder.held_len() <= MAX_PAYLOAD_LEN, "{} bytes are held", decoder.held_len());
    }
    (frames, None)
}

/// However the bytes are cut, the same frames come out, and a header that is none ends them.
#[test]
fn version_2_frames_are_read_back_up_to_the_first_bad_header() {
    let mut rng = Rng(setting("FUZZ_SEED", DEFAULT_SEED).max(1));
    let mut decoder = V2FrameDecoder::new();
    for _ in 0..setting("FUZZ_ROUNDS", DEFAULT_ROUNDS) {
        let mut sent = Vec::new();
        for _ in 0..rng.below(4) {
            let kind = KINDS[rng.below(8) as usize];
            let stream_id = if kind == FrameType::Hello { 0 } else { rng.next() as u32 };
            sent.push(Frame { kind, stream_id, payload: vec![rng.next() as u8; v2_length(&mut rng)] });
        }
        let encode = |frame: &Frame| encode_frame(frame.kind, frame.stream_id, &frame.payload).unwrap();
        let mut bytes = sent.iter().map(encode).collect::<Vec<_>>().concat();
        let stream_id = 1 + rng.below(u64::from(u32::MAX)) as u32;
        let bad = match rng.below(4) {
            0 => {
                let over = 1 + rng.below(u64::from(u32::MAX) - MAX_PAYLOAD_LEN as u64) as u32;
                let length = MAX_PAYLOAD_LEN as u32 + over;
                bytes.extend(length.to_le_bytes());
                // The length is looked at first, so the rest may be anything.
                bytes.extend((0..5).map(|_| rng.next() as u8));
                Some(DecodeError::FrameTooLarge { length })
            }
            1 => {
                let length = v2_length(&mut rng);
                bytes.extend(encode_frame(FrameType::Hello, stream_id, &vec![0; length]).unwrap());
                Some(DecodeError::NotAHello)
            }
            2 => {
                let byte = if rng.below(8) == 0 { 0 } else { 9 + rng.below(247) as u8 };
                bytes.extend([0, 0, 0, 0, byte]);
                bytes.extend(stream_id.to_le_bytes());
                Some(DecodeError::UnknownType { byte })
            }
            _ => None,
        };
        assert_eq!(v2_frames_of(&mut rng, &mut decoder, &bytes), (sent, bad));
        if bad.is_some() {
            decoder.reset();
        }
        assert_eq!(decoder.held_len(), 0);
    }
}

/// A payload of version 2 that suits the type, most of the time.
fn v2_payload(rng: &mut Rng, kind: FrameType) -> Vec<u8> {
    match kind {
        _ if rng.below(16) == 0 => rng.bytes(64),
        FrameType::Hello => HelloV2::new(1 + rng.below(6) as u32, 65_536 << rng.below(3)).encode().unwrap(),
        FrameType::Open => {
            let path = "a".repeat(1 + rng.below(40) as usize);
            encode_open_v2(&match rng.below(3) {
                0 => OpenKind::CpGet(CpOpen { path, recursive: rng.below(2) == 0 }),
                1 => OpenKind::CpPut(CpPutOpen {
                    path,
                    size_hint: Some(rng.next()),
                    mode: None,
                    recursive: rng.below(2) == 0,
                }),
                _ => decode_open(&payload(rng, kind))
                    .unwrap_or(OpenKind::CpGet(CpOpen { path, recursive: false })),
            })
            .unwrap()
        }
        _ => payload(rng, kind),
    }
}

/// What can be read can be written and read again, and means the same.
fn v2_read_everything(payload: &[u8]) {
    let _ = HelloV2::decode(payload);
    if let Ok(open) = decode_open_v2(payload) {
        assert_eq!(decode_open_v2(&encode_open_v2(&open).unwrap()), Ok(open));
    }
    if let Ok(result) = decode_exec_result_v2(payload) {
        let again = decode_exec_result_v2(&encode_exec_result_v2(&result.payload).unwrap()).unwrap();
        assert_eq!(again.payload, result.payload);
    }
    if let Ok(result) = decode_cp_result_v2(payload) {
        assert_eq!(decode_cp_result_v2(&encode_cp_result_v2(&result).unwrap()), Ok(result));
    }
}

/// The number for the next frame. The OPENs come in any order, as the clients' do, and now and then
/// one has a number that is taken or was used before. `next_stream` is over all that were opened.
fn v2_stream_id(rng: &mut Rng, kind: FrameType, next_stream: u32) -> u32 {
    match kind {
        FrameType::Hello => 0,
        FrameType::Open if rng.below(8) > 0 => next_stream.saturating_add(u32::from(rng.below(8) == 0)),
        FrameType::Cancel if rng.below(8) == 0 => 1 + rng.below(u64::from(u32::MAX)) as u32,
        _ => rng.below(u64::from(next_stream)).max(1) as u32,
    }
}

#[test]
fn no_bytes_from_the_host_cause_a_panic_in_a_version_2_guest() {
    let seed = setting("FUZZ_SEED", DEFAULT_SEED).max(1);
    let mut rng = Rng(seed);
    let mut session = V2GuestSession::new(MAX_STREAMS, 131_072);
    let mut decoder = V2FrameDecoder::new();
    let (mut frames_seen, mut resets, mut opened, mut next_stream) = (0u64, 0u64, 0u64, 1u32);
    let (mut active, mut out_of_order) = (BTreeSet::new(), 0u64);
    for _ in 0..setting("FUZZ_ROUNDS", DEFAULT_ROUNDS) {
        let kind = match rng.below(80) {
            _ if session.peer().is_none() => FrameType::Hello,
            0 => KINDS[rng.below(8) as usize],
            _ => [FrameType::Open, FrameType::Data, FrameType::Credit, FrameType::Cancel]
                [rng.below(4) as usize],
        };
        let stream_id = v2_stream_id(&mut rng, kind, next_stream);
        let mut bytes = encode_frame(kind, stream_id, &v2_payload(&mut rng, kind)).unwrap();
        if rng.below(40) == 0 {
            let at = rng.below(bytes.len() as u64) as usize;
            bytes[at] = rng.next() as u8;
        }
        let (frames, error) = v2_frames_of(&mut rng, &mut decoder, &bytes);
        let mut broken = error.is_some();
        for frame in frames {
            frames_seen += 1;
            v2_read_everything(&frame.payload);
            let (kind, stream_id) = (frame.kind, frame.stream_id);
            let (connected, is_active) = (session.peer().is_some(), active.contains(&stream_id));
            let event = session.receive(frame.clone());
            if connected && !broken && stream_id != 0 {
                match kind {
                    FrameType::Open => assert_eq!(event.is_err(), is_active, "only an open one's is taken"),
                    FrameType::Cancel if !is_active => assert_eq!(event, Ok(V2GuestEvent::Dropped)),
                    FrameType::Cancel => assert_eq!(event, Ok(V2GuestEvent::Cancel { stream_id })),
                    FrameType::Credit if !is_active => {
                        let read = CreditPayload::decode(&frame.payload);
                        assert_eq!(event, read.map(|_| V2GuestEvent::Dropped).map_err(SessionError::from));
                    }
                    _ => {}
                }
            }
            match event {
                Ok(V2GuestEvent::Connected { reply, .. }) => {
                    assert_eq!(HelloV2::decode(&reply.encode().unwrap()), Ok(reply));
                    assert_eq!(session.active_streams(), 0);
                    active.clear();
                    next_stream = 1;
                }
                Ok(V2GuestEvent::Open { stream_id, .. }) => {
                    opened += 1;
                    out_of_order += u64::from(stream_id < next_stream);
                    assert!(active.insert(stream_id));
                    next_stream = next_stream.max(stream_id.saturating_add(1));
                    assert_eq!(session.sending_credit(stream_id), Some(session.negotiated_window()));
                }
                Ok(V2GuestEvent::Refused { stream_id, payload }) => {
                    next_stream = next_stream.max(stream_id.saturating_add(1));
                    assert!(decode_exec_result_v2(&payload).unwrap().payload.error.is_some());
                    assert!(decode_cp_result_v2(&payload).unwrap().error.is_some());
                    assert!(!session.finish(stream_id));
                }
                Ok(V2GuestEvent::Data { stream_id, bytes }) if !bytes.is_empty() => {
                    assert_eq!(session.grant(stream_id, bytes.len() as u32), Ok(true));
                }
                Ok(V2GuestEvent::Cancel { stream_id }) => {
                    assert!(session.finish(stream_id));
                    assert!(active.remove(&stream_id));
                }
                Ok(_) => {}
                Err(_) => {
                    assert!(session.receive(frame).is_err(), "an error lasts until a reset");
                    broken = true;
                }
            }
        }
        let _ = session.send_output(rng.below(u64::from(next_stream)) as u32, rng.below(5000) as usize);
        assert_eq!(session.active_streams(), active.len());
        assert!(session.active_streams() <= session.negotiated_max_streams() as usize);
        assert!(session.negotiated_max_streams() <= MAX_STREAMS);
        // A damaged length can leave the decoder in the middle of a payload, which it can't tell.
        if broken || decoder.held_len() > 0 {
            resets += 1;
            decoder.reset();
            assert!(session.disconnect().into_iter().eq(std::mem::take(&mut active)));
            assert!(session.peer().is_none());
        }
    }
    println!(
        "seed {seed}: {frames_seen} frames, {resets} resets, {opened} streams opened, {out_of_order} out of order"
    );
    assert!(frames_seen > 0 && resets > 0 && opened > 0 && out_of_order > 0);
}
