// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm lens`: offline comparison of Lens runs (`compare`), perceptual PNG diffing
//! (`image-diff`), and capturing a PNG of a running machine's screen (`picture`).

use crate::cli::{Problem, find_machine, ops};
use crate::store;
use guesthouse_basics::json_text::compact;
use guesthouse_basics::text::shown;
use guesthouse_guest_exec::result::CLI_FAILED;
use guesthouse_lens_compare::image_diff::{DEFAULT_TOLERANCE, MAX_IGNORE_RECTS, MAX_PNG_BYTES};
use guesthouse_lens_compare::run::MAX_RUN_JSON_BYTES;
use guesthouse_lens_compare::{
    CompareOptions, ImageDiffError, ImageDiffOptions, Rect, compare_runs, diff_png_bytes,
    format_compare_text, format_image_diff_text, parse_run_json,
};
use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SNAP_HELPER: &str = "guesthouse-frame-snap";
const RMFS_MAGIC: u32 = 0x5346_4D52;
const SNAP_TIMEOUT_MS: &str = "1500";

/// Parsed `guesthouse-vm lens ...` subcommand.
#[derive(Debug, Clone, PartialEq)]
pub enum LensCommand {
    Compare(CompareRequest),
    ImageDiff(ImageDiffRequest),
    Picture(PictureRequest),
}

impl Eq for LensCommand {}

#[derive(Debug, Clone)]
pub struct CompareRequest {
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub min_change_pct: f64,
    pub json: bool,
}

impl PartialEq for CompareRequest {
    fn eq(&self, other: &Self) -> bool {
        self.before == other.before
            && self.after == other.after
            && self.min_change_pct.to_bits() == other.min_change_pct.to_bits()
            && self.json == other.json
    }
}

impl Eq for CompareRequest {}

#[derive(Debug, Clone)]
pub struct ImageDiffRequest {
    pub reference: String,
    pub actual: String,
    pub tolerance: f64,
    pub ignore: Vec<Rect>,
    pub out_png: Option<String>,
    pub json: bool,
}

impl PartialEq for ImageDiffRequest {
    fn eq(&self, other: &Self) -> bool {
        self.reference == other.reference
            && self.actual == other.actual
            && self.tolerance.to_bits() == other.tolerance.to_bits()
            && self.ignore == other.ignore
            && self.out_png == other.out_png
            && self.json == other.json
    }
}

impl Eq for ImageDiffRequest {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureRequest {
    pub machine: String,
    pub out_png: String,
    pub json: bool,
}

impl LensCommand {
    pub fn wants_json(&self) -> bool {
        match self {
            Self::Compare(r) => r.json,
            Self::ImageDiff(r) => r.json,
            Self::Picture(r) => r.json,
        }
    }

