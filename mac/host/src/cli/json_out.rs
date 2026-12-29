// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Output routing for `guesthouse-vm`: plain text on stdout by default, and single-line compact
//! sorted JSON on stdout (with progress/notes/warnings on stderr) when `--json` is active.

use crate::cli::Problem;
use guesthouse_basics::json_text::compact;
use serde_json::{Map, Value, json};
use std::io::Write;

/// Output sink for a `guesthouse-vm` invocation.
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

    pub(super) fn is_json(&self) -> bool {
        self.json
    }

    /// Primary text writer (stdout).
    pub(super) fn stdout(&mut self) -> &mut dyn Write {
        self.raw_out
    }

    /// Human progress/notes/warning writer: stdout in text mode, stderr in `--json` mode.
    pub(super) fn progress(&mut self) -> &mut dyn Write {
        if self.json
            && let Some(ref mut err) = self.err
        {
            *err
        } else {
            self.raw_out
        }
    }

    /// Writes a single line of compact UTF-8 JSON with deterministically sorted object keys.
    pub(super) fn write_json(&mut self, value: &Value) -> Result<(), Problem> {
        let line = compact(value);
        writeln!(self.raw_out, "{line}")?;
        self.raw_out.flush()?;
        self.wrote_json = true;
        Ok(())
    }

    /// Emits `{"error":"confirmation_required","message":..., ...}` on stdout in JSON mode and
    /// returns `Err(Problem::Failed(message))` (exit code 1).
    pub(super) fn confirm<T>(
        &mut self,
        mut fields: Map<String, Value>,
        message: String,
    ) -> Result<T, Problem> {
        if self.json {
            fields.insert("error".to_owned(), json!("confirmation_required"));
            fields.insert("message".to_owned(), json!(&message));
            self.write_json(&Value::Object(fields))?;
        }
        Err(Problem::Failed(message))
    }

    /// Emits `{"error":"failed","message":...}` on stdout when a `--json` command failed before
    /// emitting any JSON payload, and returns a sanitized message for stderr.
    pub(super) fn emit_failure_if_needed(&mut self, message: &str) {
        if self.json && !self.wrote_json {
            let _ = self.write_json(&json!({ "error": "failed", "message": message }));
        }
    }
}

/// Maps an empty string to `None` so optional JSON fields serialize as `null`.
pub(super) fn non_empty(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}
