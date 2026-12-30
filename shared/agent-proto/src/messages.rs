use crate::lens::{LensOpen, LensResult, lens_if_any, lens_is_omitted};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A guest that names this in its HELLO keeps to an exec's `unprivileged`. One that doesn't would leave the field
/// unread and run the command all the same, so the field is of no use without this.
pub const FEATURE_EXEC_UNPRIVILEGED: &str = "exec_unprivileged";
/// The same for an exec's `desktop`.
pub const FEATURE_EXEC_DESKTOP: &str = "exec_desktop";
/// The same for an exec's `stdin`.
pub const FEATURE_EXEC_STDIN: &str = "exec_stdin";
/// The same for recursive directory copy (`cp_in` / `cp_out` with `recursive: true`).
pub const FEATURE_CP_DIR: &str = "cp_dir";
/// A guest that names this in its HELLO supports Lens capture (`lens` field in `exec` OPEN and
/// `clock_sync` / `lens_digest` / `lens_events` in `RESULT`).
pub const FEATURE_LENS_CAPTURE: &str = "lens_capture";

/// The start of a session, from the host's broker, and the guest's answer. How both come to one is in
/// `guesthouse-guest-exec`'s `start`.
///
/// A client of the broker may send one too, before its OPEN. The answer has the features of the very session that
/// the OPEN goes to, as a client's connection ends with that session. A broker from before this closes the
/// connection without a word.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    #[serde(default)]
    pub features: Vec<String>,
    pub max_streams: u32,
    pub initial_window: u32,
    /// The number that the broker gives the session, and the guest back in its answer. An older guest leaves it
    /// out, and so does the broker to its own clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OpenRequest {
    Exec {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default)]
        admin: bool,
        /// Not to be started at all if it would have admin rights. See [`FEATURE_EXEC_UNPRIVILEGED`].
        #[serde(default, skip_serializing_if = "is_false")]
        unprivileged: bool,
        /// With the environment of the desktop session that the guest's user is signed in to, or not at all. See
        /// [`FEATURE_EXEC_DESKTOP`].
        #[serde(default, skip_serializing_if = "is_false")]
        desktop: bool,
        /// Standard input is streamed in DATA frames (with 0-byte DATA for EOF) instead of immediate EOF. See
        /// [`FEATURE_EXEC_STDIN`].
        #[serde(default, skip_serializing_if = "is_false")]
        stdin: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// Optional Lens capture configuration. Omitted when absent or `mode: "off"`. See
        /// [`FEATURE_LENS_CAPTURE`].
        #[serde(default, skip_serializing_if = "lens_is_omitted")]
        lens: Option<LensOpen>,
    },
    CpIn {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        /// Stream an uncompressed PAX tar archive of a directory. See [`FEATURE_CP_DIR`].
        #[serde(default, skip_serializing_if = "is_false")]
        recursive: bool,
    },
    CpOut {
        path: String,
        /// Stream an uncompressed PAX tar archive of a directory. See [`FEATURE_CP_DIR`].
        #[serde(default, skip_serializing_if = "is_false")]
        recursive: bool,
    },
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecError {
    Timeout,
    VmNotRunning,
    AgentUnreachable,
    StartFailed,
    NoDesktopSession,
}

/// What a `start_failed` really was, where the five errors have no name for it. A host that doesn't know this
/// field still reads the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    /// As many streams as there may be are open.
    Busy,
    Cancelled,
    /// It may have been started, and nobody knows how it ended.
    ConnectionLost,
    /// Nothing was started, as it was asked for without admin rights and that can't be had.
    PermissionDenied,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: Option<i64>,
    pub error: Option<ExecError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<FailureReason>,
    pub duration_ms: u64,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
    /// More about the error, for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// On the heap, as few results have it, and a result is also what many a function here fails with.
    #[serde(default, flatten, skip_serializing_if = "Option::is_none", deserialize_with = "lens_if_any")]
    pub lens: Option<Box<LensResult>>,
}

