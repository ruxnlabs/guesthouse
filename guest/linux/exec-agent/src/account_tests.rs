use super::*;
use std::fs;
use std::path::PathBuf;

fn file_with(name: &str, text: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("exec-agent-{}-{name}", std::process::id()));
    fs::write(&path, text).unwrap();
    path
}

fn user(name: &str, uid: u32) -> User {
    User { name: name.into(), uid, gid: 100, home: "/home/x".into(), shell: "/bin/sh".into() }
}

#[test]
fn names_that_could_mean_something_else_are_refused() {
    for name in ["desk", "ana", "_svc", "Ana.B-2_c", &"x".repeat(32)] {
        assert!(is_user_name(name), "{name}");
    }
    let wrong =
        ["", "root", "0", "1000", "-u", ".", "a/b", "a b", "a:b", "a\nb", "a\0", "zoë", &"x".repeat(33)];
    for name in wrong {
        assert!(!is_user_name(name), "{name:?}");
    }
}

#[test]
fn the_account_file_is_read_as_the_guests_scripts_read_it() {
    for (text, name) in [
        ("user=ana\n", Some("ana")),
        ("# user=eve\nshell=x\nuser=ana\nuser=bob\n", Some("ana")),
        ("user=\n", None),
        ("", None),
    ] {
        let path = file_with("read", text);
        assert_eq!(read_name(&path).unwrap().as_deref(), name, "{text:?}");
        fs::remove_file(path).unwrap();
    }
    assert_eq!(read_name(Path::new("/no/such/file")).unwrap(), None);
}

#[test]
fn the_mac_desktop_user_file_is_read_and_validated() {
    for (text, name) in [("ana\n", Some("ana")), ("ana\r\n", Some("ana")), ("\n", None), ("", None)] {
        let path = file_with("desktop-user", text);
        assert_eq!(read_desktop_user(&path).unwrap().as_deref(), name, "{text:?}");
        fs::remove_file(path).unwrap();
    }
    assert_eq!(read_desktop_user(Path::new("/no/such/file")).unwrap(), None);
    for (number, text) in ["root\n", "ana b\n", "0\n"].into_iter().enumerate() {
        let path = file_with(&format!("desktop-wrong-{number}"), text);
        assert!(read_desktop_user(&path).is_err(), "{text:?}");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_wrong_name_in_the_account_file_is_no_reason_to_take_another() {
    for (number, text) in ["user=root\n", "user=ana b\n", "user=0\n"].into_iter().enumerate() {
        let path = file_with(&format!("wrong-{number}"), text);
        assert!(find(false, None, &path).is_err(), "{text:?}");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_user_with_roots_number_is_never_taken_for_another() {
    assert!(matches!(identity(&user("toor", 0), vec![0]), Err(NoAccount::IsRoot(_))));
    let to = identity(&user("ana", 1000), vec![100, 27]).unwrap();
    assert_eq!(to, Identity { uid: 1000, gid: 100, groups: vec![100, 27] });
}

#[test]
fn a_user_that_isnt_there_is_an_error_and_not_root() {
    let error =
        find(false, Some("nobody-has-this-name"), Path::new("/no/such/file")).unwrap_err().to_string();
    assert!(error.contains("nobody-has-this-name"), "{error}");
}

#[test]
fn an_agent_without_roots_rights_runs_commands_as_its_own_user_only() {
    let own_uid = sys::effective_uid();
    if own_uid == ROOT_UID {
        return;
    }
    let none = Path::new("/no/such/file");
    let own = find(false, None, none).unwrap();
    assert_eq!((own.user.uid, &own.change_to), (own_uid, &None));
    let name = own.user.name.to_str().unwrap();
    assert_eq!(find(false, Some(name), none).unwrap().user.uid, own_uid);

    let other = find(false, Some("daemon"), none).unwrap_err().to_string();
    assert!(other.contains("root"), "{other}");
    let admin = find(true, None, none).unwrap_err().to_string();
    assert_eq!(admin, "admin execution requires the agent to run as root");
}

#[test]
fn a_root_agent_gives_up_root_for_a_plain_command_and_keeps_it_for_an_admins() {
    if sys::effective_uid() != ROOT_UID {
        return;
    }
    let none = Path::new("/no/such/file");
    let plain = find(false, Some("daemon"), none).unwrap();
    let to = plain.change_to.unwrap();
    assert_ne!(to.uid, ROOT_UID);
    assert!(to.groups.contains(&to.gid));
    assert_eq!(find(true, None, none).unwrap().change_to, None);
}

#[test]
fn the_environment_is_the_users_and_nothing_of_the_agents() {
    let account = Account { user: user("ana", 1000), change_to: None };
    let names = account.environment().map(|(name, _)| name);
    assert_eq!(names, ["HOME", "USER", "LOGNAME", "SHELL", "PATH"]);
    let [(_, home), (_, name), ..] = account.environment();
    assert_eq!((home, name), ("/home/x".into(), "ana".into()));
}
