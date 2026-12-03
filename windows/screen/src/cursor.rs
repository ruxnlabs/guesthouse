//! The guest's cursor as the window's own: Windows draws it where the person's pointer is, so it
//! moves with no wait for the guest. Its picture comes only when it changes, and is small.

use guesthouse_frames_core::guest_view::CursorPicture;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyCursor, HCURSOR, ICONINFO};

/// A cursor this made, destroyed with it.
pub struct Cursor(pub HCURSOR);

impl Drop for Cursor {
    fn drop(&mut self) {
        // SAFETY: a cursor this made and nothing shows any more.
        let _ = unsafe { DestroyCursor(self.0) };
    }
}

impl Cursor {
    /// A cursor from the guest's picture: BGRA with straight alpha, as Windows' own 32-bit cursors.
    pub fn from_picture(picture: &CursorPicture) -> windows::core::Result<Self> {
        let shape = picture.shape;
        let (width, height) = (shape.width as usize, shape.height as usize);
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: rows from the top, as the guest's are.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        // SAFETY: a bitmap of the picture's size, filled row by row within both buffers' lengths
        // (the shape `fits` and the pixels are `pitch * height` long, checked by `GuestView`); the
        // bitmaps are deleted once the cursor has its own copies.
        unsafe {
            let mut bits = std::ptr::null_mut();
            let colour = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let row = width * 4;
            for line in 0..height {
                let from = &picture.pixels[line * shape.pitch as usize..][..row];
                std::ptr::copy_nonoverlapping(from.as_ptr(), bits.cast::<u8>().add(line * row), row);
            }
            // The mask is all clear: with alpha, Windows draws the colour by its alpha alone.
            let mask_row = width.div_ceil(16) * 2;
            let mask_bits = vec![0u8; mask_row * height];
            let mask = CreateBitmap(width as i32, height as i32, 1, 1, Some(mask_bits.as_ptr().cast()));
            let icon = ICONINFO {
                fIcon: false.into(),
                xHotspot: shape.hot_x.min(shape.width - 1),
                yHotspot: shape.hot_y.min(shape.height - 1),
                hbmMask: mask,
                hbmColor: colour,
            };
            let made = CreateIconIndirect(&icon);
            let _ = DeleteObject(colour.into());
            let _ = DeleteObject(mask.into());
            Ok(Self(HCURSOR(made?.0)))
        }
    }
}
