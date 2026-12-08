//! Shared GPUI desktop UI for Guesthouse.

#[cfg(target_os = "linux")]
mod activation;
#[cfg(any(windows, target_os = "linux"))]
pub mod areas;
#[cfg(target_os = "linux")]
mod blur;
#[cfg(target_os = "linux")]
mod client_frame;
#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(any(windows, target_os = "linux"))]
pub mod components;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(any(windows, target_os = "linux"))]
mod fields;
#[cfg(target_os = "linux")]
mod file_chooser;
#[cfg(any(windows, target_os = "linux"))]
mod line_edit;
#[cfg(any(windows, target_os = "linux"))]
pub mod modals;
#[cfg(any(windows, target_os = "linux"))]
pub mod model;
#[cfg(any(windows, target_os = "linux"))]
pub mod new_machine_modal;
#[cfg(any(windows, target_os = "linux"))]
pub mod new_machine_sections;
#[cfg(any(windows, target_os = "linux"))]
pub mod overview;
#[cfg(any(windows, target_os = "linux"))]
pub mod report_modal;
#[cfg(any(windows, target_os = "linux"))]
pub mod setup;
#[cfg(any(windows, target_os = "linux"))]
pub mod sidebar;
#[cfg(any(windows, target_os = "linux"))]
pub mod tab_hardware;
#[cfg(any(windows, target_os = "linux"))]
pub mod tab_network;
#[cfg(any(windows, target_os = "linux"))]
pub mod tab_sharing;
#[cfg(any(windows, target_os = "linux"))]
pub mod tab_storage;
#[cfg(any(windows, target_os = "linux"))]
pub mod tabs;
#[cfg(any(windows, target_os = "linux"))]
mod text_field;
#[cfg(any(windows, target_os = "linux"))]
pub mod text_input;
pub mod theme;
#[cfg(any(windows, target_os = "linux"))]
pub mod titlebar;
#[cfg(any(windows, target_os = "linux"))]
pub mod view;
#[cfg(any(windows, target_os = "linux"))]
pub mod window_buttons;
#[cfg(target_os = "linux")]
mod window_check;
#[cfg(any(windows, target_os = "linux"))]
pub mod window_placement;

#[cfg(any(windows, target_os = "linux"))]
pub use gpui::Image as UiImage;
#[cfg(any(windows, target_os = "linux"))]
pub use model::{
    AppModel, ConsoleVm, CredentialsVm, DialogKind, DialogVm, DriveOptionVm, DrivePartitionVm, FileFilter,
    HardwareDraftVm, HostText, MachineStatus, MachineVm, NetworkDraftVm, NewMachineVm, NewSystemOption,
    PaletteEntryVm, PaletteVm, PathKind, PathRequest, PortForwardVm, RemoteDeviceVm, ReportVm, ServiceView,
    SettingsVm, SharedFolderVm, SharingVm, SnapshotVm, StorageVm, TabId, ToastVm, UiAction,
};
#[cfg(any(windows, target_os = "linux"))]
pub use std::sync::Arc;
#[cfg(any(windows, target_os = "linux"))]
pub fn jpeg_image(bytes: Vec<u8>) -> Arc<gpui::Image> {
    Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Jpeg, bytes))
}
/// A PNG, such as the thumbnail a Linux screen leaves, as an image the window can draw.
#[cfg(any(windows, target_os = "linux"))]
pub fn png_image(bytes: Vec<u8>) -> Arc<gpui::Image> {
    Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, bytes))
}
/// Whether the desktop says it blurs behind a see-through window, for a host's default backdrop.
#[cfg(target_os = "linux")]
pub use desktop::blur_offered;
#[cfg(any(windows, target_os = "linux"))]
pub use text_input::TextFieldId;
pub use theme::{AccentColor, BackdropMode, CustomThemeColors, ThemeFlavor};
#[cfg(any(windows, target_os = "linux"))]
pub use theme::{Palette, resolve_flavor};
#[cfg(any(windows, target_os = "linux"))]
pub use view::GuesthouseView;

#[cfg(any(windows, target_os = "linux"))]
use gpui::{AppContext, Application, Focusable, Size, TitlebarOptions, WindowBounds, WindowOptions, px};
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(any(windows, target_os = "linux"))]
use std::sync::mpsc;
#[cfg(any(windows, target_os = "linux"))]
use std::time::Duration;

/// Options controlling the native GPUI window creation and callbacks.
#[cfg(any(windows, target_os = "linux"))]
pub struct WindowLaunch {
    pub initial: AppModel,
    pub updates: mpsc::Receiver<AppModel>,
    pub on_action: Arc<dyn Fn(UiAction) + Send + Sync>,
    #[cfg(windows)]
    pub on_hwnd: Option<Box<dyn FnOnce(isize) + Send>>,
}

/// Why the window can't open here.
#[derive(Debug)]
pub enum NoWindow {
    /// Neither `WAYLAND_DISPLAY` nor `DISPLAY` is set.
    NoDisplay,
    /// The display named doesn't answer.
    NoCompositor(String),
    /// No Vulkan device that can draw to a window: no driver, or none for this GPU.
    NoVulkan(String),
}

