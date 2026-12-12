//! The viewer's helpers, which run in the user's session while a viewer is open, as this program in
//! place of their scripts: `guesthouse-guest.exe viewer NAME`. The session's helper starts one where
//! it was asked to start or run the script of the same name (`-File "...\Guesthouse\NAME.ps1"`), with
//! the same input, so the host and the agent's `session.ps1` ask for them as before, and a guest whose
//! session helper is from before this runs the scripts.
//!
//! Each listens on its port and answers only a caller that shows it has the key its start wrote it
//! first, which is new at each start, and has been shown this end has it too: `helper-link.ps1` says
//! how, and the host's end is `helper_key.rs`. The proof is HMAC-SHA256 under the key:
//!   helper: NONCE    caller: "CALLER-NONCE PROOF(caller NONCE CALLER-NONCE)"    helper: "PROOF(helper CALLER-NONCE NONCE)"
//! Nonces are 16 random bytes and proofs 32, both in lowercase hex.

use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

/// The scripts this program does itself, by name: the session's helper runs it in their place.
pub const BUILTIN: [&str; 5] = ["clipboard", "window-size", "files", "app-windows", "idle-input"];
/// The longest line of the proof.
const LONGEST_PROOF_LINE: usize = 256;
const HMAC_BLOCK: usize = 64;

/// The helper this program does in place of the script that PowerShell's arguments run, if any:
/// only a script by one of [`BUILTIN`]'s names in Guesthouse's own folder.
pub fn builtin(arguments: &str) -> Option<&'static str> {
    let at = arguments.find("-File ")? + "-File ".len();
    let rest = arguments[at..].trim_start();
    let file = match rest.strip_prefix('"') {
        Some(quoted) => &quoted[..quoted.find('"')?],
        None => rest.split(' ').next()?,
    };
    let (folder, name) = file.rsplit_once('\\')?;
    if !folder.to_ascii_lowercase().ends_with(r"\guesthouse") {
        return None;
    }
    let name = name.strip_suffix(".ps1")?;
    BUILTIN.iter().copied().find(|builtin| builtin.eq_ignore_ascii_case(name))
}

/// HMAC-SHA256 of the text under the key, in lowercase hex.
pub fn proof(key: &str, text: &str) -> String {
    let mut block = [0u8; HMAC_BLOCK];
    if key.len() > HMAC_BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key.as_bytes()));
    } else {
        block[..key.len()].copy_from_slice(key.as_bytes());
    }
    let pad = |with: u8| block.iter().map(|byte| byte ^ with).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(text.as_bytes()).finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    hex(&outer)
}

/// Whether a proof is the one for the text, compared in a time that doesn't tell how much of it was.
pub fn proof_holds(key: &str, text: &str, given: &str) -> bool {
    let wanted = proof(key, text);
    wanted.len() == given.len()
        && wanted.bytes().zip(given.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_nonce(word: &str) -> bool {
    word.len() == 32 && word.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A connection to a helper, whose reads and writes all end within one deadline for the whole of it,
/// and whose reads take no more than they are allowed: a caller can't hold up or fill up the helper.
pub struct Link {
    stream: TcpStream,
    until: Instant,
    pending: Vec<u8>,
    ended: bool,
}

impl Link {
    pub fn new(stream: TcpStream, within: Duration) -> Self {
        Link { stream, until: Instant::now() + within, pending: Vec::new(), ended: false }
    }

    /// The time left, or None once it is up.
    fn left(&self) -> Option<Duration> {
        self.until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
    }

    /// Reads more: false at the end of the connection, the deadline or an error.
    fn more(&mut self) -> bool {
        let Some(left) = self.left() else { return false };
        if self.stream.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        let mut buffer = [0u8; 65536];
        match self.stream.read(&mut buffer) {
            Ok(0) => {
                self.ended = true;
                false
            }
            Ok(read) => {
                self.pending.extend_from_slice(&buffer[..read]);
                true
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => true,
            Err(_) => false,
        }
    }

    /// One line, without its line end, of at most `most` bytes; None otherwise.
    pub fn read_line(&mut self, most: usize) -> Option<String> {
        let mut looked = 0;
        loop {
            if let Some(end) =
                self.pending[looked..].iter().position(|&byte| byte == b'\n').map(|at| at + looked)
            {
                if end > most {
                    return None;
                }
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let text = String::from_utf8_lossy(&line[..end]).into_owned();
                return Some(text.trim_end_matches('\r').to_owned());
            }
            looked = self.pending.len();
            if self.pending.len() > most || !self.more() {
                return None;
            }
        }
    }

    /// Writes the text whole before the deadline: false otherwise.
    pub fn send(&mut self, text: &str) -> bool {
        self.send_bytes(text.as_bytes())
    }

    pub fn send_bytes(&mut self, bytes: &[u8]) -> bool {
        let Some(left) = self.left() else { return false };
        self.stream.set_write_timeout(Some(left)).is_ok() && self.stream.write_all(bytes).is_ok()
    }

    /// The helper's end, on a connection it took: true once the caller has shown it has the key, and
    /// has been shown this end has it too.
    pub fn confirm_caller(&mut self, key: &str, nonce: &str) -> bool {
        if !self.send(&format!("{nonce}\n")) {
            return false;
        }
        let Some(line) = self.read_line(LONGEST_PROOF_LINE) else { return false };
        let words: Vec<&str> = line.split(' ').collect();
        let [theirs, given] = words[..] else { return false };
        if !is_nonce(theirs) || !proof_holds(key, &format!("caller {nonce} {theirs}"), given) {
            return false;
        }
        self.send(&format!("{}\n", proof(key, &format!("helper {theirs} {nonce}"))))
    }
}

/// The key a helper's start wrote it first, on its input: None for one too short to be a key.
pub fn key_from(input: &str) -> Option<String> {
    let key = input.lines().next().unwrap_or("").trim();
    (key.len() >= 32).then(|| key.to_owned())
}
