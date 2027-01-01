// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Bounded PNG decoding with strict IEND/IDAT validation, colour-space metadata checking
//! (`gAMA`, `sRGB`, `iCCP`, `cHRM`, `cICP`), and canonical 16-bit pixel unpacking.

use crate::image_diff::{ImageDiffError, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, MAX_PNG_BYTES};
use flate2::read::ZlibDecoder;
use png::{BitDepth, ColorType, DecodeOptions, Decoder, Info, Limits, Transformations};
use std::io::{self, Cursor, Read};

/// Maximum memory `png::Decoder` may allocate while decoding a frame (160 MiB).
const MAX_DECODED_BYTES: usize = 160 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
/// Standard sRGB chromaticities scaled by 100_000: `(wx, wy, rx, ry, gx, gy, bx, by)`.
const SRGB_CHRM: [u32; 8] = [31_270, 32_900, 64_000, 33_000, 30_000, 60_000, 15_000, 6_000];

/// Colour-space metadata extracted from PNG chunks so images with incompatible colour spaces
/// or transfer functions are never silently compared as identical sRGB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColourProfile {
    /// Standard sRGB (explicit `sRGB` chunk, untagged, or standard `gAMA` ~ 1/2.2 without conflicting chunks).
    Srgb,
    /// Non-sRGB explicit `gAMA` chunk (value scaled by `100_000`, e.g. `100_000` for linear 1.0).
    Gamma(u32),
    /// Non-sRGB chromaticities (`cHRM`) with optional `gAMA`.
    Chromaticities { gamma: Option<u32>, chrm: [u32; 8] },
    /// Embedded `iCCP` ICC profile bytes.
    Icc(Vec<u8>),
    /// Coding-independent code points (`cICP`, e.g. HDR PQ/HLG or Display P3).
    Cicp { primaries: u8, transfer: u8, matrix: u8, full_range: bool },
}

impl ColourProfile {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Srgb => "sRGB".into(),
            Self::Gamma(g) => format!("gAMA {:.5}", f64::from(*g) / 100_000.0),
            Self::Chromaticities { gamma: Some(g), .. } => {
                format!("custom cHRM with gAMA {:.5}", f64::from(*g) / 100_000.0)
            }
            Self::Chromaticities { gamma: None, .. } => "custom cHRM colour space".into(),
            Self::Icc(bytes) => format!("iCCP profile ({} bytes)", bytes.len()),
            Self::Cicp { primaries, transfer, .. } => {
                format!("cICP (primaries={primaries}, transfer={transfer})")
            }
        }
    }

    /// Converts a normalized sample `c` in `[0.0, 1.0]` into linear light for OKLab conversion.
    #[inline]
    pub(crate) fn to_linear(&self, c: f32) -> f32 {
        let c = c.clamp(0.0, 1.0);
        match *self {
            Self::Gamma(g) if g > 0 => c.powf(100_000.0 / g as f32),
            Self::Chromaticities { gamma: Some(g), .. } if g > 0 => c.powf(100_000.0 / g as f32),
            _ => srgb_to_linear(c),
        }
    }
}

/// Decoded RGBA image storing both exact canonical 16-bit integer samples (`u8` widened by `* 257`)
/// and unified `f32` normalized samples (`raw16 / 65535.0`).
pub(crate) struct DecodedImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bit_depth: u8,
    pub(crate) has_alpha: bool,
    pub(crate) colour: ColourProfile,
    pub(crate) raw16: Vec<[u16; 4]>,
    pub(crate) pixels: Vec<[f32; 4]>,
}

