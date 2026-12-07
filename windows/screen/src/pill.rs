//! Drawing the viewer's bar ([`crate::bar`]) over the guest's picture, on the GPU, in the same back
//! buffer: Direct2D on the swap chain's surface, DirectWrite for the words, Windows' own icon font
//! for the buttons. The colours and sizes are the Linux viewer's (`linux/app/data/style/own.css`,
//! `.viewer-pill`): a dark pill, light text, a lighter round behind each window button.

use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Factory1,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows::core::{Interface, Result, w};

use crate::bar::{Hit, Layout, Rect};

/// Glyphs of Segoe Fluent Icons (Windows 11) and Segoe MDL2 Assets (Windows 10).
const FULLSCREEN: &str = "\u{E740}";
const LEAVE_FULLSCREEN: &str = "\u{E73F}";
const MORE: &str = "\u{E712}";
const MINIMIZE: &str = "\u{E921}";
const MAXIMIZE: &str = "\u{E922}";
const RESTORE: &str = "\u{E923}";
const CLOSE: &str = "\u{E8BB}";

const fn colour(red: u8, green: u8, blue: u8, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: red as f32 / 255.0, g: green as f32 / 255.0, b: blue as f32 / 255.0, a: alpha }
}
// Nearly opaque: at the Linux bar's 0.94 a guest's own window buttons showed through.
const PILL: D2D1_COLOR_F = colour(10, 11, 14, 0.98);
const OUTLINE: D2D1_COLOR_F = colour(255, 255, 255, 0.1);
const TEXT: D2D1_COLOR_F = colour(244, 245, 247, 1.0);
const HINT: D2D1_COLOR_F = colour(255, 255, 255, 0.08);
const ROUND: D2D1_COLOR_F = colour(255, 255, 255, 0.1);
const HOVER: D2D1_COLOR_F = colour(255, 255, 255, 0.18);
const CLOSE_HOVER: D2D1_COLOR_F = colour(196, 43, 28, 1.0);
const SEPARATOR: D2D1_COLOR_F = colour(255, 255, 255, 0.14);

/// What the bar says and how its buttons are now.
pub struct Content<'a> {
    pub name: &'a str,
    pub hint: &'a str,
    pub hover: Option<Hit>,
    pub fullscreen: bool,
    pub maximized: bool,
}

pub struct Painter {
    context: ID2D1DeviceContext,
    write: IDWriteFactory,
    scale: f32,
    name_format: Option<IDWriteTextFormat>,
    hint_format: Option<IDWriteTextFormat>,
    icon_format: Option<IDWriteTextFormat>,
    target: Option<ID2D1Bitmap1>,
}

