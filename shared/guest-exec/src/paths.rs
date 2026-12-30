//! The two sides of `guesthouse-vm cp`, and the check of a name that came from a guest.

use std::fmt;

/// One side of a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpEndpoint {
    /// A file on this PC.
    Local(String),
    /// A file in a guest, whose path goes to the guest as it was typed.
    Remote { vm: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpArgsError {
    BothLocal,
    BothRemote,
    EmptyPath,
    /// It starts with a colon.
    EmptyVm(String),
    /// `C:\file`, `C:/file` or `c:\file`, with no machine before it.
    DriveWithoutVm(String),
}

impl fmt::Display for CpArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BothLocal => {
                f.write_str("One side has to be in a machine, like game-test:C:/work/file.txt.")
            }
            Self::BothRemote => f.write_str("Only one side can be in a machine. Copy to this PC first."),
            Self::EmptyPath => f.write_str("A side of the copy has no path."),
            Self::EmptyVm(text) => write!(f, "There is no machine's name before the colon in {text}."),
            Self::DriveWithoutVm(text) => write!(
                f,
                "{text} is a path on a Windows drive, with no machine before it. Write MACHINE:{text} \
                 for a file in a machine, or ./{text} for one on this PC."
            ),
        }
    }
}

impl std::error::Error for CpArgsError {}

/// Reads one side. This PC runs Linux, where a path has no drive, so the first colon ends a machine's
/// name, and what follows it, a drive's own colon too, is the path in the guest.
///
/// It is a path on this PC instead if a slash comes before the first colon, or there is no colon:
/// `/a:b`, `./a:b` and `a/b:c` are all here.
///
/// A machine is named by its id, which has only small letters, digits and hyphens and can be a single
/// letter. So `a:/tmp/x` is in the machine `a`, and so is `c:/x` in `c`, which is refused later if there
/// is no such machine. What can only be a Windows drive whose machine was left out is refused here:
/// a single capital letter, as in `C:/x`, and a single letter of either case before `:\`, as in `c:\x`.
fn parse_side(text: &str) -> Result<CpEndpoint, CpArgsError> {
    if text.is_empty() {
        return Err(CpArgsError::EmptyPath);
    }
    let Some((vm, path)) = text.split_once(':').filter(|(vm, _)| !vm.contains('/')) else {
        return Ok(CpEndpoint::Local(text.into()));
    };
    if vm.is_empty() {
        return Err(CpArgsError::EmptyVm(text.into()));
    }
    if is_drive(vm, path) {
        return Err(CpArgsError::DriveWithoutVm(text.into()));
    }
    if path.is_empty() {
        return Err(CpArgsError::EmptyPath);
    }
    Ok(CpEndpoint::Remote { vm: vm.into(), path: path.into() })
}

fn is_drive(vm: &str, path: &str) -> bool {
    match vm.as_bytes() {
        [b'A'..=b'Z'] => true,
        [b'a'..=b'z'] => path.starts_with('\\'),
        _ => false,
    }
}

/// The two sides of a copy, of which exactly one is in a machine.
pub fn parse_cp_args(src: &str, dst: &str) -> Result<(CpEndpoint, CpEndpoint), CpArgsError> {
    let sides = (parse_side(src)?, parse_side(dst)?);
    match sides {
        (CpEndpoint::Local(_), CpEndpoint::Local(_)) => Err(CpArgsError::BothLocal),
        (CpEndpoint::Remote { .. }, CpEndpoint::Remote { .. }) => Err(CpArgsError::BothRemote),
        sides => Ok(sides),
    }
}

/// Why a name from a guest isn't used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    /// Nothing at all, or nothing between two slashes.
    Empty,
    /// `.` or `..`, which lead somewhere else.
    Dots,
    /// It starts at a root.
    Absolute,
    /// A slash of either kind in what should be one name.
    Separator,
    /// A drive, or another stream of a file.
    Colon,
    Control,
    /// Windows drops a dot or a space at the end, so the name is another one there.
    DotOrSpaceAtEnd,
    /// `NUL`, `COM1` and the like, with any extension.
    Device,
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "a name in it is empty",
            Self::Dots => "a name in it is . or ..",
            Self::Absolute => "it starts at a root",
            Self::Separator => "the name has a slash in it",
            Self::Colon => "it has a colon in it",
            Self::Control => "it has a control character in it",
            Self::DotOrSpaceAtEnd => "a name in it ends with a dot or a space",
            Self::Device => "a name in it is one of Windows' devices",
        })
    }
}

