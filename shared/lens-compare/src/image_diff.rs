// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Perceptual PNG comparison for rendered frames (8-bit and 16-bit, alpha reported separately).
//!
//! Colour differences are measured in OKLab multiplied by 100 (`oklab_100`, where 0 is identical
//! and 100 is black-to-white). With `tolerance > 0`, 1-pixel edge shifts (symmetric 3x3 Hausdorff
//! distance) and low-amplitude zero-mean dithering (3x3 local average) are tolerated so benign
//! rasterization differences do not cry wolf, while black/solid outputs, missing objects, garbled
//! blocks, swapped channels, wrong colours, upside-down frames, old frames, and alpha errors are
//! caught and diagnosed.

use crate::image_diag::{diagnose_difference, find_diff_regions, render_diff_png};
use png::{BitDepth, ColorType, Decoder, Limits, Transformations};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Write as _};
use std::io::Cursor;

/// Colour space identifier reported in text and JSON output.
pub const COLOR_SPACE_NAME: &str = "oklab_100";
/// Default perceptual tolerance in `oklab_100` units (roughly 3 JND / subtle 8-bit rounding).
pub const DEFAULT_TOLERANCE: f64 = 3.0;
/// Maximum raw PNG input size accepted from callers (64 MiB).
pub const MAX_PNG_BYTES: usize = 64 * 1024 * 1024;
/// Maximum width or height accepted (16,384 px).
pub const MAX_IMAGE_DIM: u32 = 16_384;
/// Maximum total pixels accepted (16.7 MP, covers 4K and 5K while bounding guest-input memory).
pub const MAX_IMAGE_PIXELS: usize = 16 * 1024 * 1024;
/// Maximum memory `png::Decoder` may allocate while decoding a frame (160 MiB).
const MAX_DECODED_BYTES: usize = 160 * 1024 * 1024;
/// Maximum number of `--ignore` rectangles accepted.
pub const MAX_IGNORE_RECTS: usize = 256;

/// Axis-aligned pixel rectangle (`x, y, width, height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn contains(self, px: u32, py: u32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x.saturating_add(self.width)
            && py < self.y.saturating_add(self.height)
    }
}

/// Options controlling [`diff_png_bytes`].
#[derive(Debug, Clone, PartialEq)]
pub struct ImageDiffOptions {
    /// Perceptual tolerance in `oklab_100` units (`0.0..=100.0`, default `3.0`).
    /// Setting `0.0` disables 1-pixel edge-shift and dithering slack.
    pub tolerance: f64,
    /// Pixel rectangles excluded from comparison.
    pub ignore: Vec<Rect>,
    /// Whether to render a visual diff PNG.
    pub render_diff_png: bool,
}

impl Default for ImageDiffOptions {
    fn default() -> Self {
        Self { tolerance: DEFAULT_TOLERANCE, ignore: Vec::new(), render_diff_png: false }
    }
}

/// Verdict for a picture comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageVerdict {
    Same,
    Different,
    Unclear,
}

impl ImageVerdict {
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Same => 0,
            Self::Different => 1,
            Self::Unclear => 2,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Different => "different",
            Self::Unclear => "unclear",
        }
    }
}

/// Diagnostic classification explaining why two pictures differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDiffReason {
    WithinTolerance,
    AllPixelsIgnored,
    BlackImage,
    SingleColour,
    UpsideDown,
    SwappedChannels,
    GarbledBlocks,
    WrongColours,
    MissingObject,
    OldFrame,
    AlphaDiffers,
}

/// Bounding box and magnitude of one connected differing region.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub differing_pixels: u64,
    pub share: f64,
    pub max_diff: f64,
}

/// Separate alpha-channel difference statistics (on a `0..=100` opacity percent scale).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlphaDiffStats {
    pub present_in_reference: bool,
    pub present_in_actual: bool,
    pub differing_pixels: u64,
    pub differing_share: f64,
    pub mean_diff_pct: f64,
    pub max_diff_pct: f64,
}