impl ExecResult {
    pub fn failed(error: ExecError, duration_ms: u64) -> Self {
        Self { error: Some(error), duration_ms, ..Self::default() }
    }

    /// The connection to the guest ended after the request went out. This is never `agent_unreachable`, which
    /// says that nothing was started, so that trying again is safe.
    pub fn connection_lost() -> Self {
        Self { reason: Some(FailureReason::ConnectionLost), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as there was no place for it.
    pub fn busy() -> Self {
        Self { reason: Some(FailureReason::Busy), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as the guest doesn't promise to keep admin rights from it.
    pub fn permission_denied() -> Self {
        Self { reason: Some(FailureReason::PermissionDenied), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as the guest doesn't know how to run it in the desktop session.
    pub fn knows_no_desktop() -> Self {
        let why = "This guest can't run a command in its desktop session yet, so update Guesthouse Tools in the guest.";
        Self { message: Some(why.into()), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as the guest doesn't know how to stream standard input to a command.
    pub fn knows_no_stdin() -> Self {
        let why = "This guest can't take standard input for a command yet, so update Guesthouse Tools in the guest.";
        Self { message: Some(why.into()), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as the guest doesn't support recursive folder copy yet.
    pub fn knows_no_cp_dir() -> Self {
        let why = "This guest doesn't support folder copy yet, so update Guesthouse Tools in the guest.";
        Self { message: Some(why.into()), ..Self::failed(ExecError::StartFailed, 0) }
    }

    /// Nothing was started, as the guest doesn't support Lens capture yet.
    pub fn knows_no_lens() -> Self {
        let why = "This guest doesn't support Lens capture yet, so update Guesthouse Tools in the guest.";
        Self { message: Some(why.into()), ..Self::failed(ExecError::StartFailed, 0) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpResult {
    pub bytes: u64,
    pub error: Option<String>,
}

/// Maps an `ExecResult` to the CLI exit code:
/// - `0..=122`: passed through directly from the guest command
/// - `123`: guest exit code did not fit in `0..=122` (full code stays in JSON)
/// - `124`: timeout
/// - `125`: VM not running, agent unreachable, or failed to start
pub fn cli_exit_code(result: &ExecResult) -> u8 {
    match result.error {
        Some(ExecError::Timeout) => 124,
        Some(
            ExecError::VmNotRunning
            | ExecError::AgentUnreachable
            | ExecError::StartFailed
            | ExecError::NoDesktopSession,
        ) => 125,
        None => match result.exit_code {
            Some(code) if (0..=122).contains(&code) => code as u8,
            _ => 123,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_result(code: Option<i64>) -> ExecResult {
        ExecResult { exit_code: code, duration_ms: 10, ..ExecResult::default() }
    }

    #[test]
    fn cli_exit_code_maps_windows_and_reserved_codes() {
        assert_eq!(cli_exit_code(&ok_result(Some(0))), 0);
        assert_eq!(cli_exit_code(&ok_result(Some(42))), 42);
        assert_eq!(cli_exit_code(&ok_result(Some(122))), 122);
        assert_eq!(cli_exit_code(&ok_result(Some(123))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(124))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(125))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(256))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(0xC000_0005))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(-1))), 123);
        assert_eq!(cli_exit_code(&ok_result(None)), 123);

        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::Timeout, 5)), 124);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::VmNotRunning, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::AgentUnreachable, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::StartFailed, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::NoDesktopSession, 0)), 125);
    }

    #[test]
    fn exec_result_json_has_no_timed_out_field() {
        let res = ExecResult::failed(ExecError::Timeout, 1234);
        let val = serde_json::to_value(&res).unwrap();
        assert_eq!(val["exit_code"], serde_json::Value::Null);
        assert_eq!(val["error"], "timeout");
        assert!(val.get("timed_out").is_none());
    }

    #[test]
    fn lens_fields_of_a_newer_guest_never_cost_the_rest_of_the_result() {
        let digest = r#"{"signal":"crash","run_id":"r1"}"#;
        let clock = r#"{"guest_start_ns":1,"guest_end_ns":2,"qpc_freq":3,"qpc_start":4,"qpc_end":5}"#;
        let read = |clock: &str, digest: &str, events: &str, dropped: &str| {
            let raw = format!(
                r#"{{"exit_code":7,"error":null,"duration_ms":9,"stdout":"hi","clock_sync":{clock},
                    "lens_digest":{digest},"lens_events":{events},"lens_events_dropped":{dropped}}}"#
            );
            let result: ExecResult = serde_json::from_str(&raw).unwrap();
            assert_eq!((result.exit_code, result.stdout.as_str()), (Some(7), "hi"));
            result
        };
        let known = read(clock, digest, r#"[{"id":"g1-1"}]"#, "3");
        let known = known.lens.unwrap();
        assert_eq!(known.clock_sync.as_ref().unwrap().qpc_end, 5);
        assert_eq!(known.lens_digest.as_ref().unwrap().run_id, "r1");
        assert_eq!((known.lens_events.len(), known.lens_events_dropped), (1, Some(3)));

        let other_digest = read(clock, r#"{"signal":5,"run_id":"r1"}"#, "[]", "null").lens.unwrap();
        assert_eq!(other_digest.lens_digest, None);
        assert!(other_digest.clock_sync.is_some());
        let other_clock = read(r#"{"guest_start_ns":1}"#, digest, "{}", "-1").lens.unwrap();
        assert_eq!(other_clock.clock_sync, None);
        assert!(other_clock.lens_digest.is_some() && other_clock.lens_events.is_empty());
        assert_eq!(other_clock.lens_events_dropped, None);
        assert_eq!(read("null", "null", "[]", "null").lens, None);
    }

    #[test]
    fn lens_fields_stand_beside_the_others_in_a_result() {
        let plain = ok_result(Some(0));
        let raw = serde_json::to_string(&plain).unwrap();
        assert!(!raw.contains("lens") && !raw.contains("clock_sync"), "{raw}");
        assert_eq!(serde_json::from_str::<ExecResult>(&raw).unwrap(), plain);

        let lens = LensResult {
            lens_events: vec![serde_json::json!({"id": "g1-1", "ts_ns": u64::MAX})],
            lens_events_dropped: Some(2),
            ..LensResult::default()
        };
        let with_lens = ExecResult { lens: Some(Box::new(lens)), ..plain };
        let value = serde_json::to_value(&with_lens).unwrap();
        assert_eq!((&value["exit_code"], &value["lens_events_dropped"]), (&0.into(), &2.into()));
        assert_eq!(value["lens_events"][0]["ts_ns"], u64::MAX);
        assert!(value.get("lens").is_none() && value.get("lens_digest").is_none());
        let raw = serde_json::to_string(&with_lens).unwrap();
        assert_eq!(serde_json::from_str::<ExecResult>(&raw).unwrap(), with_lens);
    }

    #[test]
    fn a_lost_connection_is_one_of_the_five_errors_with_a_reason_beside_it() {
        let lost = serde_json::to_value(ExecResult::connection_lost()).unwrap();
        assert_eq!(lost["error"], "start_failed");
        assert_eq!(lost["reason"], "connection_lost");
        assert_eq!(cli_exit_code(&ExecResult::connection_lost()), 125);
        let other = serde_json::to_value(ExecResult::failed(ExecError::StartFailed, 0)).unwrap();
        assert!(other.get("reason").is_none());
    }

    #[test]
    fn open_request_round_trips() {
        let req = OpenRequest::Exec {
            argv: vec!["cmd".into(), "/c".into(), "echo hi".into()],
            cwd: Some("C:\\work".into()),
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
            admin: true,
            unprivileged: false,
            desktop: false,
            stdin: false,
            timeout_ms: Some(10_000),
            lens: None,
        };
        let raw = serde_json::to_vec(&req).unwrap();
        let decoded: OpenRequest = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, req);

        let cp = OpenRequest::CpIn {
            path: "C:\\work\\a.bin".into(),
            mode: Some(0o644),
            size: Some(4096),
            recursive: false,
        };
        let decoded_cp: OpenRequest = serde_json::from_slice(&serde_json::to_vec(&cp).unwrap()).unwrap();
        assert_eq!(decoded_cp, cp);

        let cp_dir_in =
            OpenRequest::CpIn { path: "C:\\work\\dir".into(), mode: None, size: None, recursive: true };
        let raw_dir = serde_json::to_string(&cp_dir_in).unwrap();
        assert_eq!(raw_dir, r#"{"op":"cp_in","path":"C:\\work\\dir","recursive":true}"#);
        assert_eq!(serde_json::from_str::<OpenRequest>(&raw_dir).unwrap(), cp_dir_in);

        let cp_dir_out = OpenRequest::CpOut { path: "/tmp/dir".into(), recursive: true };
        let raw_out = serde_json::to_string(&cp_dir_out).unwrap();
        assert_eq!(raw_out, r#"{"op":"cp_out","path":"/tmp/dir","recursive":true}"#);
        assert_eq!(serde_json::from_str::<OpenRequest>(&raw_out).unwrap(), cp_dir_out);
    }

    #[test]
    fn a_promise_is_only_asked_for_where_it_is_needed() {
        let exec = |unprivileged, desktop, stdin| OpenRequest::Exec {
            argv: vec!["id".into()],
            cwd: None,
            env: BTreeMap::new(),
            admin: false,
            unprivileged,
            desktop,
            stdin,
            timeout_ms: None,
            lens: None,
        };
        let plain = r#"{"op":"exec","argv":["id"],"admin":false}"#;
        assert_eq!(serde_json::to_string(&exec(false, false, false)).unwrap(), plain);
        assert_eq!(serde_json::from_str::<OpenRequest>(plain).unwrap(), exec(false, false, false));
        let asked = r#"{"op":"exec","argv":["id"],"admin":false,"unprivileged":true}"#;
        assert_eq!(serde_json::to_string(&exec(true, false, false)).unwrap(), asked);
        assert_eq!(serde_json::from_str::<OpenRequest>(asked).unwrap(), exec(true, false, false));
        let on_desktop = r#"{"op":"exec","argv":["id"],"admin":false,"desktop":true}"#;
        assert_eq!(serde_json::to_string(&exec(false, true, false)).unwrap(), on_desktop);
        assert_eq!(serde_json::from_str::<OpenRequest>(on_desktop).unwrap(), exec(false, true, false));
        let with_stdin = r#"{"op":"exec","argv":["id"],"admin":false,"stdin":true}"#;
        assert_eq!(serde_json::to_string(&exec(false, false, true)).unwrap(), with_stdin);
        assert_eq!(serde_json::from_str::<OpenRequest>(with_stdin).unwrap(), exec(false, false, true));
        let refused = serde_json::to_value(ExecResult::knows_no_desktop()).unwrap();
        assert_eq!(refused["error"], "start_failed");
        assert!(refused["message"].as_str().unwrap().contains("update"));
        let refused_stdin = serde_json::to_value(ExecResult::knows_no_stdin()).unwrap();
        assert_eq!(refused_stdin["error"], "start_failed");
        assert!(refused_stdin["message"].as_str().unwrap().contains("update"));
        let denied = serde_json::to_value(ExecResult::permission_denied()).unwrap();
        assert!(denied.get("message").is_none());
        assert_eq!(
            (&denied["error"], &denied["reason"]),
            (&"start_failed".into(), &"permission_denied".into())
        );
    }
}
