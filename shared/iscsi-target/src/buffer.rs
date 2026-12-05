//! The session's one buffer for a command's data, aligned to a page, as a device opened to write
//! past the system's cache (Windows' `FILE_FLAG_NO_BUFFERING`, Linux's `O_DIRECT`) takes only
//! aligned memory. Data comes off the network straight into it and goes to the device from it.

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::ptr::NonNull;

const ALIGNMENT: usize = 4096;

pub struct Aligned {
    pointer: NonNull<u8>,
    capacity: usize,
}

// The buffer is plain memory that only its owner reaches.
unsafe impl Send for Aligned {}

impl Aligned {
    pub fn new() -> Aligned {
        Aligned { pointer: NonNull::dangling(), capacity: 0 }
    }

    /// The first `length` bytes, which hold whatever was there before. It grows to fit.
    pub fn get(&mut self, length: usize) -> &mut [u8] {
        if length > self.capacity {
            self.release();
            let capacity = length.next_multiple_of(ALIGNMENT);
            let layout = Layout::from_size_align(capacity, ALIGNMENT)
                .unwrap_or_else(|_| handle_alloc_error(Layout::new::<u8>()));
            // SAFETY: the layout's size isn't zero, as `length` is more than a capacity of at least 0.
            let pointer = unsafe { alloc_zeroed(layout) };
            self.pointer = NonNull::new(pointer).unwrap_or_else(|| handle_alloc_error(layout));
            self.capacity = capacity;
        }
        if length == 0 {
            return &mut [];
        }
        // SAFETY: the allocation holds `capacity` initialised bytes, at least `length` of them, and
        // `&mut self` keeps any other reference out while the slice lives.
        unsafe { std::slice::from_raw_parts_mut(self.pointer.as_ptr(), length) }
    }

    fn release(&mut self) {
        if self.capacity > 0 {
            // SAFETY: allocated in `get` with exactly this layout, and not freed since.
            unsafe {
                dealloc(self.pointer.as_ptr(), Layout::from_size_align_unchecked(self.capacity, ALIGNMENT))
            };
            self.capacity = 0;
            self.pointer = NonNull::dangling();
        }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_grows_and_stays_aligned() {
        let mut buffer = Aligned::new();
        assert!(buffer.get(0).is_empty());
        let small = buffer.get(100);
        assert_eq!(small.len(), 100);
        assert_eq!(small.as_ptr() as usize % ALIGNMENT, 0);
        small[99] = 7;
        assert_eq!(buffer.get(50).len(), 50);
        let big = buffer.get(3 * ALIGNMENT + 1);
        assert_eq!(big.as_ptr() as usize % ALIGNMENT, 0);
        big[3 * ALIGNMENT] = 1;
    }
}