impl std::error::Error for NameError {}

/// Checks one name of a file that a guest gave, so that it names a file in the folder it is put in,
/// and the same one on Windows and on Linux.
pub fn validate_file_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name == "." || name == ".." {
        return Err(NameError::Dots);
    }
    for letter in name.chars() {
        match letter {
            '/' | '\\' => return Err(NameError::Separator),
            ':' => return Err(NameError::Colon),
            letter if letter.is_control() => return Err(NameError::Control),
            _ => {}
        }
    }
    if name.ends_with(['.', ' ']) {
        return Err(NameError::DotOrSpaceAtEnd);
    }
    if is_device(name) {
        return Err(NameError::Device);
    }
    Ok(())
}

/// Checks a relative path that a guest gave, with slashes of either kind, and answers with its names,
/// to be opened one below the other. The check is of the text only: a link on the way is the business
/// of whoever opens it.
pub fn validate_untrusted_rel_path(path: &str) -> Result<Vec<&str>, NameError> {
    if path.is_empty() {
        return Err(NameError::Empty);
    }
    if path.starts_with(['/', '\\']) {
        return Err(NameError::Absolute);
    }
    path.split(['/', '\\']).map(|name| validate_file_name(name).map(|()| name)).collect()
}

/// Windows goes by what comes before the first dot, without the spaces at its end, in any case.
fn is_device(name: &str) -> bool {
    const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if DEVICES.iter().any(|device| device.eq_ignore_ascii_case(stem)) {
        return true;
    }
    let mut letters = stem.chars();
    // Windows takes the small raised digits for a port's number too.
    let numbered = letters.next_back().is_some_and(|digit| matches!(digit, '1'..='9' | '¹' | '²' | '³'));
    let port = letters.as_str();
    numbered && (port.eq_ignore_ascii_case("COM") || port.eq_ignore_ascii_case("LPT"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(path: &str) -> CpEndpoint {
        CpEndpoint::Local(path.into())
    }

    fn remote(vm: &str, path: &str) -> CpEndpoint {
        CpEndpoint::Remote { vm: vm.into(), path: path.into() }
    }

    #[test]
    fn the_first_colon_ends_the_machines_name() {
        for (text, vm, path) in [
            ("game-test:C:/work/file.txt", "game-test", "C:/work/file.txt"),
            (r"game-test:C:\work\file.txt", "game-test", r"C:\work\file.txt"),
            ("vm:/tmp/a", "vm", "/tmp/a"),
            ("vm:relative", "vm", "relative"),
            ("vm:a:b", "vm", "a:b"),
            ("7:/tmp/a", "7", "/tmp/a"),
            ("a:/tmp/x", "a", "/tmp/x"),
            ("c:/foo", "c", "/foo"),
            ("a:x", "a", "x"),
            ("c:C:/work", "c", "C:/work"),
            (r"c:C:\work", "c", r"C:\work"),
            ("My machine:/tmp/a b", "My machine", "/tmp/a b"),
        ] {
            assert_eq!(parse_cp_args(text, "./here"), Ok((remote(vm, path), local("./here"))), "{text}");
            assert_eq!(parse_cp_args("here", text), Ok((local("here"), remote(vm, path))), "{text}");
        }
    }

    #[test]
    fn a_slash_before_the_colon_or_no_colon_is_a_path_on_this_pc() {
        for text in ["./local", "/abs/local", "../up", "plain.txt", "/a:b", "./C:/work", "a/b:c", "."] {
            assert_eq!(parse_cp_args(text, "vm:/tmp/a"), Ok((local(text), remote("vm", "/tmp/a"))), "{text}");
        }
    }

    #[test]
    fn exactly_one_side_is_in_a_machine() {
        assert_eq!(parse_cp_args("one:/a", "two:/b"), Err(CpArgsError::BothRemote));
        assert_eq!(parse_cp_args("./a", "/b"), Err(CpArgsError::BothLocal));
    }

    #[test]
    fn a_side_with_a_part_missing_is_refused() {
        let here = "./here";
        for (text, error) in [
            ("", CpArgsError::EmptyPath),
            ("vm:", CpArgsError::EmptyPath),
            (":/tmp/a", CpArgsError::EmptyVm(":/tmp/a".into())),
            (":", CpArgsError::EmptyVm(":".into())),
            (r"C:\foo", CpArgsError::DriveWithoutVm(r"C:\foo".into())),
            (r"c:\foo", CpArgsError::DriveWithoutVm(r"c:\foo".into())),
            ("C:/foo", CpArgsError::DriveWithoutVm("C:/foo".into())),
            ("C:foo", CpArgsError::DriveWithoutVm("C:foo".into())),
            ("a:", CpArgsError::EmptyPath),
            ("C:", CpArgsError::DriveWithoutVm("C:".into())),
        ] {
            assert_eq!(parse_cp_args(text, here), Err(error.clone()), "{text}");
            assert_eq!(parse_cp_args(here, text), Err(error), "{text}");
        }
        let said = parse_cp_args("C:/foo", here).unwrap_err().to_string();
        assert!(said.contains("MACHINE:C:/foo") && said.contains("./C:/foo"), "{said}");
    }

    #[test]
    fn ordinary_names_and_paths_pass() {
        for name in
            ["a", "file.txt", ".hidden", "...a", "Übung 1.txt", "CONSOLE", "COM10", "COM", "LPT0", "nul_"]
        {
            assert_eq!(validate_file_name(name), Ok(()), "{name}");
        }
        assert_eq!(validate_untrusted_rel_path("a/b\\c.txt"), Ok(vec!["a", "b", "c.txt"]));
    }

    #[test]
    fn a_name_that_leads_elsewhere_is_refused() {
        for (name, error) in [
            ("", NameError::Empty),
            (".", NameError::Dots),
            ("..", NameError::Dots),
            ("a/b", NameError::Separator),
            (r"a\b", NameError::Separator),
            ("C:", NameError::Colon),
            ("file.txt:hidden", NameError::Colon),
            ("file.txt::$DATA", NameError::Colon),
            ("a\0", NameError::Control),
            ("a\nb", NameError::Control),
            ("a\u{7f}", NameError::Control),
            ("a\u{9b}", NameError::Control),
            ("a.", NameError::DotOrSpaceAtEnd),
            ("a ", NameError::DotOrSpaceAtEnd),
            ("...", NameError::DotOrSpaceAtEnd),
        ] {
            assert_eq!(validate_file_name(name), Err(error), "{name:?}");
        }
    }

    #[test]
    fn a_path_that_leads_elsewhere_is_refused() {
        for (path, error) in [
            ("", NameError::Empty),
            ("/etc/passwd", NameError::Absolute),
            (r"\\server\share", NameError::Absolute),
            (r"C:\Windows", NameError::Colon),
            ("C:relative", NameError::Colon),
            ("../a", NameError::Dots),
            (r"a\..\..\b", NameError::Dots),
            ("a/./b", NameError::Dots),
            ("a//b", NameError::Empty),
            ("a/", NameError::Empty),
            ("a/b:stream", NameError::Colon),
            ("a/NUL/b", NameError::Device),
            ("a /b", NameError::DotOrSpaceAtEnd),
        ] {
            assert_eq!(validate_untrusted_rel_path(path), Err(error), "{path:?}");
        }
    }

    #[test]
    fn a_devices_name_is_refused_in_any_case_and_with_any_extension() {
        let mut names: Vec<String> = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM¹", "LPT³"]
            .map(String::from)
            .into_iter()
            .chain((1..=9).flat_map(|number| [format!("COM{number}"), format!("LPT{number}")]))
            .collect();
        names.extend(names.clone().iter().map(|name| name.to_lowercase()));
        for name in names {
            for name in
                [name.clone(), format!("{name}.txt"), format!("{name}.tar.gz"), format!("{name} .txt")]
            {
                assert_eq!(validate_file_name(&name), Err(NameError::Device), "{name}");
            }
        }
    }
}