/// Structured result of comparing two PNG images.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageDiffReport {
    pub schema_version: u32,
    pub verdict: ImageVerdict,
    pub exit_code: u8,
    pub reason: ImageDiffReason,
    pub reason_text: String,
    pub color_space: String,
    pub tolerance: f64,
    pub width: u32,
    pub height: u32,
    pub reference_bit_depth: u8,
    pub actual_bit_depth: u8,
    pub compared_pixels: u64,
    pub ignored_pixels: u64,
    pub differing_pixels: u64,
    pub differing_share: f64,
    pub mean_diff: f64,
    pub max_diff: f64,
    pub alpha: AlphaDiffStats,
    pub regions: Vec<DiffRegion>,
}

/// Errors returned when PNG inputs cannot be decoded or compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageDiffError {
    InputTooLarge { which: &'static str, bytes: usize, limit: usize },
    DecodeFailed { which: &'static str, message: String },
    InvalidDimensions { which: &'static str, width: u32, height: u32 },
    SizeMismatch { ref_width: u32, ref_height: u32, actual_width: u32, actual_height: u32 },
    InvalidOptions(String),
    EncodeFailed(String),
}

impl fmt::Display for ImageDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { which, bytes, limit } => {
                write!(f, "{which} PNG is too large ({bytes} bytes, limit {limit})")
            }
            Self::DecodeFailed { which, message } => write!(f, "could not decode {which} PNG: {message}"),
            Self::InvalidDimensions { which, width, height } => {
                write!(f, "{which} PNG has unsupported dimensions {width}x{height}")
            }
            Self::SizeMismatch { ref_width, ref_height, actual_width, actual_height } => write!(
                f,
                "same size needed: reference is {ref_width}x{ref_height}, actual is {actual_width}x{actual_height}"
            ),
            Self::InvalidOptions(msg) => f.write_str(msg),
            Self::EncodeFailed(msg) => write!(f, "could not encode diff PNG: {msg}"),
        }
    }
}

impl std::error::Error for ImageDiffError {}

/// Decoded normalized RGBA image (sRGB `0.0..=1.0` for R, G, B and linear `0.0..=1.0` for alpha).
pub(crate) struct DecodedImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bit_depth: u8,
    pub(crate) has_alpha: bool,
    pub(crate) pixels: Vec<[f32; 4]>,
}

/// Compares two PNG byte slices and optionally renders an annotated 8-bit RGBA diff PNG.
pub fn diff_png_bytes(
    reference_png: &[u8],
    actual_png: &[u8],
    opts: &ImageDiffOptions,
) -> Result<(ImageDiffReport, Option<Vec<u8>>), ImageDiffError> {
    if !opts.tolerance.is_finite() || opts.tolerance < 0.0 || opts.tolerance > 100.0 {
        return Err(ImageDiffError::InvalidOptions(format!(
            "tolerance must be between 0 and 100, got {}",
            opts.tolerance
        )));
    }
    if opts.ignore.len() > MAX_IGNORE_RECTS {
        return Err(ImageDiffError::InvalidOptions(format!(
            "at most {MAX_IGNORE_RECTS} --ignore rectangles are allowed"
        )));
    }

    let ref_img = decode_png("reference", reference_png)?;
    let act_img = decode_png("actual", actual_png)?;

    if ref_img.width != act_img.width || ref_img.height != act_img.height {
        return Err(ImageDiffError::SizeMismatch {
            ref_width: ref_img.width,
            ref_height: ref_img.height,
            actual_width: act_img.width,
            actual_height: act_img.height,
        });
    }

    compare_decoded(&ref_img, &act_img, opts)
}

fn decode_png(which: &'static str, bytes: &[u8]) -> Result<DecodedImage, ImageDiffError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(ImageDiffError::InputTooLarge { which, bytes: bytes.len(), limit: MAX_PNG_BYTES });
    }
    let mut decoder = Decoder::new_with_limits(Cursor::new(bytes), Limits { bytes: MAX_DECODED_BYTES });
    // Expand 1/2/4-bit grayscale, indexed palette, and tRNS transparency, while keeping 16-bit precision.
    decoder.set_transformations(Transformations::EXPAND);
    let mut reader =
        decoder.read_info().map_err(|e| ImageDiffError::DecodeFailed { which, message: e.to_string() })?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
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
    let pixels = unpack_pixels(which, data, pixel_count, frame.color_type, bit_depth)?;
    Ok(DecodedImage { width, height, bit_depth, has_alpha, pixels })
}

