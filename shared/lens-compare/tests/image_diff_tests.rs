// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for `guesthouse-lens-compare` perceptual PNG image diffing, structural edge shifts,
//! canonical 16-bit strict comparison, colour metadata checks, and strict PNG stream validation.

use guesthouse_lens_compare::{
    COLOR_SPACE_NAME, ImageDiffError, ImageDiffOptions, ImageDiffReason, ImageVerdict, Rect, diff_png_bytes,
    format_image_diff_text,
};
use png::{BitDepth, ColorType, Encoder, ScaledFloat, SrgbRenderingIntent};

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

fn encode_rgb16(w: u32, h: u32, rgb16: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(rgb16.len() * 2);
    for &v in rgb16 {
        bytes.extend_from_slice(&v.to_be_bytes());
    }
    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, w, h);
        enc.set_color(ColorType::Rgb);
        enc.set_depth(BitDepth::Sixteen);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&bytes).unwrap();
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

/// Computes IEEE 802.3 CRC-32 (used by PNG chunks) to craft synthetic corrupted-IHDR tests.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Builds a rich 128x96 test scene with asymmetric gradients and distinct coloured objects.
fn make_scene(w: u32, h: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let r = (30 + (x * 90 / w)) as u8;
            let g = (40 + (y * 120 / h)) as u8;
            let b = (160 - (y * 100 / h)) as u8;
            rgba[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    fill_rect(&mut rgba, w, 16, 12, 32, 24, [220, 40, 35, 255]);
    fill_rect(&mut rgba, w, 76, 52, 32, 28, [235, 200, 30, 255]);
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

    let (rep, _) = diff_png_bytes(&ref_png, &ref_png, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Same);
    assert_eq!(rep.exit_code, 0);
    assert_eq!(rep.differing_pixels, 0);
    assert_eq!(rep.color_space, COLOR_SPACE_NAME);

    // Bayer-style alternating +/-4/255 dithering across the entire frame.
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
    let (rep_dith, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &dithered), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_dith.verdict, ImageVerdict::Same, "dithering should not cry wolf: {rep_dith:?}");

    // 1-pixel coherent shift on sharp objects.
    let mut shifted = vec![0u8; (w * h * 4) as usize];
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
    let (rep_shift, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &shifted), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_shift.verdict, ImageVerdict::Same, "1-px edge shift: {rep_shift:?}");

    // Global 1-pixel horizontal scene shift.
    let mut global_shift = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let sx = x.saturating_sub(1);
            let src = ((y * w + sx) * 4) as usize;
            let dst = ((y * w + x) * 4) as usize;
            global_shift[dst..dst + 4].copy_from_slice(&base[src..src + 4]);
        }
    }
    let (rep_gshift, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &global_shift), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_gshift.verdict, ImageVerdict::Same, "global 1-px shift: {rep_gshift:?}");
}

#[test]
fn detects_all_visual_failure_modes_with_reasons_and_bboxes() {
    let (w, h) = (128, 96);
    let base = make_scene(w, h);
    let ref_png = encode_rgba8(w, h, &base);
    let opts = ImageDiffOptions { render_diff_png: true, ..ImageDiffOptions::default() };

    // 1. Black picture.
    let black = (0..(w * h)).flat_map(|_| [0u8, 0, 0, 255]).collect::<Vec<_>>();
    let (rep, diff_png) = diff_png_bytes(&ref_png, &encode_rgba8(w, h, &black), &opts).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Different);
    assert_eq!(rep.exit_code, 1);
    assert_eq!(rep.reason, ImageDiffReason::BlackImage);
    assert!(diff_png.unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

    // 2. Single-coloured picture.
    let magenta = (0..(w * h)).flat_map(|_| [220u8, 30, 210, 255]).collect::<Vec<_>>();
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &magenta), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::SingleColour);

    // 3. Missing object.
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
    assert_eq!(rep.reason, ImageDiffReason::MissingObject);
    let r0 = &rep.regions[0];
    assert!(r0.x <= 78 && r0.y <= 54 && r0.x + r0.width >= 106 && r0.y + r0.height >= 78);

    // 4. Garbled blocks.
    let mut garbled = base.clone();
    let mut state = 0x1234_5678u32;
    for y in 48..72 {
        for x in 16..40 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let idx = ((y * w + x) * 4) as usize;
            garbled[idx..idx + 4].copy_from_slice(&[
                (state >> 24) as u8,
                (state >> 16) as u8,
                (state >> 8) as u8,
                255,
            ]);
        }
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &garbled), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::GarbledBlocks);

    // 5. Swapped channels (BGR).
    let mut bgr = base.clone();
    for px in bgr.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let (rep, _) = diff_png_bytes(&ref_png, &encode_rgba8(w, h, &bgr), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::SwappedChannels);
    assert!(rep.reason_text.contains("BGR"));

    // 6. Wrong colours.
    let mut wrong_col = base.clone();
    for px in wrong_col.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as f32 / 255.0).powf(2.2) * 255.0) as u8;
        px[1] = ((px[1] as f32 / 255.0).powf(2.2) * 255.0) as u8;
        px[2] = ((px[2] as f32 / 255.0).powf(2.2) * 255.0) as u8;
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &wrong_col), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::WrongColours);

    // 7. Upside down.
    let mut flipped = vec![0u8; base.len()];
    let row_bytes = (w * 4) as usize;
    for y in 0..h as usize {
        flipped[y * row_bytes..(y + 1) * row_bytes]
            .copy_from_slice(&base[(h as usize - 1 - y) * row_bytes..(h as usize - y) * row_bytes]);
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &flipped), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::UpsideDown);

    // 8. Old frame.
    let mut old_frame = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let col = if ((x / 16 + y / 16) & 1) == 0 { [200, 120, 60, 255] } else { [35, 90, 110, 255] };
            old_frame[idx..idx + 4].copy_from_slice(&col);
        }
    }
    let (rep, _) =
        diff_png_bytes(&ref_png, &encode_rgba8(w, h, &old_frame), &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep.reason, ImageDiffReason::OldFrame);
    assert!(format_image_diff_text(&rep).contains(COLOR_SPACE_NAME));
}

