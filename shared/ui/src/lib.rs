//! Shared GPUI desktop UI for Guesthouse.

#[cfg(windows)]
pub mod components;
#[cfg(windows)]
pub mod modals;
#[cfg(windows)]
pub mod model;
#[cfg(windows)]
pub mod new_machine_modal;
#[cfg(windows)]
pub mod new_machine_sections;
#[cfg(windows)]
pub mod overview;
#[cfg(windows)]
pub mod report_modal;
#[cfg(windows)]
pub mod sidebar;
#[cfg(windows)]
pub mod tab_hardware;
#[cfg(windows)]
pub mod tab_network;
#[cfg(windows)]
pub mod tab_sharing;
#[cfg(windows)]
pub mod tab_storage;
#[cfg(windows)]
pub mod tabs;
#[cfg(windows)]
pub mod text_input;
pub mod theme;
#[cfg(windows)]
pub mod titlebar;
#[cfg(windows)]
pub mod view;
#[cfg(windows)]
pub mod window_placement;

#[cfg(windows)]
pub use gpui::Image as UiImage;
#[cfg(windows)]
pub use model::{
    AppModel, ConsoleVm, CredentialsVm, DialogKind, DialogVm, DriveOptionVm, DrivePartitionVm,
    HardwareDraftVm, MachineStatus, MachineVm, NetworkDraftVm, NewMachineVm, NewSystemOption, PaletteEntryVm,
    PaletteVm, PortForwardVm, RemoteDeviceVm, ReportVm, ServiceView, SettingsVm, SharedFolderVm, SharingVm,
    SnapshotVm, StorageVm, TabId, ToastVm, UiAction,
};
#[cfg(windows)]
pub use std::sync::Arc;
#[cfg(windows)]
pub fn jpeg_image(bytes: Vec<u8>) -> Arc<gpui::Image> {
    Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Jpeg, bytes))
}
#[cfg(windows)]
pub use text_input::TextFieldId;
pub use theme::{AccentColor, BackdropMode, CustomThemeColors, ThemeFlavor};
#[cfg(windows)]
pub use theme::{Palette, resolve_flavor};
#[cfg(windows)]
pub use view::GuesthouseView;

#[cfg(windows)]
use gpui::{AppContext, Application, Focusable, Size, TitlebarOptions, WindowBounds, WindowOptions, px};
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use std::time::Duration;

/// Options controlling the native GPUI window creation and callbacks.
#[cfg(windows)]
pub struct WindowLaunch {
    pub initial: AppModel,
    pub updates: mpsc::Receiver<AppModel>,
    pub on_action: Arc<dyn Fn(UiAction) + Send + Sync>,
    pub on_hwnd: Option<Box<dyn FnOnce(isize) + Send>>,
}

/// Runs the GPUI desktop window loop on the current thread until the window closes.
#[cfg(windows)]
pub fn run_window(launch: WindowLaunch) {
    let WindowLaunch { initial, updates, on_action, mut on_hwnd } = launch;

    Application::new().run(move |cx| {
        let (display_id, bounds) =
            window_placement::centered_window_bounds(Size::new(px(1160.0), px(740.0)), cx);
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
                    ..Default::default()
                },
                |window, cx| {
                    window.set_window_title("Guesthouse");
                    window_placement::place_window_centered_on_cursor_monitor(window, 1160.0, 740.0);
                    if let Some(cb) = on_hwnd.take()
                        && let Some(hwnd) = extract_win32_hwnd(window)
                    {
                        cb(hwnd);
                    }
                    let view = cx.new(|cx| GuesthouseView::new(initial_clone, on_action.clone(), cx));
                    let focus = view.read(cx).focus_handle(cx);
                    window.focus(&focus);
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
                                    view.apply_model(next_model, window);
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
