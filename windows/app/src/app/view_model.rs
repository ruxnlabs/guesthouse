//! Maps live backend [`Main`] state into pure [`guesthouse_ui::AppModel`] snapshots.

use guesthouse_basics::words::memory_as_given as say_memory;
use guesthouse_control::{Card, HyperV, Machine, NetworkMode, State, System};
use guesthouse_ui::{
    AppModel, DialogKind, DialogVm, DriveOptionVm, HardwareDraftVm, MachineStatus, MachineVm,
    NetworkDraftVm, NewMachineVm, NewSystemOption, PaletteEntryVm, PaletteVm, PortForwardVm,
    ReportVm, ServiceView, SettingsVm, SharedFolderVm, SharingVm, SnapshotVm, StorageVm, ToastVm,
};

use super::ui_actions::tab_for_section;
use super::{Choice, Main, Page, ReportStage};
use crate::palette;
use crate::preferences::WhenOut;
use crate::remote_view::PairingShown;
use crate::update::Phase;

/// Builds a complete immutable UI snapshot from `main`.
pub fn build(main: &Main) -> AppModel {
    let service = service_view(main);
    let machines: Vec<MachineVm> = main
        .machines()
        .iter()
        .map(|m| machine_vm(main, m))
        .collect();

    let (title_version, news) = (
        main.status()
            .map(|s| format!("v{}", s.version))
            .unwrap_or_else(|| format!("v{}", guesthouse_control::WINDOWS_VERSION)),
        main.news.as_ref().map(|n| n.text.clone()),
    );

    AppModel {
        title_version,
        sidebar_open: main.sidebar_open,
        active_tab: tab_for_section(main.section),
        selected_machine: main.selected.clone().or_else(|| {
            main.machines().first().map(|m| m.name.clone())
        }),
        service,
        machines,
        news,
        more_menu_open: main.more_menu_open,
        theme: main.theme,
        accent: main.accent,
        backdrop: main.backdrop,
        toast: main.news.as_ref().map(|n| ToastVm {
            message: n.text.clone(),
            is_error: n.bad,
        }),
        new_machine: new_machine_vm(main),
        palette: palette_vm(main),
        settings: settings_vm(main),
        report: report_vm(main),
        dialog: dialog_vm(main),
        should_close: main.closing,
    }
}

fn service_view(main: &Main) -> ServiceView {
    match &main.seen {
        Ok(_) => {
            if let Some(m) = main.machine()
                && m.needs_owner
            {
                ServiceView::NeedsOwner {
                    note: format!(
                        "{} has no owner yet. Assign it to your Windows account to inspect or start it.",
                        m.name
                    ),
                    action_label: if main.assigning.as_deref() == Some(&m.name) {
                        "Assigning...".into()
                    } else {
                        "Make Mine".into()
                    },
                    busy: main.assigning.is_some(),
                }
            } else {
                ServiceView::Ready
            }
        }
        Err(reason) if reason.is_empty() => ServiceView::Connecting,
        Err(reason) => ServiceView::ServiceAway {
            reason: reason.clone(),
            retry_label: "Retry Connection".into(),
        },
    }
}

