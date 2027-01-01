// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Diagnostic classification, connected differing region bounding boxes, and visual diff PNG
//! rendering for [`crate::image_diff`].

use crate::image_diff::{
    DiffRegion, ImageDiffError, ImageDiffReason, oklab100_dist, rgb_to_oklab_with_profile,
};
use crate::png_decode::DecodedImage;
use png::{BitDepth, ColorType, Encoder};
use std::collections::VecDeque;

#[allow(clippy::too_many_arguments)]
pub(crate) fn diagnose_difference(
    ref_img: &DecodedImage,
    act_img: &DecodedImage,
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    ignored: &[bool],
    is_rgb_diff: &[bool],
    diff_share: f64,
    tol: f32,
    regions: &[DiffRegion],
) -> (ImageDiffReason, String) {
    let w = ref_img.width as usize;
    let h = ref_img.height as usize;

    // 1. Check black or single-coloured actual image (over unmasked pixels).
    let mut act_max_rgb = 0.0f32;
    let mut ref_max_rgb = 0.0f32;
    let mut act_lab_sum = [0.0f64; 3];
    let mut ref_lab_sum = [0.0f64; 3];
    let mut act_rgb_sum = [0.0f64; 3];
    let mut n_unmasked = 0u64;

    for i in 0..(w * h) {
        if ignored[i] {
            continue;
        }
        n_unmasked += 1;
        let rp = ref_img.pixels[i];
        let ap = act_img.pixels[i];
        act_max_rgb = act_max_rgb.max(ap[0]).max(ap[1]).max(ap[2]);
        ref_max_rgb = ref_max_rgb.max(rp[0]).max(rp[1]).max(rp[2]);
        for c in 0..3 {
            act_lab_sum[c] += f64::from(act_lab[i][c]);
            ref_lab_sum[c] += f64::from(ref_lab[i][c]);
            act_rgb_sum[c] += f64::from(ap[c]);
        }
    }

    if n_unmasked > 0 {
        if act_max_rgb < 0.015 && ref_max_rgb >= 0.08 {
            return (ImageDiffReason::BlackImage, "actual image is black".into());
        }
        let inv_n = 1.0 / n_unmasked as f64;
        let act_mean = [
            (act_lab_sum[0] * inv_n) as f32,
            (act_lab_sum[1] * inv_n) as f32,
            (act_lab_sum[2] * inv_n) as f32,
        ];
        let ref_mean = [
            (ref_lab_sum[0] * inv_n) as f32,
            (ref_lab_sum[1] * inv_n) as f32,
            (ref_lab_sum[2] * inv_n) as f32,
        ];
        let mut act_far = 0u64;
        let mut ref_far = 0u64;
        for i in 0..(w * h) {
            if ignored[i] {
                continue;
            }
            if oklab100_dist(act_lab[i], act_mean) > 1.5 {
                act_far += 1;
            }
            if oklab100_dist(ref_lab[i], ref_mean) > 5.0 {
                ref_far += 1;
            }
        }
        if (act_far as f64 * inv_n) < 0.005 && (ref_far as f64 * inv_n) > 0.05 {
            let r = (act_rgb_sum[0] * inv_n * 255.0).round() as u8;
            let g = (act_rgb_sum[1] * inv_n * 255.0).round() as u8;
            let b = (act_rgb_sum[2] * inv_n * 255.0).round() as u8;
            return (
                ImageDiffReason::SingleColour,
                format!("actual image is a single colour (RGB {r},{g},{b})"),
            );
        }
    }

    // Build a fast strided sample grid (up to 64x64) for global checks (upside down, channel swap, edges).
    let step_x = (w / 64).max(1);
    let step_y = (h / 64).max(1);
    let mut raw_sum = 0.0f64;
    let mut flip_sum = 0.0f64;
    let mut swap_sums = [0.0f64; 5]; // BGR, RBG, GRB, GBR, BRG
    let mut sample_n = 0u64;
    let mut flip_n = 0u64;

    for y in (0..h).step_by(step_y) {
        let fy = h - 1 - y;
        for x in (0..w).step_by(step_x) {
            let idx = y * w + x;
            if ignored[idx] {
                continue;
            }
            let rlab = ref_lab[idx];
            let alab = act_lab[idx];
            raw_sum += f64::from(oklab100_dist(rlab, alab));
            sample_n += 1;

            let fidx = fy * w + x;
            if !ignored[fidx] {
                flip_sum += f64::from(oklab100_dist(rlab, act_lab[fidx]));
                flip_n += 1;
            }

            let ap = act_img.pixels[idx];
            let perms = [
                [ap[2], ap[1], ap[0]], // BGR
                [ap[0], ap[2], ap[1]], // RBG
                [ap[1], ap[0], ap[2]], // GRB
                [ap[1], ap[2], ap[0]], // GBR
                [ap[2], ap[0], ap[1]], // BRG
            ];
            for (p_idx, [pr, pg, pb]) in perms.iter().enumerate() {
                let plab = rgb_to_oklab_with_profile(*pr, *pg, *pb, &act_img.colour);
                swap_sums[p_idx] += f64::from(oklab100_dist(rlab, plab));
            }
        }
    }

    let raw_mean = if sample_n > 0 { raw_sum / sample_n as f64 } else { 0.0 };
    let match_thresh = f64::from(tol.max(3.0));

    // 2. Upside-down check.
    if flip_n > 0 && raw_mean > match_thresh {
        let flip_mean = flip_sum / flip_n as f64;
        if flip_mean < raw_mean * 0.25 && flip_mean <= match_thresh {
            return (ImageDiffReason::UpsideDown, "actual image is upside down (vertically flipped)".into());
        }
    }

    // 3. Swapped channels check.
    if sample_n > 0 && raw_mean > match_thresh {
        const PERM_NAMES: [&str; 5] = ["BGR", "RBG", "GRB", "GBR", "BRG"];
        let mut best_perm = 0usize;
        let mut best_mean = f64::MAX;
        for (p_idx, &sum) in swap_sums.iter().enumerate() {
            let m = sum / sample_n as f64;
            if m < best_mean {
                best_mean = m;
                best_perm = p_idx;
            }
        }
        if best_mean < raw_mean * 0.25 && best_mean <= match_thresh {
            return (
                ImageDiffReason::SwappedChannels,
                format!("colour channels appear swapped ({} instead of RGB)", PERM_NAMES[best_perm]),
            );
        }
    }

    // 4. Garbled blocks check: high spatial roughness inside differing pixels compared to reference.
    if w >= 3 && h >= 3 {
        let mut ref_rough_sum = 0.0f64;
        let mut act_rough_sum = 0.0f64;
        let mut rough_n = 0u64;
        let r_step = if w * h > 500_000 { 2 } else { 1 };
        for y in (0..(h - 1)).step_by(r_step) {
            for x in (0..(w - 1)).step_by(r_step) {
                let idx = y * w + x;
                if !is_rgb_diff[idx] || ignored[idx] {
                    continue;
                }
                let r_dx = oklab100_dist(ref_lab[idx], ref_lab[idx + 1]);
                let r_dy = oklab100_dist(ref_lab[idx], ref_lab[idx + w]);
                let a_dx = oklab100_dist(act_lab[idx], act_lab[idx + 1]);
                let a_dy = oklab100_dist(act_lab[idx], act_lab[idx + w]);
                ref_rough_sum += f64::from(r_dx + r_dy) * 0.5;
                act_rough_sum += f64::from(a_dx + a_dy) * 0.5;
                rough_n += 1;
            }
        }
        if rough_n >= 16 {
            let ref_rough = ref_rough_sum / rough_n as f64;
            let act_rough = act_rough_sum / rough_n as f64;
            if act_rough > ref_rough * 2.0 + 12.0 {
                return (
                    ImageDiffReason::GarbledBlocks,
                    format!(
                        "garbled or noisy blocks detected ({:.1} % of pixels, local roughness {:.1} vs reference {:.1})",
                        diff_share * 100.0,
                        act_rough,
                        ref_rough
                    ),
                );
            }
        }
    }

    // 5. Wrong colours (same structure/edges, different colour/gamma/tint) vs missing object vs old frame.
    let edge_corr = luminance_gradient_correlation(ref_lab, act_lab, ignored, w, h);
    let uniform_shift = is_uniform_colour_shift(ref_lab, act_lab, ignored, w, h);
    if diff_share >= 0.25 && (edge_corr.is_some_and(|c| c >= 0.65) || uniform_shift) {
        return (
            ImageDiffReason::WrongColours,
            format!("wrong colours or brightness across {:.1} % of the image", diff_share * 100.0),
        );
    }

    // 6. Localized difference (missing or altered object).
    if diff_share < 0.45 {
        let loc = regions
            .first()
            .map(|r| format!(" at ({},{}) {}x{}", r.x, r.y, r.width, r.height))
            .unwrap_or_default();
        return (
            ImageDiffReason::MissingObject,
            format!(
                "localized difference on {:.2} % of pixels{loc} (possible missing or changed object)",
                diff_share * 100.0
            ),
        );
    }

    // 7. Broad structural difference (old frame / different scene).
    (
        ImageDiffReason::OldFrame,
        format!(
            "scene differs broadly across {:.1} % of pixels (possible old or different frame)",
            diff_share * 100.0
        ),
    )
}

