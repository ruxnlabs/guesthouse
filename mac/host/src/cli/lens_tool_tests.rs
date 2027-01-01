// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! CLI tests for `guesthouse-vm lens` (`compare`, `image-diff`, `picture`), safe atomic output
//! writing, duplicate input rejection, usage errors without HOME, and broken pipe handling.

use super::*;
use crate::cli::{report_missing_machines_folder, run_cli_with_io};
use std::io;
use std::os::unix::fs::symlink;

fn s(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn make_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    encode_screenshot(
        FrameView { pixels: rgba, width: w, height: h, stride: w as usize * 4, format: PixelFormat::Rgba8 },
        EncodeOptions { format: "png", quality: 100, max_width: None },
    )
    .unwrap()
    .bytes
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
    }
}

#[test]
fn parses_lens_compare_image_diff_and_picture_arguments() {
    assert_eq!(
        parse(&s(&["compare", "a1.json", "a2.json", "--with", "b1.json", "--min-change", "5", "--json"]))
            .unwrap(),
        LensCommand::Compare(CompareRequest {
            before: s(&["a1.json", "a2.json"]),
            after: s(&["b1.json"]),
            min_change_pct: 5.0,
            json: true,
        })
    );
    assert!(parse(&s(&["compare", "a1.json"])).is_err());
    assert!(parse(&s(&["compare", "--with", "b1.json"])).is_err());
    assert!(parse(&s(&["compare", "a.json", "--with", "b.json", "--min-change", "100"])).is_err());

    assert_eq!(
        parse(&s(&[
            "image-diff",
            "ref.png",
            "act.png",
            "--tolerance",
            "4.5",
            "--ignore",
            "10,20,30,40",
            "--ignore",
            "0,0,5,5",
            "--out",
            "diff.png",
            "--force",
            "--json"
        ]))
        .unwrap(),
        LensCommand::ImageDiff(ImageDiffRequest {
            reference: "ref.png".into(),
            actual: "act.png".into(),
            tolerance: 4.5,
            ignore: vec![
                Rect { x: 10, y: 20, width: 30, height: 40 },
                Rect { x: 0, y: 0, width: 5, height: 5 },
            ],
            out_png: Some("diff.png".into()),
            force: true,
            json: true,
        })
    );
    assert!(parse(&s(&["image-diff", "ref.png", "act.png", "--force"])).is_err());
    assert!(parse(&s(&["image-diff", "only_one.png"])).is_err());
    assert!(parse(&s(&["image-diff", "a.png", "b.png", "--ignore", "1,2,0,4"])).is_err());

    assert_eq!(
        parse(&s(&["picture", "win11", "shot.png", "--force", "--json"])).unwrap(),
        LensCommand::Picture(PictureRequest {
            machine: "win11".into(),
            out_png: "shot.png".into(),
            force: true,
            json: true,
        })
    );
    assert!(parse(&s(&["picture", "win11"])).is_err());
    assert!(parse(&s(&["bogus"])).is_err());
}