fn machine_vm(main: &Main, m: &Machine) -> MachineVm {
    let is_selected = main.selected.as_deref() == Some(&m.name);
    let dl = if is_selected { super::downloading(&main.log) } else { None };
    let status = match m.state {
        State::Off => MachineStatus::Off,
        State::Starting => MachineStatus::Starting,
        State::Running => MachineStatus::Running,
        State::Stopping | State::StoppingStalled => MachineStatus::Stopping,
        State::Installing => MachineStatus::Installing {
            percent: dl.as_ref().map(|d| (d.done * 100.0).round() as u8),
            label: dl.map(|d| d.what).unwrap_or_else(|| "Installing".into()),
        },
        State::Failed => MachineStatus::NeedsSetup { label: "Needs attention".into() },
    };

    let system_label = match m.system {
        System::Windows => "Windows".to_owned(),
        System::Linux => m
            .desktop
            .map(|d| format!("Linux · {}", super::desktop_name(d)))
            .unwrap_or_else(|| "Linux Server".to_owned()),
    };
    let short_tag = if m.system == System::Windows { "Win" } else { "Lnx" }.to_owned();

    let (gfx_sum, gfx_det) = match (&m.chosen_card, &m.card) {
        (Card::None, _) => ("Disabled".into(), "Display only".into()),
        (_, Some(card)) => (card.clone(), "GPU-PV · Shared".into()),
        (Card::Default, None) => ("Default GPU".into(), "Assigned at start".into()),
        (Card::Named(n), None) => (n.clone(), "Assigned at start".into()),
    };
    let net_sum = match &m.network_mode {
        NetworkMode::Shared => "Shared NAT".into(),
        NetworkMode::Bridged { adapter } => format!("Bridged · {adapter}"),
    };
    let net_det = format!(
        "{} · {} fwds",
        m.address.as_deref().unwrap_or("No IP yet"),
        m.forwards.len()
    );

    let activity_lines: Vec<String> = if is_selected {
        let all: Vec<String> = main.log.iter().map(|l| l.text.clone()).collect();
        all[all.len().saturating_sub(200)..].to_vec()
    } else {
        Vec::new()
    };

    MachineVm {
        name: m.name.clone(),
        system_label,
        short_tag,
        status,
        is_drive: m.drive.is_some(),
        can_start: palette::can_start(m),
        can_stop: palette::can_ask_to_stop(m),
        stop_label: if matches!(m.state, State::Stopping | State::StoppingStalled) {
            "Force Stop".into()
        } else {
            "Shut Down".into()
        },
        can_screen: palette::can_open_screen(m, super::address(m).is_some()),
        graphics_summary: gfx_sum,
        graphics_detail: gfx_det,
        compute_summary: format!("{} · {} vCPU", say_memory(m.memory_mb), m.processors),
        compute_detail: m
            .size_gb
            .map(|gb| format!("Disk {gb} GB max"))
            .unwrap_or_else(|| "Physical drive".into()),
        network_summary: net_sum,
        network_detail: net_det,
        access_summary: if m.remote_view { "Remote View On".into() } else { "Remote View Off".into() },
        access_detail: if m.allow_mcp { "MCP Allowed".into() } else { "MCP Off".into() },
        autostart: main.opens_at_sign_in,
        needs_restart_banner: m.problem.clone().or_else(|| {
            (!main.restart_line_closed && matches!(main.hyper_v(), HyperV::RestartPending))
                .then(|| crate::hyper_v::HOME_LINE.to_owned())
        }),
        install_step: if m.state == State::Installing { m.working.clone() } else { None },
        install_detail: None,
        can_cancel_install: m.state == State::Installing,
        can_eject_installer: false,
        can_reinstall: m.state == State::Off && !m.needs_owner,
        can_delete: m.state == State::Off && !m.needs_owner,
        can_assign_owner: m.needs_owner,
        activity_lines,
        sharing: sharing_vm(main, m),
        hardware: hardware_vm(main, m),
        network: network_vm(main, m),
        storage: storage_vm(main, m),
    }
}

