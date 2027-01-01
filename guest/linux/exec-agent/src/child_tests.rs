use super::*;

#[test]
fn an_exit_code_is_the_programs_or_tells_the_signal() {
    let code = |raw| exit_code(ExitStatus::from_raw(raw));
    assert_eq!(code(0), (0, None));
    assert_eq!(code(7 << 8), (7, None));
    assert_eq!(code(255 << 8), (255, None));
    assert_eq!(code(libc::SIGKILL), (137, Some(libc::SIGKILL)));
    // With a core dump, which isn't part of the number.
    assert_eq!(code(libc::SIGSEGV | 0x80), (139, Some(libc::SIGSEGV)));
}

#[test]
fn every_step_that_can_fail_says_which_it_was() {
    let steps = [Step::JoinCgroup, Step::StartSession, Step::ChangeUser, Step::ChangeFolder];
    let mut said: Vec<_> = steps.iter().map(|step| Step::failure(Some(*step as u8))).collect();
    said.push(Step::failure(None));
    said.sort_unstable();
    said.dedup();
    assert_eq!(said.len(), steps.len() + 1);
}

#[test]
fn a_command_is_looked_for_where_a_shell_would() {
    let found = |command, search_path: &str| {
        let places = places(command, search_path.as_bytes()).unwrap();
        places.into_iter().map(|place| String::from_utf8(place).unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(found("ls", "/usr/bin:/bin"), ["/usr/bin/ls", "/bin/ls"]);
    // An empty folder is the one the command starts in.
    assert_eq!(found("ls", "/bin::"), ["/bin/ls", "ls", "ls"]);
    for command in ["/bin/ls", "./ls", "bin/ls"] {
        assert_eq!(found(command, "/usr/bin"), [command]);
    }
    assert!(places("", b"/bin").is_err());
    assert!(places(&"x".repeat(256), b"/bin").is_err());
}
