//! What the service hands a guest's viewer: which machine, and the guest's sockets the service
//! connected ([`super::HvStream::share_with`]), as the viewer may not connect to a VM itself. It
//! goes down the viewer's standard input as records, each a u32 length and a [`Handoff`]: the
//! first as the viewer starts, with whichever sockets were ready, then one for each socket that
//! comes later (a Linux guest's presenter starts late in its boot; a Windows guest's session
//! helper only once someone has signed in). The pipe closes when nothing more will come.
//!
//! A hand-over, little endian: "GHVH", a u16 version, the VM's runtime ID (16 bytes), the
//! machine's name (u16 length, UTF-8), then the guest's screen socket and the session helper's
//! (each a u32 length and the protocol information; 0 for none).

use std::io::Read;

/// The most bytes of one socket's protocol information this takes (a WSAPROTOCOL_INFOW is 628).
const MOST_SHARED: usize = 4096;
/// The most bytes of one record: two sockets' information and a name.
const MOST_RECORD: usize = 2 * MOST_SHARED + 64 * 1024 + 64;
const MAGIC: &[u8; 4] = b"GHVH";
const VERSION: u16 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub vm: u128,
    pub name: String,
    /// The guest's screen: a Linux guest's presenter or a Windows guest's display driver.
    pub screen: Option<Vec<u8>>,
    /// A Windows guest's session helper, when it answered.
    pub helper: Option<Vec<u8>>,
}

impl Handoff {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend(self.vm.to_le_bytes());
        let name = &self.name.as_bytes()[..self.name.len().min(u16::MAX as usize)];
        bytes.extend((name.len() as u16).to_le_bytes());
        bytes.extend(name);
        for shared in [self.screen.as_ref(), self.helper.as_ref()] {
            let shared = shared.map_or(&[][..], Vec::as_slice);
            bytes.extend((shared.len() as u32).to_le_bytes());
            bytes.extend(shared);
        }
        bytes
    }

    /// As a record of the viewer's input: its length, then itself.
    pub fn record(&self) -> Vec<u8> {
        let body = self.encode();
        let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
        bytes.extend(body);
        bytes
    }

    /// The next record from `input`, or `None` once it has closed between records.
    pub fn read_record(input: &mut impl Read) -> Result<Option<Self>, String> {
        let mut length = [0u8; 4];
        match input.read_exact(&mut length) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error.to_string()),
        }
        let length = u32::from_le_bytes(length) as usize;
        if length > MOST_RECORD {
            return Err("a hand-over too long".into());
        }
        let mut body = vec![0u8; length];
        input.read_exact(&mut body).map_err(|error| format!("a hand-over cut short: {error}"))?;
        Self::decode(&body).map(Some)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut at = 0usize;
        let mut take = |count: usize| -> Result<&[u8], String> {
            let piece = bytes.get(at..at + count).ok_or("the hand-over ends early")?;
            at += count;
            Ok(piece)
        };
        if take(4)? != MAGIC {
            return Err("not a hand-over".into());
        }
        let version = u16::from_le_bytes(take(2)?.try_into().expect("two"));
        if version != VERSION {
            return Err(format!("a hand-over of version {version}, and this is {VERSION}"));
        }
        let vm = u128::from_le_bytes(take(16)?.try_into().expect("sixteen"));
        let name_length = u16::from_le_bytes(take(2)?.try_into().expect("two")) as usize;
        let name = String::from_utf8(take(name_length)?.to_vec()).map_err(|_| "the name isn't UTF-8")?;
        let mut shared = || -> Result<Option<Vec<u8>>, String> {
            let length = u32::from_le_bytes(take(4)?.try_into().expect("four")) as usize;
            if length > MOST_SHARED {
                return Err("a socket's information is too long".into());
            }
            Ok(Some(take(length)?.to_vec()).filter(|shared| !shared.is_empty()))
        };
        let screen = shared()?;
        let helper = shared()?;
        Ok(Self { vm, name, screen, helper })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hand_over_comes_back_as_it_went() {
        let handoff = Handoff {
            vm: 0xB785_4F45,
            name: "win".into(),
            screen: Some(vec![1; 628]),
            helper: Some(vec![2; 628]),
        };
        assert_eq!(Handoff::decode(&handoff.encode()), Ok(handoff.clone()));
        let linux = Handoff { helper: None, ..handoff.clone() };
        assert_eq!(Handoff::decode(&linux.encode()), Ok(linux));
        let booting = Handoff { screen: None, helper: None, ..handoff };
        assert_eq!(Handoff::decode(&booting.encode()), Ok(booting));
    }

    #[test]
    fn records_follow_one_another_until_the_input_closes() {
        let first = Handoff { vm: 7, name: "gpudesk".into(), screen: None, helper: None };
        let later = Handoff { screen: Some(vec![3; 628]), ..first.clone() };
        let mut input = first.record();
        input.extend(later.record());
        let mut input = input.as_slice();
        assert_eq!(Handoff::read_record(&mut input), Ok(Some(first)));
        assert_eq!(Handoff::read_record(&mut input), Ok(Some(later)));
        assert_eq!(Handoff::read_record(&mut input), Ok(None));
    }

    #[test]
    fn what_isnt_one_is_refused() {
        assert!(Handoff::decode(b"GHVH").is_err());
        assert!(Handoff::decode(b"nope").is_err());
        let mut long = Handoff { vm: 1, name: "x".into(), screen: Some(vec![0; 8]), helper: None }.encode();
        let at = long.len() - 8 - 4 - 4;
        long[at..at + 4].copy_from_slice(&(MOST_SHARED as u32 + 1).to_le_bytes());
        assert!(Handoff::decode(&long).is_err());
        let mut cut = Handoff { vm: 1, name: "x".into(), screen: None, helper: None }.record();
        cut.pop();
        assert!(Handoff::read_record(&mut cut.as_slice()).is_err());
        let huge = (MOST_RECORD as u32 + 1).to_le_bytes();
        assert!(Handoff::read_record(&mut huge.as_slice()).is_err());
    }
}