fn unpack_pixels(
    which: &'static str,
    data: &[u8],
    pixel_count: usize,
    color_type: ColorType,
    bit_depth: u8,
) -> Result<Vec<[f32; 4]>, ImageDiffError> {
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

    let mut out = Vec::with_capacity(pixel_count);
    if bit_depth == 8 {
        const INV255: f32 = 1.0 / 255.0;
        let step = channels;
        for chunk in data[..expected].chunks_exact(step) {
            let px = match channels {
                1 => {
                    let g = chunk[0] as f32 * INV255;
                    [g, g, g, 1.0]
                }
                2 => {
                    let g = chunk[0] as f32 * INV255;
                    [g, g, g, chunk[1] as f32 * INV255]
                }
                3 => [chunk[0] as f32 * INV255, chunk[1] as f32 * INV255, chunk[2] as f32 * INV255, 1.0],
                4 => [
                    chunk[0] as f32 * INV255,
                    chunk[1] as f32 * INV255,
                    chunk[2] as f32 * INV255,
                    chunk[3] as f32 * INV255,
                ],
                _ => unreachable!(),
            };
            out.push(px);
        }
    } else {
        const INV65535: f32 = 1.0 / 65535.0;
        let step = channels * 2;
        let u16_norm = |b0: u8, b1: u8| u16::from_be_bytes([b0, b1]) as f32 * INV65535;
        for chunk in data[..expected].chunks_exact(step) {
            let px = match channels {
                1 => {
                    let g = u16_norm(chunk[0], chunk[1]);
                    [g, g, g, 1.0]
                }
                2 => {
                    let g = u16_norm(chunk[0], chunk[1]);
                    [g, g, g, u16_norm(chunk[2], chunk[3])]
                }
                3 => [
                    u16_norm(chunk[0], chunk[1]),
                    u16_norm(chunk[2], chunk[3]),
                    u16_norm(chunk[4], chunk[5]),
                    1.0,
                ],
                4 => [
                    u16_norm(chunk[0], chunk[1]),
                    u16_norm(chunk[2], chunk[3]),
                    u16_norm(chunk[4], chunk[5]),
                    u16_norm(chunk[6], chunk[7]),
                ],
                _ => unreachable!(),
            };
            out.push(px);
        }
    }
    Ok(out)
}

