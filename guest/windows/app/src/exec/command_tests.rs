use super::*;
use guesthouse_guest_exec::windows_cmd::{ProgramError, resolve_windows_program_pure};

const SYSTEM: &str = r"C:\Windows\system32";

fn environment(variables: &[(&str, &str)]) -> Environment {
    let units = |text: &str| text.encode_utf16().collect();
    variables.iter().map(|(name, value)| (units(name), units(value))).collect()
}

fn more(variables: &[(&str, &str)]) -> Vec<(String, String)> {
    variables.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
}

fn entry(id: i32, state: &str) -> SessionEntry {
    SessionEntry { id, state: state.to_owned(), user: r"PC\user".to_owned() }
}

#[test]
fn a_worker_only_knows_the_agents_names() {
    let nonce = "0123456789abcdef0123456789abcdef";
    assert!(is_pipe_name(&pipe_name(nonce)));
    for wrong in [
        nonce.to_owned(),
        pipe_name(""),
        pipe_name(&nonce[1..]),
        pipe_name(&format!("{nonce}0")),
        pipe_name(&nonce.to_uppercase()),
        pipe_name(&format!(r"{}\..", &nonce[3..])),
        format!(r"\\.\pipe\{}", pipe_name(nonce)),
    ] {
        assert!(!is_pipe_name(&wrong), "{wrong}");
    }
}

#[test]
fn a_command_goes_to_a_desktop_and_never_to_session_0() {
    assert_eq!(desktop_session(vec![entry(1, "active"), entry(2, "active")], 2), Some(2));
    assert_eq!(desktop_session(vec![entry(1, "disconnected"), entry(3, "active")], 5), Some(3));
    assert_eq!(desktop_session(vec![entry(4, "disconnected")], -1), Some(4));
    assert_eq!(desktop_session(vec![entry(0, "active"), entry(1, "active")], 0), Some(1));
    assert_eq!(desktop_session(vec![entry(0, "active")], 0), None);
    assert_eq!(desktop_session(Vec::new(), 1), None);
}

/// Whoever waits for a session asks again after the one error and not after the other.
#[test]
fn a_worker_that_a_sign_out_ended_had_no_session() {
    assert_eq!(not_connected("command", Some(0xC000_026B)).0, ExecError::NoDesktopSession);
    // One that is still there, one that ended by itself, and one that couldn't be started with no sign-out.
    for ended_with in [None, Some(1), Some(0xC000_0142)] {
        let (error, why) = not_connected("copy", ended_with);
        assert_eq!(error, ExecError::StartFailed);
        assert_eq!(why, "the copy's worker didn't connect to the agent");
    }
}

#[test]
fn admin_rights_come_from_the_user_or_not_at_all() {
    assert_eq!(admin_token(2, true), Some(AdminToken::Own));
    assert_eq!(admin_token(3, false), Some(AdminToken::Linked));
    assert_eq!(admin_token(1, true), Some(AdminToken::Own));
    assert_eq!(admin_token(1, false), None);
    assert_eq!(admin_token(0, true), None);
}

#[test]
fn a_copy_takes_a_token_without_admin_rights_or_none() {
    use StandardToken::{Linked, Own};
    // The usual one, the one with all rights, and the one without them.
    assert_eq!([1, 2, 3].map(|kind| standard_token(kind, false)), [Some(Own), None, Some(Own)]);
    assert_eq!([1, 2, 3].map(|kind| standard_token(kind, true)), [None, Some(Linked), None]);
    // Of no known kind, whatever else is said of it.
    for elevation in [0, 4, -1, i32::MAX, i32::MIN] {
        for is_elevated in [false, true] {
            assert_eq!(standard_token(elevation, is_elevated), None, "{elevation}");
        }
    }
}

const USER: &str = "S-1-5-21-1-2-3-1001";

fn rights(account: &str, elevation: i32, is_elevated: bool) -> Rights {
    Rights { account: account.to_owned(), elevation, is_elevated }
}

/// Which of two tokens a copy takes. What Windows doesn't say is `None`.
fn taken(own: Option<Rights>, beside: Option<Option<Rights>>) -> Option<(&'static str, String)> {
    let look = |token: &&str| if *token == "own" { own.clone() } else { beside.clone().flatten() };
    unprivileged("own", look, |_| beside.is_some().then_some("beside"))
}