fn sharing_vm(main: &Main, m: &Machine) -> SharingVm {
    let facts = crate::remote_view::Facts {
        running: m.state == State::Running,
        bridged: matches!(m.network_mode, NetworkMode::Bridged { .. }),
        switch: m.remote_view,
        port: m.remote_port,
    };
    let viewing = main.viewing.as_ref().filter(|v| v.machine == m.name);
    let shown = viewing.map(|v| v.shown(&facts));
    let pin = shown.as_ref().and_then(|s| match &s.pairing {
        Some(PairingShown::Waiting { code, .. }) => Some(code.clone()),
        Some(PairingShown::Open { .. }) => Some("Pairing open — enter code on client".into()),
        _ => None,
    });
    let dev = shown
        .as_ref()
        .and_then(|s| s.devices.first())
        .map(|d| d.name.clone());
    let mcp_cfg = if m.allow_mcp {
        let exe = guesthouse_mcp_core::config::find_bundled_mcp(None).unwrap_or_else(|| {
            std::path::PathBuf::from(guesthouse_mcp_core::config::bundled_mcp_binary_name())
        });
        guesthouse_mcp_core::config::mcp_config_json(&exe)
    } else {
        String::new()
    };

    SharingVm {
        rv_enabled: shown.as_ref().is_some_and(|s| s.on),
        rv_toggle_enabled: shown.as_ref().is_none_or(|s| s.switch_enabled),
        rv_status: shown
            .as_ref()
            .map(|s| s.headline.clone())
            .unwrap_or_else(|| "Windows-only".into()),
        rv_pin_code: pin,
        rv_pin_busy: false,
        rv_device_name: dev,
        rv_can_unpair: shown.as_ref().is_some_and(|s| !s.devices.is_empty()),
        rv_address: shown.as_ref().and_then(|s| s.address.clone()),
        rv_note: shown
            .as_ref()
            .and_then(|s| s.refused.clone().or_else(|| s.note.clone())),
        mcp_enabled: m.allow_mcp,
        mcp_can_toggle: !m.needs_owner,
        mcp_status: if m.allow_mcp { "Enabled".into() } else { "Off".into() },
        mcp_config_snippet: mcp_cfg,
        mcp_clients: Vec::new(),
    }
}

fn hardware_vm(main: &Main, m: &Machine) -> HardwareDraftVm {
    let draft = main.draft.as_ref().filter(|d| d.machine == m.name);
    let can_edit = m.state == State::Off && !m.needs_owner;
    let mem_gb = draft
        .and_then(|d| d.memory_mb)
        .map(|mb| (mb / 1024.0).round() as u32)
        .unwrap_or((m.memory_mb / 1024) as u32);
    let cpus = draft
        .and_then(|d| d.processors)
        .map(|c| c.round() as u32)
        .unwrap_or(m.processors);
    let disk_gb = draft
        .and_then(|d| d.size_gb)
        .map(|g| g.round() as u32)
        .or(m.size_gb.map(|g| g as u32))
        .unwrap_or(128);
    let card = draft.map(|d| &d.card).unwrap_or(&m.chosen_card);
    let gpu_mode = match card {
        Card::Default => "Auto".to_owned(),
        Card::None => "None".to_owned(),
        Card::Named(n) => n.clone(),
    };
    let mut gpu_modes = vec!["Auto".to_owned()];
    for c in main.cards() {
        gpu_modes.push(c.name.clone());
    }
    gpu_modes.push("None".to_owned());

    HardwareDraftVm {
        memory_gb: mem_gb,
        memory_min_gb: 2,
        memory_max_gb: 128,
        cpus,
        cpus_min: 1,
        cpus_max: 32,
        disk_gb,
        disk_min_gb: 24,
        disk_max_gb: 1024,
        gpu_mode,
        gpu_modes,
        gpu_name: m.card.clone().unwrap_or_else(|| "Automatic host GPU".into()),
        dirty: draft.is_some_and(|d| d.changed(m)),
        saving: draft.is_some_and(|d| d.saving),
        can_edit,
        apply_hint: draft
            .and_then(|d| d.refused.clone())
            .or_else(|| (!can_edit).then(|| "Turn off the machine to edit hardware.".into())),
    }
}

