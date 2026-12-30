use super::connect::{ConnectError, GuestConnector, GuestStream};
use super::copy::CpOptions;
use super::copy_fs::{AnchoredDir, OpenedLocalSource, PUT_UNCONFIRMED_CLEANUP_WARNING};
use super::copy_mcp::{CopyLimits, LimitedCopy, run_cp_get_anchored, run_cp_put_opened};
use super::mock::{MockBroker, stream_pair, wait_until};
use super::mock_guest::MockGuest;
use super::v2_client_tests::{MockV2BrokerEnd, dir_entries, quick_cp};
use crate::testing::Scratch;
use guesthouse_guest_exec::{CpResult, CpResultPayload, ExecError, FrameType};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

const PLENTY: Duration = Duration::from_secs(60);

/// As [`quick_cp`], for a guest that does answer a CANCEL, however busy this PC is.
fn patient_cp() -> CpOptions {
    CpOptions { put_cancel_wait: Some(Duration::from_secs(10)), ..quick_cp() }
}

fn limits(max_bytes: u64) -> CopyLimits {
    CopyLimits { max_bytes, timeout: PLENTY }
}

fn source(scratch: &Scratch, bytes: &[u8]) -> OpenedLocalSource {
    let file = File::open(scratch.write("source", bytes)).unwrap();
    OpenedLocalSource { file, size: bytes.len() as u64, basename: "source".into() }
}

fn ended(copy: LimitedCopy) -> CpResult {
    match copy {
        LimitedCopy::Ended(result) => result,
        LimitedCopy::TooLarge(why) => panic!("too large: {why}"),
        LimitedCopy::Denied(why) => panic!("denied: {why}"),
    }
}

fn too_large(copy: LimitedCopy) -> String {
    match copy {
        LimitedCopy::TooLarge(why) => why,
        LimitedCopy::Ended(result) => panic!("{result:?}"),
        LimitedCopy::Denied(why) => panic!("denied: {why}"),
    }
}

/// A guest behind a broker that speaks version 1, as one reached over ssh or its port does.
fn v1() -> (MockBroker, MockGuest) {
    let (host, guest) = stream_pair();
    let guest = MockGuest::start(&guest, 32);
    let broker = MockBroker::start(&host);
    broker.wait_for_guest();
    (broker, guest)
}

/// Of a copy that never ends by itself. A busy PC has to get to the point where it stands still in this time.
const STALLED_WITHIN: Duration = Duration::from_millis(1500);

#[test]
fn both_ways_work_over_version_1_up_to_the_limit_and_not_past_it() {
    let scratch = Scratch::new();
    let (broker, guest) = v1();
    let bytes = vec![7; 200_000];
    let copied = run_cp_put_opened(&broker, source(&scratch, &bytes), "/up", limits(200_000), &quick_cp());
    let copied = ended(copied);
    assert_eq!((copied.error, copied.bytes, copied.files), (None, 200_000, 1), "{copied:?}");
    assert_eq!(guest.read_file("/up").unwrap(), bytes);

    let folder = scratch.path("out");
    fs::create_dir(&folder).unwrap();
    let dir = AnchoredDir::open(&folder).unwrap();
    let copied = run_cp_get_anchored(&broker, "/up", dir.clone(), "down", limits(200_000), &quick_cp());
    assert_eq!(ended(copied).error, None);
    assert_eq!(fs::read(folder.join("down")).unwrap(), bytes);

    guest.add_file("/more", vec![8; 200_001]);
    let why = too_large(run_cp_get_anchored(&broker, "/more", dir, "down", limits(200_000), &quick_cp()));
    assert!(why.starts_with("The file is larger than the copy limit of 200000 bytes."), "{why}");
    assert_eq!(fs::read(folder.join("down")).unwrap(), bytes, "what was there stays");
    assert_eq!(dir_entries(&folder), ["down"]);
}

