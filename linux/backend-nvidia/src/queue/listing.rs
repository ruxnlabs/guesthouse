//! What is done with a submission's own entries and commands: reading them, mending what a
//! channel here would refuse, and standing in for the ones that did not run.

use super::*;

/// The guest writes this method to end a copy, which a channel here is refused. The launch method
/// does the same in the same two words.
const COPY_SEMAPHORE_HEADER: u32 = 0x2001_80C1;
const COPY_LAUNCH_HEADER: u32 = 0x2001_80C0;
const COPY_SEMAPHORE_OPERATION_RELEASE: u32 = 1;
const COPY_LAUNCH_RELEASE_ONE_WORD: u32 = 0xC;
/// The host's own semaphore method, and the words of a release up to its payload.
const HOST_SEMAPHORE_METHOD: u32 = 0x5C;
const HOST_SEMAPHORE_WORDS: u32 = 5;

/// The commands at a GPU address, if all of them can be read.
fn read_words(host: &dyn HostServices, space: SpaceId, address: u64, count: u32) -> Option<Vec<u32>> {
    let mut bytes = vec![0; count as usize * 4];
    let read = host.read_at_gpu_address(space, address, &mut bytes)?;
    (read == bytes.len()).then(|| {
        let (words, _) = bytes.as_chunks::<4>();
        words.iter().map(|word| u32::from_le_bytes(*word)).collect()
    })
}

/// Hands the commands each ring entry of a listing points at to `each`, for those that can be read.
/// One entry's commands are held at a time: a list can name far more than the host should keep.
pub(super) fn each_command_buffer(
    host: &dyn HostServices,
    space: SpaceId,
    listing: &[u8],
    mut each: impl FnMut(&[u32]),
) {
    let (entries, _) = listing.as_chunks::<ENTRY_SIZE>();
    let (mut bytes, mut words) = (Vec::new(), Vec::new());
    for entry in entries {
        let entry = RingEntry::parse(*entry);
        bytes.clear();
        bytes.resize(entry.length as usize * 4, 0);
        if entry.length == 0 || host.read_guest_span(space, entry.address, &mut bytes) != Some(bytes.len()) {
            continue;
        }
        words.clear();
        words.extend(bytes.as_chunks::<4>().0.iter().map(|word| u32::from_le_bytes(*word)));
        each(&words);
    }
}

/// The largest power of two entries that fit a mapping, if a channel can count that far.
pub(super) fn ring_entries_of(mapping_length: u64) -> Option<u32> {
    let entries = mapping_length / ENTRY_SIZE as u64;
    u32::try_from(1u64 << (u64::BITS - 1 - entries.max(1).leading_zeros())).ok()
}

/// A list as a channel of this class can run it. The guest's driver starts some lists with an entry
/// that sets the extended base to zero, whatever card it's on: NVENC through CUDA does, on the
/// encoder's queue and on a copy queue. A channel with no such opcode faults on the entry, and the
/// rest of the list never runs. At zero the base changes nothing, so the entry is left out. Any
/// other entry stays, and so would another base, for the channel to refuse.
pub(super) fn without_zero_extended_bases(channel_class: u32, listing: &[u8]) -> Cow<'_, [u8]> {
    let (entries, rest) = listing.as_chunks::<ENTRY_SIZE>();
    if !has_no_extended_base(channel_class) || !entries.iter().any(sets_zero_extended_base) {
        return Cow::Borrowed(listing);
    }
    let kept = entries.iter().filter(|entry| !sets_zero_extended_base(entry));
    Cow::Owned(kept.flatten().chain(rest).copied().collect())
}

pub(super) fn sets_zero_extended_base(entry: &[u8; ENTRY_SIZE]) -> bool {
    u64::from_le_bytes(*entry) == ZERO_EXTENDED_BASE
}

/// Turns a copy queue's semaphore releases into launches, in the guest's own commands. Says whether
/// it could read every entry's commands: an unread one may hold a release a channel here refuses.
pub(super) fn patch_copy_semaphores(host: &mut dyn HostServices, space: SpaceId, listing: &[u8]) -> bool {
    let (entries, _) = listing.as_chunks::<ENTRY_SIZE>();
    let mut read_them_all = true;
    for entry in entries {
        let entry = RingEntry::parse(*entry);
        if entry.length == 0 {
            continue;
        }
        let mut bytes = vec![0; entry.length as usize * 4];
        if host.read_guest_span(space, entry.address, &mut bytes) != Some(bytes.len()) {
            read_them_all = false;
            continue;
        }
        let (words, _) = bytes.as_chunks::<4>();
        let words: Vec<u32> = words.iter().map(|word| u32::from_le_bytes(*word)).collect();
        let mut index = 0;
        while index < words.len() {
            let header = words[index];
            if header == COPY_SEMAPHORE_HEADER && index + 1 < words.len() {
                if words[index + 1] == COPY_SEMAPHORE_OPERATION_RELEASE {
                    let at = entry.address + index as u64 * 4;
                    host.write_guest_span(space, at, COPY_LAUNCH_HEADER);
                    host.write_guest_span(space, at + 4, COPY_LAUNCH_RELEASE_ONE_WORD);
                } else {
                    log::warn!("a copy semaphore with operation {:#x}", words[index + 1]);
                }
            }
            index += Header::parse(header).stride();
        }
    }
    read_them_all
}

/// Does what a submission's host semaphores would have done, when it did not really run.
///
/// The last one in each submission writes the ring position of its last entry. If that never moves,
/// the ring looks full to the guest's driver, which ends in the device failing.
pub(super) fn release_host_semaphores(
    host: &mut dyn HostServices,
    space: SpaceId,
    ring: &[u8],
    entries: u32,
    end: u32,
) {
    for index in end.wrapping_sub(entries)..end {
        let entry = entry_at(ring, index);
        if entry.length == 0 {
            continue;
        }
        let Some(words) = read_words(host, space, entry.address, entry.length) else { continue };
        let mut at = 0;
        while at < words.len() {
            let header = Header::parse(words[at]);
            if header.mode == 1
                && header.method == HOST_SEMAPHORE_METHOD
                && header.count >= HOST_SEMAPHORE_WORDS
                && at + 5 < words.len()
            {
                let address = u64::from(words[at + 1]) | u64::from(words[at + 2]) << 32;
                if let Some(span) = host.shared_span(space, address)
                    && let Err(error) = host.write_u32(span.guest_address, words[at + 3])
                {
                    log::warn!("a semaphore can't be released: {error}");
                }
            }
            at += header.stride();
        }
    }
}
