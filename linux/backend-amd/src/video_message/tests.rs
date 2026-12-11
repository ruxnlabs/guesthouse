use super::*;
use crate::video_ib::{self, ADDRESS};

/// What amdgpu says of its video ring: a command buffer starts on a multiple of 256 bytes.
const START: u32 = 256;
/// Where the guest's commands and message lie in these tests.
const COMMANDS_AT: u64 = 0x4_2000_1000;
const MESSAGE_AT: u64 = 0x4_2000_8000;
/// Mesa's IDs: a signature, and the decode buffer that follows an engine's info.
const SIGNATURE: u32 = 0x3000_0002;
const DECODE_BUFFER: u32 = 1;
/// Mesa's kinds of message and of buffer in one: a create, and the buffer that names the codec.
const MESSAGE_CREATE: u32 = 0;
const BUFFER_CREATE: u32 = 1;
const AV1: u32 = 0x13;

/// Guest memory: dwords from `base`, and nothing outside them.
struct Guest {
    base: u64,
    words: Vec<u32>,
}

impl Guest {
    fn read(&self) -> impl FnMut(&Ib, &mut [u32]) -> Option<()> + '_ {
        move |ib, room| {
            let start = usize::try_from(ib.address.checked_sub(self.base)? / 4).ok()?;
            let from = self.words.get(start..start + room.len())?;
            (size_of_val(room) <= ib.bytes as usize).then(|| room.copy_from_slice(from))
        }
    }
}

/// A decode command as Mesa writes one: the signature, the engine's info, the decode buffer with
/// the message's address and flags.
fn decode_commands(message: u64, flags: u32) -> Vec<u32> {
    let mut words = vec![16, SIGNATURE, 0, 0, 16, ENGINE_INFO, ENGINE_DECODE, 0x60];
    words.extend([0x60, DECODE_BUFFER, flags, (message >> 32) as u32, message as u32]);
    words.resize(8 + 0x60 / 4, 0);
    words
}

/// A create message for AV1: a header, one index entry, and the codec's buffer after them.
fn create_message() -> Vec<u32> {
    let mut words = vec![24 + 16, 0, 1, MESSAGE_CREATE, 0x55, 0];
    words.extend([BUFFER_CREATE, 0x40, 0x20, 0]);
    words.resize(0x40 / 4, 0);
    words.extend([AV1, 1920, 1088, 0, 0, 0, 0, 0]);
    words[1] = (words.len() * 4) as u32;
    words
}

/// Guest memory with `commands` at [`COMMANDS_AT`] and `message` at [`MESSAGE_AT`].
fn memory(commands: &[u32], message: &[u32]) -> Guest {
    let mut words = vec![0u32; ((MESSAGE_AT - COMMANDS_AT) / 4) as usize];
    words[..commands.len()].copy_from_slice(commands);
    words.extend_from_slice(message);
    Guest { base: COMMANDS_AT, words }
}

fn copy(guest: &Guest, commands: &[u32], copied: &mut Copied) -> io::Result<()> {
    let ib = Ib { address: COMMANDS_AT, bytes: size_of_val(commands) as u32 };
    copy_video_commands(&[ib], START, copied, guest.read())
}

/// What place `slot` holds once written: the copy with its pointers into that place.
fn written(copied: &Copied, slot: usize) -> Vec<u32> {
    let mut words = copied.words().to_vec();
    for (at, word) in copied.pointed(slot) {
        words[at] = word;
    }
    words
}

