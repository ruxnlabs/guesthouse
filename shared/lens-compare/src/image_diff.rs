// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Perceptual PNG comparison for rendered frames (8-bit and 16-bit, alpha reported separately).
//!
//! Colour differences are measured in OKLab multiplied by 100 (`oklab_100`, where 0 is identical
//! and 100 is black-to-white). With `tolerance > 0`, a 1-pixel coherent structural edge shift
//! (one uniform displacement over the unmasked 3x3 block where both images have an edge) and
//! low-amplitude zero-mean dithering (unmasked 3x3 local average) are tolerated so benign
//! rasterization differences do not cry wolf, while black/solid outputs, missing objects, garbled
//! blocks, swapped channels, wrong colours, upside-down frames, old frames, and alpha errors are
//! caught and diagnosed. Strict mode (`tolerance == 0`) compares exact canonical 16-bit integers
//! (8-bit widened by `* 257`) across all four channels including fully transparent pixels.

use crate::image_diag::{diagnose_difference, find_diff_regions, render_diff_png};
use crate::png_decode::{ColourProfile, DecodedImage, decode_png, srgb_to_linear};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Write as _};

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
    /// Setting `0.0` switches to strict canonical 16-bit integer comparison.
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
    ColourProfileMismatch { reference: String, actual: String },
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
            Self::ColourProfileMismatch { reference, actual } => write!(
                f,
                "colour metadata differs (reference is {reference}, actual is {actual}); the two images are marked differently and cannot be compared as they are"
            ),
            Self::InvalidOptions(msg) => f.write_str(msg),
            Self::EncodeFailed(msg) => write!(f, "could not encode diff PNG: {msg}"),
        }
    }
}