#[test]
fn must_fix_5_checkerboard_vs_dots_stripes_and_masked_neighbor_isolation() {
    let (w, h) = (128, 96);
    let mut checker = vec![0u8; (w * h * 3) as usize];
    let mut dots = vec![0u8; (w * h * 3) as usize];
    let mut stripes = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 3) as usize;
            if ((x + y) & 1) == 0 {
                checker[idx..idx + 3].copy_from_slice(&[255, 255, 255]);
            }
            if (x & 1) == 1 && (y & 1) == 1 {
                dots[idx..idx + 3].copy_from_slice(&[255, 255, 255]);
            }
            if (x & 1) == 0 {
                stripes[idx..idx + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
    }
    let p_check = encode_rgb8(w, h, &checker);
    let p_dots = encode_rgb8(w, h, &dots);
    let p_stripes = encode_rgb8(w, h, &stripes);

    // Checkerboard vs odd-x-odd-y dots differs on all 3072 (even x, even y) pixels -> MUST be Different!
    let (rep_dots, _) = diff_png_bytes(&p_check, &p_dots, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_dots.verdict, ImageVerdict::Different, "checker vs dots: {rep_dots:?}");
    assert_eq!(rep_dots.differing_pixels, 3072);

    // Checkerboard vs vertical stripes differs on odd-y pixels -> MUST be Different!
    let (rep_stripes, _) = diff_png_bytes(&p_check, &p_stripes, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_stripes.verdict, ImageVerdict::Different, "checker vs stripes: {rep_stripes:?}");
    assert!(rep_stripes.differing_pixels >= 6000);

    // Masked pixels must NEVER serve as neighbors: white line at x=63 on black; ignore x=64;
    // actual is black at x=63 and white at masked x=64 -> MUST report all 96 pixels at x=63 different!
    let mut masked_ref = vec![0u8; (w * h * 3) as usize];
    let mut masked_act = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        let r_idx = ((y * w + 63) * 3) as usize;
        masked_ref[r_idx..r_idx + 3].copy_from_slice(&[255, 255, 255]);
        let a_idx = ((y * w + 64) * 3) as usize;
        masked_act[a_idx..a_idx + 3].copy_from_slice(&[255, 255, 255]);
    }
    let opts = ImageDiffOptions {
        ignore: vec![Rect { x: 64, y: 0, width: 1, height: h }],
        ..ImageDiffOptions::default()
    };
    let (rep_mask, _) =
        diff_png_bytes(&encode_rgb8(w, h, &masked_ref), &encode_rgb8(w, h, &masked_act), &opts).unwrap();
    assert_eq!(rep_mask.verdict, ImageVerdict::Different, "masked neighbor leaked: {rep_mask:?}");
    assert_eq!(rep_mask.differing_pixels, u64::from(h));
}

