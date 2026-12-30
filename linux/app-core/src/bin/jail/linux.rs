use guesthouse_jail::launch::{Guard, Launch};
use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::ExitCode;

pub fn main() -> ExitCode {
    let mut words: Vec<OsString> = env::args_os().skip(1).collect();
    if words.first().is_some_and(|word| word == "--await-storage-owner") {
        // The supervisor records this process by its kernel credentials before it becomes
        // QSD. A supervisor lost before then leaves no process holding the disk open.
        let mut go = [0];
        let mut hello = io::stdout().lock();
        if hello.write_all(&[1]).and_then(|_| hello.flush()).is_err()
            || io::stdin().read_exact(&mut go).is_err()
            || go != [1]
        {
            return ExitCode::FAILURE;
        }
        words.remove(0);
    }
    if let Some(guard) = Guard::parse(&words) {
        return match guard.and_then(|guard| guard.run().map_err(|error| error.to_string())) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("guesthouse-jail: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let error = match Launch::parse(words) {
        Ok(launch) => launch.run().to_string(),
        Err(error) => error,
    };
    eprintln!("guesthouse-jail: {error}");
    ExitCode::FAILURE
}
