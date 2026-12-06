//! On-demand screenshot downscaling and PNG/JPEG encoding for headless MCP screen handlers.

use base64::Engine;
use jpeg_encoder::{ColorType as JpegColor, Encoder as JpegEncoder};
use png::{BitDepth, ColorType as PngColor, Encoder as PngEncoder};

/// Pixel layout of a captured frame buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 8-bit BGRA (DXGI `B8G8R8A8_UNORM`, Linux `AR24`, macOS `BGRA`).
    Bgra8,
    /// 8-bit BGRX (DXGI `B8G8R8X8_UNORM`, Linux `XR24`, alpha ignored).
    Bgrx8,
    /// 8-bit RGBA (DXGI `R8G8B8A8_UNORM`, Linux `AB24`, PPM/PNG RGB expanded).
    Rgba8,
    /// 16-bit half-float scRGB (`DXGI_FORMAT_R16G16B16A16_FLOAT`, macOS `'RGhA'`).
    Rgba16F,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 | Self::Bgrx8 | Self::Rgba8 => 4,
            Self::Rgba16F => 8,
        }
    }
}

/// Encoded screenshot ready to send over JSON-RPC or write to `out_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub base64: String,
    pub format: String,
    pub width: u32,
    pub height: u32,
}

/// Borrowed frame buffer passed to [`encode_screenshot`].
#[derive(Debug, Clone, Copy)]
pub struct FrameView<'a> {
    pub pixels: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
}

/// Output format, JPEG quality, and optional max width for [`encode_screenshot`].
#[derive(Debug, Clone, Copy)]
pub struct EncodeOptions<'a> {
    pub format: &'a str,
    pub quality: u8,
    pub max_width: Option<u32>,
}

/// Converts `frame` to tight RGB (3 bytes/px), optionally downscaling to `max_width`,
/// and encodes as PNG or JPEG. `"webp"` falls back cleanly to `"png"` (which `format` reflects).
pub fn encode_screenshot(frame: FrameView<'_>, opts: EncodeOptions<'_>) -> Result<EncodedImage, String> {
    let FrameView { pixels, width, height, stride, format: fmt } = frame;
    if width == 0 || height == 0 {
        return Err("cannot encode a 0x0 frame".into());
    }
    let min_stride = (width as usize)
        .checked_mul(fmt.bytes_per_pixel())
        .ok_or_else(|| "frame dimensions overflow".to_owned())?;
    if stride < min_stride {
        return Err(format!("stride {stride} smaller than row size {min_stride}"));
    }
    let needed = stride
        .checked_mul(height as usize - 1)
        .and_then(|s| s.checked_add(min_stride))
        .ok_or_else(|| "buffer size overflow".to_owned())?;
    if pixels.len() < needed {
        return Err(format!("frame buffer too small: got {}, need {needed}", pixels.len()));
    }

    let (out_w, out_h) = target_dimensions(width, height, opts.max_width);
    let rgb = extract_and_scale_rgb(pixels, width, height, stride, fmt, out_w, out_h);

    let use_jpeg = opts.format.eq_ignore_ascii_case("jpeg") || opts.format.eq_ignore_ascii_case("jpg");
    let (bytes, out_fmt) = if use_jpeg {
        (encode_jpeg(&rgb, out_w, out_h, opts.quality.clamp(1, 100))?, "jpeg".to_owned())
    } else {
        (encode_png(&rgb, out_w, out_h)?, "png".to_owned())
    };
    let base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(EncodedImage { bytes, base64, format: out_fmt, width: out_w, height: out_h })
}

/// Encodes already-encoded PNG bytes (e.g. QMP screendump) into `EncodedImage`, re-encoding if
/// downscaling or JPEG output is requested.
pub fn transcode_png(
    png_bytes: &[u8],
    req_format: &str,
    quality: u8,
    max_width: Option<u32>,
) -> Result<EncodedImage, String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().map_err(|e| format!("decode png: {e}"))?;
    let buf_size = reader.output_buffer_size();
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("read png frame: {e}"))?;
    let width = info.width;
    let height = info.height;
    let raw = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        PngColor::Rgba => raw.to_vec(),
        PngColor::Rgb => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for px in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        other => return Err(format!("unsupported png color type: {other:?}")),
    };
    encode_screenshot(
        FrameView { pixels: &rgba, width, height, stride: width as usize * 4, format: PixelFormat::Rgba8 },
        EncodeOptions { format: req_format, quality, max_width },
    )
}

fn target_dimensions(width: u32, height: u32, max_width: Option<u32>) -> (u32, u32) {
    match max_width.filter(|&mw| mw > 0 && mw < width) {
        Some(mw) => {
            let scaled_h = ((height as u64 * mw as u64) / width as u64).max(1) as u32;
            (mw, scaled_h)
        }
        None => (width, height),
    }
}

