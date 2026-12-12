//! Pictures as System.Drawing made them for the helper, with the GDI+ it is built on: an icon or an
//! image file drawn on a transparent square, and saved as a PNG.

use super::native::wide;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows_sys::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW,
};
use windows_sys::Win32::Graphics::GdiPlus as gp;
use windows_sys::Win32::UI::Shell::SHCreateMemStream;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO};
use windows_sys::core::GUID;

// PixelFormat32bppARGB
const ARGB: i32 = 0x0026_200A;
const HIGH_QUALITY_BICUBIC: i32 = 7;
const PIXEL_OFFSET_HIGH_QUALITY: i32 = 2;
// The PNG encoder, as ImageFormat.Png names it.
const PNG_ENCODER: GUID = GUID::from_u128(0x557c_f406_1a04_11d3_9a73_0000_f81e_f32e);

/// GDI+, started once, as System.Drawing does when it is first used.
fn started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let input = gp::GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        let mut token = 0usize;
        // SAFETY: the input is a local; GDI+ stays started for the program's life.
        unsafe { gp::GdiplusStartup(&mut token, &input, std::ptr::null_mut()) == 0 }
    })
}

/// A GDI+ image, freed when dropped, with the pixels it was made from, which it does not copy.
pub struct Image {
    image: *mut gp::GpImage,
    _pixels: Vec<u32>,
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: an image this program made.
        unsafe { gp::GdipDisposeImage(self.image) };
    }
}

impl Image {
    fn from_bitmap(bitmap: *mut gp::GpBitmap, pixels: Vec<u32>) -> Option<Image> {
        (!bitmap.is_null()).then(|| Image { image: bitmap.cast(), _pixels: pixels })
    }

    /// An empty 32-bit ARGB bitmap, transparent black, as new Bitmap(w, h) is.
    fn new(w: i32, h: i32) -> Option<Image> {
        let mut bitmap = std::ptr::null_mut();
        // SAFETY: GDI+ allocates the pixels.
        let status = unsafe { gp::GdipCreateBitmapFromScan0(w, h, 0, ARGB, std::ptr::null(), &mut bitmap) };
        if status != 0 { None } else { Image::from_bitmap(bitmap, Vec::new()) }
    }

    /// An image file, as new Bitmap(file) reads it.
    pub fn from_file(path: &str) -> Option<Image> {
        if !started() {
            return None;
        }
        let path = wide(path);
        let mut bitmap = std::ptr::null_mut();
        // SAFETY: the path lives through the call.
        let status = unsafe { gp::GdipCreateBitmapFromFile(path.as_ptr(), &mut bitmap) };
        if status != 0 { None } else { Image::from_bitmap(bitmap, Vec::new()) }
    }

    /// An icon as Icon.ToBitmap() gives it: a 32-bit icon with alpha by its own pixels, any other through its mask.
    pub fn from_icon(icon: HICON) -> Option<Image> {
        if !started() {
            return None;
        }
        if let Some(image) = icon_with_alpha(icon) {
            return Some(image);
        }
        let mut bitmap = std::ptr::null_mut();
        // SAFETY: the icon is the caller's; GDI+ copies it.
        let status = unsafe { gp::GdipCreateBitmapFromHICON(icon, &mut bitmap) };
        if status != 0 { None } else { Image::from_bitmap(bitmap, Vec::new()) }
    }

    pub fn width(&self) -> i32 {
        let mut width = 0u32;
        // SAFETY: an image of this program's.
        unsafe { gp::GdipGetImageWidth(self.image, &mut width) };
        width as i32
    }

    pub fn height(&self) -> i32 {
        let mut height = 0u32;
        // SAFETY: as above.
        unsafe { gp::GdipGetImageHeight(self.image, &mut height) };
        height as i32
    }

    /// Draws this image over another at a place and size, with the drawing's settings.
    fn draw_onto(
        &self,
        target: &Image,
        clear: Option<u32>,
        offset: bool,
        (x, y, w, h): (i32, i32, i32, i32),
    ) -> bool {
        let mut graphics = std::ptr::null_mut();
        // SAFETY: images of this program's; the graphics is freed here.
        unsafe {
            if gp::GdipGetImageGraphicsContext(target.image, &mut graphics) != 0 {
                return false;
            }
            if let Some(color) = clear {
                gp::GdipGraphicsClear(graphics, color);
            }
            gp::GdipSetInterpolationMode(graphics, HIGH_QUALITY_BICUBIC);
            if offset {
                gp::GdipSetPixelOffsetMode(graphics, PIXEL_OFFSET_HIGH_QUALITY);
            }
            let drawn = gp::GdipDrawImageRectI(graphics, self.image, x, y, w, h) == 0;
            gp::GdipDeleteGraphics(graphics);
            drawn
        }
    }

