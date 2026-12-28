// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Legacy `guest_channel::exec` recipe runner used strictly when `<run_dir>/agent-v2.sock` is absent.
//!
//! Steps exceeding `guest_channel::MAX_EXEC_TIMEOUT` (300 s) run detached in the guest and publish
//! their exit code atomically (`rc.tmp` -> `rc`), with bounded cleanup on timeout or poll failure.
//! Windows commands always invoke `powershell.exe` explicitly via `ExecRequest.argv` because
//! `win_exec.cs` executes bare `command` strings through `cmd.exe /d /c`.

use super::UTF8_BOM;
use crate::guest_channel::{self, ExecRequest};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum UTF-16 code units passed inline via `-EncodedCommand` (~29.3k encoded chars < 32,767).
const MAX_PS_ENCODED_SOURCE_UNITS: usize = 11_000;
/// Chunk size in base64 ASCII chars when staging large scripts (~16.3k encoded chars < 32,767).
const WIN_STAGE_CHUNK_B64_CHARS: usize = 6_000;

pub(super) fn run_ubuntu(
    socket: &Path,
    script: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if timeout <= guest_channel::MAX_EXEC_TIMEOUT {
        let req = ExecRequest {
            argv: vec!["/bin/bash".into(), "-c".into(), script.to_owned()],
            command: None,
            cwd: None,
            timeout,
        };
        return run_step_req(socket, &req);
    }
    let dir = format!("/tmp/gh-recipe-{}", random_hex());
    let b64 = encode_base64(script.as_bytes());
    let start_cmd = format!(
        "set -e; d={dir}; mkdir -m 700 \"$d\"; printf '%s' '{b64}' | base64 -d > \"$d/step.sh\"; \
         nohup setsid /bin/sh -c '/bin/bash \"$1/step.sh\"; rc=$?; printf \"%s\" \"$rc\" > \"$1/rc.tmp\"; mv -f \"$1/rc.tmp\" \"$1/rc\"' _ \"$d\" \
         </dev/null >\"$d/out\" 2>\"$d/err\" & echo $! > \"$d/pid\"",
    );
    let start_req =
        ExecRequest { argv: Vec::new(), command: Some(start_cmd), cwd: None, timeout: CONTROL_TIMEOUT };
    run_step_req(socket, &start_req)?;

    let poll_cmd = format!(
        "d={dir}; \
         if [ -f \"$d/rc\" ]; then \
           rc=$(cat \"$d/rc\"); err=$(tail -c 4096 \"$d/err\" 2>/dev/null || true); \
           rm -rf \"$d\"; printf 'DONE:%s\\n%s' \"$rc\" \"$err\"; \
         elif [ -f \"$d/pid\" ] && kill -0 \"$(cat \"$d/pid\")\" 2>/dev/null; then \
           printf 'RUNNING'; \
         elif [ -f \"$d/rc\" ]; then \
           rc=$(cat \"$d/rc\"); err=$(tail -c 4096 \"$d/err\" 2>/dev/null || true); \
           rm -rf \"$d\"; printf 'DONE:%s\\n%s' \"$rc\" \"$err\"; \
         else \
           err=$(tail -c 4096 \"$d/err\" 2>/dev/null || true); \
           rm -rf \"$d\"; printf 'GONE\\n%s' \"$err\"; \
         fi"
    );
    let kill_cmd = format!(
        "d={dir}; \
         if [ -f \"$d/pid\" ]; then \
           p=$(cat \"$d/pid\"); \
           kill -TERM \"-$p\" 2>/dev/null || kill -TERM \"$p\" 2>/dev/null || true; \
           sleep 1; \
           kill -KILL \"-$p\" 2>/dev/null || kill -KILL \"$p\" 2>/dev/null || true; \
         fi; rm -rf \"$d\""
    );
    poll_detached_step(
        socket,
        || ExecRequest {
            argv: Vec::new(),
            command: Some(poll_cmd.clone()),
            cwd: None,
            timeout: CONTROL_TIMEOUT,
        },
        || ExecRequest {
            argv: Vec::new(),
            command: Some(kill_cmd.clone()),
            cwd: None,
            timeout: CONTROL_TIMEOUT,
        },
        timeout,
        poll_interval,
    )
}

