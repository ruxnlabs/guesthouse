//! What only shows at one moment inside the broker.

use super::*;
use guesthouse_agent_proto::OpenRequest;
use std::sync::Barrier;

const PATIENCE: Duration = Duration::from_secs(30);

/// A broker with a guest that this end plays, whose HELLO is answered.
struct Session {
    broker: BrokerHandle,
    guest: UnixStream,
    folder: PathBuf,
}

impl Session {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("gh-broker-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let (mut guest, port) = UnixStream::pair().unwrap();
        guest.set_read_timeout(Some(PATIENCE)).unwrap();
        let config = BrokerConfig::new(folder.join("agent.sock"));
        let starting = thread::spawn(move || Broker::start_unix(config, port).unwrap());
        let asked: Hello = read_frame(&mut guest).unwrap().decode_json().unwrap();
        write_frame(&mut guest, &Frame::json(FrameType::Hello, STREAM_CONTROL, &asked).unwrap()).unwrap();
        Self { broker: starting.join().unwrap(), guest, folder }
    }

    fn client(&self) -> UnixStream {
        let client = UnixStream::connect(self.broker.socket_path()).unwrap();
        client.set_read_timeout(Some(PATIENCE)).unwrap();
        client
    }
}

fn copy_in() -> Frame {
    let open = OpenRequest::CpIn { path: "/up".into(), mode: None, size: None, recursive: false };
    Frame::json(FrameType::Open, CLIENT_STREAM_ID, &open).unwrap()
}

/// The guest is done and hears nothing of the CANCEL any more, so nobody would say it again.
#[test]
fn a_result_that_is_here_as_the_client_cancels_still_gets_to_it() {
    let mut session = Session::new("result-and-cancel");
    let (routed, goes_on) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let (is_routed, may_go_on) = (Arc::clone(&routed), Arc::clone(&goes_on));
    let hook = move || {
        is_routed.wait();
        may_go_on.wait();
    };
    assert!(session.broker.shared.after_route.set(Box::new(hook)).is_ok());
    let mut client = session.client();
    write_frame(&mut client, &copy_in()).unwrap();
    let stream_id = read_frame(&mut session.guest).unwrap().stream_id;
    let shared = Arc::clone(&session.broker.shared);
    let key = shared.upstream.lock().unwrap().queue.find(stream_id).unwrap();
    let done = Frame::new(FrameType::Result, stream_id, br#"{"files":1,"bytes":0}"#.to_vec());
    write_frame(&mut session.guest, &done).unwrap();
    routed.wait();
    let waits = shared.cancel_stream_waiting(key);
    goes_on.wait();
    let heard = read_frame(&mut client).expect("the RESULT is lost");
    assert_eq!(heard, done.with_stream_id(CLIENT_STREAM_ID));
    assert!(waits.is_none(), "there was nothing left to cancel");
    assert!(shared.state.lock().unwrap().tombstones.is_empty());
    let Session { broker, folder, .. } = session;
    broker.shutdown();
    fs::remove_dir_all(folder).unwrap();
}

/// The guest may never say anything of the stream again, and what waited for the client would stay for as long.
#[test]
fn nothing_is_kept_for_a_client_that_left_after_its_cancel() {
    let mut session = Session::new("left-after-cancel");
    let shared = Arc::clone(&session.broker.shared);
    let (key, sink) = shared.open_stream(copy_in()).unwrap();
    let number = read_frame(&mut session.guest).unwrap().stream_id;
    assert_eq!(shared.cancel_stream_waiting(key), Some(number));
    // What the thread that writes to the client does once it can't.
    sink.close();
    let (connection, _client) = UnixStream::pair().unwrap();
    crate::client::wait_for_cancel_end(&shared, number, &sink, &connection, Instant::now() + PATIENCE);
    assert!(shared.state.lock().unwrap().tombstones[&number].waiting.is_none());
    assert_eq!(Arc::strong_count(&sink), 1, "somebody else still has what waited for it");
    let Session { broker, folder, .. } = session;
    broker.shutdown();
    fs::remove_dir_all(folder).unwrap();
}

/// An agent that ends refuses the numbers after the last one it knows, which must never be those of streams that it
/// has.
#[test]
fn a_session_that_has_given_its_last_number_ends_before_it_gives_one_twice() {
    let mut session = Session::new("last-number");
    let mut first = session.client();
    write_frame(&mut first, &copy_in()).unwrap();
    assert_eq!(read_frame(&mut session.guest).unwrap().stream_id, 1);
    session.broker.shared.upstream.lock().unwrap().queue.next_number = Some(u32::MAX);
    let mut last = session.client();
    write_frame(&mut last, &copy_in()).unwrap();
    assert_eq!(read_frame(&mut session.guest).unwrap().stream_id, u32::MAX);
    assert!(session.broker.is_alive());

    let mut late = session.client();
    write_frame(&mut late, &copy_in()).unwrap();
    let heard = |client: &mut UnixStream| read_frame(client).unwrap().decode_json::<ExecResult>().unwrap();
    let refused = heard(&mut late);
    assert_eq!((refused.error, refused.reason), (Some(ExecError::AgentUnreachable), None));
    for client in [&mut first, &mut last] {
        assert_eq!(heard(client).reason, Some(FailureReason::ConnectionLost));
    }
    assert!(!session.broker.is_alive());
    let Session { broker, mut guest, folder } = session;
    broker.shutdown();
    assert!(matches!(read_frame(&mut guest), Err(WireError::Eof)), "the guest got something more");
    fs::remove_dir_all(folder).unwrap();
}
