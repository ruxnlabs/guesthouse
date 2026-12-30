//! The worker's threads meet in the flow; here a test plays them.

use super::*;
use guesthouse_guest_exec::{FrameDecoder, INITIAL_CREDIT};
use std::sync::Arc;
use std::thread;

const SOON: Duration = Duration::from_secs(20);

/// What a frame is, and its payload.
fn read(frame: Option<Vec<u8>>) -> (FrameType, Vec<u8>) {
    let frame = frame.expect("there is a frame");
    let mut left = &frame[..];
    let frame = FrameDecoder::at_frame_start().next_frame(&mut left).unwrap().unwrap();
    assert_eq!((frame.stream_id, left.len()), (STREAM, 0));
    (frame.kind, frame.payload)
}

/// A writer that takes every frame there is, and gives them all at the end.
fn writer(flow: &Arc<Flow>) -> thread::JoinHandle<Vec<(FrameType, Vec<u8>)>> {
    let flow = flow.clone();
    thread::spawn(move || {
        let mut all = Vec::new();
        while let Some(frame) = flow.next_to_write() {
            all.push(read(Some(frame)));
        }
        all
    })
}

fn result_of(frames: &[(FrameType, Vec<u8>)]) -> &[u8] {
    let (kind, bytes) = frames.last().unwrap();
    assert_eq!(*kind, FrameType::Result);
    bytes
}

fn result(bytes: &[u8]) -> Vec<u8> {
    encode_frame(FrameType::Result, STREAM, bytes).unwrap()
}

#[test]
fn output_goes_out_in_order_and_then_the_result() {
    let flow = Arc::new(Flow::default());
    let writing = writer(&flow);
    assert!(flow.push(FrameType::Stdout, b"one") && flow.push(FrameType::Stderr, b"two"));
    flow.output_ended();
    flow.output_ended();
    flow.program_ended();
    assert_eq!(flow.wait_for_end(None), End::Ended);
    assert_eq!(flow.send_rest(false), Rest::Sent);
    assert!(flow.finish(result(b"{}"), Instant::now() + SOON));
    let mut frames = writing.join().unwrap();
    assert_eq!(result_of(&frames), b"{}");
    // It may overtake output, as it needs no credit.
    frames.retain(|(kind, _)| *kind != FrameType::Data);
    assert_eq!(frames[..2], [(FrameType::Stdout, b"one".to_vec()), (FrameType::Stderr, b"two".to_vec())]);
    assert_eq!(frames.len(), 3);
}

#[test]
fn no_more_goes_out_than_there_is_credit_for() {
    let flow = Flow::default();
    let mut sent = 0;
    while sent < INITIAL_CREDIT as usize {
        assert!(flow.push(FrameType::Stdout, &[b'x'; MAX_PAYLOAD_LEN]));
        sent += read(flow.next_to_write()).1.len();
    }
    assert_eq!(sent, INITIAL_CREDIT as usize);
    assert!(flow.push(FrameType::Stdout, b"12345"));
    flow.grant(3).unwrap();
    assert_eq!(read(flow.next_to_write()), (FrameType::Stdout, b"123".to_vec()));
    flow.grant(100).unwrap();
    assert_eq!(read(flow.next_to_write()), (FrameType::Stdout, b"45".to_vec()));
    assert!(flow.grant(u32::MAX).is_err());
}

/// Uses up the credit and leaves output behind that waits for more.
fn stalled() -> Arc<Flow> {
    let flow = Arc::new(Flow::default());
    for _ in 0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN {
        flow.push(FrameType::Stdout, &[b'x'; MAX_PAYLOAD_LEN]);
        read(flow.next_to_write());
    }
    flow.push(FrameType::Stdout, b"more");
    flow
}

