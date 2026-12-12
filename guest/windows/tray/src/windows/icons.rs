//! The tray's three icons: the exe's own for a guest that is fine or not yet known, and the same
//! with an amber or a red dot in its corner. The dots are painted onto the icon's pixels at run
//! time (src/parse.rs's paint_dot), at the size the tray asks for, so they are crisp at any DPI.

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, DIB_RGB_COLORS, GetDC, GetDIBits, HBITMAP, ReleaseDC,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, GetIconInfo, GetSystemMetrics, HICON, ICONINFO, IDI_APPLICATION, IMAGE_ICON,
    LR_DEFAULTCOLOR, LoadIconW, LoadImageW, SM_CXSMICON, SM_CYSMICON,
};

use super::handles::Owned;
use crate::facts::Tone;
use crate::parse;

/// Catppuccin's amber and red, as the window's pills have them in Light.
const AMBER: u32 = 0x00df_8e1d;
const RED: u32 = 0x00d2_0f39;

pub struct Icons {
    /// The exe's own, ours to destroy; None when Windows' shared one stands in.
    _own: Option<Owned>,
    base: HICON,
    amber: Option<Owned>,
    red: Option<Owned>,
}

// SAFETY: icons are plain handles, used on the tray's thread.
unsafe impl Send for Icons {}

impl Icons {
    pub fn load() -> Icons {
        let size = small_size();
        // SAFETY: resource 1 of this exe (build.rs), by number as MAKEINTRESOURCE has it.
        let own = Owned::icon(unsafe {
            LoadImageW(
                GetModuleHandleW(null()),
                std::ptr::without_provenance::<u16>(1),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
        });
        // SAFETY: Windows' shared icon, never destroyed.
        let base = own.as_ref().map_or_else(|| unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }, Owned::raw);
        let (amber, red) =
            if own.is_some() { (dotted(base, size, AMBER), dotted(base, size, RED)) } else { (None, None) };
        Icons { _own: own, base, amber, red }
    }

    /// The icon for a headline's tone.
    pub fn for_tone(&self, tone: Tone) -> HICON {
        let dotted = match tone {
            Tone::Warning => self.amber.as_ref(),
            Tone::Bad => self.red.as_ref(),
            Tone::Good | Tone::Unknown | Tone::Off => None,
        };
        dotted.map_or(self.base, Owned::raw)
    }
}

fn small_size() -> i32 {
    // SAFETY: plain queries.
    unsafe { GetSystemMetrics(SM_CXSMICON).max(GetSystemMetrics(SM_CYSMICON)).max(16) }
}

/// The icon with a dot of `colour`.
fn dotted(base: HICON, size: i32, colour: u32) -> Option<Owned> {
    // SAFETY: a plain struct; the bitmaps it gets are ours, deleted when their owners drop.
    let mut info: ICONINFO = unsafe { zeroed() };
    if unsafe { GetIconInfo(base, &mut info) } == 0 {
        return None;
    }
    let colour_bitmap = Owned::gdi(info.hbmColor);
    let mask_bitmap = Owned::gdi(info.hbmMask);
    let colour_bitmap = colour_bitmap?;
    let mut pixels = read_pixels(colour_bitmap.raw(), size)?;
    // An icon with no alpha of its own takes it from its mask, or the dot's alpha would hide the rest.
    if pixels.iter().all(|p| p >> 24 == 0) {
        let mask = mask_bitmap.as_ref().and_then(|mask| read_pixels(mask.raw(), size));
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let transparent = mask.as_ref().is_some_and(|mask| mask[index] & 0x00ff_ffff != 0);
            *pixel = (*pixel & 0x00ff_ffff) | if transparent { 0 } else { 0xff00_0000 };
        }
    }
    let side = size as usize;
    parse::paint_dot(&mut pixels, side, colour);
    // SAFETY: size × size pixels of 32 bits; and a mask of zeros, rows rounded to 16 bits.
    let new_colour = Owned::gdi(unsafe { CreateBitmap(size, size, 1, 32, pixels.as_ptr().cast()) })?;
    let zeros = vec![0u8; side.div_ceil(16) * 2 * side];
    let new_mask = Owned::gdi(unsafe { CreateBitmap(size, size, 1, 1, zeros.as_ptr().cast()) })?;
    let made =
        ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: new_mask.raw(), hbmColor: new_colour.raw() };
    // SAFETY: the icon copies the bitmaps, which are deleted after.
    Owned::icon(unsafe { CreateIconIndirect(&made) })
}

/// A bitmap's pixels as 0xAARRGGBB, top row first, at size × size.
fn read_pixels(bitmap: HBITMAP, size: i32) -> Option<Vec<u32>> {
    // SAFETY: a plain struct describing the pixels wanted.
    let mut info: BITMAPINFO = unsafe { zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { zeroed() }
    };
    let mut pixels = vec![0u32; (size * size) as usize];
    // SAFETY: the screen's DC, released below; the buffer holds size × size pixels.
    let lines = unsafe {
        let dc = GetDC(null_mut());
        let lines =
            GetDIBits(dc, bitmap, 0, size as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
        ReleaseDC(null_mut(), dc);
        lines
    };
    (lines == size).then_some(pixels)
}