#[test]
fn must_fix_6_strict_mode_canonical_16bit_widening_and_transparent_rgb() {
    let strict = ImageDiffOptions { tolerance: 0.0, ..ImageDiffOptions::default() };

    // 1. 1x1 8-bit (1,1,1) vs 16-bit (257,257,257) -> exact match in strict mode!
    let p8 = encode_rgb8(1, 1, &[1, 1, 1]);
    let p16 = encode_rgb16(1, 1, &[257, 257, 257]);
    let (rep, _) = diff_png_bytes(&p8, &p16, &strict).unwrap();
    assert_eq!(rep.verdict, ImageVerdict::Same);
    assert_eq!(rep.differing_pixels, 0);

    // 2. Full 256x16 RGB and RGBA ramps widened by v * 257 -> 0 RGB diffs and 0 alpha diffs!
    let (w, h) = (256, 16);
    let mut r8 = Vec::with_capacity((w * h * 4) as usize);
    let mut r16 = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..h {
        for x in 0..w {
            let v = x as u8;
            let v16 = u16::from(v) * 257;
            r8.extend_from_slice(&[v, v, v, v]);
            r16.extend_from_slice(&[v16, v16, v16, v16]);
        }
    }
    let (rep_ramp, _) =
        diff_png_bytes(&encode_rgba8(w, h, &r8), &encode_rgba16(w, h, &r16), &strict).unwrap();
    assert_eq!(rep_ramp.verdict, ImageVerdict::Same);
    assert_eq!(rep_ramp.differing_pixels, 0);
    assert_eq!(rep_ramp.alpha.differing_pixels, 0);

    // 3. Fully transparent pixels with differing RGB: strict mode catches it, perceptual ignores it.
    let trans_black = encode_rgba8(4, 4, &[0u8; 4 * 4 * 4]);
    let trans_grey = encode_rgba8(4, 4, &(0..16).flat_map(|_| [128u8, 128, 128, 0]).collect::<Vec<_>>());
    let (rep_t_strict, _) = diff_png_bytes(&trans_black, &trans_grey, &strict).unwrap();
    assert_eq!(rep_t_strict.verdict, ImageVerdict::Different);
    assert_eq!(rep_t_strict.differing_pixels, 16);
    let (rep_t_perc, _) = diff_png_bytes(&trans_black, &trans_grey, &ImageDiffOptions::default()).unwrap();
    assert_eq!(rep_t_perc.verdict, ImageVerdict::Same);

    // 4. 16-bit 1-LSB difference is caught under strict mode.
    let a16 =
        encode_rgba16(8, 8, &(0..64).flat_map(|_| [32_000u16, 32_000, 32_000, 65_535]).collect::<Vec<_>>());
    let b16 =
        encode_rgba16(8, 8, &(0..64).flat_map(|_| [32_001u16, 32_000, 32_000, 65_535]).collect::<Vec<_>>());
    let (rep_lsb, _) = diff_png_bytes(&a16, &b16, &strict).unwrap();
    assert_eq!(rep_lsb.verdict, ImageVerdict::Different);
    assert_eq!(rep_lsb.differing_pixels, 64);
}

