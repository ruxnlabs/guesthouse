//! A Windows command line, which is one text the started program takes apart again, and the programs
//! that can't be started that way.
//!
//! All of it is plain text in and out, so it is tested on any system.

use crate::result::ExecError;
use std::fmt;

/// The most a command line may be, in UTF-16 units and with the zero that ends it.
pub const WINDOWS_CMD_LINE_LIMIT_UTF16: usize = 32_767;

/// What `PATHEXT` is on a Windows nobody changed, for a guest that has none.
pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandLineError {
    TooLong {
        units: usize,
    },
    /// A zero would end the command line early.
    Zero,
    /// No file's name has a quote in it, and there is no way to write one in a program's name.
    QuoteInProgram,
}

impl fmt::Display for CommandLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { units } => write!(
                f,
                "the command line is {units} characters long, and Windows takes {}",
                WINDOWS_CMD_LINE_LIMIT_UTF16 - 1
            ),
            Self::Zero => f.write_str("the command or an argument has a zero character in it"),
            Self::QuoteInProgram => f.write_str("the program's name has a quote in it"),
        }
    }
}

impl std::error::Error for CommandLineError {}

/// One argument as `CommandLineToArgvW` and the C runtime read it back. Backslashes count as
/// themselves unless a quote follows them, so only those before a quote, and before the one that is
/// added at the end, are doubled.
pub fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty() || arg.contains([' ', '\t', '\n', '\r', '\u{b}', '"']);
    if !needs_quotes {
        return arg.into();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0;
    for letter in arg.chars() {
        match letter {
            '\\' => backslashes += 1,
            '"' => {
                // As many again, and one for the quote.
                quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        quoted.push(letter);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// The whole command line. The program's name is read by a rule of its own, in which a backslash is
/// never special, so it is only put in quotes.
pub fn build_windows_command_line(program: &str, args: &[String]) -> Result<String, CommandLineError> {
    if program.contains('"') {
        return Err(CommandLineError::QuoteInProgram);
    }
    if program.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
        return Err(CommandLineError::Zero);
    }
    let mut line = format!("\"{program}\"");
    for arg in args {
        line.push(' ');
        line.push_str(&quote_windows_arg(arg));
    }
    let units = line.encode_utf16().count();
    if units + 1 > WINDOWS_CMD_LINE_LIMIT_UTF16 {
        return Err(CommandLineError::TooLong { units });
    }
    Ok(line)
}

/// Whether Windows would hand this file to `cmd.exe`, which reads the arguments again by rules of its
/// own, so that no quoting is right for both. The dots and spaces Windows drops at a name's end don't
/// hide it.
pub fn is_batch_extension(program: &str) -> bool {
    extension(program.trim_end_matches(['.', ' ']))
        .is_some_and(|extension| [".cmd", ".bat"].iter().any(|batch| extension.eq_ignore_ascii_case(batch)))
}

/// With its dot, and only that of the path's last name.
fn extension(path: &str) -> Option<&str> {
    let name = path.rfind(['\\', '/', ':']).map_or(path, |at| &path[at + 1..]);
    name.rfind('.').map(|at| &name[at..])
}

/// What to type instead of a batch file. It is an example and not the command as it was typed: that can
/// hold secrets, and a message ends up in logs.
pub const BATCH_HINT: &str =
    "a .cmd or .bat file can't be started by itself: for npm test, use cmd.exe /d /c npm test";

/// Why a program isn't started, in the message of a `start_failed`.
#[derive(Clone, PartialEq, Eq)]
pub enum ProgramError {
    NotFound {
        program: String,
    },
    /// It is a batch file, which [`BATCH_HINT`] says what to do about.
    Batch,
}

/// The name is for the person who typed it, in the message, and not for a log.
impl fmt::Debug for ProgramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound { .. } => "NotFound { program: <redacted> }",
            Self::Batch => "Batch",
        })
    }
}

impl ProgramError {
    pub fn error(&self) -> ExecError {
        ExecError::StartFailed
    }
}

impl fmt::Display for ProgramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { program } => write!(f, "there is no program {program}"),
            Self::Batch => f.write_str(BATCH_HINT),
        }
    }
}

impl std::error::Error for ProgramError {}

/// Finds the program as `cmd.exe` would, folder by folder and in each by `path_ext`, the text of
/// `PATHEXT`. `is_file` is asked whether there is a file, and is the only thing here that isn't text.
///
/// A name with a folder or a drive in it isn't looked for in `folders`. The current folder is only
/// looked in if it is one of them. A name without an extension is never taken as it is: beside
/// `npm.cmd` lies an `npm` for other systems, which Windows can't start.
pub fn resolve_windows_program_pure(
    program: &str,
    folders: &[String],
    path_ext: &str,
    is_file: impl Fn(&str) -> bool,
) -> Result<String, ProgramError> {
    let not_found = || ProgramError::NotFound { program: program.into() };
    // Also when there is no such file, as the hint helps more than hearing that.
    if is_batch_extension(program) {
        return Err(ProgramError::Batch);
    }
    if program.is_empty() {
        return Err(not_found());
    }
    let as_it_is = extension(program).map(|_| "");
    let endings = || as_it_is.into_iter().chain(path_ext.split(';').filter(|ending| !ending.is_empty()));
    let found = if program.contains(['\\', '/', ':']) {
        endings().map(|ending| format!("{program}{ending}")).find(|path| is_file(path))
    } else {
        let folders = folders.iter().map(|folder| folder.trim_end_matches(['\\', '/']));
        folders
            .filter(|folder| !folder.is_empty())
            .flat_map(|folder| endings().map(move |ending| format!("{folder}\\{program}{ending}")))
            .find(|path| is_file(path))
    };
    match found {
        Some(path) if is_batch_extension(&path) => Err(ProgramError::Batch),
        Some(path) => Ok(path),
        None => Err(not_found()),
    }
}

#[cfg(test)]
#[path = "windows_cmd_tests.rs"]
mod tests;
