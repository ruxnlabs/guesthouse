// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for `guesthouse-lens-compare` perceptual PNG image diffing.

use guesthouse_lens_compare::{
    COLOR_SPACE_NAME, ImageDiffError, ImageDiffOptions, ImageDiffReason, ImageVerdict, Rect, diff_png_bytes,
    format_image_diff_text,
};
use png::{BitDepth, ColorType, Encoder};

fn encode_rgba8(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, w, h);
        enc.set_color(ColorType::Rgba);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
    }
    out
}

fn encode_rgb8(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, w, h);
        enc.set_color(ColorType::Rgb);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgb).unwrap();
    }
    out
}

fn encode_rgba16(w: u32, h: u32, rgba16: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(rgba16.len() * 2);
    for &v in rgba16 {
        bytes.extend_from_slice(&v.to_be_bytes());
    }
    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, w, h);
        enc.set_color(ColorType::Rgba);
        enc.set_depth(BitDepth::Sixteen);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&bytes).unwrap();
    }
    out
}

/// Builds a rich 128x96 test scene with asymmetric gradients and distinct coloured objects.
fn make_scene(w: u32, h: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            // Asymmetric gradient sky/floor so upside-down & channel-swap are unambiguous.
            let r = (30 + (x * 90 / w)) as u8;
            let g = (40 + (y * 120 / h)) as u8;
            let b = (160 - (y * 100 / h)) as u8;
            rgba[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    // Red box top-left (16..48, 12..36).
    fill_rect(&mut rgba, w, 16, 12, 32, 24, [220, 40, 35, 255]);
    // Yellow circle-ish block bottom-right (76..108, 52..80).
    fill_rect(&mut rgba, w, 76, 52, 32, 28, [235, 200, 30, 255]);
    // Green vertical bar center-left (52..60, 20..76).
    fill_rect(&mut rgba, w, 52, 20, 8, 56, [30, 210, 70, 255]);
    rgba
}

fn fill_rect(rgba: &mut [u8], w: u32, x0: u32, y0: u32, rw: u32, rh: u32, color: [u8; 4]) {
    for y in y0..(y0 + rh) {
        for x in x0..(x0 + rw) {
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
}

#[test]
fn identical_dithered_and_1px_edge_shift_are_same() {
    let (w, h) = (128, 96);
    let base = make_scene(w, h);
    let ref_png = encode_rgba8(w, h, &base);

    // 1. Identical
    let (rep, _) = diff_png_bytes(&ref_png, &ref_png, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Same);
    assert_eq!(rep.exit_code, 0);
    assert_eq!(rep.differing_pixels, 0);
    assert_eq!(rep.color_space, COLOR_SPACE_NAME);

    // 2. Bayer-style alternating +/-4/255 dithering across the entire frame.
    let mut dithered = base.clone();
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let delta: i16 = if ((x + y) & 1) == 0 { 4 } else { -4 };
            for c in 0..3 {
                dithered[idx + c] = (dithered[idx + c] as i16 + delta).clamp(0, 255) as u8;
            }
        }
    }
    let dith_png = encode_rgba8(w, h, &dithered);
    let (rep_dith, _) = diff_png_bytes(&ref_png, &dith_png, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_dith.verdict, ImageVerdict::Same, "dithering should not cry wolf: {rep_dith:?}");

    // 3. 1-pixel shift on all sharp edges (shift the red box, yellow box, and green bar right by 1 px).
    let mut shifted = make_scene(w, h);
    // Rebuild shifted objects by 1 px horizontally on the same background.
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let r = (30 + (x * 90 / w)) as u8;
            let g = (40 + (y * 120 / h)) as u8;
            let b = (160 - (y * 100 / h)) as u8;
            shifted[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    fill_rect(&mut shifted, w, 17, 12, 32, 24, [220, 40, 35, 255]);
    fill_rect(&mut shifted, w, 77, 52, 32, 28, [235, 200, 30, 255]);
    fill_rect(&mut shifted, w, 53, 20, 8, 56, [30, 210, 70, 255]);
    let shift_png = encode_rgba8(w, h, &shifted);
    let (rep_shift, _) = diff_png_bytes(&ref_png, &shift_png, &ImageDiffOptions::default()).unwrap();
    assert_eq!(
        rep_shift.verdict,
        ImageVerdict::Same,
        "1-pixel edge shift should not cry wolf: {rep_shift:?}"
    );
}

#[test]
fn detects_all_six_visual_failure_modes_with_reasons_and_bboxes() {
    let (w, h) = (128, 96);
    let base = make_scene(w, h);
    let ref_png = encode_rgba8(w, h, &base);
    let opts = ImageDiffOptions { render_diff_png: true, ..ImageDiffOptions::default() };

    // 1. Black picture.
    let black =
        vec![0u8; (w * h * 4) as usize].chunks_exact(4).flat_map(|_| [0, 0, 0, 255]).collect::<Vec<_>>();
    let (rep, diff_png) = diff_png_bytes(&ref_png, &encode_rgba8(w, h, &black), &opts).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.exit_code, 1);
    assert_eq!(rep.reason, ImageDiffReason::BlackImage);
    assert!(diff_png.unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

    // 2. Single-coloured picture (solid magenta).
    let magenta = (0..(w * h)).flat_map(|_| [220u8, 30, 210, 255]).collect::<Vec<_>>();
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &magenta), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::SingleColour);

    // 3. Missing object (remove yellow box at 76..108, 52..80).
    let mut missing = base.clone();
    for y in 52..80 {
        for x in 76..108 {
            let idx = ((y * w + x) * 4) as usize;
            let r = (30 + (x * 90 / w)) as u8;
            let g = (40 + (y * 120 / h)) as u8;
            let b = (160 - (y * 100 / h)) as u8;
            missing[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &missing), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::MissingObject);
    assert!(!rep.regions.is_empty());
    let r0 = &rep.regions[0];
    assert!(r0.x <= 78 && r0.y <= 54 && r0.x + r0.width >= 106 && r0.y + r0.height >= 78, "bbox: {r0:?}");

    // 4. Garbled blocks (high-contrast corrupted noise inside 24x24 block at 16..40, 48..72).
    let mut garbled = base.clone();
    let mut state = 0x1234_5678u32;
    for y in 48..72 {
        for x in 16..40 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (state >> 24) as u8;
            let g = (state >> 16) as u8;
            let b = (state >> 8) as u8;
            let idx = ((y * w + x) * 4) as usize;
            garbled[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &garbled), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::GarbledBlocks);

    // 5. Swapped channels (RGB -> BGR).
    let mut bgr = base.clone();
    for px in bgr.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let (rep, _) = diff_png_bytes(&ref_png, &encode_rgba8(w, h, &bgr), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::SwappedChannels);
    assert!(rep.reason_text.contains("BGR"));

    // 6. Wrong colours (gamma / brightness shift preserving edges).
    let mut wrong_col = base.clone();
    for px in wrong_col.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as f32 / 255.0).powf(2.2) * 255.0) as u8;
        px[1] = ((px[1] as f32 / 255.0).powf(2.2) * 255.0) as u8;
        px[2] = ((px[2] as f32 / 255.0).powf(2.2) * 255.0) as u8;
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &wrong_col), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::WrongColours);

    // 7. Upside down (vertically flipped).
    let mut flipped = vec![0u8; base.len()];
    let row_bytes = (w * 4) as usize;
    for y in 0..h as usize {
        let src = (h as usize - 1 - y) * row_bytes;
        let dst = y * row_bytes;
        flipped[dst..dst + row_bytes].copy_from_slice(&base[src..src + row_bytes]);
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &flipped), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::UpsideDown);

    // 8. Old frame (completely different scene layout across the whole frame).
    let mut old_frame = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let checker = ((x / 16 + y / 16) & 1) == 0;
            let col = if checker { [200, 120, 60, 255] } else { [35, 90, 110, 255] };
            old_frame[idx..idx + 4].copy_from_slice(&col);
        }
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &old_frame), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.reason, ImageDiffReason::OldFrame);
    let text = format_image_diff_text(&rep);
    assert!(text.contains(COLOR_SPACE_NAME));
}