fn compare_decoded(
    ref_img: &DecodedImage,
    act_img: &DecodedImage,
    opts: &ImageDiffOptions,
) -> Result<(ImageDiffReport, Option<Vec<u8>>), ImageDiffError> {
    let w = ref_img.width as usize;
    let h = ref_img.height as usize;
    let total_px = w * h;
    let tol = opts.tolerance as f32;
    let strict = tol == 0.0;

    // Build ignore mask.
    let mut ignored = vec![false; total_px];
    let mut ignored_pixels = 0u64;
    if !opts.ignore.is_empty() {
        for y in 0..h {
            for x in 0..w {
                if opts.ignore.iter().any(|r| r.contains(x as u32, y as u32)) {
                    ignored[y * w + x] = true;
                    ignored_pixels += 1;
                }
            }
        }
    }
    let compared_pixels = total_px as u64 - ignored_pixels;
    if compared_pixels == 0 {
        let report = ImageDiffReport {
            schema_version: 1,
            verdict: ImageVerdict::Unclear,
            exit_code: ImageVerdict::Unclear.exit_code(),
            reason: ImageDiffReason::AllPixelsIgnored,
            reason_text: "all pixels are covered by --ignore rectangles".into(),
            color_space: COLOR_SPACE_NAME.into(),
            tolerance: opts.tolerance,
            width: ref_img.width,
            height: ref_img.height,
            reference_bit_depth: ref_img.bit_depth,
            actual_bit_depth: act_img.bit_depth,
            compared_pixels: 0,
            ignored_pixels,
            differing_pixels: 0,
            differing_share: 0.0,
            mean_diff: 0.0,
            max_diff: 0.0,
            alpha: AlphaDiffStats {
                present_in_reference: ref_img.has_alpha,
                present_in_actual: act_img.has_alpha,
                differing_pixels: 0,
                differing_share: 0.0,
                mean_diff_pct: 0.0,
                max_diff_pct: 0.0,
            },
            regions: Vec::new(),
        };
        let diff_png = if opts.render_diff_png {
            Some(render_diff_png(ref_img, &ignored, &vec![0.0; total_px], &vec![false; total_px], &[], tol)?)
        } else {
            None
        };
        return Ok((report, diff_png));
    }

    // Precompute OKLab only when needed: fast exact-equality pass first to see if images are identical.
    let mut all_exact = true;
    for i in 0..total_px {
        if !ignored[i] && ref_img.pixels[i] != act_img.pixels[i] {
            all_exact = false;
            break;
        }
    }
    if all_exact {
        let report = ImageDiffReport {
            schema_version: 1,
            verdict: ImageVerdict::Same,
            exit_code: ImageVerdict::Same.exit_code(),
            reason: ImageDiffReason::WithinTolerance,
            reason_text: "images are identical".into(),
            color_space: COLOR_SPACE_NAME.into(),
            tolerance: opts.tolerance,
            width: ref_img.width,
            height: ref_img.height,
            reference_bit_depth: ref_img.bit_depth,
            actual_bit_depth: act_img.bit_depth,
            compared_pixels,
            ignored_pixels,
            differing_pixels: 0,
            differing_share: 0.0,
            mean_diff: 0.0,
            max_diff: 0.0,
            alpha: AlphaDiffStats {
                present_in_reference: ref_img.has_alpha,
                present_in_actual: act_img.has_alpha,
                differing_pixels: 0,
                differing_share: 0.0,
                mean_diff_pct: 0.0,
                max_diff_pct: 0.0,
            },
            regions: Vec::new(),
        };
        let diff_png = if opts.render_diff_png {
            Some(render_diff_png(ref_img, &ignored, &vec![0.0; total_px], &vec![false; total_px], &[], tol)?)
        } else {
            None
        };
        return Ok((report, diff_png));
    }

    // Precompute OKLab coordinates for both images (fast linear pass).
    let ref_lab: Vec<[f32; 3]> = ref_img.pixels.iter().map(|p| srgb_to_oklab(p[0], p[1], p[2])).collect();
    let act_lab: Vec<[f32; 3]> = act_img.pixels.iter().map(|p| srgb_to_oklab(p[0], p[1], p[2])).collect();

    let mut eff_diff = vec![0.0f32; total_px];
    let mut is_rgb_diff = vec![false; total_px];
    let mut is_alpha_diff = vec![false; total_px];

    let mut rgb_diff_count = 0u64;
    let mut rgb_diff_sum = 0.0f64;
    let mut rgb_diff_max = 0.0f32;

    let mut alpha_diff_count = 0u64;
    let mut alpha_diff_sum = 0.0f64;
    let mut alpha_diff_max = 0.0f32;

    // Dither amplitude cap: high-contrast garbled blocks must never be hidden by the 3x3 mean check.
    let dither_amp_cap = (tol * 2.5).max(tol + 3.0);
    let dither_mean_cap = tol * 0.5;

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if ignored[idx] {
                continue;
            }
            let rp = ref_img.pixels[idx];
            let ap = act_img.pixels[idx];

            // Alpha is measured separately on a 0..=100% scale.
            let a_delta = (rp[3] - ap[3]).abs() * 100.0;
            alpha_diff_sum += f64::from(a_delta);
            if a_delta > alpha_diff_max {
                alpha_diff_max = a_delta;
            }
            if (strict && a_delta > 0.0) || (!strict && a_delta > tol) {
                is_alpha_diff[idx] = true;
                alpha_diff_count += 1;
            }

            // If both pixels are completely transparent, RGB values are invisible.
            if rp[3] == 0.0 && ap[3] == 0.0 {
                continue;
            }
            if rp[0] == ap[0] && rp[1] == ap[1] && rp[2] == ap[2] {
                continue;
            }

            let d_raw = oklab100_dist(ref_lab[idx], act_lab[idx]);
            let d_eff = if strict || d_raw <= tol {
                d_raw
            } else {
                // 1. Symmetric 1-pixel edge-shift tolerance (3x3 Hausdorff distance).
                let d_shift = symmetric_3x3_dist(&ref_lab, &act_lab, w, h, x, y);
                if d_shift <= tol {
                    d_shift
                } else if d_raw <= dither_amp_cap {
                    // 2. Low-amplitude zero-mean dithering tolerance (3x3 local average).
                    let m_ref = mean_3x3_lab(&ref_lab, w, h, x, y);
                    let m_act = mean_3x3_lab(&act_lab, w, h, x, y);
                    let d_mean = oklab100_dist(m_ref, m_act);
                    if d_mean <= dither_mean_cap { d_mean } else { d_raw.min(d_shift) }
                } else {
                    d_raw.min(d_shift)
                }
            };

            eff_diff[idx] = d_eff;
            rgb_diff_sum += f64::from(d_eff);
            if d_eff > rgb_diff_max {
                rgb_diff_max = d_eff;
            }
            if (strict && d_eff > 0.0) || (!strict && d_eff > tol) {
                is_rgb_diff[idx] = true;
                rgb_diff_count += 1;
            }
        }
    }

    let diff_share = rgb_diff_count as f64 / compared_pixels as f64;
    let mean_diff = rgb_diff_sum / compared_pixels as f64;
    let max_diff = f64::from(rgb_diff_max);

    let alpha_share = alpha_diff_count as f64 / compared_pixels as f64;
    let alpha = AlphaDiffStats {
        present_in_reference: ref_img.has_alpha,
        present_in_actual: act_img.has_alpha,
        differing_pixels: alpha_diff_count,
        differing_share: alpha_share,
        mean_diff_pct: alpha_diff_sum / compared_pixels as f64,
        max_diff_pct: f64::from(alpha_diff_max),
    };

    let regions = find_diff_regions(&is_rgb_diff, &eff_diff, w, h, compared_pixels);
    let largest_region_px = regions.first().map_or(0, |r| r.differing_pixels);

    let alpha_regions = if alpha_diff_count > 0 {
        let a_diffs: Vec<f32> = (0..total_px)
            .map(|i| {
                if is_alpha_diff[i] {
                    (ref_img.pixels[i][3] - act_img.pixels[i][3]).abs() * 100.0
                } else {
                    0.0
                }
            })
            .collect();
        find_diff_regions(&is_alpha_diff, &a_diffs, w, h, compared_pixels)
    } else {
        Vec::new()
    };
    let largest_alpha_region_px = alpha_regions.first().map_or(0, |r| r.differing_pixels);

    // Decide whether RGB or alpha differences are meaningful (catching tiny >= 4x4 missing objects even on 4K).
    let small_image = compared_pixels < 1_600;
    let rgb_triggers = if strict {
        rgb_diff_count > 0
    } else {
        diff_share > 0.001 || largest_region_px >= 16 || (small_image && rgb_diff_count > 0)
    };
    let alpha_triggers = if strict {
        alpha_diff_count > 0
    } else {
        alpha_share > 0.001 || largest_alpha_region_px >= 16 || (small_image && alpha_diff_count > 0)
    };

    let (verdict, reason, reason_text) = if !rgb_triggers && !alpha_triggers {
        (
            ImageVerdict::Same,
            ImageDiffReason::WithinTolerance,
            format!("images match within tolerance {:.1} ({COLOR_SPACE_NAME})", opts.tolerance),
        )
    } else if !rgb_triggers && alpha_triggers {
        (
            ImageVerdict::Different,
            ImageDiffReason::AlphaDiffers,
            format!(
                "alpha channel differs on {:.2} % of pixels (max {:.1} %)",
                alpha_share * 100.0,
                alpha_diff_max
            ),
        )
    } else {
        let (reason, text) = diagnose_difference(
            ref_img,
            act_img,
            &ref_lab,
            &act_lab,
            &ignored,
            &is_rgb_diff,
            diff_share,
            tol,
            &regions,
        );
        (ImageVerdict::Different, reason, text)
    };

    let report_regions =
        if regions.is_empty() && verdict == ImageVerdict::Different { alpha_regions } else { regions };

    let diff_png = if opts.render_diff_png {
        Some(render_diff_png(ref_img, &ignored, &eff_diff, &is_alpha_diff, &report_regions, tol)?)
    } else {
        None
    };

    let report = ImageDiffReport {
        schema_version: 1,
        verdict,
        exit_code: verdict.exit_code(),
        reason,
        reason_text,
        color_space: COLOR_SPACE_NAME.into(),
        tolerance: opts.tolerance,
        width: ref_img.width,
        height: ref_img.height,
        reference_bit_depth: ref_img.bit_depth,
        actual_bit_depth: act_img.bit_depth,
        compared_pixels,
        ignored_pixels,
        differing_pixels: rgb_diff_count,
        differing_share: diff_share,
        mean_diff,
        max_diff,
        alpha,
        regions: report_regions,
    };

    Ok((report, diff_png))
}

