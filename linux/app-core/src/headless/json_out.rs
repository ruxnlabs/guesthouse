//! Output routing for `guesthouse-vm`: sanitized plain text in normal mode, and raw compact JSON on
//! stdout (with progress, notes, and warnings routed to sanitized stderr) when `--json` is active.

use super::plain::Plain;
use crate::failure::{Failure, Result};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::Path;

/// Output sink for a `guesthouse-vm` invocation.
///
/// In text mode, both primary output and progress lines go to stdout through [`Plain`].
/// In JSON mode, `write_json` and `write_raw_json_line` write directly to the raw stdout writer
/// (bypassing [`Plain`] so Unicode characters inside JSON string values are never mangled to `<xx>`),
/// while `progress` writes sanitized human lines to stderr.
pub(super) struct Output<'a> {
    json: bool,
    raw_out: &'a mut dyn Write,
    err: Option<&'a mut dyn Write>,
    wrote_json: bool,
}

impl<'a> Output<'a> {
    pub(super) fn new(json: bool, raw_out: &'a mut dyn Write, err: &'a mut dyn Write) -> Self {
        Self { json, raw_out, err: Some(err), wrote_json: false }
    }

    /// A text-only sink for callers that never use `--json`.
    pub(super) fn text(raw_out: &'a mut dyn Write) -> Self {
        Self { json: false, raw_out, err: None, wrote_json: false }
    }

    pub(super) fn is_json(&self) -> bool {
        self.json
    }

    /// Sanitized plain-text writer for stdout (used in non-JSON mode).
    pub(super) fn plain(&mut self) -> Plain<'_> {
        Plain(self.raw_out)
    }

    /// Sanitized writer for human progress lines, notes, and warnings: stdout in text mode,
    /// stderr in `--json` mode.
    pub(super) fn progress(&mut self) -> Plain<'_> {
        if self.json
            && let Some(ref mut err) = self.err
        {
            Plain(*err)
        } else {
            Plain(self.raw_out)
        }
    }

    /// Writes a compact JSON value (with deterministically sorted keys) directly to raw stdout.
    pub(super) fn write_json(&mut self, value: &Value) -> Result<()> {
        let line = guesthouse_basics::json_text::compact(value);
        writeln!(self.raw_out, "{line}")?;
        self.wrote_json = true;
        Ok(())
    }

    /// Writes an already-serialized JSON line directly to raw stdout (bypassing [`Plain`]).
    pub(super) fn write_raw_json_line(&mut self, line: &str) -> Result<()> {
        writeln!(self.raw_out, "{line}")?;
        self.wrote_json = true;
        Ok(())
    }

    /// Emits a structured `confirmation_required` JSON object on stdout (in JSON mode) and returns
    /// `Err(Failure(message))` so the CLI exits with status 1.
    pub(super) fn confirm<T>(&mut self, mut fields: Map<String, Value>, message: String) -> Result<T> {
        if self.json {
            fields.insert("error".to_owned(), json!("confirmation_required"));
            fields.insert("message".to_owned(), json!(&message));
            self.write_json(&Value::Object(fields))?;
        }
        Err(Failure(message))
    }

    /// Emits a structured `failed` JSON object with additional fields on stdout (in JSON mode) and
    /// returns `Err(Failure(message))`.
    pub(super) fn fail_with<T>(&mut self, mut fields: Map<String, Value>, message: String) -> Result<T> {
        if self.json {
            fields.insert("error".to_owned(), json!("failed"));
            fields.insert("message".to_owned(), json!(&message));
            self.write_json(&Value::Object(fields))?;
        }
        Err(Failure(message))
    }

    /// Emits `{"error":"failed","message":...}` on stdout when a `--json` command failed before
    /// writing any JSON payload.
    pub(super) fn emit_failure_if_needed(&mut self, failure: &Failure) {
        if self.json && !self.wrote_json {
            let _ = self.write_json(&json!({"error": "failed", "message": failure.0}));
        }
    }

    /// The same for a lease that no machine in the folder `machines` has under its id any more. A program that
    /// finds other machines there than those it has leases on has learnt nothing of them.
    pub(super) fn emit_lease_ended(&mut self, machines: &Path, failure: &Failure) {
        if self.json && !self.wrote_json {
            let machines = machines.display().to_string();
            let error = json!({"error": "lease_ended", "machines": machines, "message": failure.0});
            let _ = self.write_json(&error);
        }
    }
}

/// Converts an empty string to `None` so JSON fields serialize as `null` instead of `""`.
pub(super) fn non_empty(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}
