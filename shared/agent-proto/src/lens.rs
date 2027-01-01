use serde::de::{DeserializeOwned, Error as DeError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Strictly positive, finite duration in milliseconds. Implements [`Eq`] via canonical IEEE 754 bits
/// so wire request structs retain `Eq`.
#[derive(Debug, Clone, Copy)]
pub struct FiniteMs(f64);

impl FiniteMs {
    /// Returns `Some(FiniteMs)` iff `ms` is finite and strictly greater than `0.0`.
    pub fn new(ms: f64) -> Option<Self> {
        (ms.is_finite() && ms > 0.0).then_some(Self(ms))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for FiniteMs {
    fn eq(&self, other: &Self) -> bool {
        canonical_f64_bits(self.0) == canonical_f64_bits(other.0)
    }
}

impl Eq for FiniteMs {}

impl Serialize for FiniteMs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for FiniteMs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| D::Error::custom("must be a finite positive number of milliseconds"))
    }
}

fn canonical_f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0f64.to_bits()
    } else if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    }
}

fn opt_canonical_f64_bits(value: Option<f64>) -> Option<u64> {
    value.map(canonical_f64_bits)
}

fn deserialize_opt_finite_f64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    let value = Option::<f64>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(v) if v.is_finite() => Ok(Some(if v == 0.0 { 0.0 } else { v })),
        Some(_) => Err(D::Error::custom("must be a finite number")),
    }
}

/// Reads what a RESULT says for diagnosis only. What this build can't read, as from a newer guest, counts as not
/// there, so the exit code and the output beside it still arrive.
fn deserialize_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(serde_json::from_value(serde_json::Value::deserialize(deserializer)?).unwrap_or_default())
}

/// Requested Lens capture mode for an `exec` stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensMode {
    #[default]
    Auto,
    On,
    Off,
}

/// Additive `OPEN` (`op: "exec"`) parameters enabling guest-side Lens capture.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensOpen {
    #[serde(default)]
    pub mode: LensMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pdb_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_frame_ms: Option<FiniteMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_vram: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hang_lead_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_t0_ns: Option<u64>,
}

impl LensOpen {
    pub const DEFAULT_SLOW_FRAME_MS: f64 = 33.3;
    pub const DEFAULT_TRACK_VRAM: bool = true;
    pub const DEFAULT_HANG_LEAD_MS: u64 = 1500;

    pub fn effective_slow_frame_ms(&self) -> f64 {
        self.slow_frame_ms.map_or(Self::DEFAULT_SLOW_FRAME_MS, FiniteMs::get)
    }

    pub fn effective_track_vram(&self) -> bool {
        self.track_vram.unwrap_or(Self::DEFAULT_TRACK_VRAM)
    }

    pub fn effective_hang_lead_ms(&self) -> u64 {
        self.hang_lead_ms.unwrap_or(Self::DEFAULT_HANG_LEAD_MS)
    }
}

impl fmt::Debug for LensOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LensOpen")
            .field("mode", &self.mode)
            .field("pdb_paths", &format_args!("<{} redacted>", self.pdb_paths.len()))
            .field("slow_frame_ms", &self.slow_frame_ms)
            .field("track_vram", &self.track_vram)
            .field("hang_lead_ms", &self.hang_lead_ms)
            .field("host_t0_ns", &self.host_t0_ns)
            .finish()
    }
}

/// Returns `true` when `lens` should be omitted on the wire for V1 byte-compatibility.
pub fn lens_is_omitted(lens: &Option<LensOpen>) -> bool {
    matches!(lens, None | Some(LensOpen { mode: LensMode::Off, .. }))
}

/// Bracketed guest wall-clock and QPC readings for aligning guest ETW timestamps with host L0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockSync {
    pub guest_start_ns: u64,
    pub guest_end_ns: u64,
    pub qpc_freq: u64,
    pub qpc_start: u64,
    pub qpc_end: u64,
}

/// Primary diagnostic classification for a Lens capture run.
/// Precedence: `crash > gpu_stall > vram_cap > hang > frame_stall > unknown > quiet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensSignal {
    Crash,
    GpuStall,
    VramCap,
    Hang,
    FrameStall,
    Quiet,
    /// Nothing was seen, but not all was looked at. A signal that only a newer guest knows reads as this too.
    #[serde(other)]
    Unknown,
}

