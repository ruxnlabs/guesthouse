//! What the Linux desktop says about how the window should look: the titlebar's button layout,
//! and whether the compositor blurs what is behind a window.
//!
//! GPUI reads neither for an app. It reads the colour scheme and the cursor from the Settings
//! portal, with the same `ashpd` this uses; and it asks for blur on Wayland through the standard
//! `ext-background-effect-v1`, which GNOME's Mutter 51 offers, or KDE's `org_kde_kwin_blur_manager`,
//! and never on X11.

mod compositor;

use futures::StreamExt;

const WM: &str = "org.gnome.desktop.wm.preferences";
const LAYOUT: &str = "button-layout";

/// Calls `apply` with the desktop's button layout (`"appmenu:close"`), then again whenever it
/// changes. Returns at once, without calling it, where there is no Settings portal or no layout.
pub async fn watch_button_layout(mut apply: impl FnMut(String)) {
    let Ok(settings) = ashpd::desktop::settings::Settings::new().await else { return };
    let Ok(first) = settings.read::<String>(WM, LAYOUT).await else { return };
    apply(first);
    let Ok(mut changes) = settings.receive_setting_changed_with_args::<String>(WM, LAYOUT).await else {
        return;
    };
    while let Some(change) = changes.next().await {
        if let Ok(layout) = change {
            apply(layout);
        }
    }
}

/// The standard Wayland protocol for blur behind a window (`ext-background-effect-v1`), and KDE's
/// own. GPUI asks through whichever the compositor offers.
const EXT_BLUR: &str = "ext_background_effect_manager_v1";
const KDE_BLUR: &str = "org_kde_kwin_blur_manager";

/// Whether the desktop says it blurs behind a see-through window: on Wayland, when the compositor
/// offers KDE's blur protocol or the standard one, or when Hyprland or SwayFX are set
/// to blur every window (`compositor.rs`). On X11 GPUI asks for no blur, so only those two count.
/// A desktop can blur without saying so; the window is drawn as chosen either way.
pub fn blur_offered() -> bool {
    let protocol = gpui::guess_compositor() == "Wayland"
        && wayland_globals().is_some_and(|names| {
            names.iter().any(|n| n == EXT_BLUR || n == KDE_BLUR)
        });
    protocol || compositor::compositor_blurs()
}

/// The interface names the Wayland compositor offers, or `None` when it can't be reached.
pub(crate) fn wayland_globals() -> Option<Vec<String>> {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct Listen;
    impl Dispatch<WlRegistry, GlobalListContents> for Listen {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    let conn = Connection::connect_to_env().ok()?;
    let (globals, _queue) = registry_queue_init::<Listen>(&conn).ok()?;
    Some(globals.contents().clone_list().into_iter().map(|g| g.interface).collect())
}