/// amdgpu's checks of a message before it reads a create's codec (`vcn_v4_0_dec_msg`), on a
/// message at `address` in a buffer that ends at `end`, and the codec it finds, if any.
fn amdgpus_reading(
    place: &[u32],
    place_at: u64,
    address: u64,
    end: u64,
) -> Result<Option<u32>, &'static str> {
    if address & 7 != 0 {
        return Err("VCN messages must be 8 byte aligned!");
    }
    if end - address < 16 {
        return Err("VCN messages must be at least 4 DWORDs!");
    }
    let msg = &place[((address - place_at) / 4) as usize..];
    if u64::from(msg[1]) > end - address {
        return Err("VCN message header does not fit in BO!");
    }
    if msg[3] != MESSAGE_CREATE {
        return Ok(None);
    }
    let (length, buffers) = (msg[1] / 4, msg[2]);
    if length < 6 || buffers > (length - 6) / 4 {
        return Err("Invalid VCN message!");
    }
    let mut codec = None;
    for entry in msg[6..].as_chunks::<4>().0.iter().take(buffers as usize) {
        if entry[0] != BUFFER_CREATE {
            continue;
        }
        let end_of_buffer = u64::from(entry[1]) + u64::from(entry[2]);
        if entry[2] < 4 || end_of_buffer > end - address {
            return Err("VCN message buffer exceeds BO bounds!");
        }
        codec = Some(msg[(entry[1] / 4) as usize]);
    }
    Ok(codec)
}

#[test]
fn a_decode_commands_message_is_found_where_amdgpu_finds_it() {
    let commands = decode_commands(MESSAGE_AT, 1);
    assert_eq!(decode_message(&commands), Some((11, MESSAGE_AT)));
    // Encode commands, a decode buffer whose message isn't given, and a walk that stops early.
    let mut encode = decode_commands(MESSAGE_AT, 1);
    encode[6] = 2;
    assert_eq!(decode_message(&encode), None);
    assert_eq!(decode_message(&decode_commands(MESSAGE_AT, 0)), None);
    let mut short = decode_commands(MESSAGE_AT, 1);
    short[0] = 4;
    assert_eq!(decode_message(&short), None);
    // Commands cut off before the address, and nothing at all.
    assert_eq!(decode_message(&commands[..10]), None);
    assert_eq!(decode_message(&[]), None);
}

#[test]
fn a_message_is_copied_after_the_commands_and_the_copy_points_at_it_in_each_place() {
    let (commands, message) = (decode_commands(MESSAGE_AT, 1), create_message());
    let guest = memory(&commands, &message);
    let mut copied = Copied::default();
    copy(&guest, &commands, &mut copied).unwrap();

    // The commands run from the daemon's buffer as before, as the guest wrote them.
    assert_eq!(copied.runs(), [Ib { address: ADDRESS, bytes: size_of_val(&commands[..]) as u32 }]);
    assert_eq!(copied.buffers().next().unwrap(), &commands[..]);
    // The message is after them, at the next 256 bytes, as the guest wrote it.
    let at = 256 / 4;
    assert_eq!(&copied.words()[at..at + message.len()], &message[..]);

    for slot in [0, 3, video_ib::SLOTS - 1] {
        let place_at = ADDRESS + (slot * video_ib::BYTES) as u64;
        let words = written(&copied, slot);
        let pointed = (u64::from(words[11]) << 32) | u64::from(words[12]);
        assert_eq!(pointed, place_at + 256, "slot {slot}");
        // amdgpu takes it, and finds the codec that has it keep the work on the first instance.
        let end = ADDRESS + (video_ib::SLOTS * video_ib::BYTES) as u64;
        assert_eq!(amdgpus_reading(&words, place_at, pointed, end), Ok(Some(AV1)));
        // Nothing else changed.
        let mut unpointed = words.clone();
        unpointed[11..13].copy_from_slice(&commands[11..13]);
        assert_eq!(unpointed, copied.words());
    }
}

#[test]
fn a_message_is_copied_as_far_as_its_index_reaches() {
    let commands = decode_commands(MESSAGE_AT, 1);
    let mut message = create_message();
    // The codec's buffer is said to be longer than the message's own length.
    message[8] = 0x60;
    message.resize(0x40 / 4 + 0x60 / 4, 7);
    let guest = memory(&commands, &message);
    let mut copied = Copied::default();
    copy(&guest, &commands, &mut copied).unwrap();
    assert_eq!(&copied.words()[64..], &message[..]);
}