impl std::error::Error for ImageDiffError {}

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

    if ref_img.colour != act_img.colour {
        return Err(ImageDiffError::ColourProfileMismatch {
            reference: ref_img.colour.describe(),
            actual: act_img.colour.describe(),
        });
    }

    compare_decoded(&ref_img, &act_img, opts)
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

    // Fast exact-equality check on canonical 16-bit integer samples.
    let mut all_exact = true;
    for i in 0..total_px {
        if !ignored[i] && ref_img.raw16[i] != act_img.raw16[i] {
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

    let profile = &ref_img.colour;
    let ref_lab: Vec<[f32; 3]> =
        ref_img.pixels.iter().map(|p| rgb_to_oklab_with_profile(p[0], p[1], p[2], profile)).collect();
    let act_lab: Vec<[f32; 3]> =
        act_img.pixels.iter().map(|p| rgb_to_oklab_with_profile(p[0], p[1], p[2], profile)).collect();

    let mut eff_diff = vec![0.0f32; total_px];
    let mut is_rgb_diff = vec![false; total_px];
    let mut is_alpha_diff = vec![false; total_px];

    let mut rgb_diff_count = 0u64;
    let mut rgb_diff_sum = 0.0f64;
    let mut rgb_diff_max = 0.0f32;

    let mut alpha_diff_count = 0u64;
    let mut alpha_diff_sum = 0.0f64;
    let mut alpha_diff_max = 0.0f32;

    let dither_amp_cap = (tol * 2.5).max(tol + 3.0);
    let dither_mean_cap = tol * 0.5;
    const ALPHA_TO_PCT: f32 = 100.0 / 65535.0;

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if ignored[idx] {
                continue;
            }
            let r16 = ref_img.raw16[idx];
            let a16 = act_img.raw16[idx];

            // Alpha is measured separately on a 0..=100% scale (exact canonical 16-bit delta).
            let a_abs = r16[3].abs_diff(a16[3]);
            let a_delta = a_abs as f32 * ALPHA_TO_PCT;
            alpha_diff_sum += f64::from(a_delta);
            if a_delta > alpha_diff_max {
                alpha_diff_max = a_delta;
            }
            if (strict && a_abs > 0) || (!strict && a_delta > tol) {
                is_alpha_diff[idx] = true;
                alpha_diff_count += 1;
            }

            if strict {
                // Strict mode compares exact canonical 16-bit integers across all pixels,
                // including fully transparent pixels.
                if r16[0] == a16[0] && r16[1] == a16[1] && r16[2] == a16[2] {
                    continue;
                }
                let d_eff = oklab100_dist(ref_lab[idx], act_lab[idx]).max(1e-5);
                eff_diff[idx] = d_eff;
                rgb_diff_sum += f64::from(d_eff);
                if d_eff > rgb_diff_max {
                    rgb_diff_max = d_eff;
                }
                is_rgb_diff[idx] = true;
                rgb_diff_count += 1;
                continue;
            }

            // In perceptual mode, completely transparent pixels have no visible RGB colour.
            if r16[3] == 0 && a16[3] == 0 {
                continue;
            }
            if r16[0] == a16[0] && r16[1] == a16[1] && r16[2] == a16[2] {
                continue;
            }

            let d_raw = oklab100_dist(ref_lab[idx], act_lab[idx]);
            let d_eff = if d_raw <= tol {
                d_raw
            } else if let Some(d_shift) =
                coherent_edge_shift_dist(&ref_lab, &act_lab, &ignored, w, h, x, y, tol)
            {
                // 1. Coherent structural 1-pixel edge shift (one shift for the unmasked 3x3 block,
                //    only where both pictures have an edge).
                d_shift
            } else if d_raw <= dither_amp_cap {
                // 2. Low-amplitude zero-mean dithering tolerance over unmasked 3x3 neighbors.
                let (m_ref, m_act) = mean_3x3_lab_unmasked(&ref_lab, &act_lab, &ignored, w, h, x, y);
                let d_mean = oklab100_dist(m_ref, m_act);
                if d_mean <= dither_mean_cap { d_mean } else { d_raw }
            } else {
                d_raw
            };

            eff_diff[idx] = d_eff;
            rgb_diff_sum += f64::from(d_eff);
            if d_eff > rgb_diff_max {
                rgb_diff_max = d_eff;
            }
            if d_eff > tol {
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
                    ref_img.raw16[i][3].abs_diff(act_img.raw16[i][3]) as f32 * ALPHA_TO_PCT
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

    let report_regions = if reason == ImageDiffReason::AlphaDiffers { alpha_regions } else { regions };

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

/// Checks whether `(x, y)` lies on a real edge in BOTH images and matches under a single uniform
/// 1-pixel displacement `(dx, dy)` across the entire unmasked 3x3 block around `(x, y)`.
///
/// Masked (`ignored`) pixels are never consulted as neighbors in either edge detection or block
/// matching. High-contrast structural mismatches (such as checkerboard vs dots or stripes) fail
/// because no single displacement aligns the 3x3 block.
#[inline]
#[allow(clippy::too_many_arguments)]
fn coherent_edge_shift_dist(
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    ignored: &[bool],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    tol: f32,
) -> Option<f32> {
    if w < 2 && h < 2 {
        return None;
    }
    let x0 = x.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y0 = y.saturating_sub(1);
    let y1 = (y + 1).min(h - 1);

    let center_idx = y * w + x;
    let r_center = ref_lab[center_idx];
    let a_center = act_lab[center_idx];

    // Both pictures must exhibit a real local edge among unmasked 3x3 neighbors.
    let mut ref_contrast = 0.0f32;
    let mut act_contrast = 0.0f32;
    for ny in y0..=y1 {
        let row = ny * w;
        for nx in x0..=x1 {
            let nidx = row + nx;
            if ignored[nidx] {
                continue;
            }
            ref_contrast = ref_contrast.max(oklab100_dist(r_center, ref_lab[nidx]));
            act_contrast = act_contrast.max(oklab100_dist(a_center, act_lab[nidx]));
        }
    }
    if ref_contrast <= tol || act_contrast <= tol {
        return None;
    }

    const SHIFTS: [(isize, isize); 8] =
        [(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)];
    let is_border = x == 0 || x + 1 == w || y == 0 || y + 1 == h;
    let min_pairs: usize = if !is_border && w >= 3 && h >= 3 { 4 } else { 2 };

    let wi = w as isize;
    let hi = h as isize;
    let xi = x as isize;
    let yi = y as isize;
    let mut best: Option<f32> = None;

    'shift: for &(dx, dy) in &SHIFTS {
        // Center check: require forward target `(x + dx, y + dy)` to match when in image bounds
        // (and unmasked). Only at the literal image border where forward is out of bounds, allow
        // checking reverse `(x - dx, y - dy)`.
        let fx = xi + dx;
        let fy = yi + dy;
        let d_center = if fx >= 0 && fx < wi && fy >= 0 && fy < hi {
            let fidx = (fy as usize) * w + (fx as usize);
            if ignored[fidx] {
                continue 'shift;
            }
            let d = oklab100_dist(r_center, act_lab[fidx]);
            if d > tol {
                continue 'shift;
            }
            d
        } else {
            let rx = xi - dx;
            let ry = yi - dy;
            if rx < 0 || rx >= wi || ry < 0 || ry >= hi {
                continue 'shift;
            }
            let ridx = (ry as usize) * w + (rx as usize);
            if ignored[ridx] {
                continue 'shift;
            }
            let d = oklab100_dist(ref_lab[ridx], a_center);
            if d > tol {
                continue 'shift;
            }
            d
        };

        // Require the entire unmasked 3x3 block to agree with this single displacement `(dx, dy)`.
        let mut pairs = 0usize;
        for py in y0..=y1 {
            let qy = py as isize + dy;
            if qy < 0 || qy >= hi {
                continue;
            }
            let p_row = py * w;
            let q_row = (qy as usize) * w;
            for px in x0..=x1 {
                let qx = px as isize + dx;
                if qx < 0 || qx >= wi {
                    continue;
                }
                let pidx = p_row + px;
                let qidx = q_row + (qx as usize);
                if ignored[pidx] || ignored[qidx] {
                    continue;
                }
                if oklab100_dist(ref_lab[pidx], act_lab[qidx]) > tol {
                    continue 'shift;
                }
                pairs += 1;
            }
        }
        if pairs >= min_pairs {
            best = Some(best.map_or(d_center, |b| b.min(d_center)));
        }
    }

    best
}

#[inline]
fn mean_3x3_lab_unmasked(
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    ignored: &[bool],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
) -> ([f32; 3], [f32; 3]) {
    let x0 = x.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y0 = y.saturating_sub(1);
    let y1 = (y + 1).min(h - 1);
    let mut sr = [0.0f32; 3];
    let mut sa = [0.0f32; 3];
    let mut n = 0.0f32;
    for ny in y0..=y1 {
        let row = ny * w;
        for nx in x0..=x1 {
            let idx = row + nx;
            if ignored[idx] {
                continue;
            }
            let rp = ref_lab[idx];
            let ap = act_lab[idx];
            sr[0] += rp[0];
            sr[1] += rp[1];
            sr[2] += rp[2];
            sa[0] += ap[0];
            sa[1] += ap[1];
            sa[2] += ap[2];
            n += 1.0;
        }
    }
    let inv = 1.0 / n.max(1.0);
    ([sr[0] * inv, sr[1] * inv, sr[2] * inv], [sa[0] * inv, sa[1] * inv, sa[2] * inv])
}

#[inline]
pub(crate) fn rgb_to_oklab_with_profile(r: f32, g: f32, b: f32, profile: &ColourProfile) -> [f32; 3] {
    linear_to_oklab(profile.to_linear(r), profile.to_linear(g), profile.to_linear(b))
}

/// Converts sRGB `(r, g, b)` in `[0.0, 1.0]` to perceptual OKLab `(L, a, b)`.
#[inline]
pub fn srgb_to_oklab(r: f32, g: f32, b: f32) -> [f32; 3] {
    linear_to_oklab(srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b))
}

#[inline]
fn linear_to_oklab(lr: f32, lg: f32, lb: f32) -> [f32; 3] {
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
