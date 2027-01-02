//! Which parts of the adapter block an adapter query of type 0 gets, by the size of its buffer.
//!
//! The kernel's answer is [`super::adapter_header`], then a body when the buffer has room for one:
//! the whole block of [`super::adapter_info`], the record or the directory of
//! [`super::adapter_records`]. A buffer of just the block is answered with the block, as an older
//! path of the kernel answers it.
//!
//! A buffer too short for the header is told so with `STATUS_BUFFER_TOO_SMALL`, the way Windows
//! answers a query whose buffer is short. The answer still fills the guest's buffer, with zeros: the
//! guest's kernel takes an answer of another length as malformed and gives the caller
//! `STATUS_INVALID_PARAMETER` in its place (seen 2026-12-05 with the status alone). AMD's FidelityFX code (the FSR upscaler that games ship and
//! the driver's own `amdxcffx64.dll`) asks first with a short buffer, and on that status alone asks
//! again with room for the header and the block. Any other failure makes it pass over the adapter,
//! and FSR 4 is then not offered.

use super::adapter_header::{self, HEADER_SIZE};
use super::adapter_info::{BLOCK_SIZE, QUERY_TYPE, build_for};
use super::adapter_records::{ADAPTER_RECORD_SIZE, DIRECTORY_SIZE, adapter_record, directory};
use super::bytes::first_dwords;
use crate::info::DeviceInfo;
use guesthouse_backend::{Status, VendorQuery};

/// Answers the adapter query, if it is the one for this block.
pub fn answer(query: &VendorQuery<'_>, info: &DeviceInfo, out: &mut Vec<u8>) -> Option<Status> {
    if query.kind != QUERY_TYPE {
        return None;
    }
    if query.size < HEADER_SIZE {
        log::debug!("adapter block: the guest asked with {} bytes, too few for the header", query.size);
        out.resize(out.len() + query.size, 0);
        return Some(Status::BUFFER_TOO_SMALL);
    }
    let block = || build_for(info, query.process_is_32_bit);
    let answer = match query.size {
        size if size == HEADER_SIZE => adapter_header::build(info, size),
        size if size == HEADER_SIZE + BLOCK_SIZE => [adapter_header::build(info, size), block()].concat(),
        BLOCK_SIZE => block(),
        size if size == HEADER_SIZE + ADAPTER_RECORD_SIZE => {
            [adapter_header::build(info, size), adapter_record(&info.details)].concat()
        }
        size if size == HEADER_SIZE + DIRECTORY_SIZE => {
            [adapter_header::build(info, size), directory()].concat()
        }
        _ => Vec::new(),
    };
    if answer.is_empty() {
        log::info!(
            "adapter block refused: the guest asked for {} bytes, with {} bytes of input ({})",
            query.size,
            query.data.len(),
            first_dwords(query.data, 4)
        );
        return Some(Status::INVALID_PARAMETER);
    }
    log::debug!("answered the adapter block, {} bytes", query.size);
    out.extend_from_slice(&answer);
    Some(Status::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::adapter_info::tests::small_card;

    fn query(kind: u32, size: usize) -> VendorQuery<'static> {
        VendorQuery { kind, size, data: &[], process_is_32_bit: false, program: "" }
    }

    #[test]
    fn only_the_block_query_is_answered() {
        let info = small_card();
        let mut out = Vec::new();
        assert_eq!(answer(&query(7, BLOCK_SIZE), &info, &mut out), None);
        assert_eq!(
            answer(&query(QUERY_TYPE, BLOCK_SIZE + 4), &info, &mut out),
            Some(Status::INVALID_PARAMETER)
        );
        assert!(out.is_empty());
        assert_eq!(answer(&query(QUERY_TYPE, BLOCK_SIZE), &info, &mut out), Some(Status::SUCCESS));
        assert_eq!(out.len(), BLOCK_SIZE);
        out.clear();
        assert_eq!(answer(&query(QUERY_TYPE, HEADER_SIZE), &info, &mut out), Some(Status::SUCCESS));
        assert_eq!(out, adapter_header::build(&info, HEADER_SIZE));
        out.clear();
        let both_size = HEADER_SIZE + BLOCK_SIZE;
        assert_eq!(answer(&query(QUERY_TYPE, both_size), &info, &mut out), Some(Status::SUCCESS));
        assert_eq!(out[..HEADER_SIZE], adapter_header::build(&info, both_size)[..]);
        assert_eq!(out[HEADER_SIZE..], build_for(&info, false)[..]);
    }

    #[test]
    fn a_32_bit_program_gets_its_own_block_with_the_header_or_without() {
        let info = small_card();
        for (size, header) in [(BLOCK_SIZE, 0), (HEADER_SIZE + BLOCK_SIZE, HEADER_SIZE)] {
            let mut out = Vec::new();
            let asked = VendorQuery { process_is_32_bit: true, ..query(QUERY_TYPE, size) };
            assert_eq!(answer(&asked, &info, &mut out), Some(Status::SUCCESS));
            assert_eq!(out[header..], build_for(&info, true)[..]);
        }
    }

    /// How FidelityFX asks: 0x260 bytes first, then on `STATUS_BUFFER_TOO_SMALL` the header and the
    /// block, where it finds the card's ids in the header and its family in the block.
    #[test]
    fn a_buffer_short_of_the_header_is_told_it_is_too_small_and_filled_with_zeros() {
        let info = small_card();
        for size in [0, 0x100, 0x260, HEADER_SIZE - 4] {
            let mut out = vec![0xAA; 4];
            assert_eq!(answer(&query(QUERY_TYPE, size), &info, &mut out), Some(Status::BUFFER_TOO_SMALL));
            assert_eq!(out.len(), 4 + size);
            assert!(out[4..].iter().all(|&byte| byte == 0));
        }
        let mut out = Vec::new();
        assert_eq!(answer(&query(QUERY_TYPE, 0x4360), &info, &mut out), Some(Status::SUCCESS));
        assert_eq!(out.len(), 0x4360);
    }

    #[test]
    fn the_record_and_the_directory_follow_the_header_by_the_size_asked() {
        let info = small_card();
        for (tail, body) in
            [(ADAPTER_RECORD_SIZE, adapter_record(&info.details)), (DIRECTORY_SIZE, directory())]
        {
            let mut out = Vec::new();
            let size = HEADER_SIZE + tail;
            assert_eq!(answer(&query(QUERY_TYPE, size), &info, &mut out), Some(Status::SUCCESS));
            assert_eq!(out[HEADER_SIZE..], body[..]);
        }
    }
}
