//! The target driven over a real socket by a scripted initiator, as a host's initiator logs in
//! and uses a disk.

use super::*;
use crate::pdu::{Bhs, FINAL, NO_TAG, from, to};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::thread;

const TARGET: &str = "iqn.2026-12.com.ruxn.guesthouse:test";
const SECRET: &[u8] = b"0123456789abcdef";
const BLOCK: usize = 512;

struct Memory(Mutex<Vec<u8>>);

impl BlockDevice for Memory {
    fn block_size(&self) -> u32 {
        BLOCK as u32
    }

    fn blocks(&self) -> u64 {
        (self.0.lock().unwrap().len() / BLOCK) as u64
    }

    fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        let at = lba as usize * BLOCK;
        buffer.copy_from_slice(&self.0.lock().unwrap()[at..at + buffer.len()]);
        Ok(())
    }

    fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
        let at = lba as usize * BLOCK;
        self.0.lock().unwrap()[at..at + buffer.len()].copy_from_slice(buffer);
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

fn not_random(buffer: &mut [u8]) {
    for (at, byte) in buffer.iter_mut().enumerate() {
        *byte = (at * 37 + 11) as u8;
    }
}

fn config(chap: bool) -> Config {
    Config {
        target_name: TARGET.into(),
        address: "127.0.0.1:3260".into(),
        serial: "gh0001".into(),
        id: 42,
        chap: chap.then(|| Chap { user: "guesthouse".into(), secret: SECRET.to_vec() }),
        random: not_random,
    }
}

/// Starts a target with a 2 MiB disk on a socket of its own, and connects to it.
fn start(config: Config) -> (Initiator, thread::JoinHandle<Ended>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let target = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let device = Memory(Mutex::new(vec![0; 4096 * BLOCK]));
        serve(stream.try_clone().unwrap(), stream, &device, &config).unwrap()
    });
    let stream = TcpStream::connect(address).unwrap();
    (Initiator { stream, cmd_sn: 1, itt: 0, stat_sn: None }, target)
}

struct Initiator {
    stream: TcpStream,
    cmd_sn: u32,
    itt: u32,
    /// The last status number the target sent, to check each one is the next.
    stat_sn: Option<u32>,
}

type Keys = Vec<(String, String)>;

impl Initiator {
    fn send(&mut self, bhs: Bhs, data: &[u8]) {
        pdu::write(&mut self.stream, bhs, data).unwrap();
    }

    fn receive(&mut self) -> (Bhs, Vec<u8>) {
        let bhs = pdu::read_header(&mut self.stream).unwrap().expect("the target went");
        let mut data = vec![0; bhs.data_len()];
        pdu::read_data(&mut self.stream, &mut data).unwrap();
        let has_status = match bhs.opcode() {
            to::DATA_IN => bhs.flags() & 0x01 != 0,
            to::R2T => false,
            _ => true,
        };
        if has_status {
            let sn = bhs.u32_at(24);
            if let Some(last) = self.stat_sn {
                assert_eq!(sn, last.wrapping_add(1), "status numbers in order");
            }
            self.stat_sn = Some(sn);
        }
        (bhs, data)
    }

    fn next_itt(&mut self) -> u32 {
        self.itt += 1;
        self.itt
    }

    fn login(&mut self, stage: u8, next: Option<u8>, keys: &[(&str, &str)]) -> (Bhs, Keys) {
        let mut bhs = Bhs::new(from::LOGIN | 0x40);
        let flags = (stage << 2) | next.map_or(0, |next| 0x80 | next);
        bhs.set_flags(flags).set_bytes(8, &[0x40, 0, 0, 0, 0, 1]);
        let itt = self.next_itt();
        bhs.set_itt(itt).set_u32(24, self.cmd_sn);
        let keys: Keys = keys.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect();
        self.send(bhs, &text::encode(&keys));
        let (answer, data) = self.receive();
        assert_eq!(answer.opcode(), to::LOGIN_RESPONSE);
        assert_eq!(answer.itt(), itt);
        (answer, text::parse(&data))
    }