#[test]
fn cli_end_to_end_exit_codes_for_compare_image_diff_and_rmfs_encode() {
    let dir = tempfile::tempdir().unwrap();
    let make_run = |p: &Path, p50: f64, run_id: &str, start_ns: u64| {
        let obj = json!({
            "exit_code": 0,
            "error": null,
            "duration_ms": (p50 * 1000.0) as u64,
            "stdout": "",
            "stderr": "",
            "truncated": false,
            "killed_children": false,
            "clock_sync": {"guest_start_ns": start_ns, "guest_end_ns": start_ns + 10_000_000_000u64},
            "lens_digest": {
                "signal": "quiet",
                "run_id": run_id,
                "own_frame": "bench.exe+0x1",
                "frames": {"count": 1000, "p50_ms": p50, "p95_ms": p50 * 1.05, "max_ms": p50 * 1.3, "spikes": 0}
            },
            "lens_events": []
        });
        fs::write(p, obj.to_string()).unwrap();
    };

    let mut b_paths = Vec::new();
    let mut a_paths = Vec::new();
    for i in 0..5u64 {
        let bp = dir.path().join(format!("b{i}.json"));
        let ap = dir.path().join(format!("a{i}.json"));
        make_run(&bp, 10.0 + i as f64 * 0.02, &format!("rb-{i}"), 1_000 + i * 20);
        make_run(&ap, 12.0 + i as f64 * 0.02, &format!("ra-{i}"), 1_010 + i * 20);
        b_paths.push(bp.display().to_string());
        a_paths.push(ap.display().to_string());
    }

    // Slower -> exit 1 + valid JSON with worse_by = "metrics".
    let mut argv = vec!["lens".into(), "compare".into()];
    argv.extend(b_paths.clone());
    argv.push("--with".into());
    argv.extend(a_paths.clone());
    argv.push("--json".into());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli_with_io(dir.path(), &argv, &mut out, &mut err, false);
    assert_eq!(code, 1, "stderr: {}", String::from_utf8_lossy(&err));
    let parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["verdict"], "slower");
    assert_eq!(parsed["worse_by"], "metrics");

    // 1 vs 1 -> unclear -> exit 2.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli_with_io(
        dir.path(),
        &["lens".into(), "compare".into(), b_paths[0].clone(), "--with".into(), a_paths[0].clone()],
        &mut out,
        &mut err,
        false,
    );
    assert_eq!(code, 2);

    // Missing file -> CLI_FAILED (125).
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli_with_io(
        dir.path(),
        &[
            "lens".into(),
            "compare".into(),
            "/nonexistent/x.json".into(),
            "--with".into(),
            a_paths[0].clone(),
            "--json".into(),
        ],
        &mut out,
        &mut err,
        false,
    );
    assert_eq!(code, CLI_FAILED);
    let err_json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(err_json["error"], "failed");

    // image-diff: same (0), different (1) + --out, size mismatch (125).
    let p_ref = dir.path().join("ref.png");
    let p_same = dir.path().join("same.png");
    let p_blk = dir.path().join("blk.png");
    let p_small = dir.path().join("small.png");
    let p_diff = dir.path().join("diff.png");
    let bright: Vec<u8> = (0..(16 * 16)).flat_map(|_| [200u8, 120, 60, 255]).collect();
    let black: Vec<u8> = (0..(16 * 16)).flat_map(|_| [0u8, 0, 0, 255]).collect();
    fs::write(&p_ref, make_png(16, 16, &bright)).unwrap();
    fs::write(&p_same, make_png(16, 16, &bright)).unwrap();
    fs::write(&p_blk, make_png(16, 16, &black)).unwrap();
    fs::write(&p_small, make_png(8, 8, &black[..8 * 8 * 4])).unwrap();

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &["lens".into(), "image-diff".into(), p_ref.display().to_string(), p_same.display().to_string()],
            &mut out,
            &mut err,
            false,
        ),
        0
    );

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "image-diff".into(),
                p_ref.display().to_string(),
                p_blk.display().to_string(),
                "--out".into(),
                p_diff.display().to_string(),
                "--json".into(),
            ],
            &mut out,
            &mut err,
            false,
        ),
        1
    );
    assert!(p_diff.is_file());
    let diff_json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(diff_json["verdict"], "different");
    assert_eq!(diff_json["reason"], "black_image");

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "image-diff".into(),
                p_ref.display().to_string(),
                p_small.display().to_string(),
                "--json".into(),
            ],
            &mut out,
            &mut err,
            false,
        ),
        CLI_FAILED
    );
    let mm_json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(mm_json["error"], "size_mismatch");

    // RMFS decode helper round-trips BGRA8 into PNG bytes.
    let mut rmfs = Vec::new();
    rmfs.extend_from_slice(&RMFS_MAGIC.to_le_bytes());
    rmfs.extend_from_slice(&2u32.to_le_bytes());
    rmfs.extend_from_slice(&1u32.to_le_bytes());
    rmfs.extend_from_slice(&8u32.to_le_bytes());
    rmfs.extend_from_slice(&0u32.to_le_bytes());
    rmfs.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
    let enc = encode_rmfs_to_png(&rmfs).unwrap();
    assert_eq!((enc.width, enc.height), (2, 1));
    assert!(enc.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // lens picture with unknown machine fails cleanly with exit 1 (using a fresh out path).
    let fresh_pic = dir.path().join("fresh-pic.png");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "picture".into(),
                "no-such-vm".into(),
                fresh_pic.display().to_string(),
                "--json".into()
            ],
            &mut out,
            &mut err,
            false,
        ),
        1
    );
}

