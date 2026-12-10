//! The desktop's file chooser on Linux, asked through the FileChooser portal directly, with the
//! title and the kinds of file the request names and the window as its parent, as the GTK app's
//! `gtk::FileDialog` asked it. GPUI 0.2.2's own prompts ask the same portal, with no title of ours,
//! no filter and no parent, so they are no way round a portal that isn't there: when it can't be
//! asked, or fails, the user is told what is missing.

use crate::model::{FileFilter, PathKind, PathRequest};
use ashpd::WindowIdentifier;
use ashpd::desktop::file_chooser::{self, OpenFileRequest, SaveFileRequest};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::path::PathBuf;

/// The window a chooser belongs to, by its handles on the desktop's display. They are the window's
/// own and live as long as it does; the portal is given a name for it, never the handles.
#[derive(Clone, Copy)]
pub(crate) struct Parent {
    window: RawWindowHandle,
    display: RawDisplayHandle,
}

impl Parent {
    pub(crate) fn of(window: &gpui::Window) -> Option<Self> {
        // GPUI picks its platform by this; its X11 window panics when asked for its handles, so a
        // chooser on X11 goes with no parent.
        if gpui::guess_compositor() != "Wayland" {
            return None;
        }
        let handle = HasWindowHandle::window_handle(window).ok()?.as_raw();
        let display = HasDisplayHandle::display_handle(window).ok()?.as_raw();
        Some(Self { window: handle, display })
    }
}

/// What came of asking.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// What was chosen; nothing when the chooser was closed.
    Chosen(Vec<PathBuf>),
    /// No chooser was shown, and why, in words for the user.
    Failed(String),
}

/// What a desktop with no file chooser portal is told: what Guesthouse asks, and what answers it.
pub(crate) const NO_PORTAL: &str = "A file chooser couldn't be opened on this desktop: it needs \
     xdg-desktop-portal and a backend for it, such as xdg-desktop-portal-gnome, -kde or -gtk.";

/// The words for a failed request: no portal, or what the portal said.
fn failed(error: &ashpd::Error) -> Answer {
    let said = error.to_string();
    // A bus with no portal on it answers with D-Bus's own words, wrapped in the portal's error.
    let no_portal = matches!(error, ashpd::Error::PortalNotFound(_) | ashpd::Error::Zbus(_))
        || ["ServiceUnknown", "NameHasNoOwner", "not provided by any .service files"]
            .iter()
            .any(|words| said.contains(words));
    Answer::Failed(if no_portal {
        NO_PORTAL.to_owned()
    } else {
        format!("The desktop's file chooser failed: {said}.")
    })
}

/// The title a chooser gets: the request's, else GPUI's own words.
pub(crate) fn title(request: &PathRequest) -> &str {
    match (&request.title, &request.kind) {
        (Some(title), _) => title,
        (None, PathKind::Open { folders: true, .. }) => "Open Folder",
        (None, PathKind::Open { .. }) => "Open File",
        (None, PathKind::Save { .. }) => "Save File",
    }
}

/// The portal's glob for a file name ending: any case, as GTK's `add_suffix` makes it ("iso" is
/// `*.[iI][sS][oO]`), so a disc named `WIN11.ISO` is offered too.
pub(crate) fn glob(suffix: &str) -> String {
    let letters: String = suffix
        .chars()
        .map(|letter| match (letter.to_lowercase().next(), letter.to_uppercase().next()) {
            (Some(lower), Some(upper)) if lower != upper => format!("[{lower}{upper}]"),
            _ => letter.to_string(),
        })
        .collect();
    format!("*.{letters}")
}

fn portal_filter(filter: &FileFilter) -> file_chooser::FileFilter {
    filter
        .suffixes
        .iter()
        .fold(file_chooser::FileFilter::new(&filter.name), |portal, suffix| portal.glob(&glob(suffix)))
}

/// Asks the portal for `request`, as a modal chooser over `parent`.
pub(crate) async fn ask(parent: Option<Parent>, request: PathRequest) -> Answer {
    let identifier = match parent {
        Some(parent) => WindowIdentifier::from_raw_handle(&parent.window, Some(&parent.display)).await,
        None => None,
    };
    let filters: Vec<_> = request.filters.iter().map(portal_filter).collect();
    let first = filters.first().cloned();
    let title = title(&request);
    let sent = match &request.kind {
        PathKind::Open { folders, multiple, accept } => {
            OpenFileRequest::default()
                .identifier(identifier)
                .modal(true)
                .title(title)
                .accept_label(accept.as_deref())
                .multiple(*multiple)
                .directory(*folders)
                .filters(filters)
                .current_filter(first)
                .send()
                .await
        }
        PathKind::Save { folder, name } => {
            let Ok(asking) = SaveFileRequest::default()
                .identifier(identifier)
                .modal(true)
                .title(title)
                .current_name(name.as_deref())
                .filters(filters)
                .current_filter(first)
                .current_folder::<&std::path::Path>(Some(folder.as_path()))
            else {
                return Answer::Failed(NO_PORTAL.to_owned());
            };
            asking.send().await
        }
    };
    let sent = match sent {
        Ok(sent) => sent,
        Err(error) => return failed(&error),
    };
    // Closed or cancelled is nothing chosen, as GPUI's prompt answers it.
    let files = match sent.response() {
        Ok(files) => files.uris().to_vec(),
        Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => Vec::new(),
        Err(error) => return failed(&error),
    };
    Answer::Chosen(
        files.iter().filter_map(|uri| url::Url::parse(uri.as_str()).ok()?.to_file_path().ok()).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(folders: bool) -> PathKind {
        PathKind::Open { folders, multiple: false, accept: None }
    }

    #[test]
    fn a_bus_without_the_portal_says_what_is_missing() {
        let error = ashpd::Error::Portal(ashpd::PortalError::ZBus(ashpd::zbus::Error::Failure(
            "org.freedesktop.zbus.Error: The name org.freedesktop.portal.Desktop was not provided by any .service files"
                .to_owned(),
        )));
        assert_eq!(failed(&error), Answer::Failed(NO_PORTAL.to_owned()));
    }

    #[test]
    fn a_suffix_matches_in_any_case() {
        assert_eq!(glob("iso"), "*.[iI][sS][oO]");
        assert_eq!(glob("qcow2"), "*.[qQ][cC][oO][wW]2");
        assert_eq!(glob("guesthouse"), "*.[gG][uU][eE][sS][tT][hH][oO][uU][sS][eE]");
    }

    #[test]
    fn a_chooser_has_the_requests_title_or_gpuis_own() {
        let mut request = PathRequest::new(1, open(false));
        assert_eq!(title(&request), "Open File");
        request.kind = open(true);
        assert_eq!(title(&request), "Open Folder");
        request.kind = PathKind::Save { folder: "/home".into(), name: None };
        assert_eq!(title(&request), "Save File");
        request.title = Some("Choose an ISO".to_owned());
        assert_eq!(title(&request), "Choose an ISO");
    }

    #[test]
    fn a_filter_is_its_name_and_a_glob_for_each_ending() {
        let filter = portal_filter(&FileFilter::new("Disc images", "iso"));
        assert_eq!(filter.label(), "Disc images");
        assert_eq!(filter.pattern_filters(), ["*.[iI][sS][oO]"]);
    }
}
