//! A clearsigned message: a header line, `Hash:` headers, the text with its dash-escaping, then an armored
//! signature over the text.

use super::sig::hash_name;

const BEGIN: &str = "-----BEGIN PGP SIGNED MESSAGE-----";
const SIGNATURE: &str = "-----BEGIN PGP SIGNATURE-----";

/// A clearsigned message taken apart.
pub(super) struct Clearsigned<'a> {
    /// The hash algorithms the `Hash:` headers name; empty when there are none, which allows any.
    hashes: Vec<&'a str>,
    /// The text as it was signed: dash-escaping undone, trailing spaces and tabs gone, lines joined by CR LF,
    /// without the line ending before the signature.
    pub(super) signed: Vec<u8>,
    /// The same text with lines joined by LF.
    pub(super) text: String,
    /// The armored signature, from its first line on.
    pub(super) armor: &'a str,
}

/// The line at the start of `rest`, without its line ending, and moves `rest` past it.
fn line<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let (line, after) = rest.split_once('\n')?;
    *rest = after;
    Some(line.strip_suffix('\r').unwrap_or(line))
}

impl<'a> Clearsigned<'a> {
    /// The parts of `message`, if it is framed as a clearsigned message.
    pub(super) fn parse(message: &'a str) -> Option<Self> {
        let mut rest = message;
        if line(&mut rest)? != BEGIN {
            return None;
        }
        let mut hashes = Vec::new();
        loop {
            let header = line(&mut rest)?;
            if header.is_empty() {
                break;
            }
            let names = header.strip_prefix("Hash:")?;
            hashes.extend(names.split(',').map(str::trim));
        }
        let mut lines = Vec::new();
        loop {
            let at = rest;
            let next = line(&mut rest)?;
            if next == SIGNATURE {
                let armor = at;
                let text = lines.join("\n");
                let signed = lines.join("\r\n").into_bytes();
                return Some(Self { hashes, signed, text, armor });
            }
            let next = match next.strip_prefix("- ") {
                Some(escaped) => escaped,
                // A line that starts with a dash must be escaped, so another is refused rather than guessed at.
                None if next.starts_with('-') => return None,
                None => next,
            };
            lines.push(next.trim_end_matches([' ', '\t']));
        }
    }

    /// Whether the `Hash:` headers allow a signature made with the OpenPGP hash algorithm `hash`.
    pub(super) fn allows(&self, hash: u8) -> bool {
        self.hashes.is_empty() || hash_name(hash).is_some_and(|name| self.hashes.contains(&name))
    }
}
