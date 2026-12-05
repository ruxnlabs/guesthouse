//! iSCSI's protocol data units: a 48-byte basic header, optional additional headers this target
//! skips, and a data segment padded to four bytes. Digests are never negotiated, so there are none.

use std::io::{self, Read, Write};

pub const BHS_LEN: usize = 48;
/// No task tag, as in a NOP-Out that wants no answer or a Data-In that wasn't asked for by R2T.
pub const NO_TAG: u32 = 0xFFFF_FFFF;

/// Opcodes from the initiator.
pub mod from {
    pub const NOP_OUT: u8 = 0x00;
    pub const SCSI_COMMAND: u8 = 0x01;
    pub const TASK: u8 = 0x02;
    pub const LOGIN: u8 = 0x03;
    pub const TEXT: u8 = 0x04;
    pub const DATA_OUT: u8 = 0x05;
    pub const LOGOUT: u8 = 0x06;
}

/// Opcodes from the target.
pub mod to {
    pub const NOP_IN: u8 = 0x20;
    pub const SCSI_RESPONSE: u8 = 0x21;
    pub const TASK_RESPONSE: u8 = 0x22;
    pub const LOGIN_RESPONSE: u8 = 0x23;
    pub const TEXT_RESPONSE: u8 = 0x24;
    pub const DATA_IN: u8 = 0x25;
    pub const LOGOUT_RESPONSE: u8 = 0x26;
    pub const R2T: u8 = 0x31;
    pub const REJECT: u8 = 0x3F;
}

/// The final bit, in byte 1 of most units.
pub const FINAL: u8 = 0x80;
const IMMEDIATE: u8 = 0x40;
const OPCODE: u8 = 0x3F;

/// A basic header.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Bhs(pub [u8; BHS_LEN]);

impl std::fmt::Debug for Bhs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bhs(opcode {:#04x}, itt {:#010x})", self.opcode(), self.itt())
    }
}

impl Bhs {
    /// A header from the target, with `opcode` and nothing else set.
    pub fn new(opcode: u8) -> Bhs {
        let mut bytes = [0u8; BHS_LEN];
        bytes[0] = opcode;
        Bhs(bytes)
    }

    pub fn opcode(&self) -> u8 {
        self.0[0] & OPCODE
    }

    pub fn immediate(&self) -> bool {
        self.0[0] & IMMEDIATE != 0
    }

    pub fn flags(&self) -> u8 {
        self.0[1]
    }

    pub fn set_flags(&mut self, flags: u8) -> &mut Bhs {
        self.0[1] = flags;
        self
    }

    #[cfg(test)]
    pub fn byte(&self, at: usize) -> u8 {
        self.0[at]
    }

    pub fn set_byte(&mut self, at: usize, value: u8) -> &mut Bhs {
        self.0[at] = value;
        self
    }

    /// The additional headers' length, in bytes.
    pub fn ahs_len(&self) -> usize {
        self.0[4] as usize * 4
    }

    pub fn data_len(&self) -> usize {
        u32::from_be_bytes([0, self.0[5], self.0[6], self.0[7]]) as usize
    }

    pub fn set_data_len(&mut self, length: usize) -> &mut Bhs {
        let bytes = (length as u32).to_be_bytes();
        self.0[5..8].copy_from_slice(&bytes[1..]);
        self
    }

    pub fn u32_at(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.0[at..at + 4].try_into().unwrap_or_default())
    }

    pub fn set_u32(&mut self, at: usize, value: u32) -> &mut Bhs {
        self.0[at..at + 4].copy_from_slice(&value.to_be_bytes());
        self
    }

    pub fn bytes(&self, at: usize, length: usize) -> &[u8] {
        &self.0[at..at + length]
    }

    pub fn set_bytes(&mut self, at: usize, value: &[u8]) -> &mut Bhs {
        self.0[at..at + value.len()].copy_from_slice(value);
        self
    }

    /// The initiator task tag, which ties an answer to its request.
    pub fn itt(&self) -> u32 {
        self.u32_at(16)
    }

    pub fn set_itt(&mut self, tag: u32) -> &mut Bhs {
        self.set_u32(16, tag)
    }
}

/// The padding after a data segment of `length` bytes.
pub fn padding(length: usize) -> usize {
    (4 - length % 4) % 4
}

/// Reads the next header, skipping its additional headers. `None` at a clean end of the stream.
pub fn read_header(reader: &mut impl Read) -> io::Result<Option<Bhs>> {
    let mut bytes = [0u8; BHS_LEN];
    match reader.read_exact(&mut bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let bhs = Bhs(bytes);
    skip(reader, bhs.ahs_len())?;
    Ok(Some(bhs))
}

/// Reads a data segment of `into.len()` bytes and its padding.
pub fn read_data(reader: &mut impl Read, into: &mut [u8]) -> io::Result<()> {
    reader.read_exact(into)?;
    skip(reader, padding(into.len()))
}

/// Reads and drops `length` bytes.
pub fn skip(reader: &mut impl Read, length: usize) -> io::Result<()> {
    let copied = io::copy(&mut reader.take(length as u64), &mut io::sink())?;
    if copied < length as u64 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Writes `bhs` with `data` as its data segment, which sets its length.
pub fn write(writer: &mut impl Write, mut bhs: Bhs, data: &[u8]) -> io::Result<()> {
    bhs.set_data_len(data.len());
    writer.write_all(&bhs.0)?;
    writer.write_all(data)?;
    writer.write_all(&[0u8; 3][..padding(data.len())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_goes_out_padded_and_comes_back() {
        let mut bhs = Bhs::new(to::TEXT_RESPONSE);
        bhs.set_flags(FINAL).set_itt(0x1234_5678).set_u32(24, 9);
        let mut wire = Vec::new();
        write(&mut wire, bhs, b"hello").unwrap();
        assert_eq!(wire.len(), 48 + 8);
        let mut reader = &wire[..];
        let read = read_header(&mut reader).unwrap().unwrap();
        assert_eq!(read.opcode(), to::TEXT_RESPONSE);
        assert_eq!(read.flags(), FINAL);
        assert_eq!(read.itt(), 0x1234_5678);
        assert_eq!(read.u32_at(24), 9);
        let mut data = vec![0; read.data_len()];
        read_data(&mut reader, &mut data).unwrap();
        assert_eq!(data, b"hello");
        assert!(reader.is_empty());
        assert!(read_header(&mut reader).unwrap().is_none());
    }

    #[test]
    fn additional_headers_are_skipped() {
        let mut bhs = Bhs::new(from::SCSI_COMMAND | IMMEDIATE);
        bhs.set_byte(4, 2);
        let mut wire = bhs.0.to_vec();
        wire.extend([0xAB; 8]);
        wire.extend([1, 2, 3, 4]);
        let mut reader = &wire[..];
        let read = read_header(&mut reader).unwrap().unwrap();
        assert!(read.immediate());
        assert_eq!(read.opcode(), from::SCSI_COMMAND);
        assert_eq!(reader, &[1, 2, 3, 4]);
    }
}
