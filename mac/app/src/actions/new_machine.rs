// SPDX-License-Identifier: GPL-2.0-or-later
//! New Machine modal actions: Install Windows/Linux (`Op::Install`), Use Disk (`create`), Import (`carry`).

use std::path::PathBuf;
use std::thread;

use guesthouse_core::install::plan::Guest;
use guesthouse_core::install::ubuntu::Desktop;
use guesthouse_core::protocol::{Op, Secret as WireSecret};
use guesthouse_core::{carry, create};
use guesthouse_ui::areas::new_machine::{NewMachineAction, NewMachineField};
use guesthouse_ui::{FileFilter, PathKind, PathRequest};

use crate::app::App;
use crate::app::message::AppMsg;
use crate::shell::prefs::keychain_service;
use crate::view_model::devices::host_limits;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacNewKind {
    Windows,
    Linux,
    Disk,
    Import,
}

impl MacNewKind {
    pub const ALL: [Self; 4] = [Self::Windows, Self::Linux, Self::Disk, Self::Import];

    pub fn title(self) -> &'static str {
        match self {
            Self::Windows => "Install Windows",
            Self::Linux => "Install Linux",
            Self::Disk => "Use an Existing Disk",
            Self::Import => "Import .guesthouse Machine",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Self::Windows => "Windows 11 ARM64 with automatic setup & Guesthouse display driver",
            Self::Linux => "Ubuntu, Debian or Fedora ARM64 with Paravirtual Metal GPU",
            Self::Disk => "Create a VM from an existing .img / .raw / .qcow2 disk image",
            Self::Import => "Import an exported .guesthouse bundle",
        }
    }
}

/// What Install Linux installs: one of the core's Linux guests (`Guest::LINUX`) and one of the
/// desktops the core takes for it (`Guest::desktops`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxChoice {
    pub guest: Guest,
    pub desktop: Desktop,
}

impl Default for LinuxChoice {
    /// Ubuntu with GNOME, what the sheet installed before it offered a choice.
    fn default() -> Self {
        Self { guest: Guest::LINUX[0], desktop: Desktop::Gnome }
    }
}