    /// Logs in to a normal session through CHAP and the operational stage.
    fn log_in(&mut self, secret: &[u8]) -> Result<Keys, u16> {
        let (answer, keys) = self.login(
            0,
            Some(1),
            &[
                ("InitiatorName", "iqn.1991-05.com.microsoft:test"),
                ("SessionType", "Normal"),
                ("TargetName", TARGET),
                ("AuthMethod", "CHAP,None"),
            ],
        );
        assert_eq!(answer.flags() & 0x80, 0, "not past security yet");
        assert_eq!(text::get(&keys, "TargetPortalGroupTag"), Some("1"));
        assert_eq!(text::get(&keys, "AuthMethod"), Some("CHAP"));
        let (_, keys) = self.login(0, None, &[("CHAP_A", "5")]);
        let id: u8 = text::get(&keys, "CHAP_I").unwrap().parse().unwrap();
        let challenge = text::binary(text::get(&keys, "CHAP_C").unwrap()).unwrap();
        let mut message = vec![id];
        message.extend(secret);
        message.extend(challenge);
        let response = text::hex(&md5::digest(&message));
        let (answer, _) = self.login(0, Some(1), &[("CHAP_N", "guesthouse"), ("CHAP_R", &response)]);
        let status = u16::from_be_bytes([answer.byte(36), answer.byte(37)]);
        if status != 0 {
            return Err(status);
        }
        assert_eq!(answer.flags(), 0x80 | 1, "on to the operational stage");
        let (answer, keys) = self.login(
            1,
            Some(3),
            &[
                ("HeaderDigest", "CRC32C,None"),
                ("DataDigest", "None"),
                ("MaxRecvDataSegmentLength", "65536"),
                ("MaxBurstLength", "262144"),
                ("FirstBurstLength", "65536"),
                ("InitialR2T", "No"),
                ("ImmediateData", "Yes"),
                ("X-com.microsoft.SecondaryLogin", "Yes"),
            ],
        );
        assert_eq!(answer.flags(), 0x80 | (1 << 2) | 3, "into the full feature phase");
        assert_eq!(answer.bytes(14, 2), &[0, 1], "a session handle");
        Ok(keys)
    }

    /// Sends a SCSI command; `write` is how many bytes it moves out, of which `immediate` come with it.
    fn command(&mut self, cdb: &[u8], expected: usize, write: bool, immediate: &[u8]) -> u32 {
        let mut bhs = Bhs::new(from::SCSI_COMMAND);
        bhs.set_flags(FINAL | if write { 0x20 } else { 0x40 });
        let itt = self.next_itt();
        bhs.set_itt(itt).set_u32(20, expected as u32).set_u32(24, self.cmd_sn);
        self.cmd_sn += 1;
        let mut padded = [0u8; 16];
        padded[..cdb.len()].copy_from_slice(cdb);
        bhs.set_bytes(32, &padded);
        self.send(bhs, immediate);
        itt
    }

    /// Reads a command's Data-In to its status, and gives the data and the status.
    fn data_in(&mut self, itt: u32) -> (Vec<u8>, u8, Vec<u8>) {
        let mut data = Vec::new();
        loop {
            let (bhs, segment) = self.receive();
            assert_eq!(bhs.itt(), itt);
            match bhs.opcode() {
                to::DATA_IN => {
                    assert_eq!(bhs.u32_at(40) as usize, data.len(), "offsets in order");
                    assert!(segment.len() <= 65536, "units no longer than the initiator takes");
                    data.extend(segment);
                    if bhs.flags() & 0x01 != 0 {
                        return (data, bhs.byte(3), Vec::new());
                    }
                }
                to::SCSI_RESPONSE => return (data, bhs.byte(3), segment),
                other => panic!("opcode {other:#04x} in a read"),
            }
        }
    }
}

fn read10(lba: u32, blocks: u16) -> Vec<u8> {
    let mut cdb = vec![0x28, 0];
    cdb.extend(lba.to_be_bytes());
    cdb.push(0);
    cdb.extend(blocks.to_be_bytes());
    cdb
}