pub(crate) fn decode_png(which: &'static str, bytes: &[u8]) -> Result<DecodedImage, ImageDiffError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(ImageDiffError::InputTooLarge { which, bytes: bytes.len(), limit: MAX_PNG_BYTES });
    }
    let mut decode_opts = DecodeOptions::default();
    decode_opts.set_ignore_adler32(false);
    decode_opts.set_ignore_crc(false);

    let mut decoder = Decoder::new_with_options(Cursor::new(bytes), decode_opts);
    decoder.set_limits(Limits { bytes: MAX_DECODED_BYTES });
    // Expand 1/2/4-bit grayscale, indexed palette, and tRNS transparency while keeping 16-bit precision.
    decoder.set_transformations(Transformations::EXPAND);

    let mut reader =
        decoder.read_info().map_err(|e| ImageDiffError::DecodeFailed { which, message: e.to_string() })?;

    let info = reader.info();
    let width = info.width;
    let height = info.height;
    let raw_color_type = info.color_type;
    let raw_bit_depth = info.bit_depth;
    let interlaced = info.interlaced;
    let colour = extract_colour_profile(info);

    let pixel_count = (width as usize).saturating_mul(height as usize);
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || pixel_count > MAX_IMAGE_PIXELS
    {
        return Err(ImageDiffError::InvalidDimensions { which, width, height });
    }

    let buf_size = reader.output_buffer_size().filter(|&sz| sz <= MAX_DECODED_BYTES).ok_or_else(|| {
        ImageDiffError::DecodeFailed { which, message: "decoded image exceeds memory bound".into() }
    })?;
    let mut raw = vec![0u8; buf_size];
    let frame = reader
        .next_frame(&mut raw)
        .map_err(|e| ImageDiffError::DecodeFailed { which, message: e.to_string() })?;

    // Finish reading through the complete CRC-checked IEND chunk (rejects truncated/missing IEND).
    reader.finish().map_err(|e| ImageDiffError::DecodeFailed { which, message: e.to_string() })?;

    // Verify the decompressed IDAT stream has the exact raw filtered byte count declared by IHDR
    // (rejects extra rows hidden behind a shrunk IHDR as well as truncated row streams).
    verify_idat_exact_extent(which, bytes, width, height, raw_color_type, raw_bit_depth, interlaced)?;

    let data = &raw[..frame.buffer_size()];
    let bit_depth = match frame.bit_depth {
        BitDepth::Eight => 8,
        BitDepth::Sixteen => 16,
        other => {
            return Err(ImageDiffError::DecodeFailed {
                which,
                message: format!("unsupported decoded bit depth {other:?}"),
            });
        }
    };
    let has_alpha = matches!(frame.color_type, ColorType::GrayscaleAlpha | ColorType::Rgba);
    let (raw16, pixels) = unpack_canonical_16(which, data, pixel_count, frame.color_type, bit_depth)?;
    Ok(DecodedImage { width, height, bit_depth, has_alpha, colour, raw16, pixels })
}

fn extract_colour_profile(info: &Info<'_>) -> ColourProfile {
    if let Some(cicp) = info.coding_independent_code_points {
        // ITU-T H.273 / PNG cICP for standard sRGB is primaries=1, transfer=13, matrix=0, full_range=true.
        if cicp.color_primaries == 1
            && cicp.transfer_function == 13
            && cicp.matrix_coefficients == 0
            && cicp.is_video_full_range_image
        {
            return ColourProfile::Srgb;
        }
        return ColourProfile::Cicp {
            primaries: cicp.color_primaries,
            transfer: cicp.transfer_function,
            matrix: cicp.matrix_coefficients,
            full_range: cicp.is_video_full_range_image,
        };
    }
    if let Some(icc) = &info.icc_profile {
        return ColourProfile::Icc(icc.to_vec());
    }
    if info.srgb.is_some() {
        return ColourProfile::Srgb;
    }

    let gamma_scaled = info.gamma().or(info.source_gamma).map(|g| g.into_scaled()).filter(|&g| g > 0);
    let is_srgb_gamma = gamma_scaled.is_none_or(|g| (45_000..=46_000).contains(&g));

    if let Some(chrm) = info.chromaticities().or(info.source_chromaticities) {
        let vals = [
            chrm.white.0.into_scaled(),
            chrm.white.1.into_scaled(),
            chrm.red.0.into_scaled(),
            chrm.red.1.into_scaled(),
            chrm.green.0.into_scaled(),
            chrm.green.1.into_scaled(),
            chrm.blue.0.into_scaled(),
            chrm.blue.1.into_scaled(),
        ];
        let is_srgb_chrm = vals.iter().zip(SRGB_CHRM.iter()).all(|(&a, &b)| a.abs_diff(b) <= 250);
        if !is_srgb_chrm {
            return ColourProfile::Chromaticities {
                gamma: (!is_srgb_gamma).then_some(gamma_scaled).flatten(),
                chrm: vals,
            };
        }
    }

    if let Some(g) = gamma_scaled
        && !is_srgb_gamma
    {
        return ColourProfile::Gamma(g);
    }

    ColourProfile::Srgb
}