    /// The image as a PNG, or None.
    fn png(&self) -> Option<Vec<u8>> {
        // SAFETY: the stream is released here; it is read through its own methods.
        unsafe {
            let stream = SHCreateMemStream(std::ptr::null(), 0);
            if stream.is_null() {
                return None;
            }
            let calls = &**(stream as *mut *const StreamCalls);
            let mut bytes = None;
            if gp::GdipSaveImageToStream(self.image, stream, &PNG_ENCODER, std::ptr::null()) == 0 {
                let mut size = 0u64;
                if (calls.seek)(stream, 0, 2, &mut size) == 0
                    && (calls.seek)(stream, 0, 0, std::ptr::null_mut()) == 0
                {
                    let mut buffer = vec![0u8; size as usize];
                    let mut read = 0u32;
                    if (calls.read)(stream, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read) >= 0 {
                        buffer.truncate(read as usize);
                        bytes = Some(buffer);
                    }
                }
            }
            (calls.release)(stream);
            bytes
        }
    }
}

// The start of IStream's table of methods, as far as they are called here.
#[repr(C)]
struct StreamCalls {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    read: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> i32,
    write: usize,
    seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> i32,
}

// A 32-bit icon whose pixels carry alpha, as Icon.ToBitmap copies them; None for any other.
fn icon_with_alpha(icon: HICON) -> Option<Image> {
    // SAFETY: the icon's bitmaps are read and freed here.
    unsafe {
        let mut info: ICONINFO = std::mem::zeroed();
        if GetIconInfo(icon, &mut info) == 0 {
            return None;
        }
        let mut found = None;
        if !info.hbmColor.is_null() {
            let mut bitmap: BITMAP = std::mem::zeroed();
            GetObjectW(info.hbmColor, size_of::<BITMAP>() as i32, (&raw mut bitmap).cast());
            if bitmap.bmBitsPixel == 32 && bitmap.bmWidth > 0 && bitmap.bmHeight > 0 {
                let (w, h) = (bitmap.bmWidth, bitmap.bmHeight);
                let dc = CreateCompatibleDC(std::ptr::null_mut());
                let mut header: BITMAPINFO = std::mem::zeroed();
                header.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..std::mem::zeroed()
                };
                let mut pixels = vec![0u32; (w as usize) * (h as usize)];
                let read =
                    GetDIBits(dc, info.hbmColor, 0, h as u32, pixels.as_mut_ptr().cast(), &mut header, 0)
                        != 0;
                DeleteDC(dc);
                if read && pixels.iter().any(|pixel| pixel >> 24 != 0) {
                    let mut target = std::ptr::null_mut();
                    let status =
                        gp::GdipCreateBitmapFromScan0(w, h, w * 4, ARGB, pixels.as_ptr().cast(), &mut target);
                    if status == 0 {
                        found = Image::from_bitmap(target, pixels);
                    }
                }
            }
        }
        if !info.hbmColor.is_null() {
            DeleteObject(info.hbmColor);
        }
        if !info.hbmMask.is_null() {
            DeleteObject(info.hbmMask);
        }
        found
    }
}

/// The picture on a transparent square of the wanted side, kept in proportion, as a PNG (PngBase64).
pub fn png_on_square(source: &Image, side: i32) -> Option<Vec<u8>> {
    let square = Image::new(side, side)?;
    let (sw, sh) = (f64::from(source.width()), f64::from(source.height()));
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let k = (f64::from(side) / sw).min(f64::from(side) / sh);
    let w = 1.max((sw * k).round_ties_even() as i32);
    let h = 1.max((sh * k).round_ties_even() as i32);
    // Color.Transparent: white with no alpha.
    if !source.draw_onto(&square, Some(0x00FF_FFFF), true, ((side - w) / 2, (side - h) / 2, w, h)) {
        return None;
    }
    square.png()
}

/// The picture drawn at side x side on a new bitmap, as a PNG (the Start menu's icons).
pub fn png_stretched(source: &Image, side: i32) -> Option<Vec<u8>> {
    let small = Image::new(side, side)?;
    if !source.draw_onto(&small, None, false, (0, 0, side, side)) {
        return None;
    }
    small.png()
}
