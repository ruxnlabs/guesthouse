//! The key a helper in the guest user's session answers to, for the helpers the app reaches itself.
//! Each start of a helper makes it a new one, in the guest, which only the helper and the guest's
//! agent have, and which the start's answer tells the app; so the agent's token never reaches the
//! user's session, and a key from an earlier start stops working. The key is kept in the slot's notes
//! folder, which only this user can open, where the app's other processes, as a command beside the
//! viewer, find it.
//!
//! Neither end ever sends the key: each shows the other it has it, as the guest's `helper-link.ps1`
//! says. The helper says a nonce; the app answers with its own and an HMAC-SHA256 under the key of
//! `caller HELPER-NONCE APP-NONCE`; the helper answers with one of `helper APP-NONCE HELPER-NONCE`;
//! and only then does the app say what it wants. So a program that took the helper's port while the
//! helper wasn't there learns nothing from the app and can't answer for the helper.

use crate::context::Context;
use crate::random::random_hex;
use guesthouse_daemon::slot::Slot;
use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

/// The key's and a nonce's length, in bytes, which travel in lowercase hex.
const KEY_BYTES: usize = 16;
/// The longest line of the proof: a nonce, a proof and a word after them.
const LONGEST_PROOF_LINE: usize = 128;
const HMAC_BLOCK: usize = 64;

#[derive(Clone, Debug)]
pub struct HelperKey(PathBuf);

/// The app's hold on the starts of one helper, until it is dropped.
pub struct StartHold {
    _held: File,
}

impl HelperKey {
    /// The key of the helper by that name, for the machine in the slot.
    pub fn of(context: &Context, slot: Option<Slot>, helper: &str) -> Self {
        Self(context.notes_folder(slot).join(format!("{helper}.key")))
    }

    /// A key kept in `file`, as a test keeps one.
    pub fn in_file(file: PathBuf) -> Self {
        Self(file)
    }

    /// The key the helper was last started with, if it was.
    pub fn read(&self) -> Option<String> {
        let key = fs::read_to_string(&self.0).ok()?.trim().to_owned();
        (!key.is_empty()).then_some(key)
    }

    /// Waits until no other of the app's processes is starting this helper, and holds its starts
    /// until the hold is dropped: a start's answer and the key kept from it go together, so the key
    /// kept is the one the guest's helper was last started with.
    pub fn hold_starts(&self) -> io::Result<StartHold> {
        self.folder()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.0.with_extension("key.lock"))?;
        flock(&file, FlockOperation::LockExclusive)?;
        Ok(StartHold { _held: file })
    }

    /// Keeps the key a start of the helper answered with, in place of the last one.
    pub fn keep(&self, key: &str) -> io::Result<()> {
        if !is_hex(key, KEY_BYTES) {
            return Err(io::Error::new(ErrorKind::InvalidData, "the helper's start gave no key"));
        }
        self.folder()?;
        // A name of its own, as another process may be writing one beside it.
        let part = self.0.with_extension(format!("key.{}.{}.part", std::process::id(), random_hex::<4>()));
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
        let written = writeln!(file, "{key}").and_then(|()| fs::rename(&part, &self.0));
        if written.is_err() {
            let _ = fs::remove_file(&part);
        }
        written
    }

    fn folder(&self) -> io::Result<()> {
        match self.0.parent() {
            Some(folder) => fs::DirBuilder::new().recursive(true).mode(0o700).create(folder),
            None => Ok(()),
        }
    }
}

fn is_hex(text: &str, bytes: usize) -> bool {
    text.len() == bytes * 2 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shows the helper at the other end of `stream` that this end has `key`, and checks that the
/// helper has it too, before anything else is said. `more` goes after the app's proof, as a word
/// the helper takes with it. The stream's own timeouts bound each step.
pub fn prove(stream: &mut (impl Read + Write), key: &str, more: Option<&str>) -> io::Result<()> {
    let refused = || io::Error::new(ErrorKind::ConnectionRefused, "the helper didn't show it has the key");
    let theirs = read_short_line(stream)?;
    if !is_hex(&theirs, KEY_BYTES) {
        return Err(refused());
    }
    let mine = random_hex::<KEY_BYTES>();
    let mut line = format!("{mine} {}", proof(key, &format!("caller {theirs} {mine}")));
    if let Some(more) = more {
        line = format!("{line} {more}");
    }
    stream.write_all(format!("{line}\n").as_bytes())?;
    let answer = read_short_line(stream)?;
    if !same(&answer, &proof(key, &format!("helper {mine} {theirs}"))) {
        return Err(refused());
    }
    Ok(())
}

/// One line of the proof, a byte at a time, as what the helper says next follows it.
fn read_short_line(stream: &mut impl Read) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8];
    loop {
        if stream.read(&mut byte)? == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "the other end closed the connection"));
        }
        match byte[0] {
            b'\n' => break,
            other if line.len() < LONGEST_PROOF_LINE => line.push(other),
            _ => return Err(io::Error::new(ErrorKind::InvalidData, "the helper's line is too long")),
        }
    }
    let line = String::from_utf8(line).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
    Ok(line.trim_end_matches('\r').to_owned())
}