    pub fn needs_machines_folder(&self) -> bool {
        matches!(self, Self::Picture(_))
    }
}

fn usage(msg: impl Into<String>) -> Problem {
    Problem::Usage(msg.into())
}

/// Parses arguments following `guesthouse-vm lens`.
pub(crate) fn parse(rest: &[String]) -> Result<LensCommand, Problem> {
    let Some(sub) = rest.first().map(String::as_str) else {
        return Err(usage("Missing lens subcommand (compare, image-diff, or picture)."));
    };
    let tail = &rest[1..];
    match sub {
        "compare" => parse_compare(tail).map(LensCommand::Compare),
        "image-diff" => parse_image_diff(tail).map(LensCommand::ImageDiff),
        "picture" => parse_picture(tail).map(LensCommand::Picture),
        other => Err(usage(format!(
            "Unknown lens subcommand `{other}` (expected compare, image-diff, or picture)."
        ))),
    }
}

fn parse_compare(args: &[String]) -> Result<CompareRequest, Problem> {
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut seen_with = false;
    let mut min_change_pct = guesthouse_lens_compare::compare::DEFAULT_MIN_CHANGE_PCT;
    let mut seen_min_change = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        match word {
            "--with" => {
                if seen_with {
                    return Err(usage("Give --with only once."));
                }
                seen_with = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--min-change" => {
                if seen_min_change {
                    return Err(usage("Give --min-change only once."));
                }
                let raw = take_flag_value(args, &mut i, "--min-change", "a percentage")?;
                let pct: f64 =
                    raw.parse().map_err(|_| usage(format!("Invalid --min-change percentage `{raw}`.")))?;
                if !pct.is_finite() || !(0.0..100.0).contains(&pct) {
                    return Err(usage("--min-change must be between 0 and 100."));
                }
                min_change_pct = pct;
                seen_min_change = true;
            }
            other if other.starts_with("--json=") => {
                return Err(usage("--json takes no value."));
            }
            other if other.starts_with("--min-change=") => {
                return Err(usage("lens compare takes --min-change PCT, not --min-change=..."));
            }
            other if other.starts_with("--with=") => {
                return Err(usage("--with takes no value."));
            }
            other if other.starts_with('-') => {
                return Err(usage(format!("Unknown option `{other}` for lens compare.")));
            }
            path => {
                if seen_with {
                    after.push(path.to_owned());
                } else {
                    before.push(path.to_owned());
                }
                i += 1;
            }
        }
    }

    if before.is_empty() {
        return Err(usage("lens compare needs at least one BEFORE.json file."));
    }
    if !seen_with || after.is_empty() {
        return Err(usage("lens compare needs --with followed by at least one AFTER.json file."));
    }

    Ok(CompareRequest { before, after, min_change_pct, json })
}

fn parse_image_diff(args: &[String]) -> Result<ImageDiffRequest, Problem> {
    let mut positional = Vec::new();
    let mut tolerance = DEFAULT_TOLERANCE;
    let mut seen_tol = false;
    let mut ignore = Vec::new();
    let mut out_png = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        match word {
            "--json" => {
                json = true;
                i += 1;
            }
            "--tolerance" => {
                if seen_tol {
                    return Err(usage("Give --tolerance only once."));
                }
                let raw = take_flag_value(args, &mut i, "--tolerance", "a number")?;
                let tol: f64 = raw.parse().map_err(|_| usage(format!("Invalid --tolerance `{raw}`.")))?;
                if !tol.is_finite() || !(0.0..=100.0).contains(&tol) {
                    return Err(usage("--tolerance must be between 0 and 100."));
                }
                tolerance = tol;
                seen_tol = true;
            }
            "--ignore" => {
                if ignore.len() >= MAX_IGNORE_RECTS {
                    return Err(usage(format!("Give --ignore at most {MAX_IGNORE_RECTS} times.")));
                }
                let raw = take_flag_value(args, &mut i, "--ignore", "X,Y,W,H")?;
                ignore.push(parse_rect(raw)?);
            }
            "--out" => {
                if out_png.is_some() {
                    return Err(usage("Give --out only once."));
                }
                let raw = take_flag_value(args, &mut i, "--out", "an output PNG path")?;
                if raw.is_empty() {
                    return Err(usage("--out path cannot be empty."));
                }
                out_png = Some(raw.to_owned());
            }
            other if other.starts_with("--json=") => return Err(usage("--json takes no value.")),
            other if other.starts_with("--tolerance=") => {
                return Err(usage("lens image-diff takes --tolerance N, not --tolerance=..."));
            }
            other if other.starts_with("--ignore=") => {
                return Err(usage("lens image-diff takes --ignore X,Y,W,H, not --ignore=..."));
            }
            other if other.starts_with("--out=") => {
                return Err(usage("lens image-diff takes --out DIFF.png, not --out=..."));
            }
            other if other.starts_with('-') => {
                return Err(usage(format!("Unknown option `{other}` for lens image-diff.")));
            }
            path => {
                positional.push(path.to_owned());
                i += 1;
            }
        }
    }

    if positional.len() != 2 {
        return Err(usage("lens image-diff needs REFERENCE.png and ACTUAL.png."));
    }
    Ok(ImageDiffRequest {
        reference: positional.remove(0),
        actual: positional.remove(0),
        tolerance,
        ignore,
        out_png,
        json,
    })
}

