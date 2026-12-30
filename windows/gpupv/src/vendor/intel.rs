//! Intel's driver. Uses the shared OS-free protocol parsers from `guesthouse-surface-data-core`.

use guesthouse_messages::standard::StandardRecord;
use guesthouse_surface_data_core::intel::{allocation, bytes, command_header, context};

use super::{Escape, Named, Names, Odd, Ring, Rules, Told, Why, within_limits};

pub struct Intel;

/// Guest-process fields inside `CREATECONTEXT_PVTDATA` replaced or cleared before calling the host driver.
const NAMED_IN_CONTEXT: [Named; 4] = [
    Named { at: context::at::HW_CONTEXT_ID_POINTER, what: Names::Zero(8) },
    Named { at: context::at::HW_CONTEXT_ID_COUNT, what: Names::Zero(4) },
    Named { at: context::at::PROCESS_ID, what: Names::Program },
    Named { at: context::at::PREEMPT_EVENT, what: Names::Event(0) },
];

/// Escape header offset for the escape code.
const ESCAPE_CODE_AT: usize = 8;

impl Rules for Intel {
    fn tell_of_virtual_machine(&self, answer: &mut [u8]) -> Told {
        const RECORD_SIZE: usize = 0x2574;
        const FROM_VIRTUAL_MACHINE: usize = 0x2468;
        const SECURE_VIRTUAL_MACHINE: usize = 0x2469;
        const VM_WORKAROUND_BYTE: usize = 0x584;
        const RECORD_SIZE_COMPACT: usize = 0x2548;
        const FROM_VIRTUAL_MACHINE_COMPACT: usize = 0x2448;
        const SECURE_VIRTUAL_MACHINE_COMPACT: usize = 0x2449;
        match answer.len() {
            RECORD_SIZE => {
                answer[FROM_VIRTUAL_MACHINE] = 1;
                answer[SECURE_VIRTUAL_MACHINE] = 0;
                answer[VM_WORKAROUND_BYTE] = (answer[VM_WORKAROUND_BYTE] & 0xF0) | 1;
                Told::Yes
            }
            RECORD_SIZE_COMPACT => {
                answer[FROM_VIRTUAL_MACHINE_COMPACT] = 1;
                answer[SECURE_VIRTUAL_MACHINE_COMPACT] = 0;
                Told::Yes
            }
            _ => Told::NoPlace,
        }
    }

    fn allocation(&self, private: &[u8], odd: Odd<'_>) -> Result<Option<u64>, Why> {
        if StandardRecord::parse(private).is_some() {
            return Err("it has our own description, which Intel's driver doesn't know".into());
        }
        within_limits(private)?;
        if private.is_empty() {
            return Ok(None);
        }
        match allocation::Resource::parse(private) {
            Ok(res) if !res.size_is_sane() => Err("its stated size is past every GPU address".into()),
            Ok(_) => Ok(None),
            Err(refused) => {
                odd(format!("private data of an allocation, {} bytes ({})", private.len(), refused.0));
                Ok(None)
            }
        }
    }

    fn context(&self, private: &[u8], odd: Odd<'_>) -> Result<&'static [Named], Why> {
        within_limits(private)?;
        if private.is_empty() {
            return Ok(&[]);
        }
        context::Context::parse(private).map_err(|refused| Why::from(refused.0))?;
        odd(format!("private data of a context, {} bytes", private.len()));
        Ok(&NAMED_IN_CONTEXT)
    }

    fn driver_protection(&self, word: u64, odd: Odd<'_>) {
        if word != 0 {
            odd(format!("the driver's own word on addresses, with the bits {word:#x}"));
        }
    }

    fn submission(&self, private: &[u8], _commands: u64, odd: Odd<'_>) -> Result<(), Why> {
        within_limits(private)?;
        let header = command_header::Header::read(private);
        odd(format!("private data of a context's work, {} bytes ({})", header.length, header.verdict.word()));
        Ok(())
    }

    fn hardware_queue(&self, private: &[u8], odd: Odd<'_>) -> Result<Option<Ring>, Why> {
        within_limits(private)?;
        odd(format!("private data of a hardware queue, {} bytes", private.len()));
        Ok(None)
    }

    fn queue_submission(&self, private: &[u8], odd: Odd<'_>) -> Result<(), Why> {
        within_limits(private)?;
        let header = command_header::Header::read(private);
        odd(format!("private data of a queue's work, {} bytes ({})", header.length, header.verdict.word()));
        Ok(())
    }

    fn escape(&self, data: &mut [u8]) -> Escape {
        let payload_size = bytes::dword(data, 0).unwrap_or(0);
        let code = bytes::dword(data, ESCAPE_CODE_AT).unwrap_or(0);
        let action = bytes::dword(data, 16).unwrap_or(0);
        if data.len() == 368 && code == 6 && payload_size == 0x160 && action == 0xe {
            bytes::put_dword(data, 0x134, 0x1300);
            return Escape::Answered;
        }
        Escape::Refused(format!("Intel escape code {code:#x}, {} bytes", data.len()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tell_of_virtual_machine_handles_known_and_unknown_sizes() {
        let mut full = vec![0u8; 0x2574];
        full[0x584] = 0xA0;
        full[0x2469] = 1;
        assert_eq!(Intel.tell_of_virtual_machine(&mut full), Told::Yes);
        assert_eq!(full[0x2468], 1);
        assert_eq!(full[0x2469], 0);
        assert_eq!(full[0x584], 0xA1);

        let mut compact = vec![0u8; 0x2548];
        compact[0x2449] = 1;
        assert_eq!(Intel.tell_of_virtual_machine(&mut compact), Told::Yes);
        assert_eq!(compact[0x2448], 1);
        assert_eq!(compact[0x2449], 0);

        let mut small = vec![0u8; 4];
        assert_eq!(Intel.tell_of_virtual_machine(&mut small), Told::NoPlace);
        let mut unknown = vec![0u8; 0x100];
        assert_eq!(Intel.tell_of_virtual_machine(&mut unknown), Told::NoPlace);
    }

    #[test]
    fn escape_answers_display_query_and_refuses_others() {
        let mut query = vec![0u8; 368];
        bytes::put_dword(&mut query, 0, 0x160);
        bytes::put_dword(&mut query, ESCAPE_CODE_AT, 6);
        bytes::put_dword(&mut query, 16, 0xe);
        bytes::put_dword(&mut query, 0x124, 1920);
        bytes::put_dword(&mut query, 0x128, 32);
        let before = query.clone();
        assert_eq!(Intel.escape(&mut query), Escape::Answered);
        assert_eq!(bytes::dword(&query, 0x134), Some(0x1300));
        for (i, (&a, &b)) in before.iter().zip(query.iter()).enumerate() {
            if !(0x134..0x138).contains(&i) {
                assert_eq!(a, b, "unexpected change at {i:#x}");
            }
        }

        let mut other = vec![0u8; 64];
        bytes::put_dword(&mut other, ESCAPE_CODE_AT, 0x12);
        assert_eq!(Intel.escape(&mut other), Escape::Refused("Intel escape code 0x12, 64 bytes".into()));
    }
}
