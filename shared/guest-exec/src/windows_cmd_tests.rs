use super::*;

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

/// Takes a command line apart by the rules Microsoft documents for `CommandLineToArgvW`.
fn taken_apart(line: &str) -> Vec<String> {
    let mut letters = line.chars().peekable();
    // The program: up to the next quote if it starts with one, and otherwise up to a blank.
    let quoted = letters.next_if_eq(&'"').is_some();
    let ends = |letter: &char| if quoted { *letter == '"' } else { matches!(letter, ' ' | '\t') };
    let mut args = vec![String::new()];
    while let Some(letter) = letters.next_if(|letter| !ends(letter)) {
        args[0].push(letter);
    }
    letters.next();
    loop {
        while letters.next_if(|letter| matches!(letter, ' ' | '\t')).is_some() {}
        if letters.peek().is_none() {
            return args;
        }
        let (mut arg, mut in_quotes) = (String::new(), false);
        while let Some(letter) = letters.next_if(|letter| in_quotes || !matches!(letter, ' ' | '\t')) {
            match letter {
                '\\' => {
                    let mut backslashes = 1;
                    while letters.next_if_eq(&'\\').is_some() {
                        backslashes += 1;
                    }
                    if letters.peek() == Some(&'"') {
                        arg.extend(std::iter::repeat_n('\\', backslashes / 2));
                        if backslashes % 2 == 1 {
                            arg.extend(letters.next());
                        }
                    } else {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                    }
                }
                '"' if in_quotes && letters.next_if_eq(&'"').is_some() => arg.push('"'),
                '"' => in_quotes = !in_quotes,
                letter => arg.push(letter),
            }
        }
        args.push(arg);
    }
}

fn assert_round_trip(program: &str, args: &[String]) {
    let line = build_windows_command_line(program, args).unwrap();
    let expected: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    assert_eq!(taken_apart(&line), expected, "{line}");
}