/// A Direct3D 11 decode buffer from AMD's Windows driver (32.0.32015.12012, R9700, H.264), as the
/// daemon logged it: a decode engine's info and decode buffer, then a second decode engine's info
/// with parameter 0xA after it, whose dwords aren't a message's address.
const DIRECT3D_11: [u32; 49] = [
    0x10,
    0x3000_0001,
    0x3,
    0x9c,
    0x8c,
    0x1,
    0x10_0a0d,
    0x2,
    0x5_0080,
    0x0,
    0x0,
    0x3,
    0x2ba0_0000,
    0x3,
    0x12e2_0000,
    0x3,
    0xb7c_0000,
    0x3,
    0x2c60_0000,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x2,
    0x5_0800,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x0,
    0x10,
    0x3000_0001,
    0x3,
    0x28,
    0x18,
    0xa,
    0x3,
    0x12e2_0000,
    0x3,
    0x246b_0000,
];

#[test]
fn only_the_message_amdgpu_reads_is_taken_the_first_decode_engines() {
    assert_eq!(decode_message(&DIRECT3D_11), Some((7, 0x2_0005_0080)));
    // A second decode command in one buffer is never read by amdgpu, and isn't copied.
    let mut commands = decode_commands(MESSAGE_AT, 1);
    commands.extend(decode_commands(0x9000_0000, 1));
    assert_eq!(decode_message(&commands), Some((11, MESSAGE_AT)));
    // A decode engine whose next parameter isn't the decode buffer names no message.
    let mut other = decode_commands(MESSAGE_AT, 1);
    other[9] = 0xa;
    assert_eq!(decode_message(&other), None);
}

#[test]
fn each_command_buffer_gets_its_own_copy() {
    let (first, second) = (decode_commands(MESSAGE_AT, 1), decode_commands(MESSAGE_AT + 0x100, 1));
    let mut message = create_message();
    message.resize(0x100 / 4, 0);
    let mut other = create_message();
    other[4] = 0x66;
    message.extend(&other);
    let mut commands = first.clone();
    commands.resize(0x1000 / 4, 0);
    commands.extend(&second);
    let guest = memory(&commands, &message);
    let ibs = [
        Ib { address: COMMANDS_AT, bytes: size_of_val(&first[..]) as u32 },
        Ib { address: COMMANDS_AT + 0x1000, bytes: size_of_val(&second[..]) as u32 },
    ];
    let mut copied = Copied::default();
    copy_video_commands(&ibs, START, &mut copied, guest.read()).unwrap();
    let words = written(&copied, 0);
    let first_at = (u64::from(words[11]) << 32) | u64::from(words[12]);
    let second_at = (u64::from(words[64 + 11]) << 32) | u64::from(words[64 + 12]);
    assert_eq!((first_at, second_at), (ADDRESS + 512, ADDRESS + 768));
    assert_eq!((words[128 + 4], words[192 + 4]), (0x55, 0x66));
}

#[test]
fn a_message_the_daemon_cannot_copy_is_not_run() {
    let commands = decode_commands(0x9000_0000, 1);
    let guest = memory(&commands, &create_message());
    let mut copied = Copied::default();
    let error = copy(&guest, &commands, &mut copied).unwrap_err().to_string();
    assert_eq!(error, "its decode message at 0x90000000 is not in guest pages the daemon can read");

    // One longer than a place holds.
    let commands = decode_commands(MESSAGE_AT, 1);
    let mut message = create_message();
    message[1] = video_ib::BYTES as u32;
    message.resize(video_ib::BYTES / 4, 0);
    let guest = memory(&commands, &message);
    let error = copy(&guest, &commands, &mut copied).unwrap_err().to_string();
    assert_eq!(error, "its decode message at 0x420008000 is more than the daemon's buffer holds");

    // An index entry whose end no u32 holds.
    let mut message = create_message();
    message[7] = u32::MAX;
    let guest = memory(&commands, &message);
    let error = copy(&guest, &commands, &mut copied).unwrap_err().to_string();
    assert_eq!(error, "its decode message at 0x420008000 is longer than any buffer");
}

#[test]
fn encode_commands_are_copied_with_nothing_more() {
    let mut commands = decode_commands(MESSAGE_AT, 1);
    commands[6] = 2;
    let guest = memory(&commands, &[]);
    let mut copied = Copied::default();
    copy(&guest, &commands, &mut copied).unwrap();
    assert_eq!(copied.words(), &commands[..]);
    assert_eq!(copied.pointed(0).count(), 0);
}
