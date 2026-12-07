//! Pinned `ruxn-mcp` manifest, binary discovery, and MCP client config generation.

use serde_json::json;
use std::path::{Path, PathBuf};

/// The pinned `ruxn-mcp` and `remoteman-ctl` manifest embedded at compile time.
pub const PIN_JSON: &str = include_str!("../mcp.json");

/// Parses the pinned version from `mcp.json`.
pub fn pinned_version() -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(PIN_JSON).ok()?;
    val.get("version")?.as_str().map(str::to_owned)
}

/// Platform filename of the bundled `ruxn-mcp` executable.
pub const fn bundled_mcp_binary_name() -> &'static str {
    if cfg!(windows) { "ruxn-mcp.exe" } else { "ruxn-mcp" }
}

/// Platform filename of the bundled `remoteman-ctl` executable.
pub const fn bundled_ctl_binary_name() -> &'static str {
    if cfg!(windows) { "remoteman-ctl.exe" } else { "remoteman-ctl" }
}

/// Generates ready-to-paste MCP client configuration JSON (`mcpServers.ruxn`).
pub fn mcp_config_json(exe_path: &Path) -> String {
    let cfg = json!({
        "mcpServers": {
            "ruxn": {
                "command": exe_path.display().to_string(),
                "args": ["--transport", "stdio"]
            }
        }
    });
    serde_json::to_string_pretty(&cfg).unwrap_or_default()
}

/// Searches for the `ruxn-mcp` executable beside `beside`, in `PATH`, or in platform install dirs.
pub fn find_bundled_mcp(beside: Option<&Path>) -> Option<PathBuf> {
    let bin = bundled_mcp_binary_name();
    if let Some(dir) = beside {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(helpers) = dir.parent().map(|contents| contents.join("Helpers").join(bin))
                && helpers.is_file()
            {
                return Some(helpers);
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(parent) = dir.parent().map(|root| root.join(bin))
                && parent.is_file()
            {
                return Some(parent);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    platform_default_mcp(bin)
}

fn platform_default_mcp(bin: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let app = PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers").join(bin);
        if app.is_file() {
            return Some(app);
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for rel in [".local/lib/guesthouse/current", ".local/bin"] {
            let candidate = home.join(rel).join(bin);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(pf) = std::env::var_os("ProgramFiles").map(PathBuf::from) {
        let candidate = pf.join("Guesthouse").join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let _ = bin;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_json_is_valid_and_has_version() {
        let ver = pinned_version().expect("version in mcp.json");
        assert!(!ver.is_empty());
    }

    #[test]
    fn config_json_contains_stdio_args_and_command() {
        let path = Path::new("/opt/guesthouse/ruxn-mcp");
        let parsed: serde_json::Value = serde_json::from_str(&mcp_config_json(path)).unwrap();
        let entry = &parsed["mcpServers"]["ruxn"];
        assert_eq!(entry["command"].as_str(), Some("/opt/guesthouse/ruxn-mcp"));
        assert_eq!(entry["args"], json!(["--transport", "stdio"]));
    }

    #[test]
    fn find_bundled_mcp_prefers_beside_directory() {
        let dir = std::env::temp_dir().join(format!("gh-mcp-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(bundled_mcp_binary_name());
        std::fs::write(&bin, b"stub").unwrap();
        assert_eq!(find_bundled_mcp(Some(&dir)).as_deref(), Some(bin.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
