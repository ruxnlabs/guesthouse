//! The two versions of the protocol with one face, so that all else here works with either.
//!
//! Version 1 is spoken on the agent's stdin and stdout, and version 2 on the port that the host's broker has
//! the other end of. What differs is this:
//!
//! - In version 1 both ends say a HELLO, and after a mistake a new one goes on from there. In version 2 the
//!   agent says nothing before the host does, and nothing tells where the next frame starts after a mistake.
//!   So the connection is over with one.
//! - A RESULT of version 2 has other names for some errors and doesn't say what kind it is of.
//! - The broker of version 2 only knows for a while that it cancelled a stream. A frame of that stream after
//!   that is one of a stream that never was, and costs all the others their connection.

use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_LENS_CAPTURE, HelloV2, NO_SESSION, V2FrameDecoder, V2GuestEvent,
    V2GuestSession, encode_cp_result_v2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, CpResultPayload, DecodeError, ExecError, ExecResultPayload, Frame,
    FrameDecoder, FrameType, Hello, INITIAL_CREDIT, MessageError, OpenKind, ResultPayload, SessionError,
    encode_frame,
};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, Instant};

/// How long after a CANCEL there may be frames of its stream. The broker knows of it for 5 seconds from when
/// it sent that, and what is written here takes a moment to get there.
const HEARD_AFTER_CANCEL: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    V1,
    V2,
}

impl Protocol {
    pub fn decoder(self) -> Decoder {
        match self {
            Self::V1 => Decoder::V1(FrameDecoder::new()),
            Self::V2 => Decoder::V2(V2FrameDecoder::new()),
        }
    }

    /// Whether a new session can follow on the same connection when the host broke the rules.
    pub fn can_start_over(self) -> bool {
        self == Self::V1
    }

    /// What tells the host's broker that there is no session, for one that goes on with an old one. It closes its
    /// connection at that, tells those who wait for a command, and connects again. Version 1 says a HELLO of its
    /// own anyway.
    pub fn no_session(self, max_streams: u32) -> Option<Vec<u8>> {
        let hello = HelloV2::new(max_streams, DEFAULT_INITIAL_WINDOW)
            .with_feature(FEATURE_LENS_CAPTURE)
            .of_session(Some(NO_SESSION))
            .encode()
            .ok()?;
        (self == Self::V2).then(|| frame_of(FrameType::Hello, 0, &hello))
    }

    /// Whether the host may no longer know of a stream that it cancelled then.
    pub fn is_forgotten(self, cancelled_at: Option<Instant>) -> bool {
        self == Self::V2 && cancelled_at.is_some_and(|at| at.elapsed() >= HEARD_AFTER_CANCEL)
    }

    /// A RESULT's frame. If `lens_events` pushes an exec RESULT past the frame payload ceiling,
    /// drops `lens_events` (incrementing `lens_events_dropped`) before falling back to a stub RESULT.
    pub fn result_frame(self, stream_id: u32, result: &ResultPayload) -> Vec<u8> {
        let payload = self.encode_result(result).unwrap_or_else(|err| {
            if matches!(err, MessageError::TooLarge { .. })
                && let ResultPayload::Exec(exec) = result
                && exec.lens.as_ref().is_some_and(|lens| !lens.lens_events.is_empty())
            {
                let mut trimmed = exec.clone();
                if let Some(lens) = &mut trimmed.lens {
                    let extra = u32::try_from(lens.lens_events.len()).unwrap_or(u32::MAX);
                    lens.lens_events.clear();
                    lens.lens_events_dropped =
                        Some(lens.lens_events_dropped.unwrap_or(0).saturating_add(extra));
                    if let Some(digest) = &mut lens.lens_digest {
                        digest.primary_id = None;
                        digest.next = None;
                    }
                }
                if let Ok(encoded) = self.encode_result(&ResultPayload::Exec(trimmed)) {
                    return encoded;
                }
            }
            let error = Some(result.error().unwrap_or(ExecError::ConnectionLost));
            let message = Some("how it ended was too long to say".to_owned());
            let short = match result {
                ResultPayload::Exec(_) => {
                    ResultPayload::Exec(ExecResultPayload { error, message, ..Default::default() })
                }
                ResultPayload::Cp(_) => {
                    ResultPayload::Cp(CpResultPayload { error, message, ..Default::default() })
                }
            };
            self.encode_result(&short).expect("a RESULT holds a few numbers and a sentence")
        });
        encode_frame(FrameType::Result, stream_id, &payload).expect("its encoder checked the length")
    }

    fn encode_result(self, result: &ResultPayload) -> Result<Vec<u8>, MessageError> {
        match (self, result) {
            (Self::V1, result) => result.encode(),
            (Self::V2, ResultPayload::Exec(result)) => encode_exec_result_v2(result),
            (Self::V2, ResultPayload::Cp(result)) => encode_cp_result_v2(result),
        }
    }
}

