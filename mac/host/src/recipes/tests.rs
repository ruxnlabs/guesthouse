// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::guest_channel::{self, ExecRequest};
use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
use guesthouse_guest_exec::OpenKind;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::thread;

#[test]
fn lists_shipped_and_user_recipes_and_runs_over_guest_channel() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let yours = yours_folder(&machines);
    fs::create_dir_all(&machines).unwrap();
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("dev-tools.toml"),
        r#"
name = "Dev Tools"
description = "Git and ripgrep"
guest = "ubuntu"

[settings]
cores = 4
ram_gib = 8
disk_gib = 64

[steps]
step_minutes = 5
packages = ["git", "ripgrep"]
script = "echo ready"
"#,
    )
    .unwrap();

    let ubuntu = list_for_guest(&machines, Guest::Ubuntu);
    assert!(ubuntu.entries.iter().any(|e| e.key == "yours/dev-tools"));
    let entry = find_for_guest(&machines, Guest::Ubuntu, "dev-tools").unwrap();
    assert_eq!(entry.source, Source::Yours);

    let vm_dir = machines.join("ubu");
    let run_dir = store::run_folder(&machines, "ubu");
    fs::create_dir_all(&vm_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        vm_dir.join(store::MACHINE_FILE),
        r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
    )
    .unwrap();
    record_entry(&vm_dir, &entry).unwrap();
    assert_eq!(read_outcome(&vm_dir), Outcome::Pending);

    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
    let sock = guest_channel::socket_path(&machines, "ubu");
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let mut cmds = Vec::new();
        for stream in listener.incoming().take(2) {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["op"], "exec");
            let cmd = v["command"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v["argv"][2].as_str().unwrap().to_owned());
            if v.get("argv").is_some() {
                assert_eq!(v["argv"][0], "/bin/bash");
                assert_eq!(v["argv"][1], "-c");
            }
            cmds.push(cmd);
            writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
        }
        cmds
    });

    let machine = store::find(&machines, "ubu").unwrap();
    let outcome = run_for_machine(&machines, &machine).unwrap();
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(read_outcome(&vm_dir), Outcome::Done);
    let ran = srv.join().unwrap();
    assert_eq!(ran.len(), 2);
    assert!(ran[0].contains("apt-get install -y git ripgrep"));
    assert_eq!(ran[1], "echo ready");
}

#[test]
fn windows_multi_package_recipe_runs_each_winget_package_separately_without_and_and() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let yours = yours_folder(&machines);
    fs::create_dir_all(&machines).unwrap();
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("win-dev.toml"),
        r#"
name = "Win Dev"
description = "Git and 7zip"
guest = "windows"

[steps]
step_minutes = 5
packages = ["Git.Git", "7zip.7zip"]
"#,
    )
    .unwrap();

    let entry = find_for_guest(&machines, Guest::Windows, "win-dev").unwrap();
    let vm_dir = machines.join("win");
    let run_dir = store::run_folder(&machines, "win");
    fs::create_dir_all(&vm_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        vm_dir.join(store::MACHINE_FILE),
        r#"{"name":"Win","kind":"windows","cores":4,"memory_mb":4096,"disk":"disk.img"}"#,
    )
    .unwrap();
    record_entry(&vm_dir, &entry).unwrap();

    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
    let sock = guest_channel::socket_path(&machines, "win");
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let mut reqs = Vec::new();
        for stream in listener.incoming().take(2) {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["op"], "exec");
            assert!(v.get("command").is_none() || v["command"].is_null());
            let argv: Vec<String> =
                v["argv"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned()).collect();
            assert!(!argv.iter().any(|a| a.contains("&&")));
            reqs.push(argv);
            writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
        }
        reqs
    });

    let machine = store::find(&machines, "win").unwrap();
    let outcome = run_for_machine(&machines, &machine).unwrap();
    assert_eq!(outcome, Outcome::Done);
    let ran = srv.join().unwrap();
    assert_eq!(ran.len(), 2);
    assert_eq!(ran[0][0..4], ["winget", "install", "--id", "Git.Git"]);
    assert_eq!(ran[1][0..4], ["winget", "install", "--id", "7zip.7zip"]);
}