/// Pearson correlation of luminance gradient magnitudes on a strided grid (detects whether geometry
/// and edges stay in the same place even when colours/gamma change).
fn luminance_gradient_correlation(
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    ignored: &[bool],
    w: usize,
    h: usize,
) -> Option<f64> {
    if w < 4 || h < 4 {
        return None;
    }
    let step_x = ((w - 2) / 64).max(1);
    let step_y = ((h - 2) / 64).max(1);
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for y in (1..(h - 1)).step_by(step_y) {
        for x in (1..(w - 1)).step_by(step_x) {
            let idx = y * w + x;
            if ignored[idx] {
                continue;
            }
            let rgx = ref_lab[idx + 1][0] - ref_lab[idx - 1][0];
            let rgy = ref_lab[idx + w][0] - ref_lab[idx - w][0];
            let agx = act_lab[idx + 1][0] - act_lab[idx - 1][0];
            let agy = act_lab[idx + w][0] - act_lab[idx - w][0];
            xs.push(f64::from((rgx * rgx + rgy * rgy).sqrt()));
            ys.push(f64::from((agx * agx + agy * agy).sqrt()));
        }
    }
    if xs.len() < 16 {
        return None;
    }
    let n = xs.len() as f64;
    let mx = xs.iter().sum::<f64>() / n;
    let my = ys.iter().sum::<f64>() / n;
    let mut cov = 0.0;
    let mut vx = 0.0;
    let mut vy = 0.0;
    for (&gx, &gy) in xs.iter().zip(ys.iter()) {
        let dx = gx - mx;
        let dy = gy - my;
        cov += dx * dy;
        vx += dx * dx;
        vy += dy * dy;
    }
    if vx < 1e-8 || vy < 1e-8 {
        return None;
    }
    Some(cov / (vx * vy).sqrt())
}