impl Painter {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        // SAFETY: Direct2D on the same device as the swap chain; COM objects this owns.
        unsafe {
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let d2d_device = factory.CreateDevice(&dxgi)?;
            let context = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Self {
                context,
                write,
                scale: 0.0,
                name_format: None,
                hint_format: None,
                icon_format: None,
                target: None,
            })
        }
    }

    /// The back buffer is about to be resized or let go of: Direct2D holds it while it's the target.
    pub fn let_go(&mut self) {
        // SAFETY: clears the context's target before the bitmap goes.
        unsafe { self.context.SetTarget(None) };
        self.target = None;
    }

    fn formats(&mut self, scale: f32) -> Result<()> {
        if self.scale == scale && self.name_format.is_some() {
            return Ok(());
        }
        let make = |family: windows::core::PCWSTR,
                    weight: DWRITE_FONT_WEIGHT,
                    size: f32|
         -> Result<IDWriteTextFormat> {
            // SAFETY: a text format of the shared factory.
            unsafe {
                let format = self.write.CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                Ok(format)
            }
        };
        let name = make(w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0 * scale)?;
        let hint = make(w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_NORMAL, 12.5 * scale)?;
        let icon = make(w!("Segoe Fluent Icons"), DWRITE_FONT_WEIGHT_NORMAL, 12.0 * scale)?;
        // SAFETY: setting up formats this owns; the hint ends in an ellipsis when it doesn't fit.
        unsafe {
            icon.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            name.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            hint.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            let ellipsis = self.write.CreateEllipsisTrimmingSign(&hint)?;
            hint.SetTrimming(&trimming, &ellipsis)?;
        }
        (self.name_format, self.hint_format, self.icon_format, self.scale) =
            (Some(name), Some(hint), Some(icon), scale);
        Ok(())
    }

    fn width_of(&self, text: &str, format: &IDWriteTextFormat) -> Result<f32> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: lays the text out once to measure it.
        unsafe {
            let layout = self.write.CreateTextLayout(&wide, format, 10_000.0, 1_000.0)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            Ok(metrics.widthIncludingTrailingWhitespace.ceil())
        }
    }

    /// The bar's layout for a window `width` wide at `scale`, with `name` measured.
    pub fn layout(&mut self, width: f32, scale: f32, name: &str) -> Result<Layout> {
        self.formats(scale)?;
        let name_width = self.width_of(name, self.name_format.as_ref().expect("made"))?;
        // The hint keeps one width, about HINT_CHARS characters, plus its own rounded inset.
        let typical =
            self.width_of(&"n".repeat(crate::bar::HINT_CHARS), self.hint_format.as_ref().expect("made"))?;
        Ok(Layout::new(width, scale, name_width + 8.0 * scale, typical + 24.0 * scale))
    }

    /// Draws the bar into `back`, the swap chain's back buffer, after the picture. `white` is set
    /// when the back buffer is FP16 scRGB: the monitor's SDR white over 80 nits, which the bar's
    /// colours, made linear, are scaled to, so it looks as it does over an SDR picture.
    pub fn draw(
        &mut self,
        back: &IDXGISurface,
        white: Option<f32>,
        layout: &Layout,
        content: &Content,
    ) -> Result<()> {
        // SAFETY: Direct2D drawing into the back buffer between BeginDraw and EndDraw; brushes made
        // per draw (the bar is drawn only while it shows).
        if self.name_format.is_none() {
            let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
            self.formats(scale)?;
        }
        unsafe {
            if self.target.is_none() {
                let properties = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: if white.is_some() {
                            DXGI_FORMAT_R16G16B16A16_FLOAT
                        } else {
                            DXGI_FORMAT_B8G8R8A8_UNORM
                        },
                        alphaMode: D2D1_ALPHA_MODE_IGNORE,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    colorContext: std::mem::ManuallyDrop::new(None),
                };
                self.target = Some(self.context.CreateBitmapFromDxgiSurface(back, Some(&properties))?);
            }
            let context = &self.context;
            let image: windows::Win32::Graphics::Direct2D::ID2D1Image =
                self.target.as_ref().expect("made").cast()?;
            context.SetTarget(&image);
            context.BeginDraw();
            let brush = |colour: D2D1_COLOR_F| -> Result<ID2D1SolidColorBrush> {
                context.CreateSolidColorBrush(&lit(colour, white), None)
            };
            let rounded = |rect: Rect, radius: f32| D2D1_ROUNDED_RECT {
                rect: d2d(rect),
                radiusX: radius,
                radiusY: radius,
            };
            let pill = layout.pill;
            let radius = (pill.bottom - pill.top) / 2.0;
            context.FillRoundedRectangle(&rounded(pill, radius), &brush(PILL)?);
            context.DrawRoundedRectangle(&rounded(pill, radius), &brush(OUTLINE)?, 1.0, None);

            let text = brush(TEXT)?;
            let name_format = self.name_format.as_ref().expect("made");
            draw_text(context, content.name, name_format, inset(layout.name, 4.0 * self.scale), &text);
            let hint_rect = layout.hint;
            let hint_round = Rect {
                top: hint_rect.top + 4.0 * self.scale,
                bottom: hint_rect.bottom - 4.0 * self.scale,
                ..hint_rect
            };
            context.FillRoundedRectangle(
                &rounded(hint_round, (hint_round.bottom - hint_round.top) / 2.0),
                &brush(HINT)?,
            );
            draw_text(
                context,
                content.hint,
                self.hint_format.as_ref().expect("made"),
                inset(hint_rect, 12.0 * self.scale),
                &text,
            );
            let separator = layout.separator;
            let middle = ((separator.left + separator.right) / 2.0).round();
            let line = Rect {
                left: middle,
                top: separator.top + 9.0 * self.scale,
                right: middle + 1.0,
                bottom: separator.bottom - 9.0 * self.scale,
            };
            context.FillRectangle(&d2d(line), &brush(SEPARATOR)?);
            let icon_format = self.icon_format.as_ref().expect("made");
            for (hit, rect) in &layout.buttons {
                let window_button = matches!(hit, Hit::Minimize | Hit::Maximize | Hit::Close);
                let hovered = content.hover == Some(*hit);
                let round = inset_all(*rect, if window_button { 6.0 * self.scale } else { 2.0 * self.scale });
                let round_radius = (round.bottom - round.top) / 2.0;
                if hovered {
                    let fill = if *hit == Hit::Close { CLOSE_HOVER } else { HOVER };
                    context.FillRoundedRectangle(&rounded(round, round_radius), &brush(fill)?);
                } else if window_button {
                    context.FillRoundedRectangle(&rounded(round, round_radius), &brush(ROUND)?);
                }
                let glyph = match hit {
                    Hit::Fullscreen if content.fullscreen => LEAVE_FULLSCREEN,
                    Hit::Fullscreen => FULLSCREEN,
                    Hit::More => MORE,
                    Hit::Minimize => MINIMIZE,
                    Hit::Maximize if content.maximized => RESTORE,
                    Hit::Maximize => MAXIMIZE,
                    _ => CLOSE,
                };
                draw_text(context, glyph, icon_format, *rect, &text);
            }
            context.EndDraw(None, None)
        }
    }
}

/// A colour for the back buffer: as it is in sRGB, or made linear and scaled to SDR white in scRGB.
fn lit(colour: D2D1_COLOR_F, white: Option<f32>) -> D2D1_COLOR_F {
    let Some(white) = white else { return colour };
    let linear = |value: f32| {
        if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
    };
    D2D1_COLOR_F {
        r: linear(colour.r) * white,
        g: linear(colour.g) * white,
        b: linear(colour.b) * white,
        a: colour.a,
    }
}

fn d2d(rect: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom }
}

fn inset(rect: Rect, by: f32) -> Rect {
    Rect { left: rect.left + by, right: rect.right - by, ..rect }
}

fn inset_all(rect: Rect, by: f32) -> Rect {
    Rect { left: rect.left + by, top: rect.top + by, right: rect.right - by, bottom: rect.bottom - by }
}

fn draw_text(
    context: &ID2D1DeviceContext,
    text: &str,
    format: &IDWriteTextFormat,
    rect: Rect,
    brush: &ID2D1SolidColorBrush,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: text drawn inside BeginDraw/EndDraw with objects that live for the call.
    unsafe {
        context.DrawText(
            &wide,
            format,
            &d2d(rect),
            brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        )
    };
}
