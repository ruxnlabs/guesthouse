//! The guest's hardware cursor as raw BGRA pixels (zero GTK).

use super::ring::file_size;
use guesthouse_frame_socket::CursorShape;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

const MOST_CURSOR_BYTES: u32 = 256 * 256 * 4;

/// A cursor's picture in BGRA8888 straight alpha, ready to upload to a Wayland or X11 cursor.
#[derive(Clone, Debug)]
pub struct CursorPicture {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub pixels: Vec<u8>,
}

impl CursorPicture {
    /// `None` if the file doesn't hold what the numbers say.
    pub fn read(shape: &CursorShape, file: OwnedFd) -> Option<Self> {
        let holds = file_size(&file).is_some_and(|size| size >= u64::from(shape.size));
        if !shape.fits() || shape.size > MOST_CURSOR_BYTES || !holds {
            return None;
        }
        let mut pixels = vec![0; shape.size as usize];
        File::from(file).read_exact_at(&mut pixels, 0).ok()?;
        Some(Self {
            width: shape.width,
            height: shape.height,
            pitch: shape.pitch,
            hot_x: shape.hot_x as i32,
            hot_y: shape.hot_y as i32,
            pixels,
        })
    }

    /// Writes premultiplied ARGB8888 (little-endian BGRA) into `out` (tightly packed `width*4`).
    pub fn write_premul_argb8888(&self, out: &mut [u8]) {
        for y in 0..self.height as usize {
            let src_row = &self.pixels[y * self.pitch as usize..];
            let dst_row = &mut out[y * self.width as usize * 4..];
            for x in 0..self.width as usize {
                let s = x * 4;
                let a = u32::from(src_row[s + 3]);
                dst_row[s] = ((u32::from(src_row[s]) * a + 127) / 255) as u8;
                dst_row[s + 1] = ((u32::from(src_row[s + 1]) * a + 127) / 255) as u8;
                dst_row[s + 2] = ((u32::from(src_row[s + 2]) * a + 127) / 255) as u8;
                dst_row[s + 3] = src_row[s + 3];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_frame_socket::sealed_bytes;

    fn shape(width: u32, size: u32) -> CursorShape {
        CursorShape { shape: 1, width, height: 2, pitch: width * 4, hot_x: 0, hot_y: 1, size }
    }

    #[test]
    fn numbers_that_dont_fit_are_refused_before_the_file_is_read() {
        let file = sealed_bytes("cursor", &[0; 16]).unwrap();
        assert!(CursorPicture::read(&shape(2, 8), file).is_none());
    }

    #[test]
    fn a_huge_cursor_is_refused_before_anything_is_allocated() {
        let file = sealed_bytes("cursor", &[0; 16]).unwrap();
        assert!(CursorPicture::read(&shape(2, u32::MAX), file).is_none());
    }

    #[test]
    fn a_file_shorter_than_its_numbers_is_refused() {
        let file = sealed_bytes("cursor", &[0; 4]).unwrap();
        assert!(CursorPicture::read(&shape(2, 16), file).is_none());
    }
}