/// Returns `true` when the OKLab difference vector is nearly constant across the image (e.g., global
/// tint/gamma shift on a flat gradient).
fn is_uniform_colour_shift(
    ref_lab: &[[f32; 3]],
    act_lab: &[[f32; 3]],
    ignored: &[bool],
    w: usize,
    h: usize,
) -> bool {
    let step_x = (w / 64).max(1);
    let step_y = (h / 64).max(1);
    let mut sum = [0.0f64; 3];
    let mut samples = Vec::new();
    for y in (0..h).step_by(step_y) {
        for x in (0..w).step_by(step_x) {
            let idx = y * w + x;
            if ignored[idx] {
                continue;
            }
            let d = [
                f64::from(act_lab[idx][0] - ref_lab[idx][0]) * 100.0,
                f64::from(act_lab[idx][1] - ref_lab[idx][1]) * 100.0,
                f64::from(act_lab[idx][2] - ref_lab[idx][2]) * 100.0,
            ];
            for c in 0..3 {
                sum[c] += d[c];
            }
            samples.push(d);
        }
    }
    if samples.len() < 16 {
        return false;
    }
    let n = samples.len() as f64;
    let mean = [sum[0] / n, sum[1] / n, sum[2] / n];
    let mean_mag = (mean[0] * mean[0] + mean[1] * mean[1] + mean[2] * mean[2]).sqrt();
    if mean_mag < 3.0 {
        return false;
    }
    let mut var = 0.0;
    for d in &samples {
        let e0 = d[0] - mean[0];
        let e1 = d[1] - mean[1];
        let e2 = d[2] - mean[2];
        var += e0 * e0 + e1 * e1 + e2 * e2;
    }
    let sd = (var / n).sqrt();
    sd < mean_mag * 0.45
}