#[test]
fn should_fix_7_and_small_1_colour_metadata_truncated_iend_extra_idat_and_alpha_regions() {
    let (w, h) = (32, 32);
    let grey = vec![128u8; (w * h * 3) as usize];

    let encode_with_gamma = |gamma: Option<u32>, srgb: bool| -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = Encoder::new(&mut out, w, h);
            enc.set_color(ColorType::Rgb);
            enc.set_depth(BitDepth::Eight);
            if let Some(g) = gamma {
                enc.set_source_gamma(ScaledFloat::from_scaled(g));
            }
            if srgb {
                enc.set_source_srgb(SrgbRenderingIntent::Perceptual);
            }
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&grey).unwrap();
        }
        out
    };

    let p_untagged = encode_with_gamma(None, false);
    let p_srgb = encode_with_gamma(None, true);
    let p_g22 = encode_with_gamma(Some(45_455), false);
    let p_g10 = encode_with_gamma(Some(100_000), false);

    // Standard sRGB (untagged, sRGB chunk, gAMA 45455) compare cleanly.
    assert_eq!(
        diff_png_bytes(&p_untagged, &p_srgb, &ImageDiffOptions::default()).unwrap().0.verdict,
        ImageVerdict::Same
    );
    assert_eq!(
        diff_png_bytes(&p_untagged, &p_g22, &ImageDiffOptions::default()).unwrap().0.verdict,
        ImageVerdict::Same
    );

    // Mismatched gAMA (45455 vs 100000) is rejected with ColourProfileMismatch!
    let err = diff_png_bytes(&p_g22, &p_g10, &ImageDiffOptions::default()).unwrap_err();
    assert!(matches!(err, ImageDiffError::ColourProfileMismatch { .. }), "got: {err:?}");

    // Mismatched iCCP vs untagged (and two different iCCP profiles) rejected with ColourProfileMismatch!
    let encode_with_icc = |icc: &[u8]| -> Vec<u8> {
        let mut info = png::Info::with_size(w, h);
        info.color_type = ColorType::Rgb;
        info.bit_depth = BitDepth::Eight;
        info.icc_profile = Some(std::borrow::Cow::Borrowed(icc));
        let mut out = Vec::new();
        {
            let enc = Encoder::with_info(&mut out, info).unwrap();
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&grey).unwrap();
        }
        out
    };
    let p_icc_a = encode_with_icc(b"fake-icc-profile-A");
    let p_icc_b = encode_with_icc(b"fake-icc-profile-B");
    assert!(matches!(
        diff_png_bytes(&p_untagged, &p_icc_a, &ImageDiffOptions::default()),
        Err(ImageDiffError::ColourProfileMismatch { .. })
    ));
    assert!(matches!(
        diff_png_bytes(&p_icc_a, &p_icc_b, &ImageDiffOptions::default()),
        Err(ImageDiffError::ColourProfileMismatch { .. })
    ));
    assert_eq!(
        diff_png_bytes(&p_icc_a, &p_icc_a, &ImageDiffOptions::default()).unwrap().0.verdict,
        ImageVerdict::Same
    );

    // Matching non-sRGB gAMA (100000 vs 100000) compares cleanly.
    assert_eq!(
        diff_png_bytes(&p_g10, &p_g10, &ImageDiffOptions::default()).unwrap().0.verdict,
        ImageVerdict::Same
    );

    // Truncated IEND (last 1..4 bytes removed) MUST return DecodeFailed!
    for cut in 1..=4 {
        let truncated = &p_untagged[..p_untagged.len() - cut];
        let err = diff_png_bytes(&p_untagged, truncated, &ImageDiffOptions::default()).unwrap_err();
        assert!(matches!(err, ImageDiffError::DecodeFailed { which: "actual", .. }), "cut={cut}: {err:?}");
    }

    // Shrunk IHDR height with valid CRC over full-height compressed IDAT (`liemin`) MUST fail!
    let valid_32x31 = encode_rgb8(w, h - 1, &vec![128u8; (w * (h - 1) * 3) as usize]);
    let mut lied = p_untagged.clone();
    // IHDR height is at bytes 20..24; IHDR type+data is at 12..29; CRC is at 29..33.
    lied[20..24].copy_from_slice(&(h - 1).to_be_bytes());
    let new_crc = crc32(&lied[12..29]);
    lied[29..33].copy_from_slice(&new_crc.to_be_bytes());
    let err_lie = diff_png_bytes(&valid_32x31, &lied, &ImageDiffOptions::default()).unwrap_err();
    assert!(matches!(err_lie, ImageDiffError::DecodeFailed { which: "actual", .. }), "liemin: {err_lie:?}");

    // AlphaDiffers with 1 lone RGB speck (below 16-px threshold) MUST report the alpha region,
    // NOT the stray 1-px RGB speck!
    let (aw, ah) = (64, 64);
    let mut a1: Vec<u8> = (0..(aw * ah)).flat_map(|_| [120u8, 120, 120, 255]).collect();
    let mut a2 = a1.clone();
    // Lone 1-px RGB speck at (1, 1) (ignored by 16-px RGB trigger on 4096-px image).
    a2[((aw + 1) * 4) as usize] = 250;
    // Real 20x20 alpha defect at (30..50, 30..50).
    for y in 30..50 {
        for x in 30..50 {
            a2[((y * aw + x) * 4 + 3) as usize] = 40;
        }
    }
    let _ = &mut a1;
    let (rep_alpha, _) =
        diff_png_bytes(&encode_rgba8(aw, ah, &a1), &encode_rgba8(aw, ah, &a2), &ImageDiffOptions::default())
            .unwrap();
    assert_eq!(rep_alpha.reason, ImageDiffReason::AlphaDiffers);
    assert!(!rep_alpha.regions.is_empty());
    assert_eq!(rep_alpha.regions[0].x, 30);
    assert_eq!(rep_alpha.regions[0].y, 30);
    assert_eq!(rep_alpha.regions[0].differing_pixels, 400);

    // Size mismatch and corrupt input checks.
    let small = encode_rgb8(8, 8, &[0u8; 8 * 8 * 3]);
    let big = encode_rgb8(16, 16, &vec![0u8; 16 * 16 * 3]);
    assert_eq!(
        diff_png_bytes(&small, &big, &ImageDiffOptions::default()).unwrap_err(),
        ImageDiffError::SizeMismatch { ref_width: 8, ref_height: 8, actual_width: 16, actual_height: 16 }
    );
    assert!(matches!(
        diff_png_bytes(b"not a png", &small, &ImageDiffOptions::default()),
        Err(ImageDiffError::DecodeFailed { which: "reference", .. })
    ));
}