/// Makes frames of the bytes that came.
pub enum Decoder {
    V1(FrameDecoder),
    V2(V2FrameDecoder),
}

impl Decoder {
    pub fn next_frame(&mut self, input: &mut &[u8]) -> Result<Option<Frame>, DecodeError> {
        match self {
            Self::V1(decoder) => decoder.next_frame(input),
            Self::V2(decoder) => decoder.next_frame(input),
        }
    }

    /// Goes on with the next HELLO that is found. Only for a protocol that
    /// [can start over](Protocol::can_start_over).
    pub fn find_hello(&mut self) {
        match self {
            Self::V1(decoder) => decoder.reset(),
            Self::V2(_) => debug_assert!(false, "nothing marks a HELLO of version 2"),
        }
    }
}

/// What a frame from the host meant.
pub enum Event {
    /// The host started a session. `answer` is the frame that says so, for when the last one's work is over.
    Connected {
        answer: Vec<u8>,
    },
    Open {
        stream_id: u32,
        open: OpenKind,
    },
    /// The stream is over already, and `answer` is its RESULT.
    Refused {
        stream_id: u32,
        answer: Vec<u8>,
    },
    Data {
        stream_id: u32,
        bytes: Vec<u8>,
    },
    Credit {
        stream_id: u32,
    },
    Cancel {
        stream_id: u32,
    },
    Dropped,
}

/// This end's books on the session.
pub enum Wire {
    V1 { session: BrokerSession, max_streams: u32 },
    V2(V2GuestSession),
}

impl Wire {
    pub fn new(protocol: Protocol, max_streams: u32) -> Self {
        match protocol {
            Protocol::V1 => Self::V1 { session: BrokerSession::new(max_streams), max_streams },
            Protocol::V2 => Self::V2(
                V2GuestSession::new(max_streams, DEFAULT_INITIAL_WINDOW).with_feature(FEATURE_LENS_CAPTURE),
            ),
        }
    }

    pub fn protocol(&self) -> Protocol {
        match self {
            Self::V1 { .. } => Protocol::V1,
            Self::V2(_) => Protocol::V2,
        }
    }

    /// What the agent says without being asked, which is a HELLO with a new number or nothing.
    pub fn greeting(&self) -> Option<Vec<u8>> {
        match self {
            Self::V1 { max_streams, .. } => {
                Some(encode_hello(&Hello::new(new_session_id(), *max_streams)).to_vec())
            }
            Self::V2(_) => None,
        }
    }

    pub fn receive(&mut self, frame: Frame) -> Result<Event, SessionError> {
        match self {
            Self::V1 { session, max_streams } => Ok(match session.receive(frame)? {
                BrokerEvent::Connected { hello, lost: _ } => {
                    Event::Connected { answer: encode_hello(&hello.echo(*max_streams)).to_vec() }
                }
                BrokerEvent::Open { stream_id, open } => Event::Open { stream_id, open },
                BrokerEvent::Refused { stream_id, result } => {
                    Event::Refused { stream_id, answer: Protocol::V1.result_frame(stream_id, &result) }
                }
                BrokerEvent::Data { stream_id, bytes } => Event::Data { stream_id, bytes },
                BrokerEvent::Credit { stream_id, bytes: _ } => Event::Credit { stream_id },
                BrokerEvent::Cancel { stream_id } => Event::Cancel { stream_id },
                BrokerEvent::Dropped => Event::Dropped,
            }),
            Self::V2(session) => Ok(match session.receive(frame)? {
                V2GuestEvent::Connected { reply, lost: _ } => {
                    Event::Connected { answer: frame_of(FrameType::Hello, 0, &reply.encode()?) }
                }
                V2GuestEvent::Open { stream_id, open } => Event::Open { stream_id, open },
                V2GuestEvent::Refused { stream_id, payload } => {
                    Event::Refused { stream_id, answer: frame_of(FrameType::Result, stream_id, &payload) }
                }
                V2GuestEvent::Data { stream_id, bytes } => Event::Data { stream_id, bytes },
                V2GuestEvent::Credit { stream_id, bytes: _ } => Event::Credit { stream_id },
                V2GuestEvent::Cancel { stream_id } => Event::Cancel { stream_id },
                V2GuestEvent::Dropped => Event::Dropped,
            }),
        }
    }

    /// What a stream starts with in each direction.
    pub fn window(&self) -> u32 {
        match self {
            Self::V1 { .. } => INITIAL_CREDIT,
            Self::V2(session) => session.negotiated_window(),
        }
    }

