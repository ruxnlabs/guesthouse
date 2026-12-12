//! Lines, names and files on a connection with the host, as files.ps1's Wire had them.

use super::Failure;
use guesthouse_basics::text::{base64_decode, base64_encode};
use std::io::{self, ErrorKind, Read, Write};
use std::num::{IntErrorKind, ParseIntError};
use std::str::FromStr;

/// The longest line the host may send.
pub const LONGEST_LINE: usize = 64 << 10;
/// A file is copied in pieces of this many bytes.
const COPY_PIECE: usize = 1 << 20;

/// .NET's words for a request without a word it needs, and the others it said.
pub const NO_SUCH_WORD: &str = "Index was outside the bounds of the array.";
const NOT_BASE64: &str = "The input is not a valid Base-64 string as it contains a non-base 64 character, more than two padding characters, or an illegal character among the padding characters.";
const NOT_A_NUMBER: &str = "Input string was not in a correct format.";
const STREAM_ENDED: &str = "Unable to read beyond the end of the stream.";

/// Names travel in Base64, as they can hold spaces and any letter.
pub fn pack(text: &str) -> String {
    base64_encode(text.as_bytes())
}

/// Base64 as .NET's Convert.FromBase64String reads it: blanks anywhere are passed over, and what is
/// left is whole groups of four, with at most two `=` at the end. Text that isn't UTF-8 is read as
/// .NET reads it, with a stand-in for what isn't.
pub fn unpack(packed: &str) -> Result<String, Failure> {
    let letters: String = packed.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    let data = letters.trim_end_matches('=');
    if !letters.len().is_multiple_of(4) || letters.len() - data.len() > 2 || data.contains('=') {
        return Err(NOT_BASE64.into());
    }
    let bytes = base64_decode(data).ok_or(Failure::from(NOT_BASE64))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A whole number as .NET's Parse reads one: blanks around it and a sign are allowed.
pub fn number<T: FromStr<Err = ParseIntError>>(word: &str) -> Result<T, Failure> {
    let digits = word.trim_matches(|c: char| matches!(c, '\t'..='\r' | ' '));
    digits.parse().map_err(|error: ParseIntError| match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => {
            Failure(format!("Value was either too large or too small for an Int{}.", size_of::<T>() * 8))
        }
        _ => NOT_A_NUMBER.into(),
    })
}

/// One line, without its line end, of at most [`LONGEST_LINE`] bytes, or what came before the
/// other end closed. One byte at a time, as a file's bytes may follow the line.
pub fn read_line(stream: &mut impl Read) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if line.len() >= LONGEST_LINE => {
                return Err(io::Error::new(ErrorKind::InvalidData, "the request is too long"));
            }
            Ok(_) => line.push(byte[0]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

pub fn write(stream: &mut impl Write, text: &str) -> io::Result<()> {
    stream.write_all(text.as_bytes())
}

/// Copies `length` bytes, all of them or an error: nothing for a length below one.
pub fn copy(from: &mut impl Read, to: &mut impl Write, mut length: i64) -> io::Result<()> {
    let mut piece = vec![0u8; COPY_PIECE.min(length.max(0) as usize)];
    while length > 0 {
        let wanted = piece.len().min(length as usize);
        let read = match from.read(&mut piece[..wanted]) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, STREAM_ENDED)),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&piece[..read])?;
        length -= read as i64;
    }
    Ok(())
}
