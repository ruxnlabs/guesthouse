//! What the Windows app's own cards show: its Hardware, Network, Storage and Sharing.

use guesthouse_ui::{
    HardwareDraftVm, NetworkDraftVm, PortForwardVm, RemoteDeviceVm, SharedFolderVm, SharingVm, SnapshotVm,
    StorageVm,
};

pub fn hardware() -> HardwareDraftVm {
    HardwareDraftVm {
        memory_gb: 16,
        memory_min_gb: 4,
        memory_max_gb: 48,
        cpus: 8,
        cpus_min: 2,
        cpus_max: 24,
        gpu_mode: "Shared".to_owned(),
        gpu_modes: vec!["Shared".to_owned(), "None".to_owned()],
        gpu_name: "NVIDIA GeForce RTX 5090".to_owned(),
        show_dlss: true,
        dlss: true,
        show_tpm: true,
        tpm: true,
        can_edit: true,
        apply_hint: Some("Changes apply at the next start.".to_owned()),
        ..HardwareDraftVm::default()
    }
}

pub fn network() -> NetworkDraftVm {
    NetworkDraftVm {
        enabled: true,
        selected_mode: "shared".to_owned(),
        modes: vec![("shared".to_owned(), "Shared".to_owned()), ("bridged".to_owned(), "Bridged".to_owned())],
        forwards: vec![PortForwardVm {
            id: "tcp-8080".to_owned(),
            protocol: "TCP".to_owned(),
            host_port: "8080".to_owned(),
            guest_port: "80".to_owned(),
        }],
        new_protocol: "TCP".to_owned(),
        can_edit: true,
        ..NetworkDraftVm::default()
    }
}

pub fn storage() -> StorageVm {
    StorageVm {
        can_edit: true,
        shares: vec![SharedFolderVm {
            index: 0,
            name: "Projects".to_owned(),
            host_path: "/home/me/Projects".to_owned(),
            read_only: false,
        }],
        snapshots: vec![SnapshotVm {
            name: "before-update".to_owned(),
            created_label: "Today 12:40".to_owned(),
            size_label: "2.1 GB".to_owned(),
        }],
        can_snapshot: true,
        can_rollback: true,
        disk_gb: 128,
        disk_current_gb: Some(128),
        disk_current_label: "128 GB, 41 GB used".to_owned(),
        can_grow: true,
        disk_folder: "/var/lib/guesthouse-vms/win11".to_owned(),
        can_move: true,
        ..StorageVm::default()
    }
}

pub fn sharing() -> SharingVm {
    SharingVm {
        rv_enabled: true,
        rv_toggle_enabled: true,
        rv_status: "On, one device paired".to_owned(),
        rv_can_unpair: true,
        rv_address: Some("192.168.1.20:7443".to_owned()),
        rv_can_open_pairing: true,
        rv_devices: vec![RemoteDeviceVm {
            fingerprint: "ab:cd:ef".to_owned(),
            name: "iPad".to_owned(),
            line: "Last seen today".to_owned(),
            permissions: vec![
                ("keys".to_owned(), "Keyboard and mouse".to_owned(), true),
                ("audio".to_owned(), "Sound".to_owned(), false),
            ],
        }],
        mcp_can_toggle: true,
        mcp_status: "Off".to_owned(),
        mcp_clients: vec![("Claude Desktop".to_owned(), false)],
        ..SharingVm::default()
    }
}