pub(super) fn run_windows_winget(
    socket: &Path,
    args: &[String],
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if timeout <= guest_channel::MAX_EXEC_TIMEOUT {
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push("winget".into());
        argv.extend(args.iter().cloned());
        let req = ExecRequest { argv, command: None, cwd: None, timeout };
        return run_step_req(socket, &req);
    }
    let ps_cmd = format!(
        "$ErrorActionPreference = 'Stop'; \
         $p = Start-Process -FilePath 'winget' -ArgumentList @({}) -Wait -PassThru -NoNewWindow -ErrorAction Stop; \
         if ($null -eq $p -or $null -eq $p.ExitCode) {{ exit 1 }}; \
         exit [int]$p.ExitCode",
        args.iter().map(|a| ps_quote(a)).collect::<Vec<_>>().join(",")
    );
    run_windows_script(socket, &ps_cmd, timeout, poll_interval)
}

pub(super) fn run_windows_script(
    socket: &Path,
    script: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if timeout <= guest_channel::MAX_EXEC_TIMEOUT {
        if script.encode_utf16().count() <= MAX_PS_ENCODED_SOURCE_UNITS {
            return run_step_req(socket, &ps_exec_req(script, timeout));
        }
        let b64 = encode_windows_bom_base64(script);
        let dir = format!("C:\\Windows\\Temp\\gh-recipe-{}", random_hex());
        let dir_q = ps_quote(&dir);
        stage_windows_script_file(socket, &dir_q, &b64)?;
        let step_file = format!("{dir}\\step.ps1");
        let req = ExecRequest {
            argv: vec![
                "powershell.exe".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-File".into(),
                step_file,
            ],
            command: None,
            cwd: None,
            timeout,
        };
        let result = run_step_req(socket, &req);
        cleanup_windows_dir(socket, &dir_q);
        return result;
    }
    let b64 = encode_windows_bom_base64(script);
    let dir = format!("C:\\Windows\\Temp\\gh-recipe-{}", random_hex());
    let dir_q = ps_quote(&dir);
    // Construct the child runner script with literal single-quoted paths so no PowerShell
    // variables (`$p`, `$rc`, `$_`) expand prematurely in the launcher process.
    let child_runner = format!(
        "$ErrorActionPreference = 'Stop'\n\
         $d = {dir_q}\n\
         $step = Join-Path $d 'step.ps1'\n\
         $stderr = Join-Path $d 'stderr.txt'\n\
         $rcTmp = Join-Path $d 'rc.tmp'\n\
         $rcFile = Join-Path $d 'rc.txt'\n\
         $rc = 1\n\
         try {{\n\
           $p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File', $step) -Wait -PassThru -WindowStyle Hidden -RedirectStandardError $stderr -ErrorAction Stop\n\
           if ($null -eq $p -or $null -eq $p.ExitCode) {{ $rc = 1 }} else {{ $rc = [int]$p.ExitCode }}\n\
         }} catch {{\n\
           $_ | Out-File -LiteralPath (Join-Path $d 'err.txt') -Encoding UTF8\n\
           $rc = 1\n\
         }} finally {{\n\
           Set-Content -LiteralPath $rcTmp -Value $rc -Encoding ASCII\n\
           Move-Item -LiteralPath $rcTmp -Destination $rcFile -Force\n\
         }}\n"
    );
    let child_b64 = encode_utf16le_base64(&child_runner);
    let start_ps = if b64.len() <= WIN_STAGE_CHUNK_B64_CHARS {
        format!(
            "$ErrorActionPreference = 'Stop'; \
             $d = {dir_q}; New-Item -ItemType Directory -Path $d -Force | Out-Null; \
             [IO.File]::WriteAllBytes((Join-Path $d 'step.ps1'), [Convert]::FromBase64String('{b64}')); \
             $p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-EncodedCommand','{child_b64}') -WindowStyle Hidden -PassThru -ErrorAction Stop; \
             if ($null -eq $p -or $p.Id -le 0) {{ throw 'Failed to launch detached runner' }}; \
             Set-Content -LiteralPath (Join-Path $d 'pid.txt') -Value $p.Id -Encoding ASCII"
        )
    } else {
        stage_windows_script_file(socket, &dir_q, &b64)?;
        format!(
            "$ErrorActionPreference = 'Stop'; \
             $d = {dir_q}; \
             $p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-EncodedCommand','{child_b64}') -WindowStyle Hidden -PassThru -ErrorAction Stop; \
             if ($null -eq $p -or $p.Id -le 0) {{ throw 'Failed to launch detached runner' }}; \
             Set-Content -LiteralPath (Join-Path $d 'pid.txt') -Value $p.Id -Encoding ASCII"
        )
    };
    if let Err(err) = run_step_req(socket, &ps_exec_req(&start_ps, CONTROL_TIMEOUT)) {
        cleanup_windows_dir(socket, &dir_q);
        return Err(err);
    }

    let poll_ps = format!(
        "$d = {dir_q}; \
         $rcFile = Join-Path $d 'rc.txt'; \
         $pidFile = Join-Path $d 'pid.txt'; \
         $stderr = Join-Path $d 'stderr.txt'; \
         $errTxt = Join-Path $d 'err.txt'; \
         function Read-Done {{ \
           $rc = (Get-Content -LiteralPath $rcFile -Raw).Trim(); \
           $err = if (Test-Path -LiteralPath $stderr) {{ Get-Content -LiteralPath $stderr -Raw }} else {{ '' }}; \
           if (-not $err -and (Test-Path -LiteralPath $errTxt)) {{ $err = Get-Content -LiteralPath $errTxt -Raw }}; \
           Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue; \
           Write-Output (\"DONE:\" + $rc + \"`n\" + $err) \
         }}; \
         $pidVal = 0; \
         if (Test-Path -LiteralPath $pidFile) {{ \
           [void][int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$pidVal) \
         }}; \
         if (Test-Path -LiteralPath $rcFile) {{ Read-Done }} \
         elseif ($pidVal -gt 0 -and (Get-Process -Id $pidVal -ErrorAction SilentlyContinue)) {{ \
           Write-Output 'RUNNING' \
         }} elseif (Test-Path -LiteralPath $rcFile) {{ Read-Done }} \
         else {{ \
           $err = if (Test-Path -LiteralPath $stderr) {{ Get-Content -LiteralPath $stderr -Raw }} else {{ '' }}; \
           Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue; \
           Write-Output (\"GONE`n\" + $err) \
         }}"
    );
    let kill_ps = format!(
        "$d = {dir_q}; $pidFile = Join-Path $d 'pid.txt'; \
         $pidVal = 0; \
         if (Test-Path -LiteralPath $pidFile) {{ \
           [void][int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$pidVal) \
         }}; \
         if ($pidVal -gt 0) {{ \
           Start-Process -FilePath 'taskkill.exe' -ArgumentList @('/T','/F','/PID',$pidVal) -Wait -WindowStyle Hidden -ErrorAction SilentlyContinue \
         }}; \
         Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue"
    );
    poll_detached_step(
        socket,
        || ps_exec_req(&poll_ps, CONTROL_TIMEOUT),
        || ps_exec_req(&kill_ps, CONTROL_TIMEOUT),
        timeout,
        poll_interval,
    )
}