#[test]
fn step_timeout_honors_step_minutes_default_and_bounds() {
    assert_eq!(step_timeout(None), Duration::from_secs(60 * 60));
    assert_eq!(step_timeout(Some(2)), Duration::from_secs(120));
    assert_eq!(step_timeout(Some(15)), Duration::from_secs(900));
    assert_eq!(step_timeout(Some(0)), Duration::from_secs(60));
    assert_eq!(step_timeout(Some(5000)), Duration::from_secs(24 * 60 * 60));
}

#[test]
fn recipe_step_minutes_passed_to_legacy_channel_and_v2_broker() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let yours = yours_folder(&machines);
    fs::create_dir_all(&machines).unwrap();
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("short.toml"),
        "name = \"Short\"\ndescription = \"2m\"\nguest = \"ubuntu\"\n[steps]\nstep_minutes = 2\nscript = \"echo ok\"\n",
    )
    .unwrap();
    fs::write(
        yours.join("long.toml"),
        "name = \"Long\"\ndescription = \"15m\"\nguest = \"ubuntu\"\n[steps]\nstep_minutes = 15\nscript = \"echo long\"\n",
    )
    .unwrap();

    let vm_dir = machines.join("ubu");
    let run_dir = store::run_folder(&machines, "ubu");
    fs::create_dir_all(&vm_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        vm_dir.join(store::MACHINE_FILE),
        r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
    )
    .unwrap();
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();

    let short_entry = find_for_guest(&machines, Guest::Ubuntu, "short").unwrap();
    record_entry(&vm_dir, &short_entry).unwrap();
    let sock = guest_channel::socket_path(&machines, "ubu");
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
        v["timeout_ms"].as_u64().unwrap()
    });
    let machine = store::find(&machines, "ubu").unwrap();
    assert_eq!(run_for_machine(&machines, &machine).unwrap(), Outcome::Done);
    assert_eq!(srv.join().unwrap(), 120_000);

    let long_entry = find_for_guest(&machines, Guest::Ubuntu, "long").unwrap();
    record_entry(&vm_dir, &long_entry).unwrap();
    let v2_sock = run_dir.join(guest_exec::AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&v2_sock, 2, |open| match open {
        OpenKind::Exec(req) if req.args.iter().any(|a| a.contains("long")) => {
            MockOutcome::Exec(MockExecReply::Script {
                stdout: b"".to_vec(),
                stderr: b"".to_vec(),
                exit_code: Some(0),
                error: None,
                message: None,
                duration_ms: 10,
                delay: Duration::ZERO,
            })
        }
        _ => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: None,
            error: Some(ExecError::Timeout),
            message: Some("timed out".into()),
            duration_ms: 900_000,
            delay: Duration::ZERO,
        }),
    });
    assert_eq!(run_for_machine(&machines, &machine).unwrap(), Outcome::Done);
    record_entry(&vm_dir, &short_entry).unwrap();
    let failed = run_for_machine(&machines, &machine).unwrap();
    assert!(
        matches!(failed, Outcome::Failed { ref why, .. } if why == "Step timed out."),
        "unexpected outcome: {failed:?}"
    );
    let recorded = broker.recorded.clone();
    broker.join();
    match &recorded.lock().unwrap()[0] {
        OpenKind::Exec(req) => {
            assert!(req.admin);
            assert_eq!(req.command, "/bin/bash");
            assert_eq!(req.args.first().map(String::as_str), Some("-c"));
            assert_eq!(req.timeout_ms, Some(900_000));
        }
        other => panic!("expected Exec, got {other:?}"),
    }
}