/// Validates PNG chunk framing through `IEND` and verifies that the concatenated `IDAT` zlib
/// stream decompresses to the exact number of filtered scanline bytes implied by `IHDR`.
fn verify_idat_exact_extent(
    which: &'static str,
    bytes: &[u8],
    width: u32,
    height: u32,
    color_type: ColorType,
    bit_depth: BitDepth,
    interlaced: bool,
) -> Result<(), ImageDiffError> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(ImageDiffError::DecodeFailed { which, message: "missing PNG signature".into() });
    }

    let mut pos = 8usize;
    let mut idat_slices: Vec<&[u8]> = Vec::new();
    let mut saw_iend = false;

    while pos < bytes.len() {
        if bytes.len() - pos < 12 {
            return Err(ImageDiffError::DecodeFailed { which, message: "truncated PNG chunk header".into() });
        }
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let payload_start = pos + 8;
        let Some(payload_end) = payload_start.checked_add(len) else {
            return Err(ImageDiffError::DecodeFailed { which, message: "PNG chunk length overflow".into() });
        };
        let Some(chunk_end) = payload_end.checked_add(4) else {
            return Err(ImageDiffError::DecodeFailed { which, message: "PNG chunk length overflow".into() });
        };
        if chunk_end > bytes.len() {
            return Err(ImageDiffError::DecodeFailed { which, message: "truncated PNG chunk".into() });
        }
        if chunk_type == b"IDAT" {
            idat_slices.push(&bytes[payload_start..payload_end]);
        } else if chunk_type == b"IEND" {
            if len != 0 {
                return Err(ImageDiffError::DecodeFailed {
                    which,
                    message: "IEND chunk must be empty".into(),
                });
            }
            saw_iend = true;
            break;
        }
        pos = chunk_end;
    }

    if !saw_iend {
        return Err(ImageDiffError::DecodeFailed {
            which,
            message: "PNG is missing complete IEND chunk".into(),
        });
    }
    if idat_slices.is_empty() {
        return Err(ImageDiffError::DecodeFailed { which, message: "PNG has no IDAT chunk".into() });
    }

    let expected =
        expected_raw_idat_bytes(width, height, color_type, bit_depth, interlaced).ok_or_else(|| {
            ImageDiffError::DecodeFailed { which, message: "raw scanline size overflow".into() }
        })?;
    let max_allowed = expected.saturating_add(1);

    let mut zlib = ZlibDecoder::new(SliceChainReader::new(idat_slices));
    let mut scratch = [0u8; 16 * 1024];
    let mut decompressed: u64 = 0;

    loop {
        let remaining_cap = max_allowed.saturating_sub(decompressed);
        if remaining_cap == 0 {
            return Err(ImageDiffError::DecodeFailed {
                which,
                message: "IDAT stream contains extra scanline data beyond IHDR dimensions".into(),
            });
        }
        let to_read = (remaining_cap as usize).min(scratch.len());
        let n = zlib.read(&mut scratch[..to_read]).map_err(|e| ImageDiffError::DecodeFailed {
            which,
            message: format!("invalid IDAT stream: {e}"),
        })?;
        if n == 0 {
            break;
        }
        decompressed = decompressed.saturating_add(n as u64);
    }

    if decompressed < expected {
        return Err(ImageDiffError::DecodeFailed {
            which,
            message: format!(
                "IDAT stream has too few scanline bytes ({decompressed} vs expected {expected})"
            ),
        });
    }
    if decompressed > expected {
        return Err(ImageDiffError::DecodeFailed {
            which,
            message: "IDAT stream contains extra scanline data beyond IHDR dimensions".into(),
        });
    }

    Ok(())
}

fn expected_raw_idat_bytes(
    width: u32,
    height: u32,
    color_type: ColorType,
    bit_depth: BitDepth,
    interlaced: bool,
) -> Option<u64> {
    let channels: u64 = match color_type {
        ColorType::Grayscale | ColorType::Indexed => 1,
        ColorType::GrayscaleAlpha => 2,
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
    };
    let depth_bits: u64 = match bit_depth {
        BitDepth::One => 1,
        BitDepth::Two => 2,
        BitDepth::Four => 4,
        BitDepth::Eight => 8,
        BitDepth::Sixteen => 16,
    };
    let bpp = channels.checked_mul(depth_bits)?;
    let row_bytes = |pw: u64| -> Option<u64> {
        let bits = pw.checked_mul(bpp)?;
        1u64.checked_add(bits.div_ceil(8))
    };

    if !interlaced {
        let rb = row_bytes(u64::from(width))?;
        return u64::from(height).checked_mul(rb);
    }

    // Adam7 interlacing pass geometry: (x_start, y_start, x_step, y_step).
    const PASSES: [(u32, u32, u32, u32); 7] =
        [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];
    let mut total = 0u64;
    for &(x0, y0, dx, dy) in &PASSES {
        if width <= x0 || height <= y0 {
            continue;
        }
        let pw = u64::from((width - x0).div_ceil(dx));
        let ph = u64::from((height - y0).div_ceil(dy));
        let pass_bytes = ph.checked_mul(row_bytes(pw)?)?;
        total = total.checked_add(pass_bytes)?;
    }
    Some(total)
}