/// The size a file had when it was opened says nothing about how much there is to read later.
#[test]
fn a_file_that_grows_past_the_limit_is_cancelled_and_never_ended() {
    let scratch = Scratch::new();
    let grown = |source: &OpenedLocalSource| {
        assert_eq!(source.size, 5);
        OpenOptions::new().append(true).open(scratch.path("source")).unwrap().write_all(&[1; 10]).unwrap();
    };
    let (broker, guest) = v1();
    let from = source(&scratch, b"small");
    grown(&from);
    let why = too_large(run_cp_put_opened(&broker, from, "/grown", limits(14), &patient_cp()));
    assert!(why.contains("limit of 14 bytes"), "{why}");
    wait_until("the guest dropped what it began", || guest.killed() == guest.opened().len());
    assert_eq!(guest.read_file("/grown"), None);

    let (connector, mut peer) = MockV2BrokerEnd::pair();
    let broker = thread::spawn(move || {
        peer.read_open();
        let mut kinds = Vec::new();
        while let Some(frame) = peer.try_next() {
            assert!(frame.kind != FrameType::Data || !frame.payload.is_empty(), "the end is never said");
            kinds.push(frame.kind);
        }
        kinds
    });
    let from = source(&scratch, b"small");
    grown(&from);
    let options = CpOptions { put_cancel_wait: Some(Duration::from_millis(50)), ..quick_cp() };
    too_large(run_cp_put_opened(&connector, from, "/grown", limits(14), &options));
    assert_eq!(broker.join().unwrap().last(), Some(&FrameType::Cancel));

    // Grown and still within the limit, it goes whole.
    let (broker, guest) = v1();
    let from = source(&scratch, b"small");
    grown(&from);
    assert_eq!(ended(run_cp_put_opened(&broker, from, "/grown", limits(15), &quick_cp())).bytes, 15);
    assert_eq!(guest.read_file("/grown").unwrap().len(), 15);
}

#[test]
fn time_that_ran_out_is_told_from_a_cancel_and_keeps_what_was_said() {
    let scratch = Scratch::new();
    let short = CopyLimits { max_bytes: 1 << 30, timeout: STALLED_WITHIN };
    let (broker, guest) = v1();
    let options = patient_cp();
    let big = vec![0; 2 << 20];
    let copied = ended(run_cp_put_opened(&broker, source(&scratch, &big), "stall-credit", short, &options));
    assert_eq!(copied.error, Some(ExecError::Timeout));
    // What follows is what the guest said of a copy it was told to cancel.
    let message = copied.message.unwrap();
    assert!(message.strip_prefix("The time was up. ").is_some_and(|said| !said.is_empty()), "{message}");
    wait_until("the guest dropped what it began", || guest.killed() == guest.opened().len());
    assert!(options.cancel.load(Ordering::Acquire));

    let (connector, peer) = MockV2BrokerEnd::pair();
    let copied = ended(run_cp_put_opened(&connector, source(&scratch, b"x"), "/x", short, &quick_cp()));
    drop(peer);
    assert_eq!(copied.error, Some(ExecError::Timeout));
    let message = copied.message.unwrap();
    assert!(message.starts_with("The time was up. ") && message.contains(PUT_UNCONFIRMED_CLEANUP_WARNING));

    let (connector, mut peer) = MockV2BrokerEnd::pair();
    let options = quick_cp();
    let cancel = options.cancel.clone();
    let user = thread::spawn(move || {
        peer.read_open();
        cancel.store(true, Ordering::Release);
        while peer.try_next().is_some() {}
    });
    let copied = ended(run_cp_put_opened(&connector, source(&scratch, b"x"), "/x", limits(9), &options));
    user.join().unwrap();
    assert_eq!(copied.error, Some(ExecError::Cancelled));
}

/// A guest that sent all of it just as the time ran out is believed.
#[test]
fn a_copy_that_was_done_in_the_end_is_no_timeout() {
    let scratch = Scratch::new();
    let (connector, mut peer) = MockV2BrokerEnd::pair();
    let guest = thread::spawn(move || {
        peer.read_open();
        while !peer.next().payload.is_empty() {}
        assert_eq!(peer.next().kind, FrameType::Cancel);
        let done = CpResultPayload { files: 1, bytes: 3, ..Default::default() };
        peer.send(FrameType::Result, &guesthouse_guest_exec::v2::encode_cp_result_v2(&done).unwrap());
        while peer.try_next().is_some() {}
    });
    let short = CopyLimits { max_bytes: 9, timeout: STALLED_WITHIN };
    let copied = ended(run_cp_put_opened(&connector, source(&scratch, b"abc"), "/x", short, &patient_cp()));
    guest.join().unwrap();
    assert_eq!((copied.error, copied.bytes), (None, 3), "{copied:?}");
}

struct Never;

impl GuestConnector for Never {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        panic!("nothing may connect")
    }
}

#[test]
fn what_cannot_be_copied_is_refused_before_anything_connects() {
    let scratch = Scratch::new();
    let why = too_large(run_cp_put_opened(&Never, source(&scratch, b"1234"), "/x", limits(3), &quick_cp()));
    assert_eq!(why, "The file is larger than the copy limit of 3 bytes.");
    let cancelled = quick_cp();
    cancelled.cancel.store(true, Ordering::Release);
    let copied = ended(run_cp_put_opened(&Never, source(&scratch, b"1"), "/x", limits(3), &cancelled));
    assert_eq!(copied.error, Some(ExecError::Cancelled));
    let dir = AnchoredDir::open(scratch.root()).unwrap();
    let copied = ended(run_cp_get_anchored(&Never, "", dir, "x", limits(3), &quick_cp()));
    assert_eq!(copied.error, Some(ExecError::StartFailed));
}
