// SPDX-License-Identifier: GPL-2.0-or-later
//! New Machine modal view model (Install Windows, Install Linux, Use Existing Disk, Import).

use guesthouse_ui::areas::new_machine::{
    AccessVm, AccountVm, DetailsVm, KindVm, NewMachineArea, NewMachineDialogVm, NumberVm, Secret, SourceRowVm,
};

use crate::actions::new_machine::{MacNewKind, NewMachineState};
use crate::app::App;
use crate::view_model::devices::host_limits;

pub fn fill(app: &App, area: &mut NewMachineArea) {
    let st: &NewMachineState = &app.areas.new_machine;
    if !st.open {
        area.dialog = None;
        return;
    }
    let kinds = MacNewKind::ALL
        .iter()
        .map(|k| KindVm { title: k.title().into(), note: k.note().into(), preview: false })
        .collect();

    let (host_cores, host_mem_mb) = host_limits(app);
    let max_ram = ((host_mem_mb / 1024).saturating_sub(2) as u32).max(2);

    let details = st.kind.map(|kind| {
        let needs_disc = matches!(kind, MacNewKind::Windows | MacNewKind::Linux | MacNewKind::Disk);
        let subtitle = if st.source_path.is_empty() {
            match kind {
                MacNewKind::Windows => "Choose a Windows 11 ARM64 ISO (or leave empty to download)".into(),
                MacNewKind::Linux => "Choose a Linux ARM64 ISO or click Download".into(),
                MacNewKind::Disk => "Choose an existing raw/qcow2 disk image".into(),
                MacNewKind::Import => "Choose a .guesthouse machine bundle".into(),
            }
        } else {
            st.source_path.clone()
        };
        DetailsVm {
            verdict_title: kind.title().into(),
            verdict_text: kind.note().into(),
            disc: needs_disc.then_some(SourceRowVm {
                subtitle,
                can_download: matches!(kind, MacNewKind::Windows | MacNewKind::Linux),
                can_choose: !st.creating,
            }),
            image: None,
            play: None,
            play_note: String::new(),
            play_open: false,
            ready: !st.name.trim().is_empty(),
            name: st.name.clone(),
            cores: NumberVm {
                value: st.cores,
                can_less: st.cores > 1,
                can_more: st.cores < host_cores.max(2),
                subtitle: format!("Up to {host_cores} cores"),
            },
            ram: NumberVm {
                value: st.ram_gb,
                can_less: st.ram_gb > 2,
                can_more: st.ram_gb < max_ram,
                subtitle: format!("Up to {max_ram} GB"),
            },
            disk: NumberVm {
                value: st.disk_gb,
                can_less: st.disk_gb > 16,
                can_more: st.disk_gb < 1024,
                subtitle: "Sparse APFS / raw image".into(),
            },
            place: if st.place.is_empty() {
                "Default (~Library/Application Support/Guesthouse)".into()
            } else {
                st.place.clone()
            },
            can_keep_place: !st.place.is_empty(),
            cards: None,
            driver: None,
            account: matches!(kind, MacNewKind::Windows | MacNewKind::Linux).then(|| AccountVm {
                note: "Windows signs in automatically; password is saved in macOS Keychain.".into(),
                user: st.user.clone(),
                password: Secret(st.password.clone()),
                revealed: st.show_password,
                user_problem: None,
                password_problem: None,
            }),
            access: matches!(kind, MacNewKind::Windows).then(|| AccessVm {
                note: "Configure guest remote access during Windows setup.".into(),
                remote_desktop: st.remote_desktop,
                remote_desktop_note: "Enable RDP on port 3389".into(),
                ssh: st.ssh,
                ssh_note: "Enable OpenSSH Server on port 22".into(),
                can_ssh: true,
            }),
            lean: matches!(kind, MacNewKind::Windows)
                .then(|| (st.lean, "Leave out preinstalled Windows bloatware apps.".into())),
            skip_scanning: None,
            recipes: None,
        }
    });

    let can_create = st.kind.is_some_and(|k| {
        !st.name.trim().is_empty() && !st.creating && (k != MacNewKind::Disk || !st.source_path.is_empty())
    });

    area.dialog = Some(NewMachineDialogVm {
        kinds: st.kind.is_none().then_some(kinds),
        details,
        note: None,
        can_create,
        creating: st.creating,
    });
}