#[test]
fn output_safety_refuses_existing_symlinks_and_input_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let bright: Vec<u8> = (0..(16 * 16)).flat_map(|_| [200u8, 120, 60, 255]).collect();
    let black: Vec<u8> = (0..(16 * 16)).flat_map(|_| [0u8, 0, 0, 255]).collect();
    let p_ref = dir.path().join("ref.png");
    let p_blk = dir.path().join("blk.png");
    let ref_bytes = make_png(16, 16, &bright);
    fs::write(&p_ref, &ref_bytes).unwrap();
    fs::write(&p_blk, make_png(16, 16, &black)).unwrap();

    // 1. Existing regular file is refused without --force and left untouched.
    let existing = dir.path().join("existing.png");
    fs::write(&existing, b"sentinel").unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli_with_io(
        dir.path(),
        &[
            "lens".into(),
            "image-diff".into(),
            p_ref.display().to_string(),
            p_blk.display().to_string(),
            "--out".into(),
            existing.display().to_string(),
        ],
        &mut out,
        &mut err,
        false,
    );
    assert_eq!(code, CLI_FAILED);
    assert_eq!(fs::read(&existing).unwrap(), b"sentinel");

    // 2. With --force, existing regular non-input file is atomically replaced.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli_with_io(
        dir.path(),
        &[
            "lens".into(),
            "image-diff".into(),
            p_ref.display().to_string(),
            p_blk.display().to_string(),
            "--out".into(),
            existing.display().to_string(),
            "--force".into(),
        ],
        &mut out,
        &mut err,
        false,
    );
    assert_eq!(code, 1);
    assert!(fs::read(&existing).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

    // 3. Symlink target is ALWAYS refused, even with --force; sentinel stays untouched.
    let sentinel = dir.path().join("sentinel.bin");
    fs::write(&sentinel, b"do-not-touch").unwrap();
    let link = dir.path().join("link.png");
    symlink(&sentinel, &link).unwrap();
    for with_force in [false, true] {
        let mut argv = vec![
            "lens".into(),
            "image-diff".into(),
            p_ref.display().to_string(),
            p_blk.display().to_string(),
            "--out".into(),
            link.display().to_string(),
        ];
        if with_force {
            argv.push("--force".into());
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_cli_with_io(dir.path(), &argv, &mut out, &mut err, false), CLI_FAILED);
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    // 4. Overwriting an input file (directly OR via hardlink / alternate path) is ALWAYS refused,
    // even with --force!
    let hard_ref = dir.path().join("hard-ref.png");
    fs::hard_link(&p_ref, &hard_ref).unwrap();
    for out_candidate in [&p_ref, &hard_ref] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "image-diff".into(),
                p_ref.display().to_string(),
                p_blk.display().to_string(),
                "--out".into(),
                out_candidate.display().to_string(),
                "--force".into(),
            ],
            &mut out,
            &mut err,
            false,
        );
        assert_eq!(code, CLI_FAILED);
        assert_eq!(fs::read(&p_ref).unwrap(), ref_bytes);
    }

    // 5. `lens picture` also refuses existing files without --force and symlinks even with --force.
    let pic_existing = dir.path().join("pic-existing.png");
    fs::write(&pic_existing, b"keep-me").unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &["lens".into(), "picture".into(), "any-vm".into(), pic_existing.display().to_string()],
            &mut out,
            &mut err,
            false,
        ),
        1
    );
    assert_eq!(fs::read(&pic_existing).unwrap(), b"keep-me");
    assert!(String::from_utf8_lossy(&err).contains("already exists"));

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &["lens".into(), "picture".into(), "any-vm".into(), link.display().to_string(), "--force".into(),],
            &mut out,
            &mut err,
            false,
        ),
        1
    );
    assert!(String::from_utf8_lossy(&err).contains("symlink"));
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
}