#[test]
fn supports_16bit_png_alpha_apart_ignore_rects_and_rejects_mismatched_or_corrupt_inputs() {
    // 16-bit precision test: difference smaller than 1/255 (128/65535) is caught under tolerance 0.0.
    let (w, h) = (32, 32);
    let mut p16_a = vec![0u16; (w * h * 4) as usize];
    let mut p16_b = vec![0u16; (w * h * 4) as usize];
    for i in 0..(w * h) as usize {
        p16_a[i * 4..i * 4 + 4].copy_from_slice(&[32_000, 32_000, 32_000, 65_535]);
        p16_b[i * 4..i * 4 + 4].copy_from_slice(&[32_128, 32_000, 32_000, 65_535]);
    }
    let png16_a = encode_rgba16(w, h, &p16_a);
    let png16_b = encode_rgba16(w, h, &p16_b);
    let (rep_strict, _) = diff_png_bytes(
        &png16_a,
        &png16_b,
        &ImageDiffOptions { tolerance: 0.0, ..ImageDiffOptions::default() },
    )
    .unwrap();
    assert_eq!(rep_strict.reference_bit_depth, 16);
    assert_eq!(rep_strict.actual_bit_depth, 16);
    assert_eq!(rep_strict.verdict, ImageVerdict::Different);
    assert!(rep_strict.max_diff > 0.0 && rep_strict.max_diff < 1.0);

    // Alpha reported separately: identical RGB, alpha changed in a 10x10 patch.
    let mut a1 = vec![120u8; (w * h * 4) as usize];
    let mut a2 = a1.clone();
    for px in a1.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    for px in a2.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    for y in 5..15 {
        for x in 5..15 {
            a2[((y * w + x) * 4 + 3) as usize] = 64;
        }
    }
    let (rep_alpha, _) =
        diff_png_bytes(&encode_rgba8(w, h, &a1), &encode_rgba8(w, h, &a2), &ImageDiffOptions::default())
            .unwrap();
    assert_eq!(rep_alpha.verdict, ImageVerdict::Different);
    assert_eq!(rep_alpha.reason, ImageDiffReason::AlphaDiffers);
    assert_eq!(rep_alpha.differing_pixels, 0);
    assert_eq!(rep_alpha.alpha.differing_pixels, 100);
    assert!(rep_alpha.alpha.max_diff_pct > 70.0);

    // --ignore masks out the differing patch -> same.
    let opts_ignore = ImageDiffOptions {
        ignore: vec![Rect { x: 5, y: 5, width: 10, height: 10 }],
        ..ImageDiffOptions::default()
    };
    let (rep_ign, _) =
        diff_png_bytes(&encode_rgba8(w, h, &a1), &encode_rgba8(w, h, &a2), &opts_ignore).unwrap();
    assert_eq!(rep_ign.verdict, ImageVerdict::Same);
    assert_eq!(rep_ign.ignored_pixels, 100);

    // Ignoring entire image -> unclear (exit 2).
    let opts_all = ImageDiffOptions {
        ignore: vec![Rect { x: 0, y: 0, width: w, height: h }],
        ..ImageDiffOptions::default()
    };
    let (rep_all, _) = diff_png_bytes(&encode_rgba8(w, h, &a1), &encode_rgba8(w, h, &a2), &opts_all).unwrap();
    assert_eq!(rep_all.verdict, ImageVerdict::Unclear);
    assert_eq!(rep_all.exit_code, 2);

    // Size mismatch returns explicit SizeMismatch error.
    let small = encode_rgb8(8, 8, &[0u8; 8 * 8 * 3]);
    let big = encode_rgb8(16, 16, &vec![0u8; 16 * 16 * 3]);
    assert_eq!(
        diff_png_bytes(&small, &big, &ImageDiffOptions::default()).unwrap_err(),
        ImageDiffError::SizeMismatch { ref_width: 8, ref_height: 8, actual_width: 16, actual_height: 16 }
    );

    // Corrupt / untrusted PNG input fails cleanly without panicking.
    assert!(matches!(
        diff_png_bytes(b"not a png", &small, &ImageDiffOptions::default()),
        Err(ImageDiffError::DecodeFailed { which: "reference", .. })
    ));
}