impl std::fmt::Display for NoWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDisplay => {
                write!(f, "no display to open the window on (neither WAYLAND_DISPLAY nor DISPLAY is set)")
            }
            Self::NoCompositor(why) => write!(f, "can't reach the display: {why}"),
            Self::NoVulkan(why) => write!(
                f,
                "no Vulkan device can draw the window ({why}); the window draws with Vulkan, so this \
                 PC needs a Vulkan driver for its GPU (Mesa's, or the GPU maker's)"
            ),
        }
    }
}

impl std::error::Error for NoWindow {}

/// Whether `run_window` can open its window here. Call it first: where it can't, GPUI panics, and
/// this says why instead. On Linux it asks for the display and a Vulkan device as GPUI will, which
/// costs about 0.2 s at start (measured on a desktop with two GPUs); on Windows it is always `Ok`.
#[cfg(any(windows, target_os = "linux"))]
pub fn check_window() -> Result<(), NoWindow> {
    #[cfg(target_os = "linux")]
    return window_check::check();
    #[cfg(windows)]
    Ok(())
}

/// Runs the GPUI desktop window loop on the current thread until the window closes.
#[cfg(any(windows, target_os = "linux"))]
pub fn run_window(launch: WindowLaunch) {
    #[cfg(windows)]
    let WindowLaunch { initial, updates, on_action, mut on_hwnd } = launch;
    #[cfg(target_os = "linux")]
    let WindowLaunch { initial, updates, on_action } = launch;

    Application::new().run(move |cx| {
        let (display_id, bounds) =
            window_placement::centered_window_bounds(Size::new(px(1160.0), px(740.0)), cx);
        // The backdrop is drawn as chosen. Whether the compositor says it blurs only decides what the
        // Settings sheet says about it.
        #[cfg(target_os = "linux")]
        let blur = desktop::blur_offered();
        #[cfg(windows)]
        let blur = true;
        let backdrop = initial.backdrop.window_background();
        let initial_clone = initial.clone();

        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Guesthouse".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    window_background: backdrop,
                    display_id,
                    window_min_size: Some(Size::new(px(900.0), px(580.0))),
                    // The compositor draws no frame: the app draws its own (client_frame.rs).
                    #[cfg(target_os = "linux")]
                    window_decorations: Some(gpui::WindowDecorations::Client),
                    // The GTK app's id, which the desktop file and the icon are named by.
                    #[cfg(target_os = "linux")]
                    app_id: Some("io.github.xnixy.Guesthouse".into()),
                    ..Default::default()
                },
                |window, cx| {
                    window.set_window_title("Guesthouse");
                    window_placement::place_window_centered_on_cursor_monitor(window, 1160.0, 740.0);
                    #[cfg(windows)]
                    if let Some(cb) = on_hwnd.take()
                        && let Some(hwnd) = extract_win32_hwnd(window)
                    {
                        cb(hwnd);
                    }
                    let view = cx.new(|cx| {
                        let mut view = GuesthouseView::new(initial_clone, on_action.clone(), cx);
                        view.blur = blur;
                        view.model = view.tidy_model(view.model.clone());
                        view
                    });
                    #[cfg(target_os = "linux")]
                    follow_button_layout(&view, cx);
                    let focus = view.read(cx).focus_handle(cx);
                    window.focus(&focus);
                    // The desktop's light or dark comes from the settings portal after the first
                    // frame, and again whenever it changes: the System theme has to draw again then.
                    #[cfg(target_os = "linux")]
                    view.update(cx, |_, cx| {
                        cx.observe_window_appearance(window, |_, window, _| window.refresh()).detach();
                    });
                    view
                },
            )
            .expect("open Guesthouse GPUI window");

        let _ = window.update(cx, |_, window, cx| {
            let entity = cx.entity().clone();
            window
                .spawn(cx, async move |cx| {
                    loop {
                        let mut latest = None;
                        let mut disconnected = false;
                        loop {
                            match updates.try_recv() {
                                Ok(model) => latest = Some(model),
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => {
                                    disconnected = true;
                                    break;
                                }
                            }
                        }

                        if let Some(next_model) = latest {
                            let _ = cx.update(|window, app| {
                                entity.update(app, |view, view_cx| {
                                    view.apply_model(next_model, window, view_cx);
                                    view_cx.notify();
                                });
                            });
                        }

                        if disconnected {
                            break;
                        }
                        cx.background_executor().timer(Duration::from_millis(16)).await;
                    }
                })
                .detach();
        });
        cx.activate(true);
    });
}

#[cfg(windows)]
fn extract_win32_hwnd(window: &gpui::Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// The titlebar's buttons follow the desktop's layout, from the Settings portal, and its changes.
/// With no portal, or none within a second, they are minimize, maximize and close on the right.
#[cfg(target_os = "linux")]
fn follow_button_layout(view: &gpui::Entity<GuesthouseView>, cx: &mut gpui::App) {
    use window_buttons::ButtonLayout;
    view.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| {
            desktop::watch_button_layout(|layout| {
                let _ = this.update(cx, |view, cx| {
                    view.buttons = Some(ButtonLayout::parse(&layout));
                    cx.notify();
                });
            })
            .await;
            let _ = this.update(cx, |view, cx| {
                view.buttons.get_or_insert_with(ButtonLayout::default);
                cx.notify();
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = this.update(cx, |view, cx| {
                if view.buttons.is_none() {
                    view.buttons = Some(ButtonLayout::default());
                    cx.notify();
                }
            });
        })
        .detach();
    });
}
