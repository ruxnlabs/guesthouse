use guesthouse_app_core::actions::run_task_for;
use guesthouse_app_core::capped_log;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::idle;
use guesthouse_app_core::task_for::TaskFor;
use guesthouse_app_core::vm_host::LocalHost;
use std::env;
use std::io::Write;
use std::process::ExitCode;

/// `eprintln` ends the program where the log it goes to is on a full disk.
fn say(text: &dyn std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

pub fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments.first().is_some_and(|word| word == guesthouse_app_core::qcow2::RUN) {
        return match guesthouse_app_core::qcow2::run(&arguments[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                say(&error);
                ExitCode::FAILURE
            }
        };
    }
    if let [word, file, most] = &arguments[..]
        && word == capped_log::KEEP_LOG
    {
        return keep_log(file, most);
    }
    let [action, machine, rest @ ..] = &arguments[..] else {
        say(&"usage: guesthouse-task ACTION MACHINE [ARGUMENT...]");
        return ExitCode::from(2);
    };
    let context = match Context::from_process() {
        Ok(context) => context,
        Err(error) => {
            say(&error);
            return ExitCode::FAILURE;
        }
    };
    context.keep_private();
    if action == guesthouse_app_core::cpu_placement::WATCH {
        return match guesthouse_app_core::cpu_placement::run(&context, machine, rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = guesthouse_app_core::log::write_log(&context, &format!("{action}: {error}"));
                ExitCode::FAILURE
            }
        };
    }
    if action == idle::WATCH_SUBCOMMAND {
        return match idle::run_watcher(&context, machine) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                say(&error);
                ExitCode::FAILURE
            }
        };
    }
    if action == guesthouse_app_core::cpu_scheduling::WATCH {
        return match guesthouse_app_core::cpu_scheduling::run(&context, machine, rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = guesthouse_app_core::log::write_log(&context, &format!("{action}: {error}"));
                ExitCode::FAILURE
            }
        };
    }
    match run_task_for(&context, &LocalHost::new(&context), TaskFor::from_process(), action, machine, rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&error);
            ExitCode::FAILURE
        }
    }
}

/// QEMU's output or a guest's serial port, from standard input into the file, held to its size.
fn keep_log(file: &str, most: &str) -> ExitCode {
    let Ok(most) = most.parse::<u64>() else {
        say(&"usage: guesthouse-task keep-log FILE MOST_BYTES");
        return ExitCode::from(2);
    };
    match capped_log::keep_through_logout(std::io::stdin().lock(), std::path::Path::new(file), most) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&format!("{file}: {error}"));
            ExitCode::FAILURE
        }
    }
}
