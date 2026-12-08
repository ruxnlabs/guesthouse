//! The Network area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). Its jobs never run in a preview, so what the
//! host and Remote View would say is set here.

use super::{Stage, on, set_state};
use crate::actions::network::facts::Facts;
use crate::actions::network::remote::ViewState;
use crate::app::App;
use guesthouse_app_core::card_share::look::{CardShare, GpuTime, MachineShare, OnCard};
use guesthouse_app_core::card_share::whole_card::WholeCard;
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::network::{Forward, Mode, Protocol};
use guesthouse_app_core::remote_access::Access;
use guesthouse_app_core::tasks::State;
use guesthouse_remote_view_core::share::{DeviceInfo, Permissions, ShareInfo, ShareState};
use guesthouse_ui::areas::network::NetworkField;
use guesthouse_ui::areas::placement::CardId;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STAGES: &[Stage] = &[
    ("network", |app| network(app, false)),
    // Running, on the tab of Remote View and Remote Access, which a running machine fills.
    ("network-running", |app| {
        network(app, true);
        app.tab = on(CardId::RemoteView);
    }),
    ("network-bridged", |app| {
        network(app, false);
        change(app, |machine| {
            machine.network_mode = Mode::Bridged;
            machine.bridge = "br0".into();
            machine.mac = "52:54:00:4e:21:7a".into();
        });
        let facts = app.areas.network.facts.get_mut("w11").expect("facts");
        facts.mode = Some(Mode::Bridged);
        facts.bridge = "br0".into();
        facts.bridge_problems = vec!["There is no bridge named br0 on this PC.".into()];
        facts.bridge_advice = "Make br0 with enp5s0 in it, with NetworkManager.".into();
        facts.bridge_commands = Some("nmcli connection add type bridge ifname br0 con-name br0".into());
        app.areas.network.bridge_help_open = true;
    }),
    ("network-adding", |app| {
        network(app, false);
        app.areas.network.adding = Some(("w11".into(), Protocol::Tcp));
        app.areas
            .network
            .typed
            .insert(("w11".into(), guesthouse_ui::areas::network::NetworkField::ForwardHost), "8080".into());
    }),
    // Ubuntu runs with host port 8080 forwarded, which the row says as it is typed.
    ("network-clash", |app| {
        network(app, false);
        app.areas.network.adding = Some(("w11".into(), Protocol::Tcp));
        for (field, value) in [(NetworkField::ForwardHost, "8080"), (NetworkField::ForwardGuest, "80")] {
            app.areas.network.typed.insert(("w11".into(), field), value.into());
        }
        let mut ubuntu = app.entry("ubuntu").expect("ubuntu").machine.clone();
        ubuntu.forwards.push(guesthouse_app_core::network::Forward::new(Protocol::Tcp, 8080, 80));
        if let Some(facts) = app.areas.network.facts.get_mut("w11") {
            facts.beside = Some((vec![ubuntu], 1024));
        }
    }),
    ("network-devices", |app| {
        network(app, false);
        app.tab = on(CardId::Sharing);
        change(app, |machine| machine.share = "/home/me/Shared".into());
    }),
    ("network-advanced", |app| {
        network(app, false);
        app.tab = on(CardId::NetworkAdvanced);
    }),
    ("network-overview", |app| {
        network(app, true);
        app.tab = on(CardId::Token);
        app.areas.network.facts.get_mut("w11").expect("facts").token_missing = true;
        app.areas.network.cards = vec![CardShare {
            card: OnCard { maker: GpuMaker::Nvidia, pci: Some("0000:01:00.0".into()) },
            name: "NVIDIA GeForce RTX 5090".into(),
            whole: WholeCard {
                load_percent: Some(37),
                video_percent: Some(4),
                memory_used_bytes: Some(9 << 30),
                memory_total_bytes: Some(32 << 30),
            },
            per_process: true,
            machines: vec![MachineShare {
                name: "Windows 11".into(),
                time: GpuTime::Engines([("graphics".to_owned(), 31), ("video".to_owned(), 3)].into()),
                video: None,
                card_bytes: Some(6 << 30),
            }],
        }];
    }),
    ("network-card-share", |app| {
        network(app, true);
        app.tab = on(CardId::CardShare);
        app.areas.network.facts.get_mut("w11").expect("facts").token_missing = true;
        app.areas.network.cards = vec![CardShare {
            card: OnCard { maker: GpuMaker::Nvidia, pci: Some("0000:01:00.0".into()) },
            name: "NVIDIA GeForce RTX 5090".into(),
            whole: WholeCard {
                load_percent: Some(37),
                video_percent: Some(4),
                memory_used_bytes: Some(9 << 30),
                memory_total_bytes: Some(32 << 30),
            },
            per_process: true,
            machines: vec![MachineShare {
                name: "Windows 11".into(),
                time: GpuTime::Engines([("graphics".to_owned(), 31), ("video".to_owned(), 3)].into()),
                video: None,
                card_bytes: Some(6 << 30),
            }],
        }];
    }),
];

fn change(app: &mut App, change: impl FnOnce(&mut guesthouse_app_core::machine::Machine)) {
    change(&mut app.entry_mut("w11").expect("w11").machine);
}

fn network(app: &mut App, running: bool) {
    app.tab = on(CardId::NetworkMode);
    if running {
        set_state(app, "w11", State::Running);
    }
    change(app, |machine| {
        machine.forwards =
            vec![Forward::new(Protocol::Tcp, 2222, 22), Forward::new(Protocol::Tcp, 13389, 3389)];
    });
    let machine = app.entry("w11").expect("w11").machine.clone();
    let facts = Facts {
        bridge: machine.bridge.clone(),
        mode: Some(machine.network_mode),
        interfaces: vec!["enp5s0".into(), "wg0".into()],
        passt: true,
        access: Access { remote_desktop: Some(true), ssh: Some(false) },
        lan: Some("192.168.1.20".into()),
        share_address: None,
        ..Facts::default()
    };
    app.areas.network.facts.insert("w11".into(), facts);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64);
    let device = |name: &str, fingerprint: &str, connected: bool| DeviceInfo {
        fingerprint: fingerprint.into(),
        name: name.into(),
        connected,
        permissions: Permissions {
            input: true,
            clipboard: connected,
            files: false,
            ..Permissions::default()
        },
    };
    let info = ShareInfo {
        machine: machine.name.clone(),
        state: if running { ShareState::Listening } else { ShareState::default() },
        port: running.then_some(7300),
        fingerprint: running.then(|| "SHA256:3f9c0a7be41d55e2a8c6f0b1d9e7a4c2".into()),
        pairing: running,
        pairing_until_ms: running.then_some(now + 95_000),
        devices: vec![device("Pixel 9", "aa11bb22cc33", running), device("iPad", "dd44ee55ff66", false)],
        ..ShareInfo::default()
    };
    app.areas
        .network
        .views
        .insert("w11".into(), ViewState { info: Some(info), allowed: true, ..ViewState::default() });
}