fn network_vm(main: &Main, m: &Machine) -> NetworkDraftVm {
    let draft = main.draft.as_ref().filter(|d| d.machine == m.name);
    let mode = draft.map(|d| &d.network_mode).unwrap_or(&m.network_mode);
    let selected_mode = match mode {
        NetworkMode::Shared => "shared".to_owned(),
        NetworkMode::Bridged { adapter } => format!("bridged:{adapter}"),
    };
    let mut modes = vec![("shared".to_owned(), "Shared NAT".to_owned())];
    if let Some(bridging) = main.bridging() {
        for adapter in &bridging.adapters {
            modes.push((format!("bridged:{}", adapter.name), adapter.name.clone()));
        }
    }
    let forwards = if let Some(d) = draft {
        d.forwards
            .iter()
            .enumerate()
            .map(|(i, f)| PortForwardVm {
                id: i.to_string(),
                protocol: "tcp".into(),
                host_port: f.host.map(|v| (v.round() as u16).to_string()).unwrap_or_default(),
                guest_port: f.guest.map(|v| (v.round() as u16).to_string()).unwrap_or_default(),
            })
            .collect()
    } else {
        m.forwards
            .iter()
            .enumerate()
            .map(|(i, f)| PortForwardVm {
                id: i.to_string(),
                protocol: "tcp".into(),
                host_port: f.host_port.to_string(),
                guest_port: f.guest_port.to_string(),
            })
            .collect()
    };

    NetworkDraftVm {
        selected_mode,
        modes,
        forwards,
        new_host_port: main.pending_fwd_host.clone(),
        new_guest_port: main.pending_fwd_guest.clone(),
        new_protocol: main.pending_fwd_proto.clone(),
        hyper_v_needed: matches!(main.hyper_v(), HyperV::Off),
        hyper_v_note: main.bridging().and_then(|b| b.reason.clone()),
        hyper_v_busy: main.hyper_v_asking || matches!(main.hyper_v(), HyperV::TurningOn { .. }),
        dirty: draft.is_some_and(|d| d.changed(m)),
        saving: draft.is_some_and(|d| d.saving),
        can_edit: m.state == State::Off && !m.needs_owner,
    }
}

fn storage_vm(main: &Main, m: &Machine) -> StorageVm {
    let draft = main.draft.as_ref().filter(|d| d.machine == m.name);
    let shares = if let Some(d) = draft {
        d.shares
            .iter()
            .enumerate()
            .map(|(i, s)| SharedFolderVm {
                name: format!("Share {}", i + 1),
                host_path: s.folder.clone(),
                read_only: s.read_only,
            })
            .collect()
    } else {
        m.shares
            .iter()
            .enumerate()
            .map(|(i, s)| SharedFolderVm {
                name: format!("Share {}", i + 1),
                host_path: s.folder.display().to_string(),
                read_only: s.read_only,
            })
            .collect()
    };
    let snapshots = m
        .snapshots
        .iter()
        .map(|s| SnapshotVm {
            name: s.label.clone(),
            created_label: if s.current { "Current state".into() } else { format!("ID {}", s.id) },
            size_label: "Snapshot".into(),
        })
        .collect();

    StorageVm {
        shares,
        snapshots,
        snapshot_name_input: if main.selected.as_deref() == Some(&m.name) {
            main.snapshot_label.clone()
        } else {
            String::new()
        },
        snapshot_busy: m.working.is_some(),
        can_snapshot: m.state == State::Off && !m.needs_owner && !main.snapshot_label.trim().is_empty(),
        can_rollback: m.state == State::Off && !m.needs_owner,
        installer_iso: None,
        can_attach_installer: false,
    }
}

