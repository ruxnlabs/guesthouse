//! What the service hands a guest's viewer when it starts it: which machine, and the guest's
//! sockets the service connected ([`super::HvStream::share_with`]), as the viewer may not connect
//! to a VM itself. It goes down the viewer's standard input once, then the pipe closes.
//!
//! Little endian: "GHVH", a u16 version, the VM's runtime ID (16 bytes), the machine's name
//! (u16 length, UTF-8), then the guest's screen socket and the session helper's (each a u32
//! length and the protocol information; 0 for none, which only the helper's may be).

/// The most bytes of one socket's protocol information this takes (a WSAPROTOCOL_INFOW is 628).
const MOST_SHARED: usize = 4096;
const MAGIC: &[u8; 4] = b"GHVH";
const VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub vm: u128,
    pub name: String,
    /// The guest's screen: a Linux guest's presenter or a Windows guest's display driver.
    pub screen: Vec<u8>,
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
        for shared in [Some(&self.screen), self.helper.as_ref()] {
            let shared = shared.map_or(&[][..], Vec::as_slice);
            bytes.extend((shared.len() as u32).to_le_bytes());
            bytes.extend(shared);
        }
        bytes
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
        let mut shared = || -> Result<Vec<u8>, String> {
            let length = u32::from_le_bytes(take(4)?.try_into().expect("four")) as usize;
            if length > MOST_SHARED {
                return Err("a socket's information is too long".into());
            }
            Ok(take(length)?.to_vec())
        };
        let screen = shared()?;
        let helper = shared()?;
        if screen.is_empty() {
            return Err("no screen socket".into());
        }
        Ok(Self { vm, name, screen, helper: (!helper.is_empty()).then_some(helper) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hand_over_comes_back_as_it_went() {
        let handoff =
            Handoff { vm: 0xB785_4F45, name: "win".into(), screen: vec![1; 628], helper: Some(vec![2; 628]) };
        assert_eq!(Handoff::decode(&handoff.encode()), Ok(handoff.clone()));
        let linux = Handoff { helper: None, ..handoff };
        assert_eq!(Handoff::decode(&linux.encode()), Ok(linux));
    }

    #[test]
    fn what_isnt_one_is_refused() {
        assert!(Handoff::decode(b"GHVH").is_err());
        assert!(Handoff::decode(b"nope").is_err());
        let none = Handoff { vm: 1, name: String::new(), screen: Vec::new(), helper: None };
        assert_eq!(Handoff::decode(&none.encode()), Err("no screen socket".into()));
        let mut long = Handoff { vm: 1, name: "x".into(), screen: vec![0; 8], helper: None }.encode();
        let at = long.len() - 8 - 4 - 4;
        long[at..at + 4].copy_from_slice(&(MOST_SHARED as u32 + 1).to_le_bytes());
        assert!(Handoff::decode(&long).is_err());
    }
}
