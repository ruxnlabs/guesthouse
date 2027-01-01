// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Portable comparison of Guesthouse Lens runs and rendered PNG frames.
//!
//! This crate is pure: it performs no clock reads, no filesystem or network I/O, and spawns no
//! processes. Callers load JSON text or PNG bytes and pass them in.

pub mod compare;
pub mod facts;
pub mod format;
mod image_diag;
pub mod image_diff;
pub mod run;
pub mod stats;

pub use compare::{
    ComparabilityWarning, CompareOptions, CompareReport, CompareVerdict, MetricComparison, MetricId,
    MetricVerdict, SideSummary, WarningKind, compare_runs,
};
pub use facts::{FactChanges, HotspotGrowth, SideFacts};
pub use format::format_compare_text;
pub use image_diff::{
    AlphaDiffStats, COLOR_SPACE_NAME, DiffRegion, ImageDiffError, ImageDiffOptions, ImageDiffReason,
    ImageDiffReport, ImageVerdict, Rect, diff_png_bytes, format_image_diff_text,
};
pub use run::{LensDepth, ParseRunError, RunInput, RunRecord, parse_run_json};