#[inline]
fn symmetric_3x3_dist(
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
) -> f32 {
    let x0 = x.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y0 = y.saturating_sub(1);
    let y1 = (y + 1).min(h - 1);
    let r_center = ref_lab[y * w + x];
    let a_center = act_lab[y * w + x];

    let mut min_r_to_a = f32::MAX;
    let mut min_a_to_r = f32::MAX;
    for ny in y0..=y1 {
        let row = ny * w;
        for nx in x0..=x1 {
            let nidx = row + nx;
            let d1 = oklab100_dist(r_center, act_lab[nidx]);
            if d1 < min_r_to_a {
                min_r_to_a = d1;
            }
            let d2 = oklab100_dist(a_center, ref_lab[nidx]);
            if d2 < min_a_to_r {
                min_a_to_r = d2;
            }
        }
    }
    min_r_to_a.max(min_a_to_r)
}

#[inline]
fn mean_3x3_lab(lab: &[[f32; 3]], w: usize, h: usize, x: usize, y: usize) -> [f32; 3] {
    let x0 = x.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y0 = y.saturating_sub(1);
    let y1 = (y + 1).min(h - 1);
    let mut s = [0.0f32; 3];
    let mut n = 0.0f32;
    for ny in y0..=y1 {
        let row = ny * w;
        for nx in x0..=x1 {
            let p = lab[row + nx];
            s[0] += p[0];
            s[1] += p[1];
            s[2] += p[2];
            n += 1.0;
        }
    }
    let inv = 1.0 / n;
    [s[0] * inv, s[1] * inv, s[2] * inv]
}