#[test]
fn a_disk_logged_into_with_chap_is_read_and_written() {
    let (mut initiator, target) = start(config(true));
    let keys = initiator.log_in(SECRET).unwrap();
    assert_eq!(text::get(&keys, "HeaderDigest"), Some("None"));
    assert_eq!(text::get(&keys, "InitialR2T"), Some("Yes"));
    assert_eq!(text::get(&keys, "MaxRecvDataSegmentLength"), Some("262144"));
    assert_eq!(text::get(&keys, "X-com.microsoft.SecondaryLogin"), Some("NotUnderstood"));

    let itt = initiator.command(&[0x12, 0, 0, 0, 36], 36, false, &[]);
    let (inquiry, status, _) = initiator.data_in(itt);
    assert_eq!(status, 0);
    assert_eq!(&inquiry[16..32], b"Guesthouse drive");

    // 300 blocks: the first burst with the command, the rest by R2T in two Data-Outs.
    let pattern: Vec<u8> = (0..300 * BLOCK).map(|at| (at % 251) as u8).collect();
    let mut cdb = read10(10, 300);
    cdb[0] = 0x2A;
    let itt = initiator.command(&cdb, pattern.len(), true, &pattern[..65536]);
    let (r2t, _) = initiator.receive();
    assert_eq!(r2t.opcode(), to::R2T);
    assert_eq!((r2t.itt(), r2t.u32_at(40), r2t.u32_at(44)), (itt, 65536, (pattern.len() - 65536) as u32));
    let ttt = r2t.u32_at(20);
    for (part, range) in [65536..109568, 109568..pattern.len()].into_iter().enumerate() {
        let mut out = Bhs::new(from::DATA_OUT);
        out.set_flags(if part == 1 { FINAL } else { 0 }).set_itt(itt).set_u32(20, ttt);
        out.set_u32(36, part as u32).set_u32(40, range.start as u32);
        initiator.send(out, &pattern[range]);
    }
    let (response, sense) = initiator.receive();
    assert_eq!((response.opcode(), response.byte(3), response.itt()), (to::SCSI_RESPONSE, 0, itt));
    assert!(sense.is_empty());

    let itt = initiator.command(&read10(10, 300), pattern.len(), false, &[]);
    let (read, status, _) = initiator.data_in(itt);
    assert_eq!(status, 0);
    assert!(read == pattern, "what was written reads back");

    let itt = initiator.command(&read10(4095, 2), 1024, false, &[]);
    let (_, status, sense) = initiator.data_in(itt);
    assert_eq!(status, 0x02);
    assert_eq!((sense[2 + 2] & 0x0F, sense[2 + 12]), (0x05, 0x21), "LBA out of range");

    let mut ping = Bhs::new(from::NOP_OUT | 0x40);
    ping.set_flags(FINAL).set_itt(0x99).set_u32(20, NO_TAG).set_u32(24, initiator.cmd_sn);
    initiator.send(ping, b"ping");
    let (pong, echoed) = initiator.receive();
    assert_eq!((pong.opcode(), pong.itt(), echoed.as_slice()), (to::NOP_IN, 0x99, &b"ping"[..]));

    let mut logout = Bhs::new(from::LOGOUT | 0x40);
    logout.set_flags(FINAL).set_itt(0x77).set_u32(24, initiator.cmd_sn);
    initiator.send(logout, &[]);
    let (answer, _) = initiator.receive();
    assert_eq!((answer.opcode(), answer.byte(2)), (to::LOGOUT_RESPONSE, 0));
    assert_eq!(target.join().unwrap(), Ended::LoggedOut);
}

#[test]
fn a_wrong_chap_response_is_refused() {
    let (mut initiator, target) = start(config(true));
    assert_eq!(initiator.log_in(b"not the secret"), Err(0x0201));
    assert!(matches!(target.join().unwrap(), Ended::Refused(_)));
}

#[test]
fn another_target_name_is_not_found() {
    let (mut initiator, target) = start(config(true));
    let (answer, _) = initiator.login(
        0,
        Some(1),
        &[
            ("InitiatorName", "iqn.1991-05.com.microsoft:test"),
            ("TargetName", "iqn.2026-12.com.ruxn.guesthouse:other"),
            ("AuthMethod", "CHAP"),
        ],
    );
    assert_eq!((answer.byte(36), answer.byte(37)), (0x02, 0x03));
    assert!(matches!(target.join().unwrap(), Ended::Refused(_)));
}

#[test]
fn discovery_names_the_target_and_where_it_is() {
    let (mut initiator, target) = start(config(true));
    let (answer, _) = initiator.login(
        0,
        Some(3),
        &[
            ("InitiatorName", "iqn.1991-05.com.microsoft:test"),
            ("SessionType", "Discovery"),
            ("AuthMethod", "None"),
        ],
    );
    assert_eq!(answer.flags(), 0x80 | 3, "straight to the full feature phase");
    let mut ask = Bhs::new(from::TEXT);
    ask.set_flags(FINAL).set_itt(5).set_u32(20, NO_TAG).set_u32(24, initiator.cmd_sn);
    initiator.send(ask, b"SendTargets=All\0");
    let (answer, data) = initiator.receive();
    assert_eq!(answer.opcode(), to::TEXT_RESPONSE);
    let keys = text::parse(&data);
    assert_eq!(text::get(&keys, "TargetName"), Some(TARGET));
    assert_eq!(text::get(&keys, "TargetAddress"), Some("127.0.0.1:3260,1"));
    // A discovery session has no disk.
    let itt = initiator.command(&[0x00], 0, false, &[]);
    let (reject, _) = initiator.receive();
    assert_eq!(reject.opcode(), to::REJECT);
    assert_ne!(reject.itt(), itt);
    drop(initiator);
    assert_eq!(target.join().unwrap(), Ended::Closed);
}