#[test]
fn recipes_refuse_paused_or_symlink_v2_and_handle_windows_bom_cleanup_and_legacy_kill() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let yours = yours_folder(&machines);
    fs::create_dir_all(&machines).unwrap();
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("long.toml"),
        "name = \"Long\"\ndescription = \"15m\"\nguest = \"ubuntu\"\n[steps]\nstep_minutes = 15\nscript = \"echo [[ ok ]]\"\n",
    )
    .unwrap();
    fs::write(
        yours.join("winlong.toml"),
        format!(
            "name = \"WinLong\"\ndescription = \"Win\"\nguest = \"windows\"\n[steps]\nstep_minutes = 15\nscript = \"Write-Output 'äöü {}'\"\n",
            "x".repeat(32_000)
        ),
    )
    .unwrap();
    fs::write(
        yours.join("winshort.toml"),
        "name = \"WinShort\"\ndescription = \"Win\"\nguest = \"windows\"\n[steps]\nstep_minutes = 2\nscript = \"Write-Output 'ready'\"\n",
    )
    .unwrap();

    let vm_dir = machines.join("ubu");
    let run_dir = store::run_folder(&machines, "ubu");
    fs::create_dir_all(&vm_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        vm_dir.join(store::MACHINE_FILE),
        r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
    )
    .unwrap();
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
    let long_entry = find_for_guest(&machines, Guest::Ubuntu, "long").unwrap();
    record_entry(&vm_dir, &long_entry).unwrap();
    let machine = store::find(&machines, "ubu").unwrap();

    // Symlink agent-v2.sock refused.
    let v2_sock = run_dir.join(guest_exec::AGENT_V2_SOCKET_NAME);
    let dummy = dir.path().join("dummy");
    fs::write(&dummy, b"").unwrap();
    symlink(&dummy, &v2_sock).unwrap();
    assert!(run_for_machine(&machines, &machine).unwrap_err().contains("symbolic link"));
    fs::remove_file(&v2_sock).unwrap();

    // Paused VM refused.
    let vmm_sock = run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET);
    let vmm_listener = UnixListener::bind(&vmm_sock).unwrap();
    let vmm_srv = thread::spawn(move || {
        let (mut s, _) = vmm_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
        writeln!(s, r#"{{"ok":true,"running":false}}"#).unwrap();
    });
    assert!(run_for_machine(&machines, &machine).unwrap_err().contains("paused"));
    vmm_srv.join().unwrap();
    fs::remove_file(&vmm_sock).unwrap();

    // v2 RESULT with neither error nor exit_code fails instead of reporting Done.
    let broker = MockBroker::start(&v2_sock, 1, |_| {
        MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: None,
            error: None,
            message: None,
            duration_ms: 5,
            delay: Duration::ZERO,
        })
    });
    let outcome = run_for_machine(&machines, &machine).unwrap();
    assert!(matches!(outcome, Outcome::Failed { ref why, .. } if why.contains("without an exit code")));
    broker.join();
    fs::remove_file(&v2_sock).unwrap();

    // Windows v2 script uploads UTF-8 with BOM, uses `-File`, and runs cleanup even when step fails.
    let win_dir = machines.join("win");
    let win_run = store::run_folder(&machines, "win");
    fs::create_dir_all(&win_dir).unwrap();
    fs::create_dir_all(&win_run).unwrap();
    fs::write(
        win_dir.join(store::MACHINE_FILE),
        r#"{"name":"Win","kind":"windows","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
    )
    .unwrap();
    crate::process::write_file(&win_run.join(crate::agent::PID_FILE), &me).unwrap();
    let win_entry = find_for_guest(&machines, Guest::Windows, "winlong").unwrap();
    record_entry(&win_dir, &win_entry).unwrap();
    let win_machine = store::find(&machines, "win").unwrap();
    let win_sock = win_run.join(guest_exec::AGENT_V2_SOCKET_NAME);
    let win_broker = MockBroker::start(&win_sock, 3, |open| match open {
        OpenKind::CpPut(_) => MockOutcome::CpPut { error: None, message: None, report_bytes: None },
        OpenKind::Exec(req) if req.args.iter().any(|a| a == "-File") => {
            MockOutcome::Exec(MockExecReply::Script {
                stdout: b"".to_vec(),
                stderr: b"boom".to_vec(),
                exit_code: Some(9),
                error: None,
                message: None,
                duration_ms: 5,
                delay: Duration::ZERO,
            })
        }
        _ => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 2,
            delay: Duration::ZERO,
        }),
    });
    let win_outcome = run_for_machine(&machines, &win_machine).unwrap();
    assert!(matches!(win_outcome, Outcome::Failed { ref why, .. } if why == "boom"));
    let win_uploads = win_broker.received_uploads.clone();
    let win_rec = win_broker.recorded.clone();
    win_broker.join();
    assert!(win_uploads.lock().unwrap()[0].1.starts_with(UTF8_BOM));
    let recs = win_rec.lock().unwrap();
    assert!(matches!(&recs[1], OpenKind::Exec(r) if r.args.iter().any(|a| a == "-File")));
    assert!(matches!(&recs[2], OpenKind::Exec(r) if r.args.iter().any(|a| a.contains("Remove-Item"))));
    fs::remove_file(&win_sock).unwrap();

    // Legacy Windows short script invokes powershell.exe via argv (-EncodedCommand), never cmd.exe command.
    let win_short = find_for_guest(&machines, Guest::Windows, "winshort").unwrap();
    record_entry(&win_dir, &win_short).unwrap();
    let win_legacy_sock = guest_channel::socket_path(&machines, "win");
    let win_l = UnixListener::bind(&win_legacy_sock).unwrap();
    let win_srv = thread::spawn(move || {
        let (mut s, _) = win_l.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(v.get("command").is_none() || v["command"].is_null());
        assert_eq!(v["argv"][0], "powershell.exe");
        assert!(v["argv"].as_array().unwrap().iter().any(|x| x == "-EncodedCommand"));
        writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
    });
    assert_eq!(run_for_machine(&machines, &win_machine).unwrap(), Outcome::Done);
    win_srv.join().unwrap();

    // Legacy Ubuntu detached runner uses atomic rc.tmp -> rc and polls cleanly.
    let legacy_sock = guest_channel::socket_path(&machines, "ubu");
    let listener = UnixListener::bind(&legacy_sock).unwrap();
    let srv = thread::spawn(move || {
        let mut saw_start = false;
        let mut polls = 0;
        for stream in listener.incoming().take(3) {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let cmd = v["command"].as_str().unwrap_or("");
            if !saw_start {
                assert!(cmd.contains("nohup setsid") && cmd.contains("rc.tmp") && cmd.contains("mv -f"));
                saw_start = true;
                writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                    .unwrap();
            } else {
                polls += 1;
                let out = if polls == 1 { "RUNNING" } else { "DONE:0\n" };
                writeln!(
                    s,
                    r#"{{"ok":true,"exit_code":0,"stdout":"{}","stderr":"","timed_out":false}}"#,
                    out.replace('\n', "\\n")
                )
                .unwrap();
            }
        }
        assert_eq!(polls, 2);
    });
    assert_eq!(
        run_for_machine_with_poll(&machines, &machine, Duration::from_millis(5)).unwrap(),
        Outcome::Done
    );
    srv.join().unwrap();
    let _ = fs::remove_file(&legacy_sock);

    // Detached timeout sends termination command to live listener and verifies payload.
    let kill_listener = UnixListener::bind(&legacy_sock).unwrap();
    let kill_srv = thread::spawn(move || {
        let (mut s, _) = kill_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(v["command"].as_str().unwrap().contains("kill -TERM"));
        writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
    });
    let timeout_res = legacy::poll_detached_step(
        &legacy_sock,
        || ExecRequest {
            argv: vec![],
            command: Some("echo RUNNING".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        || ExecRequest {
            argv: vec![],
            command: Some("kill -TERM -1".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        Duration::ZERO,
        Duration::from_millis(1),
    );
    assert_eq!(timeout_res.unwrap_err(), "Step timed out.");
    kill_srv.join().unwrap();
    let _ = fs::remove_file(&legacy_sock);

    // Poll transport failure also triggers best-effort kill while preserving original error.
    let err_listener = UnixListener::bind(&legacy_sock).unwrap();
    let err_srv = thread::spawn(move || {
        let (s1, _) = err_listener.accept().unwrap();
        drop(s1); // drop without replying -> transport error
        let (mut s2, _) = err_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s2.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(v["command"].as_str().unwrap().contains("kill -TERM"));
        writeln!(s2, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
    });
    let err_res = legacy::poll_detached_step(
        &legacy_sock,
        || ExecRequest {
            argv: vec![],
            command: Some("poll".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        || ExecRequest {
            argv: vec![],
            command: Some("kill -TERM -1".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        Duration::from_secs(5),
        Duration::from_millis(1),
    );
    assert!(err_res.is_err());
    err_srv.join().unwrap();
}

#[test]
fn windows_legacy_large_scripts_stage_in_chunks_under_createprocess_limit() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("agent.sock");
    let big_script = format!("Write-Output '{}'\n", "x".repeat(32 * 1024));

    let decode_ps = |argv: &[serde_json::Value]| -> String {
        let pos = argv.iter().position(|a| a == "-EncodedCommand").unwrap();
        let b64 = argv[pos + 1].as_str().unwrap();
        let raw = decode_base64(b64);
        let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16(&units).unwrap()
    };

    // 1. Short (<= 300s) 32 KiB Windows script stages in chunks, executes via -File, and cleans up.
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let mut cmds = Vec::new();
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let argv = v["argv"].as_array().unwrap();
            let joined_units: usize =
                argv.iter().map(|a| a.as_str().unwrap().encode_utf16().count() + 1).sum();
            assert!(joined_units < 32_767, "argv exceeded CreateProcess limit: {joined_units}");
            assert_eq!(argv[0], "powershell.exe");
            let is_file = argv.iter().any(|a| a == "-File");
            let decoded = if is_file { "FILE".to_owned() } else { decode_ps(argv) };
            let is_cleanup = decoded.contains("Remove-Item") && decoded.contains("-Recurse");
            cmds.push(decoded);
            writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
            if is_cleanup {
                break;
            }
        }
        cmds
    });
    legacy::run_windows_script(&sock, &big_script, Duration::from_secs(120), Duration::from_millis(1))
        .unwrap();
    let cmds = srv.join().unwrap();
    assert!(cmds.iter().any(|c| c.contains("WriteAllText")));
    assert!(cmds.iter().any(|c| c.contains("AppendAllText")));
    assert!(cmds.iter().any(|c| c.contains("FromBase64String")));
    assert!(cmds.iter().any(|c| c == "FILE"));
    assert!(cmds.last().unwrap().contains("Remove-Item"));
    let _ = fs::remove_file(&sock);

    // 2. Detached (> 300s) 32 KiB Windows script stages in chunks, launches short runner, polls, and stays < 32,767.
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let mut saw_launch = false;
        let mut saw_done = false;
        let mut saw_write = false;
        let mut saw_append = false;
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let argv = v["argv"].as_array().unwrap();
            let joined_units: usize =
                argv.iter().map(|a| a.as_str().unwrap().encode_utf16().count() + 1).sum();
            assert!(joined_units < 32_767, "argv exceeded CreateProcess limit: {joined_units}");
            let decoded = decode_ps(argv);
            if decoded.contains("WriteAllText") {
                saw_write = true;
            }
            if decoded.contains("AppendAllText") {
                saw_append = true;
            }
            if decoded.contains("pid.txt") && decoded.contains("Start-Process") {
                saw_launch = true;
            }
            if decoded.contains("Test-Path -LiteralPath $rcFile") {
                saw_done = true;
                writeln!(
                    s,
                    r#"{{"ok":true,"exit_code":0,"stdout":"DONE:0\n","stderr":"","timed_out":false}}"#
                )
                .unwrap();
                break;
            }
            writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
        }
        assert!(saw_write && saw_append && saw_launch && saw_done);
    });
    legacy::run_windows_script(&sock, &big_script, Duration::from_secs(600), Duration::from_millis(1))
        .unwrap();
    srv.join().unwrap();
}

#[test]
fn windows_legacy_detached_error_guards_and_staging_cleanup() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("agent.sock");

    let decode_ps = |argv: &[serde_json::Value]| -> String {
        let pos = argv.iter().position(|a| a == "-EncodedCommand").unwrap();
        let b64 = argv[pos + 1].as_str().unwrap();
        let raw = decode_base64(b64);
        let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16(&units).unwrap()
    };
    let extract_quoted = |text: &str, marker: &str| -> String {
        let start = text.find(marker).unwrap() + marker.len();
        let end = text[start..].find('\'').unwrap() + start;
        text[start..end].to_owned()
    };

    // 1. Detached winget inline fast path verifies BOM, ErrorActionPreference, null guards, and TOCTOU recheck.
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s1.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v1: serde_json::Value = serde_json::from_str(&line).unwrap();
        let start_ps = decode_ps(v1["argv"].as_array().unwrap());
        assert!(start_ps.starts_with("$ErrorActionPreference = 'Stop';"), "{start_ps}");
        assert!(start_ps.contains("-ErrorAction Stop") && start_ps.contains("$p.Id -le 0"));
        let step_bytes = decode_base64(&extract_quoted(&start_ps, "FromBase64String('"));
        assert!(step_bytes.starts_with(UTF8_BOM), "detached Windows script missing UTF-8 BOM");
        let step_text = String::from_utf8(step_bytes[UTF8_BOM.len()..].to_vec()).unwrap();
        assert!(step_text.contains("$ErrorActionPreference = 'Stop';"), "{step_text}");
        assert!(step_text.contains("-ErrorAction Stop") && step_text.contains("$null -eq $p"));
        let child_b64 = extract_quoted(&start_ps, "'-EncodedCommand','");
        let child_raw = decode_base64(&child_b64);
        let child_units: Vec<u16> =
            child_raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let child_ps = String::from_utf16(&child_units).unwrap();
        assert!(child_ps.contains("$ErrorActionPreference = 'Stop'"));
        assert!(child_ps.contains("$p") && child_ps.contains("$rc") && child_ps.contains("$_"));
        assert!(child_ps.contains("$null -eq $p"));
        assert!(child_ps.contains("Move-Item -LiteralPath $rcTmp -Destination $rcFile -Force"));
        writeln!(s1, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();

        let (mut s2, _) = listener.accept().unwrap();
        line.clear();
        BufReader::new(s2.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&line).unwrap();
        let poll_ps = decode_ps(v2["argv"].as_array().unwrap());
        assert!(poll_ps.contains("$pidVal -gt 0"));
        assert_eq!(poll_ps.matches("Test-Path -LiteralPath $rcFile").count(), 2);
        writeln!(s2, r#"{{"ok":true,"exit_code":0,"stdout":"DONE:0\n","stderr":"","timed_out":false}}"#)
            .unwrap();
    });
    legacy::run_windows_winget(
        &sock,
        &["install".into(), "Git.Git".into()],
        Duration::from_secs(600),
        Duration::from_millis(1),
    )
    .unwrap();
    srv.join().unwrap();
    let _ = fs::remove_file(&sock);

    // 2. Mid-chunk staging failure cleans up the temporary directory and preserves the original error.
    let big_script = format!("Write-Output '{}'\n", "y".repeat(32 * 1024));
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let mut saw_cleanup = false;
        let mut count = 0;
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let decoded = decode_ps(v["argv"].as_array().unwrap());
            count += 1;
            if count == 2 {
                writeln!(
                    s,
                    r#"{{"ok":true,"exit_code":1,"stdout":"","stderr":"disk full","timed_out":false}}"#
                )
                .unwrap();
            } else if decoded.contains("Remove-Item") && decoded.contains("-Recurse") {
                saw_cleanup = true;
                writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                    .unwrap();
                break;
            } else {
                writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                    .unwrap();
            }
        }
        assert!(saw_cleanup, "expected staging failure cleanup");
    });
    let err =
        legacy::run_windows_script(&sock, &big_script, Duration::from_secs(120), Duration::from_millis(1))
            .unwrap_err();
    assert_eq!(err, "disk full");
    srv.join().unwrap();
    let _ = fs::remove_file(&sock);

    // 3. Non-zero poll exit triggers kill and fails even when stdout is non-empty.
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s1.try_clone().unwrap()).read_line(&mut line).unwrap();
        writeln!(
            s1,
            r#"{{"ok":true,"exit_code":2,"stdout":"unexpected noise","stderr":"","timed_out":false}}"#
        )
        .unwrap();
        let (mut s2, _) = listener.accept().unwrap();
        line.clear();
        BufReader::new(s2.try_clone().unwrap()).read_line(&mut line).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(v2["command"].as_str().unwrap().contains("kill -TERM"));
        writeln!(s2, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
    });
    let err = legacy::poll_detached_step(
        &sock,
        || ExecRequest {
            argv: vec![],
            command: Some("poll".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        || ExecRequest {
            argv: vec![],
            command: Some("kill -TERM -1".into()),
            cwd: None,
            timeout: Duration::from_secs(5),
        },
        Duration::from_secs(5),
        Duration::from_millis(1),
    )
    .unwrap_err();
    assert_eq!(err, "unexpected noise");
    srv.join().unwrap();
}

fn decode_base64(input: &str) -> Vec<u8> {
    let val = |b: u8| -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("unexpected base64 byte: {b}"),
        }
    };
    let mut out = Vec::new();
    for chunk in input.as_bytes().as_chunks::<4>().0 {
        let a = val(chunk[0]);
        let b = val(chunk[1]);
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]);
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]);
                out.push((c << 6) | d);
            }
        }
    }
    out
}