#[test]
fn a_reader_that_stands_still_holds_up_the_output_and_not_the_end() {
    let flow = stalled();
    let writing = writer(&flow);
    let pushing = {
        let flow = flow.clone();
        thread::spawn(move || while flow.push(FrameType::Stderr, &[b'y'; MAX_PAYLOAD_LEN]) {})
    };
    flow.cancel();
    assert_eq!(flow.wait_for_end(None), End::Stopped(ExecError::Cancelled));
    let started = Instant::now();
    assert_eq!(flow.send_rest(true), Rest::LeftOut);
    assert!(started.elapsed() >= LAST_OUTPUT_FOR);
    assert!(flow.finish(result(b"end"), Instant::now() + SOON));
    pushing.join().unwrap();
    let frames = writing.join().unwrap();
    assert_eq!(frames, [(FrameType::Data, Vec::new()), (FrameType::Result, b"end".to_vec())]);
}

#[test]
fn a_command_that_ended_by_itself_waits_for_a_slow_reader_until_a_cancel() {
    let flow = stalled();
    let _writing = writer(&flow);
    let waiting = {
        let flow = flow.clone();
        thread::spawn(move || flow.send_rest(false))
    };
    thread::sleep(LAST_OUTPUT_FOR + QUIET_FOR);
    assert!(!waiting.is_finished());
    flow.cancel();
    assert_eq!(waiting.join().unwrap(), Rest::LeftOut);
    assert!(flow.was_cancelled());
}

/// Bytes that show where one is missing, or two changed places.
fn numbered(from: usize, length: usize) -> Vec<u8> {
    (from..from + length).map(|at| (at % 251) as u8).collect()
}

