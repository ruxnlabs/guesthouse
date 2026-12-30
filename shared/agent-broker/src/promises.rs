//! Feature promise enforcement for incoming client `OPEN` frames.

use guesthouse_agent_proto::{
    ExecError, ExecResult, FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN,
    FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE, Frame, Hello, LensMode, LensOpen, OpenRequest,
};

/// Whether this session's guest promised what the OPEN needs of it, or what the client is to hear.
/// A guest that doesn't know `unprivileged` would run the command with whatever rights there are,
/// one that doesn't know `desktop` without the desktop, one that doesn't know `stdin` would
/// silently drop standard input, one that doesn't know `cp_dir` would treat a folder stream as a
/// single file, and one that doesn't know `lens_capture` would silently ignore `lens: {mode:"on"}`.
pub(crate) fn check_promises(agreed: &Hello, open: &Frame) -> Result<(), ExecResult> {
    let promises = |name| agreed.features.iter().any(|feature| feature == name);
    match open.decode_json::<OpenRequest>() {
        Ok(OpenRequest::Exec { unprivileged, desktop, stdin, lens, .. }) => {
            if unprivileged && !promises(FEATURE_EXEC_UNPRIVILEGED) {
                return Err(ExecResult::permission_denied());
            }
            if desktop && !promises(FEATURE_EXEC_DESKTOP) {
                return Err(ExecResult::knows_no_desktop());
            }
            if stdin && !promises(FEATURE_EXEC_STDIN) {
                return Err(ExecResult::knows_no_stdin());
            }
            if matches!(lens, Some(LensOpen { mode: LensMode::On, .. })) && !promises(FEATURE_LENS_CAPTURE) {
                return Err(ExecResult::knows_no_lens());
            }
        }
        Ok(OpenRequest::CpIn { recursive: true, .. } | OpenRequest::CpOut { recursive: true, .. }) => {
            if !promises(FEATURE_CP_DIR) {
                return Err(ExecResult::knows_no_cp_dir());
            }
        }
        Ok(OpenRequest::CpIn { .. } | OpenRequest::CpOut { .. }) => {}
        Err(_) => {
            // Reject malformed `exec`, `cp_in`, or `cp_out` OPENs right here so a bad field
            // (such as non-boolean `stdin` or `recursive`, or malformed `lens`) can never skip
            // promise checks and reach an older guest that ignores it.
            let is_checked_op = serde_json::from_slice::<serde_json::Value>(&open.payload)
                .ok()
                .and_then(|val| val.get("op")?.as_str().map(|op| matches!(op, "exec" | "cp_in" | "cp_out")))
                .unwrap_or(false);
            if is_checked_op {
                return Err(ExecResult::failed(ExecError::StartFailed, 0));
            }
        }
    }
    Ok(())
}