impl LensSignal {
    /// Higher value indicates higher diagnostic precedence.
    pub const fn precedence(self) -> u8 {
        match self {
            Self::Crash => 7,
            Self::GpuStall => 6,
            Self::VramCap => 5,
            Self::Hang => 4,
            Self::FrameStall => 3,
            Self::Unknown => 2,
            Self::Quiet => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DigestFrames {
    pub count: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub p50_ms: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub p95_ms: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub max_ms: Option<f64>,
    #[serde(default)]
    pub spikes: u64,
}

impl PartialEq for DigestFrames {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count
            && opt_canonical_f64_bits(self.p50_ms) == opt_canonical_f64_bits(other.p50_ms)
            && opt_canonical_f64_bits(self.p95_ms) == opt_canonical_f64_bits(other.p95_ms)
            && opt_canonical_f64_bits(self.max_ms) == opt_canonical_f64_bits(other.max_ms)
            && self.spikes == other.spikes
    }
}

impl Eq for DigestFrames {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DigestHotspot {
    pub frame: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub on_ms: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub off_ms: Option<f64>,
}

impl PartialEq for DigestHotspot {
    fn eq(&self, other: &Self) -> bool {
        self.frame == other.frame
            && opt_canonical_f64_bits(self.on_ms) == opt_canonical_f64_bits(other.on_ms)
            && opt_canonical_f64_bits(self.off_ms) == opt_canonical_f64_bits(other.off_ms)
    }
}

impl Eq for DigestHotspot {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestVram {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestAlloc {
    pub frame: String,
    pub mb: u64,
    pub count: u64,
}

/// Compact diagnostic summary attached to an `exec` `RESULT` (`<= 600` UTF-8 bytes compact JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensDigest {
    pub signal: LensSignal,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_frame: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<DigestFrames>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hotspots: Vec<DigestHotspot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram: Option<DigestVram>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alloc_hotspots: Vec<DigestAlloc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// What Lens capture adds to an `exec` `RESULT`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensResult {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_or_default")]
    pub clock_sync: Option<ClockSync>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_or_default")]
    pub lens_digest: Option<LensDigest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "deserialize_or_default")]
    pub lens_events: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_or_default")]
    pub lens_events_dropped: Option<u32>,
}

/// The lens fields among those of a RESULT, or `None` if it has none of them.
pub(crate) fn lens_if_any<'de, D>(deserializer: D) -> Result<Option<Box<LensResult>>, D::Error>
where
    D: Deserializer<'de>,
{
    let lens = LensResult::deserialize(deserializer)?;
    Ok((lens != LensResult::default()).then(|| Box::new(lens)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_with_a_field_of_a_newer_guest_is_read_without_it() {
        let raw = r#"{"signal":"crash","run_id":"r1","added_later":["x"]}"#;
        let digest: LensDigest = serde_json::from_str(raw).unwrap();
        assert_eq!((digest.signal, digest.run_id.as_str()), (LensSignal::Crash, "r1"));
        assert!(!serde_json::to_string(&digest).unwrap().contains("added_later"));

        for raw in [r#"{"signal":"unknown","run_id":"r1"}"#, r#"{"signal":"gpu_reset","run_id":"r1"}"#] {
            let digest: LensDigest = serde_json::from_str(raw).unwrap();
            assert_eq!(digest.signal, LensSignal::Unknown);
            assert!(serde_json::to_string(&digest).unwrap().contains(r#""signal":"unknown""#));
        }
    }

    #[test]
    fn lens_digest_deserializes_partial_specs_payloads_and_u64_counters() {
        let big = u64::from(u32::MAX) + 42;
        let raw = format!(
            r#"{{
                "signal": "frame_stall",
                "run_id": "r-partial",
                "frames": {{"count": {big}, "max_ms": 48.5, "spikes": {big}}},
                "hotspots": [{{"frame": "game.exe!Tick", "on_ms": 31.2}}],
                "vram": {{"live_mb": 512}},
                "alloc_hotspots": [{{"frame": "game.exe!Alloc", "mb": 128, "count": {big}}}]
            }}"#
        );
        let parsed: LensDigest = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed.frames,
            Some(DigestFrames { count: big, p50_ms: None, p95_ms: None, max_ms: Some(48.5), spikes: big })
        );
        assert_eq!(
            parsed.hotspots,
            vec![DigestHotspot { frame: "game.exe!Tick".into(), on_ms: Some(31.2), off_ms: None }]
        );
        assert_eq!(parsed.vram, Some(DigestVram { live_mb: Some(512), peak_mb: None, cap_mb: None }));
        assert_eq!(
            parsed.alloc_hotspots,
            vec![DigestAlloc { frame: "game.exe!Alloc".into(), mb: 128, count: big }]
        );
        let encoded = serde_json::to_string(&parsed).unwrap();
        assert!(!encoded.contains("p50_ms"), "{encoded}");
        assert!(!encoded.contains("p95_ms"), "{encoded}");
        assert!(!encoded.contains("off_ms"), "{encoded}");
        assert!(!encoded.contains("peak_mb"), "{encoded}");
        assert_eq!(serde_json::from_str::<LensDigest>(&encoded).unwrap(), parsed);
    }
}