pub(super) fn poll_detached_step(
    socket: &Path,
    build_poll: impl Fn() -> ExecRequest,
    build_kill: impl Fn() -> ExecRequest,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            let _ = guest_channel::exec(socket, &build_kill());
            return Err("Step timed out.".into());
        }
        let poll = match guest_channel::exec(socket, &build_poll()) {
            Ok(res) => res,
            Err(err) => {
                let _ = guest_channel::exec(socket, &build_kill());
                return Err(err);
            }
        };
        let out = poll.stdout.trim_start();
        if let Some(rest) = out.strip_prefix("DONE:") {
            let (rc_text, err_text) = rest.split_once('\n').unwrap_or((rest, ""));
            let code: i64 = rc_text
                .trim()
                .parse()
                .map_err(|_| "The guest ended the step without an exit code.".to_owned())?;
            if code != 0 {
                let detail = err_text.trim();
                return Err(if detail.is_empty() {
                    format!("Exited with status {code}.")
                } else {
                    detail.to_owned()
                });
            }
            return Ok(());
        }
        if let Some(err_text) = out.strip_prefix("GONE") {
            let detail = err_text.trim();
            return Err(if detail.is_empty() {
                "The guest step exited unexpectedly without reporting status.".into()
            } else {
                detail.to_owned()
            });
        }
        if poll.exit_code != 0 {
            let _ = guest_channel::exec(socket, &build_kill());
            let detail = poll.stderr.trim();
            let detail = if detail.is_empty() { out.trim() } else { detail };
            return Err(if detail.is_empty() {
                format!("Exited with status {}.", poll.exit_code)
            } else {
                detail.to_owned()
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining.min(poll_interval));
        }
    }
}

