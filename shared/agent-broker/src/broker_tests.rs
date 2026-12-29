//! What only shows at one moment inside the broker.

use super::*;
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
    let open = OpenRequest::CpIn { path: "/up".into(), mode: None, size: None };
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
    let done = Frame::new(FrameType::Result, stream_id, br#"{"files":1,"bytes":0}"#.to_vec());
    write_frame(&mut session.guest, &done).unwrap();
    routed.wait();
    let shared = Arc::clone(&session.broker.shared);
    let waits = shared.cancel_stream_waiting(stream_id);
    goes_on.wait();
    let heard = read_frame(&mut client).expect("the RESULT is lost");
    assert_eq!(heard, done.with_stream_id(CLIENT_STREAM_ID));
    assert!(!waits, "there was nothing left to cancel");
    assert!(shared.state.lock().unwrap().tombstones.is_empty());
    let Session { broker, folder, .. } = session;
    broker.shutdown();
    fs::remove_dir_all(folder).unwrap();
}