#[test]
fn a_copys_token_is_looked_at_before_it_is_taken() {
    let limited = Some(rights(USER, 3, false));
    let full = Some(rights(USER, 2, true));
    let is = |token| Some((token, USER.to_owned()));
    // A user who is no administrator, and one who is and wasn't asked.
    assert_eq!(taken(Some(rights(USER, 1, false)), None), is("own"));
    assert_eq!(taken(limited.clone(), None), is("own"));
    assert_eq!(taken(limited.clone(), Some(full.clone())), is("own"));
    assert_eq!(taken(full.clone(), Some(limited.clone())), is("beside"));
    // No token is beside it, or nothing is known of the one that is.
    assert_eq!(taken(full.clone(), None), None);
    assert_eq!(taken(full.clone(), Some(None)), None);
    // It has admin rights too, or is somebody else's.
    assert_eq!(taken(full.clone(), Some(full.clone())), None);
    assert_eq!(taken(full.clone(), Some(Some(rights("S-1-5-21-1-2-3-500", 3, false)))), None);
    assert_eq!(taken(full, Some(Some(rights(SYSTEM_SID, 3, false)))), None);
    // Windows splits no rights there, so what is beside it isn't even asked for.
    assert_eq!(taken(Some(rights(USER, 1, true)), Some(limited.clone())), None);
    assert_eq!(taken(None, Some(limited)), None);
}

#[test]
fn a_copys_token_is_of_a_kind_that_has_no_admin_rights() {
    let full = Some(rights(USER, 2, true));
    for elevation in [0, 1, 2, 4, -1] {
        for is_elevated in [false, true] {
            let beside = Some(Some(rights(USER, elevation, is_elevated)));
            assert_eq!(taken(full.clone(), beside), None, "{elevation}");
        }
    }
    assert_eq!(taken(full.clone(), Some(Some(rights(USER, 3, true)))), None);
    let limited = Some(Some(rights(USER, 3, false)));
    assert_eq!(taken(full, limited.clone()), Some(("beside", USER.to_owned())));
    // The user's own is as little taken, and the one beside it isn't either then.
    for elevation in [0, 2, 4, -1] {
        assert_eq!(taken(Some(rights(USER, elevation, false)), limited.clone()), None, "{elevation}");
    }
}

#[test]
fn a_command_has_the_rights_it_was_asked_for_with() {
    let asked = |admin, unprivileged| {
        let args = Vec::new();
        let (command, cwd, env, timeout_ms) = ("whoami.exe".to_owned(), None, Vec::new(), None);
        wanted(&ExecOpen {
            command,
            args,
            cwd,
            env,
            admin,
            unprivileged,
            desktop: false,
            stdin: false,
            timeout_ms,
            lens: None,
        })
    };
    assert_eq!(asked(false, false), Some(Wanted::Usual));
    assert_eq!(asked(true, false), Some(Wanted::Admin));
    assert_eq!(asked(false, true), Some(Wanted::Unprivileged));
    assert_eq!(asked(true, true), None);
}

#[test]
fn an_unprivileged_command_finds_a_token_only_where_windows_splits_the_rights() {
    // With UAC off, or as the built-in administrator, the one token has them all.
    assert_eq!(taken(Some(rights(USER, 1, true)), None), None);
    // With UAC on, whichever of the two the session has.
    let (limited, full) = (Some(rights(USER, 3, false)), Some(rights(USER, 2, true)));
    assert_eq!(taken(limited.clone(), Some(full.clone())).unwrap().0, "own");
    assert_eq!(taken(full, Some(limited)).unwrap().0, "beside");
    // And a user who is no administrator has none to lose.
    assert_eq!(taken(Some(rights(USER, 1, false)), None).unwrap().0, "own");
}

#[test]
fn a_copy_never_runs_as_system() {
    for (elevation, is_elevated) in [(1, false), (1, true), (2, true), (3, false)] {
        let beside = Some(Some(rights(SYSTEM_SID, 3, false)));
        assert_eq!(taken(Some(rights(SYSTEM_SID, elevation, is_elevated)), beside), None);
    }
}

