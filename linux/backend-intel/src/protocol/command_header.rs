//! Re-exports shared OS-free Intel command buffer header parser from `guesthouse-surface-data-core`.

pub use guesthouse_surface_data_core::intel::command_header::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::bytes::{put_dword, put_qword, put_word};

    mod at {
        pub const STAMP: usize = 0x00;
        pub const FIRST: usize = 0x00;
        pub const FLAGS: usize = 0x08;
        pub const TAG_ENABLE: usize = 0x0C;
        pub const TAG_ADDRESS: usize = 0x10;
        pub const TAG_VALUE: usize = 0x18;
        pub const PERF_TAG: usize = 0x1C;
        pub const MONITOR_FENCE_ADDRESS: usize = 0x30;
        pub const MONITOR_FENCE_VALUE: usize = 0x38;
    }

    pub fn compact() -> Vec<u8> {
        let mut data = vec![0u8; COMPACT_SIZE];
        put_word(&mut data, at::STAMP, 0x1234);
        put_dword(&mut data, at::FIRST, 3 << 16 | 0x1234);
        put_dword(&mut data, at::FLAGS, flag::MID_BATCH_PREEMPTION);
        put_dword(&mut data, at::PERF_TAG, 0x55);
        data
    }

    pub fn put_marks(data: &mut [u8], tag: (u64, u32), fence: (u64, u64)) {
        put_dword(data, at::TAG_ENABLE, 1);
        put_qword(data, at::TAG_ADDRESS, tag.0);
        put_dword(data, at::TAG_VALUE, tag.1);
        put_qword(data, at::MONITOR_FENCE_ADDRESS, fence.0);
        put_qword(data, at::MONITOR_FENCE_VALUE, fence.1);
    }
}
