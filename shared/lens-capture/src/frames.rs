//! Own-code frame classification shared by VRAM attribution, frame spike correlation,
//! crash dumps, and hang snapshots.

use std::sync::Arc;

/// The name of one frame. A run has many events with few names, so they share them.
pub type FrameName = Arc<str>;

/// Stands for a frame that nothing is known of.
pub const UNKNOWN_FRAME: &str = "<unknown>";

/// Exact lowercase module stems (without `.dll` / `.sys` / `.exe`) classified as OS, CRT, or
/// graphics runtime frames rather than user application code.
const SYSTEM_MODULE_EXACT: &[&str] = &[
    "ntdll",
    "kernel32",
    "kernelbase",
    "ntoskrnl",
    "dxgkrnl",
    "dxgmms2",
    "d3d11",
    "d3d12",
    "d3d12core",
    "dxgi",
    "ucrtbase",
    "msvcrt",
    "win32u",
    "user32",
    "gdi32",
    "gdi32full",
    "combase",
    "ole32",
    "rpcrt4",
    "sechost",
    "advapi32",
    "mswsock",
    "ws2_32",
    "vulkan-1",
    "opengl32",
    "dxcore",
    "shlwapi",
    "shcore",
    "dcomp",
    "dwmapi",
    "uxtheme",
    "imm32",
    "d3d10warp",
    "bcrypt",
    "bcryptprimitives",
    "cfgmgr32",
];

/// Lowercase module stem prefixes classified as OS, CRT, or GPU vendor driver frames.
const SYSTEM_MODULE_PREFIXES: &[&str] =
    &["nv", "amd", "ati", "igd", "vcruntime", "msvcp", "api-ms-win-", "ext-ms-win-"];

/// Returns `true` when `frame` is empty, a raw hexadecimal address (`0x...`), or belongs to an
/// OS, CRT, or GPU runtime/driver module rather than calling application code.
pub fn is_system_frame(frame: &str) -> bool {
    let trimmed = frame.trim();
    if trimmed.is_empty() {
        return true;
    }
    if is_raw_hex_frame(trimmed) {
        return true;
    }
    let module = trimmed.split(['!', '+']).next().unwrap_or("").trim().to_ascii_lowercase();
    if module.is_empty() || is_raw_hex_frame(&module) {
        return true;
    }
    let stem = module
        .strip_suffix(".dll")
        .or_else(|| module.strip_suffix(".sys"))
        .or_else(|| module.strip_suffix(".exe"))
        .unwrap_or(&module);
    SYSTEM_MODULE_EXACT.contains(&stem)
        || SYSTEM_MODULE_PREFIXES.iter().any(|prefix| stem.starts_with(prefix))
}

fn is_raw_hex_frame(text: &str) -> bool {
    (text.starts_with("0x") || text.starts_with("0X"))
        && text.len() > 2
        && text[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns the first non-system, non-hex application frame in a leaf-first stack, or `None` if
/// every frame in `stack` is a system/driver frame, raw hex address, or blank.
pub fn strict_own_frame(stack: &[String]) -> Option<String> {
    stack
        .iter()
        .map(|s| s.trim())
        .find(|frame| !frame.is_empty() && !is_system_frame(frame))
        .map(str::to_owned)
}

/// Selects the first non-system application frame in a leaf-first stack, falling back to the
/// first non-empty frame (`stack[0]`) only when every frame is system/hex.
pub fn first_own_frame(stack: &[String]) -> Option<String> {
    strict_own_frame(stack)
        .or_else(|| stack.iter().map(|s| s.trim()).find(|frame| !frame.is_empty()).map(str::to_owned))
}

/// Selects the representative frame label for a sample, CSwitch span, or VRAM allocation stack,
/// preferring the first non-system own-code frame and falling back to `stack[0]` (or `"<unknown>"`
/// if `stack` has no non-empty frames).
pub fn representative_frame(stack: &[String]) -> String {
    first_own_frame(stack).unwrap_or_else(|| UNKNOWN_FRAME.to_owned())
}

#[cfg(test)]
#[path = "frames_tests.rs"]
mod tests;
