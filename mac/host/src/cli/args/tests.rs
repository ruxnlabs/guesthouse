// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

fn s(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

#[test]
fn parses_lifecycle_and_snapshot_commands() {
    assert_eq!(parse(&[]).unwrap(), Command::Help);
    assert_eq!(parse(&s(&["list"])).unwrap(), Command::List { json: false });
    assert_eq!(parse(&s(&["list", "--json"])).unwrap(), Command::List { json: true });
    assert_eq!(parse(&s(&["mcp-screen", "win11"])).unwrap(), Command::McpScreen("win11".into()));
    assert_eq!(parse(&s(&["mcp-agent", "win11"])).unwrap(), Command::McpAgent("win11".into()));
    assert_eq!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "--json"])).unwrap(),
        Command::McpFolder {
            machine: "win11".into(),
            action: McpFolderAction::Add {
                name: "proj".into(),
                path: "/work/proj".into(),
                mode: "read-write".into(),
                hidden: false,
            },
            json: true,
        }
    );
    assert_eq!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "--hidden"])).unwrap(),
        Command::McpFolder {
            machine: "win11".into(),
            action: McpFolderAction::Add {
                name: "proj".into(),
                path: "/work/proj".into(),
                mode: "read-write".into(),
                hidden: true,
            },
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["mcp-folder", "win11", "add", "--hidden", "proj", "/work/proj", "read-write", "--json"]))
            .unwrap(),
        Command::McpFolder {
            machine: "win11".into(),
            action: McpFolderAction::Add {
                name: "proj".into(),
                path: "/work/proj".into(),
                mode: "read-write".into(),
                hidden: true,
            },
            json: true,
        }
    );
    assert_eq!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "--hidden", "/work/proj", "read-write"])).unwrap(),
        Command::McpFolder {
            machine: "win11".into(),
            action: McpFolderAction::Add {
                name: "proj".into(),
                path: "/work/proj".into(),
                mode: "read-write".into(),
                hidden: true,
            },
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "--hidden", "read-write"])).unwrap(),
        Command::McpFolder {
            machine: "win11".into(),
            action: McpFolderAction::Add {
                name: "proj".into(),
                path: "/work/proj".into(),
                mode: "read-write".into(),
                hidden: true,
            },
            json: false,
        }
    );
    assert!(parse(&s(&["mcp-folder", "win11", "list", "--hidden"])).is_err());
    assert!(parse(&s(&["mcp-folder", "win11", "remove", "proj", "--hidden"])).is_err());
    assert!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "--hidden=yes"]))
            .is_err()
    );
    assert!(
        parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "--bogus"])).is_err()
    );
    assert!(parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj"])).is_err());
    assert!(parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "extra"])).is_err());
    assert_eq!(
        parse(&s(&["start", "win11", "--no-wait"])).unwrap(),
        Command::Start { machine: "win11".into(), wait: false, json: false }
    );
    assert_eq!(
        parse(&s(&["log", "win11", "--lines", "100"])).unwrap(),
        Command::Log { machine: "win11".into(), lines: 100 }
    );
    assert_eq!(
        parse(&s(&["go-back", "win11", "clean", "--yes"])).unwrap(),
        Command::GoBack { machine: "win11".into(), snapshot: Some("clean".into()), yes: true, json: false }
    );
    assert_eq!(
        parse(&s(&["go-back", "win11"])).unwrap(),
        Command::GoBack { machine: "win11".into(), snapshot: None, yes: false, json: false }
    );
}

#[test]
fn parses_exec_cp_and_rejects_json_on_exceptions_and_valued_flags() {
    assert_eq!(
        parse(&s(&[
            "exec",
            "vm",
            "--timeout",
            "2m",
            "--cwd",
            "/tmp",
            "--env",
            "A=1",
            "--admin",
            "--json",
            "--",
            "ls",
            "-la",
        ]))
        .unwrap(),
        Command::Exec(exec::ExecRequest {
            machine: "vm".into(),
            command: "ls".into(),
            args: s(&["-la"]),
            cwd: Some("/tmp".into()),
            env: vec![("A".into(), "1".into())],
            admin: true,
            desktop: false,
            stdin: false,
            lens: None,
            lens_depth: None,
            lens_pdb_paths: vec![],
            json: true,
            timeout_ms: Some(120_000),
        })
    );
    assert_eq!(
        parse(&s(&["exec", "--lens", "vm", "--lens-pdb-path", r"C:\game\pdb", "--", "app.exe"])).unwrap(),
        Command::Exec(exec::ExecRequest {
            machine: "vm".into(),
            command: "app.exe".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            admin: false,
            desktop: false,
            stdin: false,
            lens: Some(guesthouse_guest_exec::LensMode::Auto),
            lens_depth: None,
            lens_pdb_paths: vec![r"C:\game\pdb".into()],
            json: false,
            timeout_ms: None,
        })
    );
    assert!(parse(&s(&["exec", "vm", "ls"])).is_err());
    assert!(parse(&s(&["exec", "vm", "--env", "SECRET_ONLY", "--", "id"])).is_err());
    let env_err = parse(&s(&["exec", "vm", "--env=TOKEN=supersecret", "--", "id"])).unwrap_err();
    assert!(!env_err.to_string().contains("supersecret"));

    assert_eq!(
        parse(&s(&["cp", "vm:/tmp/a", "/tmp/b", "--json"])).unwrap(),
        Command::Cp(cp::CpRequest {
            direction: cp::CpDirection::Get {
                vm: "vm".into(),
                remote_src: "/tmp/a".into(),
                local_dst: "/tmp/b".into(),
            },
            recursive: false,
            json: true,
        })
    );

    for cmd in ["help", "command", "log", "ssh", "shell", "screen", "mcp-screen", "mcp-agent"] {
        assert!(parse(&s(&[cmd, "vm", "--json"])).is_err(), "{cmd} must reject --json");
    }
    assert!(parse(&s(&["duplicate", "vm", "--name", "--json"])).is_err());
    assert!(parse(&s(&["duplicate", "vm", "--name", "--"])).is_err());
    assert!(parse(&s(&["new", "Tiny", "--iso", "-y"])).is_err());
    assert!(parse(&s(&["ssh", "vm", "--user", "--port", "2222"])).is_err());
    assert!(parse(&s(&["ssh", "vm", "--port", "-u", "dev"])).is_err());
    assert!(parse(&s(&["disk", "vm", "add", "10", "--folder", "--json"])).is_err());
}

