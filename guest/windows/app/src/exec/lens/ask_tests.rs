use super::*;
use std::collections::VecDeque;

fn names(addrs: &[u64]) -> Ask {
    let module = AskedModule { base: 0x1000, size: 0x100, path: r"C:\game\game.exe".to_owned() };
    Ask::Names { addrs: addrs.to_vec(), modules: vec![module], pdb_paths: vec![r"C:\game".to_owned()] }
}

fn thread(pid: u32) -> CapturedThread {
    CapturedThread { pid, proc_name: "game.exe".into(), tid: 7, frames: vec!["game.exe!Tick".into()] }
}

fn dump(pid: u32) -> DumpTold {
    DumpTold {
        path: r"C:\Users\u\AppData\Local\CrashDumps\game.exe.42.dmp".into(),
        pid,
        proc_name: "game.exe".into(),
        exception_code: Some(0xC000_0005),
        frames: vec!["game.exe!Crash".into()],
    }
}

/// Reads frames from what `pieces` made of it.
fn over_the_pipe(said: &[u8], most: usize) -> Option<Vec<u8>> {
    let mut frames: VecDeque<Frame> = pieces(said)
        .map(|piece| Frame { kind: FrameType::Data, stream_id: 1, payload: piece.to_vec() })
        .collect();
    gather(most, || frames.pop_front())
}

#[test]
fn a_question_comes_out_as_it_went_in() {
    let threads = Ask::Threads { pids: vec![42, 43], hold_until_ms: 1_700_000_000_000, pdb_paths: vec![] };
    let dump = Ask::Dump { pids: vec![42], since_ms: 1_735_340_000_000, pdb_paths: vec![] };
    for ask in [names(&[0x1010, u64::MAX]), threads, dump] {
        assert_eq!(Ask::decode(&ask.encode()), Some(ask));
    }
    assert_eq!(Ask::decode(b"{}"), None);
    assert_eq!(Ask::decode(b"not json"), None);
}

#[test]
fn an_answer_to_what_was_asked_is_taken() {
    let told = Told::Names(vec![Some("game.exe!Tick (game.cpp:12)".into()), None]);
    assert_eq!(names(&[1, 2]).answer(&told.encode()), Some(told));

    assert_eq!(names(&[1, 2]).answer(&Told::NoFolder.encode()), Some(Told::NoFolder));

    let ask = Ask::Threads { pids: vec![42], hold_until_ms: 0, pdb_paths: vec![] };
    assert_eq!(ask.answer(&Told::NoFolder.encode()), None);
    let told = Told::Threads(vec![thread(42)]);
    assert_eq!(ask.answer(&told.encode()), Some(told));

    let ask = Ask::Dump { pids: vec![42], since_ms: 0, pdb_paths: vec![] };
    for told in [Told::Dump(None), Told::Dump(Some(dump(42)))] {
        assert_eq!(ask.answer(&told.encode()), Some(told));
    }
}

#[test]
fn an_answer_with_another_number_of_names_is_not_taken() {
    let told = Told::Names(vec![Some("a!b".into())]).encode();
    assert_eq!(names(&[1, 2]).answer(&told), None);
    assert_eq!(names(&[]).answer(&told), None);
}

#[test]
fn a_dump_or_a_thread_of_another_process_is_not_taken() {
    let ask = Ask::Dump { pids: vec![42], since_ms: 0, pdb_paths: vec![] };
    assert_eq!(ask.answer(&Told::Dump(Some(dump(4242))).encode()), None);
    let ask = Ask::Threads { pids: vec![42], hold_until_ms: 0, pdb_paths: vec![] };
    assert_eq!(ask.answer(&Told::Threads(vec![thread(42), thread(4242)]).encode()), None);
}

#[test]
fn an_answer_that_is_not_plain_text_within_the_limits_is_not_taken() {
    let ask = names(&[1]);
    let long = "x".repeat(MAX_NAME_BYTES + 1);
    for name in [json!("line\nbreak"), json!("nul\0"), json!("\u{1b}[31m"), json!(long), json!(5)] {
        assert_eq!(ask.answer(json!({ "names": [name] }).to_string().as_bytes()), None, "{name}");
    }
    for answer in ["", "{}", "[]", "{\"names\":null}", "{\"dump\":{}}"] {
        assert_eq!(ask.answer(answer.as_bytes()), None, "{answer}");
        let dump = Ask::Dump { pids: vec![42], since_ms: 0, pdb_paths: vec![] };
        assert_eq!(dump.answer(answer.as_bytes()), None, "{answer}");
    }
    let frames = vec!["a!b"; MAX_FRAMES + 1];
    let threads = json!({ "threads": [{ "pid": 42, "proc": "a", "tid": 1, "frames": frames }] });
    let ask = Ask::Threads { pids: vec![42], hold_until_ms: 0, pdb_paths: vec![] };
    assert_eq!(ask.answer(threads.to_string().as_bytes()), None);
}

#[test]
fn a_name_the_worker_finds_too_long_or_odd_is_cut_to_what_is_taken() {
    let name = format!("game.exe!{}\n", "\u{4e2d}".repeat(MAX_NAME_BYTES));
    let Some(Told::Names(told)) = names(&[1]).answer(&Told::Names(vec![Some(name)]).encode()) else {
        panic!("the answer was refused");
    };
    let told = told[0].as_deref().unwrap();
    assert!(told.starts_with("game.exe!\u{4e2d}") && told.len() <= MAX_NAME_BYTES);
}

#[test]
fn what_is_longer_than_a_frame_is_put_back_together_up_to_the_limit() {
    let said = vec![b'x'; MAX_PAYLOAD_LEN * 2 + 5];
    assert_eq!(over_the_pipe(&said, said.len()), Some(said.clone()));
    assert_eq!(over_the_pipe(&said, said.len() - 1), None);
    assert_eq!(over_the_pipe(b"", 0), Some(Vec::new()));
}

#[test]
fn an_answer_without_its_end_or_of_another_kind_is_none() {
    let data = Frame { kind: FrameType::Data, stream_id: 1, payload: b"{}".to_vec() };
    let mut cut = vec![data.clone()].into_iter();
    assert_eq!(gather(100, || cut.next()), None);
    let other = Frame { kind: FrameType::Stdout, stream_id: 1, payload: b"{}".to_vec() };
    let mut mixed = vec![data, other].into_iter();
    assert_eq!(gather(100, || mixed.next()), None);
}