fn extract_and_scale_rgb(
    pixels: &[u8],
    src_w: u32,
    src_h: u32,
    stride: usize,
    fmt: PixelFormat,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(dst_w as usize * dst_h as usize * 3);
    let bpp = fmt.bytes_per_pixel();
    for dy in 0..dst_h {
        let sy = ((dy as u64 * src_h as u64) / dst_h as u64) as usize;
        let row = &pixels[sy * stride..];
        for dx in 0..dst_w {
            let sx = ((dx as u64 * src_w as u64) / dst_w as u64) as usize;
            let px = &row[sx * bpp..sx * bpp + bpp];
            let [r, g, b] = sample_rgb(px, fmt);
            out.push(r);
            out.push(g);
            out.push(b);
        }
    }
    out
}

#[inline]
fn sample_rgb(px: &[u8], fmt: PixelFormat) -> [u8; 3] {
    match fmt {
        PixelFormat::Bgra8 | PixelFormat::Bgrx8 => [px[2], px[1], px[0]],
        PixelFormat::Rgba8 => [px[0], px[1], px[2]],
        PixelFormat::Rgba16F => {
            let r = f16_to_srgb8(u16::from_le_bytes([px[0], px[1]]));
            let g = f16_to_srgb8(u16::from_le_bytes([px[2], px[3]]));
            let b = f16_to_srgb8(u16::from_le_bytes([px[4], px[5]]));
            [r, g, b]
        }
    }
}

/// Converts IEEE 754 binary16 scRGB linear component to clamped 8-bit sRGB.
fn f16_to_srgb8(bits: u16) -> u8 {
    let lin = f16_to_f32(bits).clamp(0.0, 1.0);
    let srgb = if lin <= 0.003_130_8 { lin * 12.92 } else { 1.055 * lin.powf(1.0 / 2.4) - 0.055 };
    (srgb.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) & 1) as u32;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let frac = (bits & 0x3ff) as u32;
    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign << 31
        } else {
            // Subnormal half-float
            let mut e = 127 - 14;
            let mut f = frac;
            while (f & 0x400) == 0 {
                f <<= 1;
                e -= 1;
            }
            (sign << 31) | (e << 23) | ((f & 0x3ff) << 13)
        }
    } else if exp == 31 {
        (sign << 31) | (0xff << 23) | (frac << 13)
    } else {
        (sign << 31) | ((exp + 127 - 15) << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

fn encode_png(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = PngEncoder::new(&mut out, width, height);
        enc.set_color(PngColor::Rgb);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
        writer.write_image_data(rgb).map_err(|e| format!("png write: {e}"))?;
    }
    Ok(out)
}

fn encode_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let width_u16 = u16::try_from(width).map_err(|_| "image too wide for jpeg".to_owned())?;
    let height_u16 = u16::try_from(height).map_err(|_| "image too tall for jpeg".to_owned())?;
    let mut out = Vec::new();
    JpegEncoder::new(&mut out, quality)
        .encode(rgb, width_u16, height_u16, JpegColor::Rgb)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_bgra8_png_and_jpeg_and_downscales() {
        // 4x2 solid red in BGRA: [B=0, G=0, R=255, A=255]
        let mut buf = Vec::new();
        for _ in 0..8 {
            buf.extend_from_slice(&[0, 0, 255, 255]);
        }
        let png_img = encode_screenshot(
            FrameView { pixels: &buf, width: 4, height: 2, stride: 16, format: PixelFormat::Bgra8 },
            EncodeOptions { format: "png", quality: 80, max_width: Some(2) },
        )
        .unwrap();
        assert_eq!((png_img.width, png_img.height), (2, 1));
        assert_eq!(png_img.format, "png");
        assert!(png_img.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let jpg_img = encode_screenshot(
            FrameView { pixels: &buf, width: 4, height: 2, stride: 16, format: PixelFormat::Bgra8 },
            EncodeOptions { format: "jpeg", quality: 85, max_width: None },
        )
        .unwrap();
        assert_eq!((jpg_img.width, jpg_img.height), (4, 2));
        assert_eq!(jpg_img.format, "jpeg");
        assert!(jpg_img.bytes.starts_with(&[0xff, 0xd8, 0xff]));
    }

    #[test]
    fn encodes_rgba16f_scrgb_to_valid_png() {
        // 1x1 white: 1.0 in f16 = 0x3c00
        let one = 0x3c00u16.to_le_bytes();
        let zero = 0x0000u16.to_le_bytes();
        let px = [one[0], one[1], zero[0], zero[1], zero[0], zero[1], one[0], one[1]];
        let img = encode_screenshot(
            FrameView { pixels: &px, width: 1, height: 1, stride: 8, format: PixelFormat::Rgba16F },
            EncodeOptions { format: "png", quality: 80, max_width: None },
        )
        .unwrap();
        assert_eq!((img.width, img.height), (1, 1));
        let transcoded = transcode_png(&img.bytes, "jpeg", 90, None).unwrap();
        assert_eq!(transcoded.format, "jpeg");
    }
}