#[test]
fn only_windows_own_console_host_is_one() {
    assert!(is_console_host(r"C:\Windows\System32\conhost.exe", SYSTEM));
    assert!(is_console_host(r"c:\windows\system32\CONHOST.EXE", r"C:\Windows\system32\"));
    assert!(!is_console_host(r"C:\Users\user\conhost.exe", SYSTEM));
    assert!(!is_console_host(r"C:\Windows\System32\cmd.exe", SYSTEM));
}

#[test]
fn a_variable_of_the_command_replaces_the_users_in_any_case() {
    let own = environment(&[("Path", "a"), ("=C:", r"C:\x"), ("überall", "1"), ("TEMP", "t")]);
    let merged = merged_environment(own, &more(&[("PATH", "b"), ("ÜBERALL", "2"), ("path", "c")])).unwrap();
    assert_eq!(merged, environment(&[("=C:", r"C:\x"), ("path", "c"), ("TEMP", "t"), ("ÜBERALL", "2")]));
    assert_eq!(variable(&merged, "PaTh").as_deref(), Some("c"));
    assert_eq!(variable(&merged, "none"), None);
}

#[test]
fn a_variable_that_cant_be_set_is_refused_without_being_named() {
    for wrong in [("", "secret"), ("se=cret", "x"), ("se\0cret", "x"), ("x", "se\0cret")] {
        let why = merged_environment(Vec::new(), &more(&[wrong])).unwrap_err();
        assert!(!why.contains("cret"), "{why}");
    }
    assert!(merged_environment(Vec::new(), &more(&[("x", ""), ("y", "a=b")])).is_ok());
}

#[test]
fn an_environment_ends_with_one_more_zero() {
    let block =
        |variables: &[(&str, &str)]| String::from_utf16(&environment_block(&environment(variables))).unwrap();
    assert_eq!(block(&[("A", "1"), ("B", "")]), "A=1\0B=\0\0");
    assert_eq!(block(&[]), "\0\0");
}

#[test]
fn programs_are_looked_for_in_whole_folders_and_in_the_commands_own_last() {
    let path = r#"C:\Tools;"D:\My Tools";;.;bin;%HOME%\x;\\server\share"#;
    let environment = environment(&[("Path", path)]);
    let folders = search_folders(&environment, SYSTEM, Some(r"E:\work"));
    assert_eq!(folders, [r"C:\Tools", r"D:\My Tools", r"\\server\share", SYSTEM, r"E:\work"]);
    assert_eq!(search_folders(&Vec::new(), SYSTEM, None), [SYSTEM]);
}

#[test]
fn a_program_without_pathext_is_found_by_windows_usual_endings() {
    let find = |command: &str, files: &[&str]| {
        let environment = environment(&[("PATH", r"C:\node")]);
        let folders = search_folders(&environment, SYSTEM, Some(r"E:\work"));
        let is_file = |path: &str| files.iter().any(|file| file.eq_ignore_ascii_case(path));
        resolve_windows_program_pure(
            &from_folder(r"E:\work", command),
            &folders,
            &path_ext(&environment),
            is_file,
        )
    };
    assert_eq!(find("node", &[r"C:\node\node.exe"]).unwrap(), r"C:\node\node.EXE");
    // A file of the command's folder doesn't take the place of the system's.
    let whoami = [r"C:\Windows\system32\whoami.exe", r"E:\work\whoami.exe"];
    assert_eq!(find("whoami", &whoami).unwrap(), r"C:\Windows\system32\whoami.EXE");
    assert_eq!(find("tool", &[r"E:\work\tool.exe"]).unwrap(), r"E:\work\tool.EXE");
    assert_eq!(find(r"bin\tool.exe", &[r"E:\work\bin\tool.exe"]).unwrap(), r"E:\work\bin\tool.exe");
    for batch in ["npm", "npm.CMD", r"bin\build.bat"] {
        let error = find(batch, &[r"C:\node\npm.cmd"]).unwrap_err();
        assert_eq!(error, ProgramError::Batch, "{batch}");
        assert!(error.to_string().contains("use cmd.exe /d /c npm test"));
    }
}

#[test]
fn a_program_that_isnt_started_is_never_named() {
    let folder = r"E:\secret-folder";
    for command in ["secret-tool", r"bin\secret-tool.exe", r"D:\secret-place\secret-tool", ""] {
        let program = from_folder(folder, command);
        let folders = search_folders(&Vec::new(), SYSTEM, Some(folder));
        let error = resolve_windows_program_pure(&program, &folders, ".EXE", |_| false).unwrap_err();
        // The message is the same whatever was asked for, so it holds neither the command nor its folder.
        assert_eq!(program_message(&error), "program not found", "{command}");
    }
    let error = resolve_windows_program_pure(r"E:\secret-folder\npm.cmd", &[], "", |_| true).unwrap_err();
    let message = program_message(&error);
    assert!(message.contains("use cmd.exe /d /c npm test") && !message.contains("secret"), "{message}");
}

#[test]
fn a_path_is_meant_from_the_commands_folder() {
    for (path, whole) in [
        ("tool", "tool"),
        (r"bin\tool", r"C:\work\bin\tool"),
        ("./tool", r"C:\work\./tool"),
        (r"\tool", r"C:\tool"),
        (r"D:\tool", r"D:\tool"),
        ("D:/tool", "D:/tool"),
        (r"\\server\share\tool", r"\\server\share\tool"),
    ] {
        assert_eq!(from_folder(r"C:\work\", path), whole);
    }
    assert_eq!(start_folder(r"C:\Users\user", "src"), r"C:\Users\user\.\src");
    assert_eq!(start_folder(r"C:\Users\user", r"D:\src"), r"D:\src");
}