#[test]
fn quotes_are_put_only_where_they_are_needed() {
    for (arg, quoted) in [
        ("plain", "plain"),
        (r"C:\a\b\", r"C:\a\b\"),
        ("", r#""""#),
        ("a b", r#""a b""#),
        ("a\tb", "\"a\tb\""),
        (r"C:\a b\", r#""C:\a b\\""#),
        (r#"say "hi""#, r#""say \"hi\"""#),
        (r#"a\"b"#, r#""a\\\"b""#),
        (r#"a\\"b\"#, r#""a\\\\\"b\\""#),
        (r"a\\b c", r#""a\\b c""#),
    ] {
        assert_eq!(quote_windows_arg(arg), quoted);
    }
}

#[test]
fn what_goes_in_comes_out_again() {
    let args = [
        "",
        " ",
        "a b",
        "\"",
        "\"\"",
        "\\",
        "\\\\",
        "\\\"",
        "a\\\\\"b",
        r"C:\Program Files\",
        r"\\server\share\",
        "tab\there",
        "line\nbreak",
        "Übung €uro 😀",
        "-x=\"a b\"",
        "%PATH% ^ & | <>",
    ];
    assert_round_trip(r"C:\Program Files\tool\tool.exe", &words(&args));
    assert_round_trip("C:\\ends with a backslash\\", &words(&["next"]));
    assert_round_trip("tool.exe", &[]);
}

#[test]
fn every_short_argument_of_the_awkward_letters_comes_out_again() {
    const LETTERS: [char; 5] = ['\\', '"', ' ', 'a', 'ü'];
    let mut args = vec![String::new()];
    let mut longest = args.clone();
    for _ in 0..5 {
        longest = longest.iter().flat_map(|arg| LETTERS.map(|letter| format!("{arg}{letter}"))).collect();
        args.extend(longest.iter().cloned());
    }
    for pair in args.windows(2) {
        assert_round_trip("a.exe", pair);
    }
}

#[test]
fn a_command_line_has_room_for_its_zero_and_no_more() {
    // Two quotes around the program, and a blank.
    let around = "\"a.exe\" ".len();
    let fits = WINDOWS_CMD_LINE_LIMIT_UTF16 - 1 - around;
    let line = build_windows_command_line("a.exe", &["x".repeat(fits)]).unwrap();
    assert_eq!(line.len(), WINDOWS_CMD_LINE_LIMIT_UTF16 - 1);
    let units = WINDOWS_CMD_LINE_LIMIT_UTF16;
    let too_long = Err(CommandLineError::TooLong { units });
    assert_eq!(build_windows_command_line("a.exe", &["x".repeat(fits + 1)]), too_long);
    // Outside the first plane a character takes two units, however many bytes it has.
    assert!(build_windows_command_line("a.exe", &["😀".repeat(fits / 2)]).is_ok());
    assert!(build_windows_command_line("a.exe", &["😀".repeat(fits / 2 + 1)]).is_err());
}

#[test]
fn what_no_command_line_can_say_is_refused() {
    assert_eq!(build_windows_command_line("a\"b", &[]), Err(CommandLineError::QuoteInProgram));
    assert_eq!(build_windows_command_line("a\0", &[]), Err(CommandLineError::Zero));
    assert_eq!(build_windows_command_line("a", &words(&["b\0"])), Err(CommandLineError::Zero));
}

#[test]
fn a_batch_file_is_known_by_its_extension() {
    for batch in ["a.cmd", "A.CMD", r"C:\x\b.Bat", "a.b.bat", "a.bat.", "a.cmd . ", "c:a.cmd", "/x/a.cmd"] {
        assert!(is_batch_extension(batch), "{batch}");
    }
    for other in ["a.exe", "cmd", "bat", "a.cmdx", r"C:\x.cmd\tool.exe", r"C:\x.cmd\tool", "", "a.cmd.exe"] {
        assert!(!is_batch_extension(other), "{other}");
    }
}

/// What is found of `program` in a guest with these files.
fn found(program: &str, files: &[&str]) -> Result<String, ProgramError> {
    let folders = words(&[r"C:\Windows\System32\", "", r"C:\Program Files\nodejs"]);
    let is_file = |path: &str| files.iter().any(|file| file.eq_ignore_ascii_case(path));
    resolve_windows_program_pure(program, &folders, DEFAULT_PATHEXT, is_file)
}

#[test]
fn a_batch_file_is_refused_with_what_to_type_instead() {
    let npm = [r"C:\Program Files\nodejs\npm", r"C:\Program Files\nodejs\npm.cmd"];
    for (program, files) in [
        ("npm", &npm[..]),
        ("npm.CMD", &npm),
        ("gone.bat", &[]),
        (r"C:\my tools\x.bat", &[]),
        (r"C:\tools\x", &[r"C:\tools\x.bat"]),
    ] {
        let error = found(program, files).unwrap_err();
        assert_eq!((&error, error.error()), (&ProgramError::Batch, ExecError::StartFailed), "{program}");
        assert!(error.to_string().contains("use cmd.exe /d /c npm test"), "{error}");
    }
}

#[test]
fn debug_shows_no_name_of_a_program() {
    let secret = "hunter2";
    for program in [secret.to_owned(), format!("{secret}.bat")] {
        let error = found(&program, &[]).unwrap_err();
        assert!(!format!("{error:?} {error:#?}").contains(secret));
    }
    assert!(!ProgramError::Batch.to_string().contains(secret));
}

#[test]
fn a_program_is_found_folder_by_folder_and_by_pathext() {
    let node = r"C:\Program Files\nodejs\node.exe";
    assert_eq!(found("node", &[node]), Ok(r"C:\Program Files\nodejs\node.EXE".into()));
    assert_eq!(found("node.exe", &[node]), Ok(node.into()));
    assert_eq!(found(node, &[node]), Ok(node.into()));
    // `.EXE` comes before `.CMD` in one folder, and an earlier folder before a later one.
    let both = [r"C:\Program Files\nodejs\a.exe", r"C:\Program Files\nodejs\a.cmd"];
    assert!(found("a", &both).is_ok());
    let earlier = [r"C:\Program Files\nodejs\a.exe", r"C:\Windows\System32\a.cmd"];
    assert!(matches!(found("a", &earlier), Err(ProgramError::Batch)));
    // A dot in the name isn't always an extension.
    let python = r"C:\Windows\System32\python3.12.exe";
    assert_eq!(found("python3.12", &[python]), Ok(r"C:\Windows\System32\python3.12.EXE".into()));
}

#[test]
fn a_program_that_isnt_there_isnt_found() {
    for (program, files) in [
        ("tool", &[][..]),
        ("tool", &[r"C:\Windows\System32\tool"]),
        ("", &[r"C:\Windows\System32\.exe"]),
        (r"sub\tool", &[r"C:\Windows\System32\sub\tool.exe"]),
    ] {
        let error = found(program, files).unwrap_err();
        assert_eq!(error, ProgramError::NotFound { program: program.into() });
        assert_eq!(error.error(), ExecError::StartFailed);
    }
}