fn parse_picture(args: &[String]) -> Result<PictureRequest, Problem> {
    let mut positional = Vec::new();
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other if other.starts_with("--json=") => return Err(usage("--json takes no value.")),
            other if other.starts_with('-') => {
                return Err(usage(format!("Unknown option `{other}` for lens picture.")));
            }
            _ => positional.push(arg.clone()),
        }
    }
    if positional.len() != 2 {
        return Err(usage("lens picture needs MACHINE and OUT.png."));
    }
    Ok(PictureRequest { machine: positional.remove(0), out_png: positional.remove(0), json })
}

fn take_flag_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
    what: &str,
) -> Result<&'a str, Problem> {
    let Some(val) = args.get(*index + 1).map(String::as_str) else {
        return Err(usage(format!("{flag} needs {what}.")));
    };
    if val.starts_with("--") {
        return Err(usage(format!("{flag} needs {what}.")));
    }
    *index += 2;
    Ok(val)
}

fn parse_rect(raw: &str) -> Result<Rect, Problem> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 4 {
        return Err(usage(format!("Invalid --ignore rectangle `{raw}` (expected X,Y,W,H).")));
    }
    let parse_u32 = |s: &str| {
        s.trim().parse::<u32>().map_err(|_| {
            usage(format!("Invalid --ignore rectangle `{raw}` (expected non-negative integers)."))
        })
    };
    let x = parse_u32(parts[0])?;
    let y = parse_u32(parts[1])?;
    let width = parse_u32(parts[2])?;
    let height = parse_u32(parts[3])?;
    if width == 0 || height == 0 {
        return Err(usage(format!("--ignore rectangle `{raw}` must have width and height > 0.")));
    }
    Ok(Rect { x, y, width, height })
}