#[test]
fn compare_rejects_duplicate_paths_symlinks_and_copied_run_identity() {
    let dir = tempfile::tempdir().unwrap();
    let run_a = dir.path().join("a.json");
    let run_b = dir.path().join("b.json");
    let run_a_copy = dir.path().join("a-copy.json");
    let run_a_link = dir.path().join("a-link.json");
    let json_a = json!({
        "exit_code": 0, "duration_ms": 1000,
        "clock_sync": {"guest_start_ns": 555_000},
        "lens_digest": {"signal": "quiet", "run_id": "r-10-1"}
    })
    .to_string();
    let json_b = json!({
        "exit_code": 0, "duration_ms": 1500,
        "clock_sync": {"guest_start_ns": 666_000},
        "lens_digest": {"signal": "quiet", "run_id": "r-10-2"}
    })
    .to_string();
    fs::write(&run_a, &json_a).unwrap();
    fs::write(&run_b, &json_b).unwrap();
    fs::write(&run_a_copy, &json_a).unwrap();
    symlink(&run_a, &run_a_link).unwrap();

    // Same file twice -> 125.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "compare".into(),
                run_a.display().to_string(),
                run_a.display().to_string(),
                "--with".into(),
                run_b.display().to_string(),
            ],
            &mut out,
            &mut err,
            false,
        ),
        CLI_FAILED
    );

    // Symlink alias of same file -> 125.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "compare".into(),
                run_a.display().to_string(),
                run_a_link.display().to_string(),
                "--with".into(),
                run_b.display().to_string(),
            ],
            &mut out,
            &mut err,
            false,
        ),
        CLI_FAILED
    );

    // Separate file copy with same run_id and guest_start_ns -> 125.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_cli_with_io(
            dir.path(),
            &[
                "lens".into(),
                "compare".into(),
                run_a.display().to_string(),
                run_a_copy.display().to_string(),
                "--with".into(),
                run_b.display().to_string(),
            ],
            &mut out,
            &mut err,
            false,
        ),
        CLI_FAILED
    );
}

#[test]
fn usage_without_home_returns_2_and_broken_stdout_pipe_returns_125() {
    // Missing HOME with invalid lens usage must return 2 (usage), empty stdout, usage on stderr.
    for argv in [
        s(&["lens", "compare", "--json"]),
        s(&["lens", "image-diff", "--json"]),
        s(&["lens", "picture", "vm", "--json"]),
        s(&["lens", "bogus"]),
    ] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = report_missing_machines_folder(&argv, &mut out, &mut err);
        assert_eq!(code, 2, "argv={argv:?}");
        assert!(out.is_empty(), "usage error must keep stdout empty for {argv:?}");
        assert!(String::from_utf8_lossy(&err).contains("usage: guesthouse-vm"));
    }

    // Broken stdout pipe on offline lens compare / image-diff must return CLI_FAILED (125), never 1.
    let dir = tempfile::tempdir().unwrap();
    let p_a = dir.path().join("a.json");
    let p_b = dir.path().join("b.json");
    fs::write(&p_a, r#"{"exit_code":0,"duration_ms":1000}"#).unwrap();
    fs::write(&p_b, r#"{"exit_code":0,"duration_ms":1000}"#).unwrap();

    let mut bad_out = FailingWriter;
    let mut err = Vec::new();
    let code = run_cli_with_io(
        dir.path(),
        &[
            "lens".into(),
            "compare".into(),
            p_a.display().to_string(),
            "--with".into(),
            p_b.display().to_string(),
            "--json".into(),
        ],
        &mut bad_out,
        &mut err,
        false,
    );
    assert_eq!(code, CLI_FAILED);

    let p_png = dir.path().join("a.png");
    let px: Vec<u8> = (0..16).flat_map(|_| [100u8, 100, 100, 255]).collect();
    fs::write(&p_png, make_png(4, 4, &px)).unwrap();
    let mut bad_out = FailingWriter;
    let mut err = Vec::new();
    let code = run_cli_with_io(
        dir.path(),
        &[
            "lens".into(),
            "image-diff".into(),
            p_png.display().to_string(),
            p_png.display().to_string(),
            "--json".into(),
        ],
        &mut bad_out,
        &mut err,
        false,
    );
    assert_eq!(code, CLI_FAILED);
}