/// Waits until that many readers stand in line with a piece.
fn wait_for_holding(flow: &Flow, holding: usize) {
    let until = Instant::now() + SOON;
    while lock(&flow.state).holding != holding {
        assert!(Instant::now() < until, "no reader waits for a place");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn none_of_the_last_output_is_lost_when_credit_comes_late() {
    const PIECES: usize = 8;
    let flow = stalled();
    // Both of the program's outputs are far longer than what has a place in the queue.
    let reading: Vec<_> = [FrameType::Stdout, FrameType::Stderr]
        .into_iter()
        .map(|kind| {
            let flow = flow.clone();
            thread::spawn(move || {
                for piece in 0..PIECES {
                    assert!(flow.push(kind, &numbered(piece * MAX_PAYLOAD_LEN, MAX_PAYLOAD_LEN)));
                }
                assert!(flow.push(kind, b"the very end"));
                flow.output_ended();
            })
        })
        .collect();
    wait_for_holding(&flow, 2);
    flow.program_ended();
    assert_eq!(flow.wait_for_end(None), End::Ended);
    let writing = writer(&flow);
    let sending = {
        let flow = flow.clone();
        thread::spawn(move || flow.send_rest(false))
    };
    // The host reads nothing for longer than an output may be quiet, and then a little at a time.
    thread::sleep(2 * QUIET_FOR);
    assert!(!sending.is_finished());
    let all = "more".len() + 2 * (PIECES * MAX_PAYLOAD_LEN + "the very end".len());
    let step = 3 * MAX_PAYLOAD_LEN;
    for granted in (0..all).step_by(step) {
        assert!(!sending.is_finished());
        flow.grant(step.min(all - granted) as u32).unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sending.join().unwrap(), Rest::Sent);
    assert!(flow.finish(result(b"end"), Instant::now() + SOON));
    reading.into_iter().for_each(|reader| reader.join().unwrap());
    let frames = writing.join().unwrap();
    assert_eq!(result_of(&frames), b"end");
    let of = |wanted| -> Vec<u8> {
        frames.iter().filter(|(kind, _)| *kind == wanted).flat_map(|(_, bytes)| bytes.clone()).collect()
    };
    let expected = [numbered(0, PIECES * MAX_PAYLOAD_LEN), b"the very end".to_vec()].concat();
    assert!(of(FrameType::Stdout) == [b"more".to_vec(), expected.clone()].concat());
    assert!(of(FrameType::Stderr) == expected);
}

#[test]
fn an_empty_queue_isnt_the_end_while_a_reader_holds_a_piece() {
    let flow = stalled();
    assert!(flow.push(FrameType::Stdout, &[b'y'; 2 * MAX_PAYLOAD_LEN]));
    let reading = {
        let flow = flow.clone();
        thread::spawn(move || {
            assert!(flow.push(FrameType::Stdout, b"tail"));
            flow.output_ended();
            flow.output_ended();
        })
    };
    wait_for_holding(&flow, 1);
    let mut state = lock(&flow.state);
    // The credit comes, and the queue is empty before the reader gets its turn.
    state.window.grant(INITIAL_CREDIT).unwrap();
    while take_next(&mut state).is_some() {}
    // All of it is written, too.
    state.writing = false;
    assert!(state.output.is_empty() && state.holding == 1);
    let long_ago = Instant::now().checked_sub(LAST_OUTPUT_FOR).unwrap();
    state.last = Some(long_ago);
    assert_eq!(quiet_at(&state, long_ago), None);
    drop(state);
    flow.changed.notify_all();
    let writing = writer(&flow);
    assert_eq!(flow.send_rest(false), Rest::Sent);
    reading.join().unwrap();
    assert!(flow.finish(result(b"end"), Instant::now() + SOON));
    let frames = writing.join().unwrap();
    assert!(frames.contains(&(FrameType::Stdout, b"tail".to_vec())));
}

#[test]
fn a_program_that_cant_be_waited_for_has_no_normal_end() {
    let flow = Flow::default();
    flow.program_lost();
    assert_eq!(flow.wait_for_end(None), End::Stopped(ExecError::ConnectionLost));
    // Its time being up as well says less.
    assert_eq!(flow.has_to_end(Some(Instant::now())), Some(End::Stopped(ExecError::ConnectionLost)));
}

#[test]
fn an_output_that_somebody_else_holds_open_isnt_waited_for() {
    let flow = Arc::new(Flow::default());
    let _writing = writer(&flow);
    flow.push(FrameType::Stdout, b"last");
    flow.output_ended();
    let started = Instant::now();
    assert_eq!(flow.send_rest(false), Rest::HeldOpen);
    assert!(started.elapsed() >= QUIET_FOR);
}

#[test]
fn time_that_is_up_ends_a_command_unless_it_ended_first() {
    let flow = Flow::default();
    let time_up = Instant::now() + Duration::from_millis(20);
    assert_eq!(flow.has_to_end(Some(time_up)), None);
    assert_eq!(flow.wait_for_end(Some(time_up)), End::Stopped(ExecError::Timeout));
    assert!(Instant::now() >= time_up);
    flow.program_ended();
    assert_eq!(flow.wait_for_end(Some(time_up)), End::Ended);
}

#[test]
fn nothing_waits_any_more_once_the_agent_is_gone() {
    let flow = stalled();
    let writing = writer(&flow);
    flow.program_ended();
    flow.unheard();
    assert_eq!(flow.wait_for_end(None), End::Unheard);
    assert!(!flow.push(FrameType::Stdout, b"x") && flow.send_rest(false) == Rest::LeftOut);
    assert!(!flow.finish(result(b""), Instant::now() + SOON));
    assert_eq!(writing.join().unwrap(), []);
}

#[test]
fn no_more_goes_out_than_the_window_the_agent_said() {
    for window in [65_536, 100_000, 1 << 20] {
        let flow = Arc::new(Flow::with_window(window));
        let filling = flow.clone();
        let filler = thread::spawn(move || while filling.push(FrameType::Stdout, &[b'x'; 50_000]) {});
        let mut sent = 0;
        while sent < window as usize {
            sent += read(flow.next_to_write()).1.len();
        }
        assert_eq!(sent, window as usize);
        assert_eq!(take_next(&mut lock(&flow.state)), None);
        flow.unheard();
        filler.join().unwrap();
    }
}

/// The credit in a frame that has to be one.
fn credit(frame: (FrameType, Vec<u8>)) -> u32 {
    assert_eq!(frame.0, FrameType::Credit);
    CreditPayload::decode(&frame.1).unwrap().0
}

/// A thread that waits for a piece of the input in vain.
fn waiting_for_stdin(flow: &Arc<Flow>) -> thread::JoinHandle<Option<Vec<u8>>> {
    let waiting = thread::spawn({
        let flow = flow.clone();
        move || flow.next_stdin()
    });
    thread::sleep(Duration::from_millis(50));
    assert!(!waiting.is_finished());
    waiting
}

#[test]
fn an_input_comes_as_it_was_and_then_its_end() {
    let flow = Arc::new(Flow::default());
    let waiting = waiting_for_stdin(&flow);
    let all: Vec<u8> = (0..=255).cycle().take(MAX_PAYLOAD_LEN).collect();
    flow.push_stdin(&all);
    assert!(waiting.join().unwrap() == Some(all));
    flow.push_stdin(b"\0\r\n\x1a");
    flow.push_stdin(b"\xff");
    flow.push_stdin(b"");
    // Nothing comes after the end.
    flow.push_stdin(b"late");
    assert_eq!(flow.next_stdin().unwrap(), b"\0\r\n\x1a");
    assert_eq!(flow.next_stdin().unwrap(), b"\xff");
    assert_eq!((flow.next_stdin(), flow.next_stdin()), (None, None));
    // The last of it was written all the same, and the host hears of that at once and in one word.
    flow.stdin_written(4);
    flow.stdin_written(1);
    assert_eq!(credit(read(flow.next_to_write())), 5);
    assert_eq!(take_next(&mut lock(&flow.state)), None);
}

#[test]
fn an_empty_input_ends_whoever_waits_for_it() {
    let flow = Arc::new(Flow::default());
    let waiting = waiting_for_stdin(&flow);
    flow.push_stdin(b"");
    assert_eq!(waiting.join().unwrap(), None);
}

#[test]
fn credit_for_the_input_doesnt_wait_behind_output_that_does() {
    let flow = stalled();
    assert_eq!(take_next(&mut lock(&flow.state)), None);
    let writing = {
        let flow = flow.clone();
        thread::spawn(move || read(flow.next_to_write()))
    };
    flow.push_stdin(b"abc");
    assert_eq!(flow.next_stdin().unwrap(), b"abc");
    flow.stdin_written(3);
    assert_eq!(credit(writing.join().unwrap()), 3);
    // Nor is it taken from the output's.
    flow.grant(4).unwrap();
    flow.stdin_written(7);
    assert_eq!(credit(read(flow.next_to_write())), 7);
    assert_eq!(read(flow.next_to_write()), (FrameType::Stdout, b"more".to_vec()));
}

#[test]
fn an_input_that_nobody_takes_is_dropped_and_gets_no_credit() {
    let flow = Arc::new(Flow::default());
    flow.push_stdin(b"written");
    flow.push_stdin(b"left");
    flow.next_stdin().unwrap();
    flow.stdin_written(7);
    flow.stop_stdin();
    assert_eq!(flow.next_stdin(), None);
    // What was on its way.
    flow.push_stdin(b"late");
    flow.stdin_written(4);
    let state = &mut lock(&flow.state);
    assert!(state.stdin.is_empty() && state.stdin_credit == 0);
    assert_eq!(take_next(state), None);
}

type Ending = fn(&Flow);

#[test]
fn whoever_waits_for_the_input_goes_on_however_the_command_ends() {
    let endings: [Ending; 4] = [
        Flow::stop_stdin,
        Flow::unheard,
        // An output that nobody ends counts as held open, after a moment.
        |flow| assert_eq!(flow.send_rest(true), Rest::HeldOpen),
        |flow| assert!(!flow.finish(result(b"end"), Instant::now())),
    ];
    for ending in endings {
        let flow = Arc::new(Flow::default());
        let waiting = waiting_for_stdin(&flow);
        ending(&flow);
        assert_eq!(waiting.join().unwrap(), None);
        flow.push_stdin(b"late");
        flow.stdin_written(1);
        let state = lock(&flow.state);
        assert!(state.stdin.is_empty() && state.stdin_credit == 0);
    }
}

#[test]
fn an_input_that_isnt_read_holds_up_neither_a_cancel_nor_the_output() {
    let flow = Arc::new(Flow::default());
    // All that a host has credit for, and the end of it.
    (0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN).for_each(|_| flow.push_stdin(&[0; MAX_PAYLOAD_LEN]));
    flow.push_stdin(b"");
    assert!(flow.push(FrameType::Stdout, b"out"));
    assert_eq!(read(flow.next_to_write()), (FrameType::Stdout, b"out".to_vec()));
    flow.cancel();
    assert_eq!(flow.wait_for_end(None), End::Stopped(ExecError::Cancelled));
}
