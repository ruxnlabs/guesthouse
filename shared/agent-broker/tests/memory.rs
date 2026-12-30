//! What the broker holds for a client that doesn't read. This is a program of its own, as it goes by the memory
//! of all of it.

#![cfg(target_os = "linux")]

mod support;

use guesthouse_agent_proto::{Frame, FrameType, write_frame};
use std::io::Write;
use support::{End, WINDOW, exec, start};

#[test]
fn small_and_empty_frames_take_no_more_than_the_window_allows() {
    let (broker, mut guest) = start("small-frames");
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    let mut empty = Vec::new();
    write_frame(&mut empty, &Frame::new(FrameType::Stdout, command, Vec::new())).unwrap();
    let many = empty.repeat(4096);
    let before = own_memory();
    // A guest may say this for ever, as it costs no credit.
    for _ in 0..512 {
        guest.0.write_all(&many).unwrap();
    }
    // And this is what a program that writes single bytes may make of its window.
    let mut single = Vec::new();
    for byte in 0..WINDOW {
        let kind = if byte % 2 == 0 { FrameType::Stdout } else { FrameType::Stderr };
        write_frame(&mut single, &Frame::new(kind, command, vec![byte as u8])).unwrap();
    }
    guest.0.write_all(&single).unwrap();
    guest.finish(command);
    let taken = own_memory().saturating_sub(before);
    assert!(taken < 16 * 1024 * 1024, "{taken} bytes for {WINDOW} of output");

    let said = client.frames_until_quiet();
    let output = |kind| said.iter().filter(move |f| f.frame_type == kind).flat_map(|f| f.payload.clone());
    let byte = |first: usize| (first..WINDOW).step_by(2).map(|byte| byte as u8);
    assert!(output(FrameType::Stdout).eq(byte(0)) && output(FrameType::Stderr).eq(byte(1)));
    assert_eq!(said.last().unwrap().frame_type, FrameType::Result);
    broker.shutdown();
}

/// What this process holds of the PC's memory, the broker in it included.
fn own_memory() -> usize {
    let pages = std::fs::read_to_string("/proc/self/statm").unwrap();
    pages.split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096
}