/// Runs a `guesthouse-vm lens` subcommand and returns its exact CLI exit code.
pub(crate) fn run(
    machines: Option<&Path>,
    cmd: &LensCommand,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, Problem> {
    match cmd {
        LensCommand::Compare(req) => run_compare(req, out, err),
        LensCommand::ImageDiff(req) => run_image_diff(req, out, err),
        LensCommand::Picture(req) => {
            let Some(machines) = machines else {
                let msg = "No machines folder found (HOME is unset).";
                emit_error(req.json, "failed", msg, None, out, err);
                return Ok(1);
            };
            run_picture(machines, req, out, err)
        }
    }
}

fn run_compare(req: &CompareRequest, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, Problem> {
    let mut before = Vec::with_capacity(req.before.len());
    for path in &req.before {
        let text = match read_bounded_utf8(Path::new(path), MAX_RUN_JSON_BYTES) {
            Ok(t) => t,
            Err(msg) => {
                emit_error(req.json, "failed", &msg, None, out, err);
                return Ok(CLI_FAILED);
            }
        };
        match parse_run_json(path, &text) {
            Ok(run) => before.push(run),
            Err(e) => {
                emit_error(req.json, "failed", &e.to_string(), None, out, err);
                return Ok(CLI_FAILED);
            }
        }
    }

    let mut after = Vec::with_capacity(req.after.len());
    for path in &req.after {
        let text = match read_bounded_utf8(Path::new(path), MAX_RUN_JSON_BYTES) {
            Ok(t) => t,
            Err(msg) => {
                emit_error(req.json, "failed", &msg, None, out, err);
                return Ok(CLI_FAILED);
            }
        };
        match parse_run_json(path, &text) {
            Ok(run) => after.push(run),
            Err(e) => {
                emit_error(req.json, "failed", &e.to_string(), None, out, err);
                return Ok(CLI_FAILED);
            }
        }
    }

    let report = compare_runs(&before, &after, CompareOptions { min_change_pct: req.min_change_pct });
    if req.json {
        let val = serde_json::to_value(&report)
            .map_err(|e| Problem::Failed(format!("Could not serialize report: {e}")))?;
        writeln!(out, "{}", compact(&val))?;
        out.flush()?;
    } else {
        let text = format_compare_text(&report);
        write!(out, "{}", shown(&text, true))?;
        out.flush()?;
    }
    Ok(report.exit_code)
}

fn run_image_diff(req: &ImageDiffRequest, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, Problem> {
    let ref_bytes = match read_bounded_bytes(Path::new(&req.reference), MAX_PNG_BYTES) {
        Ok(b) => b,
        Err(msg) => {
            emit_error(req.json, "failed", &msg, None, out, err);
            return Ok(CLI_FAILED);
        }
    };
    let act_bytes = match read_bounded_bytes(Path::new(&req.actual), MAX_PNG_BYTES) {
        Ok(b) => b,
        Err(msg) => {
            emit_error(req.json, "failed", &msg, None, out, err);
            return Ok(CLI_FAILED);
        }
    };

    let opts = ImageDiffOptions {
        tolerance: req.tolerance,
        ignore: req.ignore.clone(),
        render_diff_png: req.out_png.is_some(),
    };
    let (report, diff_png) = match diff_png_bytes(&ref_bytes, &act_bytes, &opts) {
        Ok(pair) => pair,
        Err(e @ ImageDiffError::SizeMismatch { ref_width, ref_height, actual_width, actual_height }) => {
            let extra = json!({
                "ref_width": ref_width,
                "ref_height": ref_height,
                "actual_width": actual_width,
                "actual_height": actual_height,
            });
            emit_error(req.json, "size_mismatch", &e.to_string(), Some(extra), out, err);
            return Ok(CLI_FAILED);
        }
        Err(e) => {
            emit_error(req.json, "failed", &e.to_string(), None, out, err);
            return Ok(CLI_FAILED);
        }
    };

    if let (Some(out_path), Some(bytes)) = (&req.out_png, &diff_png)
        && let Err(e) = fs::write(out_path, bytes)
    {
        emit_error(req.json, "failed", &format!("Could not write {out_path}: {e}"), None, out, err);
        return Ok(CLI_FAILED);
    }

    if req.json {
        let mut val = serde_json::to_value(&report)
            .map_err(|e| Problem::Failed(format!("Could not serialize report: {e}")))?;
        if let (Some(out_path), Some(obj)) = (&req.out_png, val.as_object_mut()) {
            obj.insert("diff_out".into(), json!(out_path));
        }
        writeln!(out, "{}", compact(&val))?;
        out.flush()?;
    } else {
        let mut text = format_image_diff_text(&report);
        if let Some(out_path) = &req.out_png {
            text.push_str(&format!("Diff PNG: {out_path}\n"));
        }
        write!(out, "{}", shown(&text, true))?;
        out.flush()?;
    }
    Ok(report.exit_code)
}

fn run_picture(
    machines: &Path,
    req: &PictureRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, Problem> {
    let machine = match find_machine(machines, &req.machine) {
        Ok(m) => m,
        Err(e) => {
            emit_error(req.json, "failed", &e.to_string(), None, out, err);
            return Ok(1);
        }
    };
    let st = ops::status_state_label(machines, &machine);
    if !st.state.eq_ignore_ascii_case("running") {
        emit_error(
            req.json,
            "failed",
            &format!("{} is {}, not running.", machine.name, st.state),
            None,
            out,
            err,
        );
        return Ok(1);
    }
    let Some(service) =
        machine.frames.clone().or_else(|| machine.launch.as_ref().map(|l| l.frame_name.clone()))
    else {
        emit_error(
            req.json,
            "failed",
            &format!("{} has no rmframes display service configured.", machine.name),
            None,
            out,
            err,
        );
        return Ok(1);
    };
    let Some(helper) = find_snap_helper() else {
        emit_error(req.json, "failed", "guesthouse-frame-snap helper not found.", None, out, err);
        return Ok(1);
    };

    let run_dir = store::run_folder(machines, &machine.id);
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp_path =
        run_dir.join(format!("lens-pic-{}-{}.raw", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _cleanup = TempFileGuard(tmp_path.clone());

    let status = match crate::environment::Child::Tool
        .command(&helper)
        .arg(&service)
        .arg(&tmp_path)
        .arg(SNAP_TIMEOUT_MS)
        .status()
    {
        Ok(s) => s,
        Err(e) => {
            emit_error(
                req.json,
                "failed",
                &format!("Could not run {}: {e}", helper.display()),
                None,
                out,
                err,
            );
            return Ok(1);
        }
    };
    if !status.success() {
        emit_error(req.json, "failed", &format!("{SNAP_HELPER} exited with {status}."), None, out, err);
        return Ok(1);
    }
    let raw = match read_bounded_bytes(&tmp_path, MAX_PNG_BYTES * 2) {
        Ok(b) => b,
        Err(msg) => {
            emit_error(req.json, "failed", &msg, None, out, err);
            return Ok(1);
        }
    };
    let image = match encode_rmfs_to_png(&raw) {
        Ok(img) => img,
        Err(msg) => {
            emit_error(req.json, "failed", &msg, None, out, err);
            return Ok(1);
        }
    };
    if let Err(e) = fs::write(&req.out_png, &image.bytes) {
        emit_error(req.json, "failed", &format!("Could not write {}: {e}", req.out_png), None, out, err);
        return Ok(1);
    }

    if req.json {
        let payload = json!({
            "machine": machine.name,
            "path": req.out_png,
            "width": image.width,
            "height": image.height,
            "bytes": image.bytes.len(),
        });
        writeln!(out, "{}", compact(&payload))?;
        out.flush()?;
    } else {
        writeln!(
            out,
            "Saved {}x{} PNG to {} ({} bytes).",
            image.width,
            image.height,
            shown(&req.out_png, true),
            image.bytes.len()
        )?;
        out.flush()?;
    }
    Ok(0)
}

fn emit_error(
    is_json: bool,
    code: &str,
    message: &str,
    extra: Option<Value>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if is_json {
        let mut obj = serde_json::Map::new();
        obj.insert("error".into(), json!(code));
        obj.insert("message".into(), json!(message));
        if let Some(Value::Object(map)) = extra {
            for (k, v) in map {
                obj.insert(k, v);
            }
        }
        let _ = writeln!(out, "{}", compact(&Value::Object(obj)));
        let _ = out.flush();
    }
    let _ = writeln!(err, "{}", shown(message, true));
}

fn read_bounded_bytes(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("Could not open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    let take_limit = (limit as u64).saturating_add(1);
    file.take(take_limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if buf.len() > limit {
        return Err(format!("{}: file exceeds {limit}-byte limit", path.display()));
    }
    Ok(buf)
}

fn read_bounded_utf8(path: &Path, limit: usize) -> Result<String, String> {
    let bytes = read_bounded_bytes(path, limit)?;
    String::from_utf8(bytes).map_err(|_| format!("{}: file is not valid UTF-8", path.display()))
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn find_snap_helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).ok()?;
    let dir = exe.parent()?;
    [dir.join(SNAP_HELPER), dir.parent()?.join("Helpers").join(SNAP_HELPER)]
        .into_iter()
        .chain(
            (!crate::environment::isolated())
                .then(|| PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers").join(SNAP_HELPER)),
        )
        .find(|candidate| candidate.is_file())
}

fn encode_rmfs_to_png(raw: &[u8]) -> Result<guesthouse_mcp_core::encode::EncodedImage, String> {
    if raw.len() < 20 {
        return Err("truncated rmframes snapshot".into());
    }
    let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
    if u32_at(0) != RMFS_MAGIC {
        return Err("invalid rmframes snapshot magic".into());
    }
    let width = u32_at(4);
    let height = u32_at(8);
    let stride = u32_at(12) as usize;
    let format = match u32_at(16) {
        0 => PixelFormat::Bgra8,
        1 => PixelFormat::Rgba16F,
        other => return Err(format!("unsupported rmframes snapshot format {other}")),
    };
    let need = stride.checked_mul(height as usize).ok_or("snapshot size overflow")?;
    if raw.len() - 20 < need {
        return Err("truncated rmframes pixel body".into());
    }
    encode_screenshot(
        FrameView { pixels: &raw[20..20 + need], width, height, stride, format },
        EncodeOptions { format: "png", quality: 100, max_width: None },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::run_cli_with_io;

    fn s(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn make_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        encode_screenshot(
            FrameView {
                pixels: rgba,
                width: w,
                height: h,
                stride: w as usize * 4,
                format: PixelFormat::Rgba8,
            },
            EncodeOptions { format: "png", quality: 100, max_width: None },
        )
        .unwrap()
        .bytes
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
                json: true,
            })
        );
        assert!(parse(&s(&["image-diff", "only_one.png"])).is_err());
        assert!(parse(&s(&["image-diff", "a.png", "b.png", "--ignore", "1,2,0,4"])).is_err());

        assert_eq!(
            parse(&s(&["picture", "win11", "shot.png", "--json"])).unwrap(),
            LensCommand::Picture(PictureRequest {
                machine: "win11".into(),
                out_png: "shot.png".into(),
                json: true
            })
        );
        assert!(parse(&s(&["picture", "win11"])).is_err());
        assert!(parse(&s(&["bogus"])).is_err());
    }

    #[test]
    fn cli_end_to_end_exit_codes_for_compare_image_diff_and_rmfs_encode() {
        let dir = tempfile::tempdir().unwrap();
        let make_run = |p: &Path, p50: f64| {
            let obj = json!({
                "exit_code": 0,
                "error": null,
                "duration_ms": (p50 * 1000.0) as u64,
                "stdout": "",
                "stderr": "",
                "truncated": false,
                "killed_children": false,
                "lens_digest": {
                    "signal": "quiet",
                    "run_id": "r1",
                    "own_frame": "bench.exe+0x1",
                    "frames": {"count": 1000, "p50_ms": p50, "p95_ms": p50 * 1.05, "max_ms": p50 * 1.3, "spikes": 0}
                },
                "lens_events": []
            });
            fs::write(p, obj.to_string()).unwrap();
        };

        let mut b_paths = Vec::new();
        let mut a_paths = Vec::new();
        for i in 0..5 {
            let bp = dir.path().join(format!("b{i}.json"));
            let ap = dir.path().join(format!("a{i}.json"));
            make_run(&bp, 10.0 + i as f64 * 0.02);
            make_run(&ap, 12.0 + i as f64 * 0.02);
            b_paths.push(bp.display().to_string());
            a_paths.push(ap.display().to_string());
        }

        // Slower -> exit 1 + valid JSON.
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
                &[
                    "lens".into(),
                    "image-diff".into(),
                    p_ref.display().to_string(),
                    p_same.display().to_string()
                ],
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

        // lens picture with unknown machine fails cleanly with exit 1.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli_with_io(
                dir.path(),
                &[
                    "lens".into(),
                    "picture".into(),
                    "no-such-vm".into(),
                    p_diff.display().to_string(),
                    "--json".into()
                ],
                &mut out,
                &mut err,
                false,
            ),
            1
        );
    }
}