#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// Converts sRGB `(r, g, b)` in `[0.0, 1.0]` to perceptual OKLab `(L, a, b)`.
#[inline]
pub fn srgb_to_oklab(r: f32, g: f32, b: f32) -> [f32; 3] {
    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);

    let l = (0.412_221_47 * lr + 0.536_332_55 * lg + 0.051_445_993 * lb).cbrt();
    let m = (0.211_903_5 * lr + 0.680_699_5 * lg + 0.107_396_96 * lb).cbrt();
    let s = (0.088_302_46 * lr + 0.281_718_84 * lg + 0.629_978_7 * lb).cbrt();

    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

#[inline]
pub(crate) fn oklab100_dist(p: [f32; 3], q: [f32; 3]) -> f32 {
    let dl = p[0] - q[0];
    let da = p[1] - q[1];
    let db = p[2] - q[2];
    100.0 * (dl * dl + da * da + db * db).sqrt()
}

/// Formats a concise human-readable summary of an [`ImageDiffReport`].
pub fn format_image_diff_text(report: &ImageDiffReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}: {}", report.verdict.as_str(), report.reason_text);
    let _ = writeln!(
        out,
        "Size: {}x{} ({}-bit ref vs {}-bit actual, colour space {}, tolerance {:.1})",
        report.width,
        report.height,
        report.reference_bit_depth,
        report.actual_bit_depth,
        report.color_space,
        report.tolerance
    );
    let _ = writeln!(
        out,
        "RGB:  {:.2} % differing ({}/{} px), mean {:.2}, max {:.2} ({})",
        report.differing_share * 100.0,
        report.differing_pixels,
        report.compared_pixels,
        report.mean_diff,
        report.max_diff,
        report.color_space
    );
    if report.ignored_pixels > 0 {
        let _ = writeln!(out, "Mask: {} pixels ignored", report.ignored_pixels);
    }
    if report.alpha.present_in_reference || report.alpha.present_in_actual {
        let _ = writeln!(
            out,
            "Alpha: {:.2} % differing ({} px), mean {:.2} %, max {:.2} %",
            report.alpha.differing_share * 100.0,
            report.alpha.differing_pixels,
            report.alpha.mean_diff_pct,
            report.alpha.max_diff_pct
        );
    }
    if !report.regions.is_empty() {
        let _ = writeln!(out, "Biggest differing areas:");
        for r in &report.regions {
            let _ = writeln!(
                out,
                "  - x={}, y={}, {}x{} ({} px, {:.2} %, max {:.1})",
                r.x,
                r.y,
                r.width,
                r.height,
                r.differing_pixels,
                r.share * 100.0,
                r.max_diff
            );
        }
    }
    out
}