struct SliceChainReader<'a> {
    slices: Vec<&'a [u8]>,
    index: usize,
    offset: usize,
}

impl<'a> SliceChainReader<'a> {
    fn new(slices: Vec<&'a [u8]>) -> Self {
        Self { slices, index: 0, offset: 0 }
    }
}

impl Read for SliceChainReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.index < self.slices.len() {
            let cur = &self.slices[self.index][self.offset..];
            if cur.is_empty() {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let n = cur.len().min(buf.len());
            buf[..n].copy_from_slice(&cur[..n]);
            self.offset += n;
            return Ok(n);
        }
        Ok(0)
    }
}

type UnpackedPixels = (Vec<[u16; 4]>, Vec<[f32; 4]>);

/// Unpacks decoded PNG pixels into exact canonical 16-bit RGBA (`u8` widened by `* 257`) and
/// unified `f32` samples normalized by a single `/ 65535.0` divisor.
fn unpack_canonical_16(
    which: &'static str,
    data: &[u8],
    pixel_count: usize,
    color_type: ColorType,
    bit_depth: u8,
) -> Result<UnpackedPixels, ImageDiffError> {
    let channels: usize = match color_type {
        ColorType::Grayscale => 1,
        ColorType::GrayscaleAlpha => 2,
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
        other => {
            return Err(ImageDiffError::DecodeFailed {
                which,
                message: format!("unsupported decoded color type {other:?}"),
            });
        }
    };
    let sample_bytes = if bit_depth == 16 { 2 } else { 1 };
    let expected = pixel_count
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(sample_bytes))
        .ok_or_else(|| ImageDiffError::DecodeFailed { which, message: "buffer length overflow".into() })?;
    if data.len() < expected {
        return Err(ImageDiffError::DecodeFailed { which, message: "truncated pixel data".into() });
    }

    const INV65535: f32 = 1.0 / 65535.0;
    let mut raw16 = Vec::with_capacity(pixel_count);
    let mut pixels = Vec::with_capacity(pixel_count);

    if bit_depth == 8 {
        let widen = |v: u8| u16::from(v) * 257;
        for chunk in data[..expected].chunks_exact(channels) {
            let s16 = match channels {
                1 => {
                    let g = widen(chunk[0]);
                    [g, g, g, u16::MAX]
                }
                2 => {
                    let g = widen(chunk[0]);
                    [g, g, g, widen(chunk[1])]
                }
                3 => [widen(chunk[0]), widen(chunk[1]), widen(chunk[2]), u16::MAX],
                4 => [widen(chunk[0]), widen(chunk[1]), widen(chunk[2]), widen(chunk[3])],
                _ => unreachable!(),
            };
            raw16.push(s16);
            pixels.push([
                s16[0] as f32 * INV65535,
                s16[1] as f32 * INV65535,
                s16[2] as f32 * INV65535,
                s16[3] as f32 * INV65535,
            ]);
        }
    } else {
        let step = channels * 2;
        let read_u16 = |b0: u8, b1: u8| u16::from_be_bytes([b0, b1]);
        for chunk in data[..expected].chunks_exact(step) {
            let s16 = match channels {
                1 => {
                    let g = read_u16(chunk[0], chunk[1]);
                    [g, g, g, u16::MAX]
                }
                2 => {
                    let g = read_u16(chunk[0], chunk[1]);
                    [g, g, g, read_u16(chunk[2], chunk[3])]
                }
                3 => [
                    read_u16(chunk[0], chunk[1]),
                    read_u16(chunk[2], chunk[3]),
                    read_u16(chunk[4], chunk[5]),
                    u16::MAX,
                ],
                4 => [
                    read_u16(chunk[0], chunk[1]),
                    read_u16(chunk[2], chunk[3]),
                    read_u16(chunk[4], chunk[5]),
                    read_u16(chunk[6], chunk[7]),
                ],
                _ => unreachable!(),
            };
            raw16.push(s16);
            pixels.push([
                s16[0] as f32 * INV65535,
                s16[1] as f32 * INV65535,
                s16[2] as f32 * INV65535,
                s16[3] as f32 * INV65535,
            ]);
        }
    }
    Ok((raw16, pixels))
}

#[inline]
pub(crate) fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}