#[test]
fn parses_new_set_forward_disk_usb_and_rejects_bad_flags() {
    let cmd = parse(&s(&[
        "new",
        "lab",
        "--disk-image",
        "/tmp/a.img",
        "--cores",
        "6",
        "--ram",
        "8",
        "--code",
        "/tmp/code.fd",
        "--vars",
        "/tmp/vars.fd",
        "--json",
    ]))
    .unwrap();
    assert!(matches!(cmd, Command::New { name, json: true, .. } if name == "lab"));

    assert_eq!(
        parse(&s(&["forward", "vm", "add", "tcp", "2222", "22"])).unwrap(),
        Command::Forward {
            machine: "vm".into(),
            action: ForwardAction::Add { protocol: Protocol::Tcp, host: 2222, guest: 22 },
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["disk", "vm", "add", "64", "--folder", "/Volumes/SSD"])).unwrap(),
        Command::Disk {
            machine: "vm".into(),
            action: DiskAction::Add { size_gb: 64, folder: Some("/Volumes/SSD".into()), label: None },
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["usb", "attach", "vm", "046d:c52b@14100000"])).unwrap(),
        Command::Usb {
            action: UsbAction::Attach { machine: "vm".into(), device_id: "046d:c52b@14100000".into() },
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["usb", "rule", "add", "vm", "1050:0407", "--serial", "SN1", "--label", "Key"])).unwrap(),
        Command::Usb {
            action: UsbAction::RuleAdd {
                machine: "vm".into(),
                vid_pid: "1050:0407".into(),
                serial: Some("SN1".into()),
                label: Some("Key".into()),
            },
            json: false,
        }
    );
    assert!(parse(&s(&["duplicate", "vm", "--delete-when-stopped"])).is_err());
    assert!(parse(&s(&["bogus"])).is_err());
}

#[test]
fn parses_pause_continue_ssh_shell_screen_app_and_forward_list_auto() {
    assert_eq!(parse(&s(&["pause", "vm"])).unwrap(), Command::Pause { machine: "vm".into(), json: false });
    assert_eq!(
        parse(&s(&["continue", "vm", "--json"])).unwrap(),
        Command::Continue { machine: "vm".into(), json: true }
    );
    assert_eq!(parse(&s(&["screen", "vm"])).unwrap(), Command::Screen("vm".into()));
    assert_eq!(
        parse(&s(&["app", "vm", "notepad.exe"])).unwrap(),
        Command::App { machine: "vm".into(), program: "notepad.exe".into(), start_menu: false, json: false }
    );
    assert_eq!(
        parse(&s(&["ssh", "vm", "--user", "dev", "--port", "2222", "--", "uname", "-a"])).unwrap(),
        Command::Ssh {
            machine: "vm".into(),
            user: Some("dev".into()),
            port: Some(2222),
            command: s(&["uname", "-a"]),
            force_tty: false,
        }
    );
    assert_eq!(
        parse(&s(&["shell", "vm"])).unwrap(),
        Command::Ssh { machine: "vm".into(), user: None, port: None, command: vec![], force_tty: true }
    );
    assert_eq!(
        parse(&s(&["forward", "vm", "list"])).unwrap(),
        Command::Forward { machine: "vm".into(), action: ForwardAction::List, json: false }
    );
    assert_eq!(
        parse(&s(&["forward", "vm", "auto"])).unwrap(),
        Command::Forward { machine: "vm".into(), action: ForwardAction::Auto, json: false }
    );
    assert!(matches!(
        parse(&s(&["lens", "compare", "a.json", "--with", "b.json", "--json"])).unwrap(),
        Command::Lens(crate::cli::lens_tool::LensCommand::Compare(_))
    ));
    assert!(matches!(
        parse(&s(&[
            "lens",
            "image-diff",
            "ref.png",
            "act.png",
            "--tolerance",
            "4",
            "--out",
            "d.png",
            "--force"
        ]))
        .unwrap(),
        Command::Lens(crate::cli::lens_tool::LensCommand::ImageDiff(_))
    ));
    assert!(matches!(
        parse(&s(&["lens", "picture", "vm", "shot.png", "--force"])).unwrap(),
        Command::Lens(crate::cli::lens_tool::LensCommand::Picture(_))
    ));
}