    /// Takes the credit for output, or says that there is none, or no such stream any more.
    pub fn send_output(&mut self, stream_id: u32, length: usize) -> Result<(), SessionError> {
        match self {
            Self::V1 { session, .. } => session.send_output(stream_id, length),
            Self::V2(session) => session.send_output(stream_id, length),
        }
    }

    pub fn sending_credit(&self, stream_id: u32) -> Option<u32> {
        match self {
            Self::V1 { session, .. } => session.sending_credit(stream_id),
            Self::V2(session) => session.sending_credit(stream_id),
        }
    }

    /// Whether to send a CREDIT. Not for a stream that is over, be it one the session still knows of or one
    /// that ended so long ago that it doesn't. Neither is a fault of the session's.
    pub fn grant(&mut self, stream_id: u32, bytes: u32) -> bool {
        let granted = match self {
            Self::V1 { session, .. } => session.grant(stream_id, bytes),
            Self::V2(session) => session.grant(stream_id, bytes),
        };
        matches!(granted, Ok(true))
    }

    pub fn finish(&mut self, stream_id: u32) {
        match self {
            Self::V1 { session, .. } => session.finish(stream_id),
            Self::V2(session) => session.finish(stream_id),
        };
    }

    pub fn disconnect(&mut self) {
        match self {
            Self::V1 { session, .. } => session.disconnect(),
            Self::V2(session) => session.disconnect(),
        };
    }
}

fn frame_of(kind: FrameType, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    encode_frame(kind, stream_id, payload).expect("its encoder checked the length")
}

/// Every hasher std makes has random keys of its own.
fn new_session_id() -> u64 {
    RandomState::new().build_hasher().finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_guest_exec::v2::decode_exec_result_v2;
    use guesthouse_guest_exec::{LensDigest, LensResult, LensSignal};
    use serde_json::json;

    #[test]
    fn oversized_result_clears_dangling_digest_references() {
        let mut events = Vec::new();
        for i in 0..40 {
            events.push(json!({
                "id": format!("g1-{i}"),
                "kind": "frame.times",
                "payload": "x".repeat(2048),
            }));
        }
        let result = ResultPayload::Exec(ExecResultPayload {
            exit_code: Some(0),
            lens: Some(Box::new(LensResult {
                clock_sync: None,
                lens_digest: Some(LensDigest {
                    signal: LensSignal::FrameStall,
                    run_id: "r-1".to_owned(),
                    primary_id: Some("g1-0".to_owned()),
                    exception: None,
                    own_frame: None,
                    threads: None,
                    frames: None,
                    gpu: None,
                    faults: None,
                    hotspots: Vec::new(),
                    vram: None,
                    alloc_hotspots: Vec::new(),
                    next: Some("inspect frame.times".to_owned()),
                }),
                lens_events: events,
                lens_events_dropped: Some(2),
            })),
            ..Default::default()
        });

        // Protocol V1 (FrameDecoder starts waiting for a HELLO frame first)
        let mut v1_decoder = FrameDecoder::new();
        let hello_bytes = encode_hello(&Hello::new(1, 1));
        let mut hello_slice = hello_bytes.as_slice();
        assert!(v1_decoder.next_frame(&mut hello_slice).unwrap().is_some());
        let v1_bytes = Protocol::V1.result_frame(1, &result);
        let mut slice = v1_bytes.as_slice();
        let v1_frame = v1_decoder.next_frame(&mut slice).unwrap().unwrap();
        let ResultPayload::Exec(v1_exec) = ResultPayload::decode(&v1_frame.payload).unwrap() else {
            panic!("expected exec result");
        };
        let v1_lens = v1_exec.lens.expect("digest preserved after dropping lens_events");
        assert!(v1_lens.lens_events.is_empty());
        assert_eq!(v1_lens.lens_events_dropped, Some(42));
        let v1_digest = v1_lens.lens_digest.expect("digest present");
        assert_eq!(v1_digest.primary_id, None);
        assert_eq!(v1_digest.next, None);

        // Protocol V2
        let v2_bytes = Protocol::V2.result_frame(1, &result);
        let mut slice = v2_bytes.as_slice();
        let v2_frame = V2FrameDecoder::new().next_frame(&mut slice).unwrap().unwrap();
        let v2_decoded = decode_exec_result_v2(&v2_frame.payload).unwrap();
        let v2_lens = v2_decoded.payload.lens.expect("digest preserved after dropping lens_events");
        assert!(v2_lens.lens_events.is_empty());
        assert_eq!(v2_lens.lens_events_dropped, Some(42));
        let v2_digest = v2_lens.lens_digest.expect("digest present");
        assert_eq!(v2_digest.primary_id, None);
        assert_eq!(v2_digest.next, None);
    }
}