fn new_machine_vm(main: &Main) -> NewMachineVm {
    let f = &main.form;
    let system_index = match f.choice {
        Some(Choice::Distro(d)) => match d {
            guesthouse_control::Distro::Ubuntu => 1,
            guesthouse_control::Distro::Debian => 2,
            guesthouse_control::Distro::Fedora => 3,
            guesthouse_control::Distro::Arch => 4,
        },
        Some(Choice::LinuxIso) => 5,
        _ => 0,
    };
    let systems = vec![
        NewSystemOption { id: "windows".into(), label: "Windows".into(), needs_installer: true, hint: "Windows 11/10 ISO".into() },
        NewSystemOption { id: "ubuntu".into(), label: "Ubuntu".into(), needs_installer: false, hint: "Automatic download".into() },
        NewSystemOption { id: "debian".into(), label: "Debian".into(), needs_installer: false, hint: "Automatic download".into() },
        NewSystemOption { id: "fedora".into(), label: "Fedora".into(), needs_installer: false, hint: "Automatic download".into() },
        NewSystemOption { id: "arch".into(), label: "Arch Linux".into(), needs_installer: false, hint: "Automatic download".into() },
        NewSystemOption { id: "linux-iso".into(), label: "Other Linux ISO".into(), needs_installer: true, hint: "Bring your own ISO".into() },
    ];
    let drive_options = match &f.drives {
        Some(Ok(list)) => list
            .iter()
            .filter_map(|d| {
                super::drive_candidate(d).map(|_| DriveOptionVm {
                    id: d.number.to_string(),
                    label: format!("Drive {} · {}", d.number, d.name),
                    busy: d.windows,
                    checked_note: None,
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let error = main.making.as_ref().and_then(|m| m.ended.as_ref().and_then(|e| e.clone()));

    NewMachineVm {
        open: main.page == Page::New,
        name: f.name.clone(),
        system_index,
        systems,
        installer_path: f.image.clone(),
        memory_gb: (f.memory_mb.unwrap_or(8192.0) / 1024.0).round() as u32,
        cpus: f.processors.unwrap_or(4.0).round() as u32,
        disk_gb: f.size_gb.unwrap_or(128.0).round() as u32,
        drive_mode: f.starts_from_drive(),
        selected_drive_id: f.drive.map(|d| d.to_string()),
        drive_options,
        error,
        creating: main.busy(),
    }
}

fn palette_vm(main: &Main) -> PaletteVm {
    let Some(pal) = &main.palette else {
        return PaletteVm::default();
    };
    let (found, _) = main.palette_found();
    let entries = found
        .into_iter()
        .map(|e| PaletteEntryVm {
            key: e.key.clone(),
            group: e.group.heading(),
            title: e.name,
            subtitle: e.hint,
            shortcut: String::new(),
            enabled: true,
        })
        .collect();
    PaletteVm {
        open: true,
        query: pal.query.clone(),
        selected: pal.at,
        entries,
    }
}

fn settings_vm(main: &Main) -> SettingsVm {
    let (update_status, update_action, update_busy) = match &main.updates.phase {
        Phase::NotInstalled => ("Repo build (updates disabled)".into(), None, false),
        Phase::NotLooked => ("Up to date".into(), None, false),
        Phase::Looking => ("Checking for updates...".into(), None, true),
        Phase::Newest { .. } => ("You're up to date".into(), None, false),
        Phase::Newer { latest, .. } => (format!("{} available", latest.version), Some("download".into()), false),
        Phase::Downloading { latest, .. } => (format!("Downloading {}...", latest.version), None, true),
        Phase::Verifying { .. } => ("Verifying download...".into(), None, true),
        Phase::Ready { latest, .. } => (format!("{} ready to install", latest.version), Some("apply".into()), false),
        Phase::Installing { latest } => (format!("Installing {}...", latest.version), None, true),
        Phase::Installed { latest } => (format!("Installed {}", latest.version), None, false),
        Phase::CantTell { why, .. } => (why.words().to_owned(), None, false),
        Phase::Failed { failure, .. } => (failure.words(), Some("download".into()), false),
    };
    SettingsVm {
        open: main.page == Page::AppSettings,
        autostart: main.opens_at_sign_in,
        when_out: if main.preferences.when_out == WhenOut::Tell {
            "tell".into()
        } else {
            "download".into()
        },
        when_out_options: vec![
            ("download".into(), "Download automatically".into()),
            ("tell".into(), "Tell me only".into()),
        ],
        update_status,
        update_action,
        update_busy,
        app_version: format!("Version {}", guesthouse_control::WINDOWS_VERSION),
    }
}

fn report_vm(main: &Main) -> ReportVm {
    let r = &main.report;
    let (stage_label, busy, done_message, error, logs_preview) = match &r.stage {
        ReportStage::Writing { problem } => ("Write details".into(), false, None, problem.clone(), String::new()),
        ReportStage::Preparing => ("Preparing diagnostics...".into(), true, None, None, String::new()),
        ReportStage::Ready(ready) => (
            "Bundle ready".into(),
            ready.sending,
            ready.saved.as_ref().map(|p| format!("Saved to {p}")),
            ready.problem.clone(),
            format!("Archive ready: {}", ready.prepared.archive.display()),
        ),
    };
    ReportVm {
        open: page_is_report(main),
        stage_label,
        note: r.what.clone(),
        logs_preview,
        busy,
        done_message,
        error,
    }
}

fn page_is_report(main: &Main) -> bool {
    main.page == Page::Report
}

fn dialog_vm(main: &Main) -> Option<DialogVm> {
    if let Some(name) = &main.deleting {
        return Some(DialogVm {
            title: format!("Delete {name}?"),
            body: format!("This permanently deletes {name} and its virtual disk."),
            confirm_label: "Delete Machine".into(),
            cancel_label: "Cancel".into(),
            destructive: true,
            confirm_enabled: true,
            kind: DialogKind::DeleteMachine(name.clone()),
        });
    }
    if let Some(ask) = &main.snapshot_ask {
        return Some(DialogVm {
            title: if ask.revert {
                format!("Restore {}?", ask.label)
            } else {
                format!("Delete {}?", ask.label)
            },
            body: if ask.revert {
                format!("Revert {} back to snapshot {}? Later disk changes will be lost.", ask.machine, ask.label)
            } else {
                format!("Permanently delete snapshot {} of {}?", ask.label, ask.machine)
            },
            confirm_label: if ask.revert { "Restore" } else { "Delete" }.into(),
            cancel_label: "Cancel".into(),
            destructive: true,
            confirm_enabled: true,
            kind: DialogKind::RollbackSnapshot {
                machine: ask.machine.clone(),
                snapshot: ask.label.clone(),
            },
        });
    }
    if main.hyper_v_ask {
        return Some(DialogVm {
            title: "Turn on Hyper-V?".into(),
            body: "Bridged networking uses Windows Hyper-V. Enabling it takes a few minutes and requires a restart.".into(),
            confirm_label: "Turn On Hyper-V".into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            confirm_enabled: true,
            kind: DialogKind::RestartComputer,
        });
    }
    if main.restart_ask {
        return Some(DialogVm {
            title: "Restart Windows now?".into(),
            body: "Close your open work first. Any unsaved files will be lost.".into(),
            confirm_label: "Restart Now".into(),
            cancel_label: "Cancel".into(),
            destructive: true,
            confirm_enabled: true,
            kind: DialogKind::RestartComputer,
        });
    }
    if main.install_ask {
        return Some(DialogVm {
            title: "Install update and stop running machines?".into(),
            body: "Installing the update stops the Guesthouse service and shuts down running machines.".into(),
            confirm_label: "Install Update".into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            confirm_enabled: true,
            kind: DialogKind::RestartComputer,
        });
    }
    if let Some(ask) = &main.drive_ask {
        let ready = matches!(ask.plan, Some(Ok(_)));
        let body = match &ask.plan {
            None => "Inspecting drive partitions...".into(),
            Some(Err(why)) => why.clone(),
            Some(Ok(_)) => if ask.remove {
                format!("Remove Guesthouse driver setup from {}?", ask.name)
            } else {
                format!("Configure {} partitions for GPU-PV boot?", ask.name)
            },
        };
        return Some(DialogVm {
            title: if ask.remove { "Remove drive setup?" } else { "Set up drive machine?" }.into(),
            body,
            confirm_label: "Continue".into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            confirm_enabled: ready,
            kind: DialogKind::DriveSetup {
                name: ask.name.clone(),
                take_out: ask.remove,
            },
        });
    }
    if main.bridge_ask {
        return Some(DialogVm {
            title: "Switch to bridged networking?".into(),
            body: "Binding the bridge switch to your network adapter can briefly interrupt host networking.".into(),
            confirm_label: "Save & Bridge".into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            confirm_enabled: true,
            kind: DialogKind::RestartComputer,
        });
    }
    if let Some((_, dev_name)) = main.viewing.as_ref().and_then(|v| v.removing.as_ref()) {
        return Some(DialogVm {
            title: format!("Unpair {dev_name}?"),
            body: "This device will need a new PIN to connect again.".into(),
            confirm_label: "Unpair".into(),
            cancel_label: "Cancel".into(),
            destructive: true,
            confirm_enabled: true,
            kind: DialogKind::UnpairRemoteView(dev_name.clone()),
        });
    }
    None
}