/// Compared in a time that doesn't tell how much of it was right.
fn same(one: &str, other: &str) -> bool {
    one.len() == other.len() && one.bytes().zip(other.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
}

/// HMAC-SHA256 of `text` under `key`, in lowercase hex.
fn proof(key: &str, text: &str) -> String {
    hmac_sha256(key.as_bytes(), text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut block = [0u8; HMAC_BLOCK];
    if key.len() > HMAC_BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |with: u8| block.iter().map(|byte| byte ^ with).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(data).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().to_vec()
}

pub mod stand_in {
    //! The helper's end of the proof, for helpers stood in by tests and page shots.

    use super::*;
    use std::net::TcpStream;

    /// The helper's end, on a connection it took: what the caller said after its proof, once each
    /// end has shown the other it has the key; `None` otherwise.
    pub fn answer(stream: &mut TcpStream, key: &str) -> Option<Vec<String>> {
        let mine = random_hex::<KEY_BYTES>();
        stream.write_all(format!("{mine}\n").as_bytes()).ok()?;
        let line = read_short_line(stream).ok()?;
        let words: Vec<&str> = line.split(' ').collect();
        if words.len() < 2 || !same(words[1], &proof(key, &format!("caller {mine} {}", words[0]))) {
            return None;
        }
        stream
            .write_all(format!("{}\n", proof(key, &format!("helper {} {mine}", words[0]))).as_bytes())
            .ok()?;
        Some(words[2..].iter().map(|word| (*word).to_owned()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::io::{BufRead, BufReader};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::thread;
    use std::time::{Duration, Instant};

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn hmac_is_rfc_4231s() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        let long = hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First");
        let hex: String = long.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    #[test]
    fn the_key_kept_is_a_starts_and_only_this_user_can_read_it() {
        let scratch = Scratch::new();
        let key = HelperKey::in_file(scratch.path("notes/files.key"));
        assert_eq!(key.read(), None, "no start, no key");
        key.keep(KEY).unwrap();
        assert_eq!(key.read().as_deref(), Some(KEY));
        assert!(key.keep("not a key").is_err());
        assert!(key.keep(&KEY.to_uppercase()).is_err());
        assert_eq!(key.read().as_deref(), Some(KEY), "an answer without a key leaves the last");
        let mode = fs::metadata(scratch.path("notes/files.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let folder = fs::metadata(scratch.path("notes")).unwrap().permissions().mode();
        assert_eq!(folder & 0o777, 0o700, "a folder it had to make is this user's alone");
        let left: Vec<_> =
            fs::read_dir(scratch.path("notes")).unwrap().flatten().map(|entry| entry.file_name()).collect();
        assert_eq!(left, ["files.key"], "no part is left behind");
    }

    #[test]
    fn starts_of_one_helper_go_one_at_a_time() {
        let scratch = Scratch::new();
        let key = HelperKey::in_file(scratch.path("notes/files.key"));
        let held = key.hold_starts().unwrap();
        let other = fs::File::open(scratch.path("notes/files.key.lock")).unwrap();
        assert!(flock(&other, FlockOperation::NonBlockingLockExclusive).is_err(), "another start waits");
        drop(held);
        // A lock belongs to the open file, and a child that another test forks has a copy of every file
        // this process has open until it runs its program, so the lock can outlive the drop by that much.
        let deadline = Instant::now() + Duration::from_secs(3);
        while flock(&other, FlockOperation::NonBlockingLockExclusive).is_err() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(flock(&other, FlockOperation::NonBlockingLockExclusive).is_ok());
    }

    fn helper_with(key: &'static str) -> TcpStream {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            if let Some(more) = stand_in::answer(&mut stream, key) {
                stream.write_all(format!("heard {}\n", more.join(" ")).as_bytes()).unwrap();
            }
        });
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap()
    }

    #[test]
    fn each_end_shows_it_has_the_key_without_sending_it() {
        let mut stream = helper_with(KEY);
        prove(&mut stream, KEY, Some("side")).unwrap();
        let mut rest = String::new();
        stream.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "heard side\n", "what follows the proof is the helper's");
    }

    #[test]
    fn a_helper_without_the_key_is_told_nothing() {
        let mut stream = helper_with("ffffffffffffffffffffffffffffffff");
        // It closes on the app's proof, so the app hears no proof of the helper's.
        let failed = prove(&mut stream, KEY, None).unwrap_err();
        assert_eq!(failed.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn something_that_only_listens_learns_nothing_of_the_key() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let heard = thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            stream.write_all(b"00000000000000000000000000000000\n").unwrap();
            let mut said = String::new();
            BufReader::new(stream).read_line(&mut said).unwrap();
            said
        });
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        assert!(prove(&mut stream, KEY, None).is_err());
        let said = heard.join().unwrap();
        assert!(!said.contains(KEY), "{said}");
    }
}