fn encode_windows_bom_base64(script: &str) -> String {
    let mut bom_script = Vec::with_capacity(UTF8_BOM.len() + script.len());
    bom_script.extend_from_slice(UTF8_BOM);
    bom_script.extend_from_slice(script.as_bytes());
    encode_base64(&bom_script)
}

fn cleanup_windows_dir(socket: &Path, dir_q: &str) {
    let cmd = format!("Remove-Item -LiteralPath {dir_q} -Recurse -Force -ErrorAction SilentlyContinue");
    let _ = guest_channel::exec(socket, &ps_exec_req(&cmd, CONTROL_TIMEOUT));
}

fn stage_windows_script_file(socket: &Path, dir_q: &str, b64: &str) -> Result<(), String> {
    for (index, chunk) in b64.as_bytes().chunks(WIN_STAGE_CHUNK_B64_CHARS).enumerate() {
        let chunk_str = std::str::from_utf8(chunk).expect("base64 is valid ASCII");
        let ps = if index == 0 {
            format!(
                "$d = {dir_q}; New-Item -ItemType Directory -Path $d -Force | Out-Null; \
                 [IO.File]::WriteAllText((Join-Path $d 'step.b64'), '{chunk_str}', [Text.Encoding]::ASCII)"
            )
        } else {
            format!(
                "$d = {dir_q}; \
                 [IO.File]::AppendAllText((Join-Path $d 'step.b64'), '{chunk_str}', [Text.Encoding]::ASCII)"
            )
        };
        if let Err(err) = run_step_req(socket, &ps_exec_req(&ps, CONTROL_TIMEOUT)) {
            cleanup_windows_dir(socket, dir_q);
            return Err(err);
        }
    }
    let decode_ps = format!(
        "$d = {dir_q}; \
         [IO.File]::WriteAllBytes((Join-Path $d 'step.ps1'), [Convert]::FromBase64String([IO.File]::ReadAllText((Join-Path $d 'step.b64')))); \
         Remove-Item -LiteralPath (Join-Path $d 'step.b64') -Force -ErrorAction SilentlyContinue"
    );
    if let Err(err) = run_step_req(socket, &ps_exec_req(&decode_ps, CONTROL_TIMEOUT)) {
        cleanup_windows_dir(socket, dir_q);
        return Err(err);
    }
    Ok(())
}

fn ps_exec_req(script: &str, timeout: Duration) -> ExecRequest {
    ExecRequest {
        argv: vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-EncodedCommand".into(),
            encode_utf16le_base64(script),
        ],
        command: None,
        cwd: None,
        timeout,
    }
}

fn run_step_req(socket: &Path, req: &ExecRequest) -> Result<(), String> {
    let res = guest_channel::exec(socket, req)?;
    if res.timed_out {
        return Err("Step timed out.".into());
    }
    if res.exit_code != 0 {
        let detail = res.stderr.trim();
        return Err(if detail.is_empty() {
            format!("Exited with status {}.", res.exit_code)
        } else {
            detail.to_owned()
        });
    }
    Ok(())
}

pub(super) fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

pub(super) fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    // SAFETY: `arc4random_buf` fills the provided byte buffer with cryptographic randomness.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    let mut out = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(super) fn encode_utf16le_base64(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64(&bytes)
}

pub(super) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}
