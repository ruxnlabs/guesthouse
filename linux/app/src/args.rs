//! What the program was started to do, from its arguments and the variable the AppImage sets.

use guesthouse_app_core::screen::FORWARDED;
use guesthouse_app_core::screen::app_request::AppRequest;
use std::path::PathBuf;

/// The variable the AppImage sets for its install run (`AppRun.sh`).
pub const INSTALL_VARIABLE: &str = "GUESTHOUSE_INSTALL_FROM";
/// What the autostart file gives the app, to say a login started it.
pub const AT_LOGIN: &str = "--at-login";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// The AppImage's install window, from this payload folder. It is still the GTK app's.
    Install(PathBuf),
    /// `--app-windows ...` and `--app ...`: the screen program's, which earlier launcher entries name
    /// this program for.
    Screen(Vec<String>),
    /// The app. A second start hands `request` to the one that runs.
    App { request: AppRequest, at_login: bool },
    /// Arguments that ask for nothing this program does.
    Wrong(String),
}

/// `install_from` is the install variable's value, if it is set.
pub fn read(arguments: &[String], install_from: Option<PathBuf>) -> Launch {
    if let Some(payload) = install_from {
        return Launch::Install(payload);
    }
    if arguments.first().is_some_and(|first| FORWARDED.contains(&first.as_str())) {
        return Launch::Screen(arguments.to_vec());
    }
    match AppRequest::from_arguments(arguments) {
        Some(Ok(request)) => return Launch::App { request, at_login: false },
        Some(Err(usage)) => return Launch::Wrong(usage),
        None => {}
    }
    match arguments {
        [] => Launch::App { request: AppRequest::Window, at_login: false },
        [only] if only == AT_LOGIN => Launch::App { request: AppRequest::Window, at_login: true },
        _ => Launch::Wrong(format!(
            "guesthouse takes no arguments but {AT_LOGIN}, --settings MACHINE_ID and --report (got: {})",
            arguments.join(" ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn the_install_variable_comes_before_any_argument() {
        let launch = read(&words("--at-login"), Some("/tmp/payload".into()));
        assert_eq!(launch, Launch::Install("/tmp/payload".into()));
    }

    #[test]
    fn app_windows_go_to_the_screen_whole() {
        assert_eq!(read(&words("--app-windows w11"), None), Launch::Screen(words("--app-windows w11")));
        let app = words("--app w11 notepad --start-menu");
        assert_eq!(read(&app, None), Launch::Screen(app.clone()));
    }

    #[test]
    fn a_screens_asks_and_a_login_are_the_app() {
        let app = |request, at_login| Launch::App { request, at_login };
        assert_eq!(read(&[], None), app(AppRequest::Window, false));
        assert_eq!(read(&words("--at-login"), None), app(AppRequest::Window, true));
        assert_eq!(read(&words("--settings w11"), None), app(AppRequest::Settings("w11".into()), false));
        assert_eq!(read(&words("--report"), None), app(AppRequest::Report, false));
    }

    #[test]
    fn anything_else_is_said_to_be_wrong() {
        assert!(matches!(read(&words("--settings"), None), Launch::Wrong(_)));
        assert!(matches!(read(&words("--frobnicate"), None), Launch::Wrong(_)));
        assert!(matches!(read(&words("--at-login --report"), None), Launch::Wrong(_)));
    }
}