/// Finds the largest connected differing areas (top 5) using 8x8 block grouping with exact pixel
/// bounding boxes. Small images (< 32 px on either side) use 1x1 blocks for exact separation.
pub(crate) fn find_diff_regions(
    mask: &[bool],
    diffs: &[f32],
    w: usize,
    h: usize,
    compared_pixels: u64,
) -> Vec<DiffRegion> {
    let block = if w < 32 || h < 32 { 1 } else { 8 };
    let bw = w.div_ceil(block);
    let bh = h.div_ceil(block);

    #[derive(Clone, Copy)]
    struct Cell {
        count: u64,
        min_x: u32,
        min_y: u32,
        max_x: u32,
        max_y: u32,
        max_diff: f32,
    }
    impl Default for Cell {
        fn default() -> Self {
            Self { count: 0, min_x: u32::MAX, min_y: u32::MAX, max_x: 0, max_y: 0, max_diff: 0.0 }
        }
    }

    let mut cells = vec![Cell::default(); bw * bh];
    for y in 0..h {
        let by = y / block;
        for x in 0..w {
            let idx = y * w + x;
            if !mask[idx] {
                continue;
            }
            let bx = x / block;
            let cell = &mut cells[by * bw + bx];
            cell.count += 1;
            let xu = x as u32;
            let yu = y as u32;
            if xu < cell.min_x {
                cell.min_x = xu;
            }
            if yu < cell.min_y {
                cell.min_y = yu;
            }
            if xu > cell.max_x {
                cell.max_x = xu;
            }
            if yu > cell.max_y {
                cell.max_y = yu;
            }
            if diffs[idx] > cell.max_diff {
                cell.max_diff = diffs[idx];
            }
        }
    }

    let mut visited = vec![false; bw * bh];
    let mut queue = VecDeque::new();
    let mut regions = Vec::new();

    for sy in 0..bh {
        for sx in 0..bw {
            let start = sy * bw + sx;
            if visited[start] || cells[start].count == 0 {
                continue;
            }
            visited[start] = true;
            queue.push_back((sx, sy));
            let mut count = 0u64;
            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut max_diff = 0.0f32;

            while let Some((cx, cy)) = queue.pop_front() {
                let c = cells[cy * bw + cx];
                count += c.count;
                min_x = min_x.min(c.min_x);
                min_y = min_y.min(c.min_y);
                max_x = max_x.max(c.max_x);
                max_y = max_y.max(c.max_y);
                max_diff = max_diff.max(c.max_diff);

                let y0 = cy.saturating_sub(1);
                let y1 = (cy + 1).min(bh - 1);
                let x0 = cx.saturating_sub(1);
                let x1 = (cx + 1).min(bw - 1);
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        let nidx = ny * bw + nx;
                        if !visited[nidx] && cells[nidx].count > 0 {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            regions.push(DiffRegion {
                x: min_x,
                y: min_y,
                width: max_x - min_x + 1,
                height: max_y - min_y + 1,
                differing_pixels: count,
                share: count as f64 / compared_pixels.max(1) as f64,
                max_diff: f64::from(max_diff),
            });
        }
    }

    regions.sort_by(|a, b| {
        b.differing_pixels.cmp(&a.differing_pixels).then_with(|| a.y.cmp(&b.y)).then_with(|| a.x.cmp(&b.x))
    });
    regions.truncate(5);
    regions
}

pub(crate) fn render_diff_png(
    ref_img: &DecodedImage,
    ignored: &[bool],
    eff_diff: &[f32],
    is_alpha_diff: &[bool],
    regions: &[DiffRegion],
    tol: f32,
) -> Result<Vec<u8>, ImageDiffError> {
    let w = ref_img.width as usize;
    let h = ref_img.height as usize;
    let mut rgba = vec![0u8; w * h * 4];

    for i in 0..(w * h) {
        let base = i * 4;
        if ignored[i] {
            rgba[base] = 36;
            rgba[base + 1] = 44;
            rgba[base + 2] = 64;
            rgba[base + 3] = 255;
            continue;
        }
        let d = eff_diff[i];
        let rgb_bad = (tol == 0.0 && d > 0.0) || (tol > 0.0 && d > tol);
        if rgb_bad {
            // Heat map from red (small diff) to bright yellow (large diff).
            let t = ((d - tol) / 35.0).clamp(0.0, 1.0);
            rgba[base] = 255;
            rgba[base + 1] = (t * 235.0).round() as u8;
            rgba[base + 2] = 20;
            rgba[base + 3] = 255;
        } else if is_alpha_diff[i] {
            // Magenta for alpha-only differences.
            rgba[base] = 220;
            rgba[base + 1] = 40;
            rgba[base + 2] = 220;
            rgba[base + 3] = 255;
        } else {
            let p = ref_img.pixels[i];
            let luma = (0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]).clamp(0.0, 1.0);
            let v = (luma * 90.0).round() as u8;
            rgba[base] = v;
            rgba[base + 1] = v;
            rgba[base + 2] = v;
            rgba[base + 3] = 255;
        }
    }

    // Draw 1-pixel cyan bounding boxes around top differing regions.
    for r in regions {
        let x0 = r.x as usize;
        let y0 = r.y as usize;
        let x1 = (r.x.saturating_add(r.width).saturating_sub(1) as usize).min(w - 1);
        let y1 = (r.y.saturating_add(r.height).saturating_sub(1) as usize).min(h - 1);
        for x in x0..=x1 {
            paint_cyan(&mut rgba, w, x, y0);
            paint_cyan(&mut rgba, w, x, y1);
        }
        for y in y0..=y1 {
            paint_cyan(&mut rgba, w, x0, y);
            paint_cyan(&mut rgba, w, x1, y);
        }
    }

    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, ref_img.width, ref_img.height);
        enc.set_color(ColorType::Rgba);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| ImageDiffError::EncodeFailed(e.to_string()))?;
        writer.write_image_data(&rgba).map_err(|e| ImageDiffError::EncodeFailed(e.to_string()))?;
    }
    Ok(out)
}

fn paint_cyan(rgba: &mut [u8], w: usize, x: usize, y: usize) {
    let base = (y * w + x) * 4;
    rgba[base] = 0;
    rgba[base + 1] = 230;
    rgba[base + 2] = 255;
    rgba[base + 3] = 255;
}