#[derive(Default)]
pub struct NewMachineState {
    pub open: bool,
    pub kind: Option<MacNewKind>,
    pub linux: LinuxChoice,
    pub name: String,
    pub source_path: String,
    pub place: String,
    pub cores: u32,
    pub ram_gb: u32,
    pub disk_gb: u32,
    pub user: String,
    pub password: String,
    pub show_password: bool,
    pub remote_desktop: bool,
    pub ssh: bool,
    pub lean: bool,
    pub creating: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {
    Disc,
    Place,
    ImportBundle,
}

pub fn open(app: &mut App) {
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    app.areas.new_machine = NewMachineState {
        open: true,
        kind: None,
        linux: LinuxChoice::default(),
        name: "Windows 11".into(),
        source_path: String::new(),
        place: String::new(),
        cores: 4,
        ram_gb: 8,
        disk_gb: 64,
        user,
        password: format!("gh-{}", std::process::id()),
        show_password: false,
        remote_desktop: true,
        ssh: false,
        lean: false,
        creating: false,
    };
}

pub fn act(app: &mut App, action: NewMachineAction) {
    let (host_cores, host_mem_mb) = host_limits(app);
    let max_ram = ((host_mem_mb / 1024).saturating_sub(2) as u32).max(2);

    match action {
        NewMachineAction::Pick(idx) => {
            if let Some(&kind) = MacNewKind::ALL.get(idx) {
                if kind == MacNewKind::Import {
                    app.areas.new_machine.open = false;
                    app.choose_paths(
                        PathRequest {
                            title: Some("Import Machine (.guesthouse)".into()),
                            filters: vec![FileFilter {
                                name: "Guesthouse Machine".into(),
                                suffixes: vec!["guesthouse".into()],
                            }],
                            ..PathRequest::new(
                                0,
                                PathKind::Open {
                                    folders: false,
                                    multiple: false,
                                    accept: Some("Import".into()),
                                },
                            )
                        },
                        super::PathFor::NewMachine(PathFor::ImportBundle),
                    );
                    return;
                }
                app.areas.new_machine.kind = Some(kind);
                app.areas.new_machine.name = match kind {
                    MacNewKind::Windows => "Windows 11".into(),
                    MacNewKind::Linux => app.areas.new_machine.linux.guest.title().into(),
                    MacNewKind::Disk => "Custom VM".into(),
                    MacNewKind::Import => unreachable!(),
                };
            }
        }
        NewMachineAction::ChooseSystem(n) => choose_system(&mut app.areas.new_machine, n),
        NewMachineAction::ChooseDesktop(n) => {
            let st = &mut app.areas.new_machine;
            if st.kind == Some(MacNewKind::Linux)
                && !st.creating
                && let Some(&desktop) = st.linux.guest.desktops().get(n)
            {
                st.linux.desktop = desktop;
            }
        }
        // Linux is downloaded when no file is chosen: Download goes back to that.
        NewMachineAction::DownloadDisc if app.areas.new_machine.kind == Some(MacNewKind::Linux) => {
            app.areas.new_machine.source_path.clear();
        }
        NewMachineAction::Back => app.areas.new_machine.kind = None,
        NewMachineAction::Cancel => app.areas.new_machine.open = false,
        NewMachineAction::ChooseDisc => {
            app.choose_paths(
                PathRequest::new(
                    0,
                    PathKind::Open { folders: false, multiple: false, accept: Some("Choose".into()) },
                ),
                super::PathFor::NewMachine(PathFor::Disc),
            );
        }
        NewMachineAction::ChoosePlace => {
            app.choose_paths(
                PathRequest::new(
                    0,
                    PathKind::Open { folders: true, multiple: false, accept: Some("Choose Folder".into()) },
                ),
                super::PathFor::NewMachine(PathFor::Place),
            );
        }
        NewMachineAction::KeepPlace => app.areas.new_machine.place.clear(),
        NewMachineAction::Cores(delta) => {
            let st = &mut app.areas.new_machine;
            st.cores = st.cores.saturating_add_signed(delta).clamp(1, host_cores.max(2));
        }
        NewMachineAction::Ram(delta) => {
            let st = &mut app.areas.new_machine;
            st.ram_gb = st.ram_gb.saturating_add_signed(delta).clamp(2, max_ram);
        }
        NewMachineAction::Disk(delta) => {
            let st = &mut app.areas.new_machine;
            st.disk_gb = st.disk_gb.saturating_add_signed(delta).clamp(16, 1024);
        }
        NewMachineAction::ToggleRemoteDesktop => {
            app.areas.new_machine.remote_desktop = !app.areas.new_machine.remote_desktop;
        }
        NewMachineAction::ToggleSsh => {
            app.areas.new_machine.ssh = !app.areas.new_machine.ssh;
        }
        NewMachineAction::TogglePassword => {
            app.areas.new_machine.show_password = !app.areas.new_machine.show_password;
        }
        NewMachineAction::ToggleLean => {
            app.areas.new_machine.lean = !app.areas.new_machine.lean;
        }
        NewMachineAction::Create => submit_create(app),
        _ => {}
    }
}

/// Install Linux's system: the name follows it until the person typed one of their own, a file
/// chosen for another system is let go, and a desktop the new one does not take becomes its first.
fn choose_system(st: &mut NewMachineState, n: usize) {
    let Some(&guest) = Guest::LINUX.get(n) else { return };
    if st.kind != Some(MacNewKind::Linux) || st.creating || guest == st.linux.guest {
        return;
    }
    if st.name.trim() == st.linux.guest.title() {
        st.name = guest.title().into();
    }
    st.source_path.clear();
    st.linux.guest = guest;
    let desktops = guest.desktops();
    if !desktops.contains(&st.linux.desktop) {
        st.linux.desktop = desktops[0];
    }
}

fn submit_create(app: &mut App) {
    let dir = app.machines_dir();
    let st = &app.areas.new_machine;
    let Some(kind) = st.kind else { return };
    if let Some(err) = create::name_problem(&dir, None, st.name.trim()) {
        app.set_toast(err, true);
        return;
    }

    match kind {
        MacNewKind::Windows | MacNewKind::Linux => {
            let pw = st.password.trim();
            if !pw.is_empty() && !st.user.trim().is_empty() {
                app.shell.keychain_save(
                    keychain_service(app.custom_support_dir),
                    st.user.trim(),
                    &format!("Guesthouse — {}", st.name.trim()),
                    pw,
                );
            }
            let file = (!st.source_path.is_empty()).then(|| st.source_path.clone());
            let disk_folder = (!st.place.is_empty()).then(|| st.place.clone());
            let guest = if kind == MacNewKind::Windows { Guest::Windows } else { st.linux.guest };
            let qemu =
                app.resolved_tool(guesthouse_core::tools::Tool::PvgQemu).or_else(|| app.resolved_qemu());
            let pvg_host = app.resolved_tool(guesthouse_core::tools::Tool::PvgHost);
            app.agent.send(Op::Install {
                name: st.name.trim().to_string(),
                guest: guest.name().into(),
                file,
                qemu,
                pvg_host,
                driver_dir: None,
                cores: Some(st.cores),
                memory_mb: Some(u64::from(st.ram_gb) * 1024),
                disk_gb: Some(u64::from(st.disk_gb)),
                desktop: (kind == MacNewKind::Linux).then(|| st.linux.desktop.word().into()),
                account: (!st.user.trim().is_empty()).then(|| st.user.trim().to_string()),
                password: (!pw.is_empty()).then(|| WireSecret(pw.to_string())),
                remote_desktop: Some(st.remote_desktop),
                ssh: Some(st.ssh),
                disk_folder,
                lean: Some(st.lean),
            });
            app.areas.new_machine.open = false;
            app.set_toast("Starting installation…", false);
        }
        MacNewKind::Disk => {
            let (host_cores, host_mem_mb) = host_limits(app);
            let fw_code = PathBuf::from("/opt/homebrew/share/qemu/edk2-aarch64-code.fd");
            let fw_vars = PathBuf::from("/opt/homebrew/share/qemu/edk2-arm-vars.fd");
            let req = create::NewMachine {
                name: st.name.trim().to_string(),
                cores: st.cores,
                memory_mb: u64::from(st.ram_gb) * 1024,
                disk: PathBuf::from(&st.source_path),
                firmware_code: fw_code,
                firmware_vars: fw_vars,
                disk_folder: (!st.place.is_empty()).then(|| PathBuf::from(&st.place)),
                host_memory_mb: host_mem_mb,
                host_cores,
            };
            match create::create(&dir, &req) {
                Ok(id) => {
                    app.areas.new_machine.open = false;
                    app.selected = Some(id);
                    app.reload_machines();
                    app.set_toast("Created machine", false);
                }
                Err(errs) => app.set_toast(errs.join("; "), true),
            }
        }
        MacNewKind::Import => {}
    }
}

pub fn set_field(app: &mut App, field: NewMachineField, value: String) {
    match field {
        NewMachineField::Name => app.areas.new_machine.name = value,
        NewMachineField::User => app.areas.new_machine.user = value,
        NewMachineField::Password => app.areas.new_machine.password = value,
    }
}

pub fn chosen_path(app: &mut App, target: PathFor, paths: Vec<PathBuf>) {
    let Some(first) = paths.into_iter().next() else {
        return;
    };
    match target {
        PathFor::Disc => {
            app.areas.new_machine.source_path = first.to_string_lossy().into_owned();
        }
        PathFor::Place => {
            app.areas.new_machine.place = first.to_string_lossy().into_owned();
        }
        PathFor::ImportBundle => {
            let dir = app.machines_dir();
            let tx = app.tx.clone();
            thread::Builder::new()
                .name("import-bundle".into())
                .spawn(move || {
                    let res = carry::import(&dir, &first, None, None)
                        .map(|new_id| Some(format!("Imported '{new_id}'")));
                    let _ = tx.send(AppMsg::JobFinished {
                        label: "Import".into(),
                        machine: None,
                        install_info: None,
                        result: res,
                    });
                })
                .ok();
        }
    }
}
