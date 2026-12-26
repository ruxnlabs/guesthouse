use super::*;
use crate::machine::load;
use crate::network::Mode;
use crate::remote_access::{Access, NO_OPENSSH, read_access};
use std::path::Path;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

#[test]
fn a_setting_is_changed_and_kept() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(said(&context, "set work cores 1"), ("cores is now 1.\n".to_owned(), Ok(())));
    assert_eq!(said(&context, "set work ram 2").1, Ok(()));
    let machine = load(&context, "work").unwrap();
    assert_eq!((machine.cores, machine.ram_gib), (1, 2));
}

#[test]
fn a_setting_out_of_range_is_refused_with_the_range() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert!(refused(&context, "set work cores 0").starts_with("Cores must be from 1 to "));
    assert!(refused(&context, "set work ram 9999").starts_with("RAM in GiB must be from 1 to "));
    assert_eq!(refused(&context, "set work cores lots"), "cores must be a whole number.");
    assert_eq!(load(&context, "work").unwrap().cores, 8, "a refusal changes nothing");
}

#[test]
fn what_the_app_greys_out_is_refused_on_a_running_machine() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "work", "Office PC", Kind::Plain);
    running(&context, &machine, 40);
    for words in [
        "set work cores 1",
        "set work ram 2",
        "set work network none",
        "set work share none",
        "forward work add tcp 8080 80",
    ] {
        assert_eq!(refused(&context, words), "The VM must be off to change this.", "{words}");
    }
}

#[test]
fn a_setting_a_kind_of_machine_does_not_have_is_refused() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "desk", "Desk", Kind::Linux);
    assert_eq!(refused(&context, "set work vram 1"), "vram is only for a Windows machine with GPU-PV.");
    assert_eq!(
        refused(&context, "set work screen 1920x1080"),
        "screen is only for a Windows machine with GPU-PV or a macOS machine."
    );
    assert_eq!(said(&context, "set desk network none").1, Ok(()));
    assert_eq!(load(&context, "desk").unwrap().network_mode, Mode::None);
    assert_eq!(said(&context, "set desk network nat").1, Ok(()));
    assert_eq!(said(&context, "set desk network off").1, Ok(()));
    assert_eq!(load(&context, "desk").unwrap().network_mode, Mode::None);
    assert_eq!(
        refused(&context, "set desk network bridged"),
        "An Ubuntu machine's network can be nat or none, not bridged."
    );
    assert_eq!(
        refused(&context, "forward desk add tcp 8080 80"),
        "An Ubuntu machine's network is fixed, with its SSH port forwarded."
    );
    assert!(
        refused(&context, "set work colour red")
            .starts_with("There is no setting called colour. They are cores, ram,")
    );
}

#[test]
fn the_network_the_bridge_and_the_shared_folder_are_set_by_the_pages_calls() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(said(&context, "set work network bridged").1, Ok(()));
    let machine = load(&context, "work").unwrap();
    assert_eq!(machine.network_mode, Mode::Bridged);
    assert!(!machine.mac.is_empty(), "a bridged machine gets an address of its own");
    assert_eq!(said(&context, "set work bridge br1").1, Ok(()));
    assert_eq!(load(&context, "work").unwrap().bridge, "br1");
    assert_eq!(refused(&context, "set work network wifi"), "The network is nat, none (or off) or bridged.");
    assert_eq!(said(&context, "set work network off").1, Ok(()));
    assert_eq!(load(&context, "work").unwrap().network_mode, Mode::None);
    assert_eq!(said(&context, "set work network bridged").1, Ok(()));
    assert_eq!(refused(&context, "set work passt on"), "passt is for the NAT network.");
    let folder = scratch.path("home/shared");
    fs::create_dir_all(&folder).unwrap();
    assert_eq!(said(&context, &format!("set work share {}", folder.display())).1, Ok(()));
    assert_eq!(load(&context, "work").unwrap().share, folder.display().to_string());
    assert_eq!(said(&context, "set work share none").1, Ok(()));
    assert_eq!(load(&context, "work").unwrap().share, "");
    assert!(
        refused(&context, &format!("set work share {}", scratch.path("home").display()))
            .starts_with("This folder can't be shared.")
    );
}

#[test]
fn a_mac_keeps_its_screen_for_the_next_start_and_cannot_change_it_while_running() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "mac", "Mac", Kind::Plain);
    machine.opencore = "/d/opencore.qcow2".into();
    machine.save(&context).unwrap();
    let set = "set mac screen 2560x1440";
    assert!(refused(&context, set).contains("newer macOS part"));
    assert!(refused(&context, "set mac refresh 165").contains("newer macOS part"));
    assert_eq!(load(&context, "mac").unwrap().screen, "1920x1080");
    let part = crate::macos_part::folder(&context.paths);
    fs::create_dir_all(&part).unwrap();
    fs::write(part.join("display-modes"), "").unwrap();
    assert_eq!(said(&context, set).1, Ok(()));
    let shown = said(&context, "show mac").0;
    assert!(shown.contains("screen    2560x1440\n"), "{shown}");
    assert!(shown.contains("refresh   60 Hz\n"), "{shown}");
    assert!(refused(&context, "set mac screen 800x600").contains("screen size"));
    for (size, allowed) in
        [("1920x1080", &[60, 90, 120, 144][..]), ("2560x1440", &[60, 90, 120][..]), ("3840x2160", &[60][..])]
    {
        assert_eq!(said(&context, &format!("set mac screen {size}")).1, Ok(()));
        for hz in [30, 60, 90, 100, 120, 144, 165, 240, 360] {
            let cmd = format!("set mac refresh {hz}");
            if allowed.contains(&hz) {
                assert_eq!(said(&context, &cmd).1, Ok(()));
                assert_eq!(load(&context, "mac").unwrap().screen_refresh_hz(), hz);
            } else {
                let before = load(&context, "mac").unwrap().screen_refresh_hz();
                assert!(refused(&context, &cmd).contains(size));
                assert_eq!(load(&context, "mac").unwrap().screen_refresh_hz(), before);
            }
        }
    }
    assert_eq!(said(&context, set).1, Ok(()));
    assert_eq!(load(&context, "mac").unwrap().screen_refresh_hz(), 60);
    for value in ["29", "361", "fast"] {
        assert_eq!(refused(&context, &format!("set mac refresh {value}")), crate::machine::refresh_limits());
    }
    running(&context, &machine, 40);
    assert_eq!(refused(&context, "set mac screen 3840x2160"), "The VM must be off to change this.");
    assert_eq!(refused(&context, "set mac refresh 120"), "The VM must be off to change this.");
    let saved = load(&context, "mac").unwrap();
    assert_eq!(saved.screen, "2560x1440");
    assert_eq!(saved.screen_refresh_hz(), 60);
}

#[test]
fn the_screen_and_the_rate_of_a_windows_machine_are_set() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    assert_eq!(said(&context, "set win screen 2560x1440").1, Ok(()));
    assert_eq!(said(&context, "set win refresh 100").1, Ok(()));
    let machine = load(&context, "win").unwrap();
    assert_eq!((machine.screen.as_str(), machine.refresh_hz), ("2560x1440", 100));
    assert_eq!(
        refused(&context, "set win screen 800x600"),
        "The screen size must be one of 1920x1080, 2560x1440, 3840x2160."
    );
    assert_eq!(refused(&context, "set win refresh fast"), crate::machine::refresh_limits());
}

#[test]
fn a_port_is_forwarded_listed_and_taken_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(
        said(&context, "forward work add tcp 28389 3389"),
        ("Forwarded TCP 28389 to 3389.\n".to_owned(), Ok(()))
    );
    assert!(said(&context, "show work").0.contains("forwards  TCP 28389 to 3389\n"));
    assert!(refused(&context, "forward work add tcp 28389 80").contains("already forwarded"));
    assert_eq!(refused(&context, "forward work add icmp 1 2"), "The protocol is tcp or udp.");
    assert_eq!(refused(&context, "forward work remove tcp 28389 80"), "TCP 28389 to 80 is not forwarded.");
    assert_eq!(said(&context, "forward work remove tcp 28389 3389").1, Ok(()));
    assert!(said(&context, "show work").0.contains("forwards  none\n"));
    assert!(usage_of("forward work toggle tcp 1 2").contains("forward is add or remove, not toggle."));
}

#[test]
fn window_speed_is_on_until_set_off_and_only_a_windows_machine_has_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    assert!(said(&context, "show win").0.contains("window-speed on\n"));
    assert_eq!(said(&context, "set win window-speed off"), ("window-speed is now off.\n".to_owned(), Ok(())));
    assert!(said(&context, "show win").0.contains("window-speed off\n"));
    assert!(!crate::machine::load(&context, "win").unwrap().window_speed());
    assert_eq!(said(&context, "set win window-speed on").1, Ok(()));
    assert!(crate::machine::load(&context, "win").unwrap().window_speed());
    assert!(refused(&context, "set work window-speed off").contains("only for a Windows machine"));
    assert!(!said(&context, "show work").0.contains("window-speed"));
}

#[test]
fn dlss_is_on_until_set_off_and_only_an_nvidia_windows_machine_has_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    assert!(said(&context, "show win").0.contains("dlss      on\n"));
    assert_eq!(said(&context, "set win dlss off"), ("dlss is now off.\n".to_owned(), Ok(())));
    assert!(said(&context, "show win").0.contains("dlss      off\n"));
    assert!(!crate::machine::load(&context, "win").unwrap().nvapi_wrapper());
    assert_eq!(said(&context, "set win dlss on").1, Ok(()));
    assert!(crate::machine::load(&context, "win").unwrap().nvapi_wrapper());
    assert!(refused(&context, "set work dlss off").contains("only for a Windows machine on an NVIDIA card"));
    assert!(!said(&context, "show work").0.contains("dlss"));
}

#[test]
fn the_one_interface_and_its_dns_server_are_set_and_listed() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(said(&context, "set work only-through wg0").0, "only-through is now wg0.\n");
    assert_eq!(said(&context, "set work dns 10.64.0.1").1, Ok(()));
    let machine = load(&context, "work").unwrap();
    assert_eq!((machine.only_through.as_str(), machine.dns.as_str()), ("wg0", "10.64.0.1"));
    let listing = said(&context, "show work").0;
    assert!(listing.contains("only-through wg0\ndns       10.64.0.1\n"), "{listing}");
    assert_eq!(said(&context, "set work only-through OFF").1, Ok(()));
    assert_eq!(said(&context, "set work dns auto").1, Ok(()));
    let machine = load(&context, "work").unwrap();
    assert_eq!((machine.only_through.as_str(), machine.dns.as_str()), ("", ""));
}

#[test]
fn the_one_interface_is_refused_where_it_cannot_work_or_is_not_a_name() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "desk", "Desk", Kind::Linux);
    assert!(refused(&context, "set work only-through wg/0").contains("up to 15"));
    assert!(refused(&context, "set work dns fc00::1").contains("IPv4"));
    assert_eq!(
        refused(&context, "set desk only-through wg0"),
        "An Ubuntu machine's network is fixed, with its SSH port forwarded."
    );
    assert_eq!(said(&context, "set work network none").1, Ok(()));
    assert_eq!(refused(&context, "set work only-through wg0"), "only-through is for the NAT network.");
    let machine = make(&context, "busy", "Busy", Kind::Plain);
    running(&context, &machine, 41);
    assert_eq!(refused(&context, "set busy only-through wg0"), "The VM must be off to change this.");
    assert_eq!(refused(&context, "set busy dns 10.0.0.1"), "The VM must be off to change this.");
}

#[test]
fn virtios_card_is_a_plain_machines_to_choose_while_it_is_off() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    make(&context, "desk", "Desk", Kind::Linux);
    assert!(said(&context, "show work").0.contains("virtio-net off\nnetwork   NAT\n"));
    assert_eq!(said(&context, "set work virtio-net on"), ("virtio-net is now on.\n".to_owned(), Ok(())));
    assert!(load(&context, "work").unwrap().virtio_net);
    assert!(said(&context, "show work").0.contains("virtio-net on\nnetwork   NAT\n"));
    assert_eq!(said(&context, "set work virtio-net off").1, Ok(()));
    assert!(!load(&context, "work").unwrap().virtio_net);
    assert!(refused(&context, "set win virtio-net on").starts_with("virtio-net is for a plain machine"));
    assert!(!load(&context, "win").unwrap().virtio_net);
    assert!(!said(&context, "show win").0.contains("virtio-net"));
    assert_eq!(
        refused(&context, "set desk virtio-net on"),
        "An Ubuntu machine's network is fixed, with its SSH port forwarded."
    );
    let machine = make(&context, "busy", "Busy", Kind::Plain);
    running(&context, &machine, 42);
    assert_eq!(refused(&context, "set busy virtio-net on"), "The VM must be off to change this.");
}

#[test]
fn show_lists_what_the_kind_of_machine_has() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    let plain = said(&context, "show work").0;
    assert!(plain.starts_with("name      Office PC\nid        work\nfolder    "), "{plain}");
    assert!(
        plain.contains("network   NAT\npasst     off\nonly-through off\ndns       auto\nshare     none\n")
            && !plain.contains("vram"),
        "{plain}"
    );
    let windows = said(&context, "show win").0;
    assert!(
        windows.contains("vram      no cap\nscreen    1920x1080\nrefresh   144 Hz\nsound     on\n"),
        "{windows}"
    );
}

#[test]
fn show_says_the_display_driver_and_the_vendor_id_of_a_gpu_machine() {
    use crate::display::{DisplayState, Driver};
    use crate::gpu_identity::{IdentityState, Shown};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    let win = make(&context, "win", "Win", Kind::Windows);
    let plain = said(&context, "show work").0;
    assert!(!plain.contains("display-driver") && !plain.contains("vendor-id"), "{plain}");
    let fresh = said(&context, "show win").0;
    assert!(fresh.contains("display-driver none in this build\n"), "{fresh}");
    assert!(fresh.contains("vendor-id 1414:008e, Microsoft's\n"), "{fresh}");
    let display = DisplayState { driver: Driver::Installed, ..DisplayState::default() };
    crate::display::write_state(&context, &win, &display).unwrap();
    let identity = IdentityState { shown: Shown::Maker, restart_due: true, ..IdentityState::default() };
    crate::gpu_identity::write_state(&context, &win, &identity).unwrap();
    let moved = said(&context, "show win").0;
    assert!(moved.contains("display-driver in Windows\n"), "{moved}");
    assert!(moved.contains("vendor-id 10de:2bfe, NVIDIA's, and Windows restarts once on it\n"), "{moved}");
    let failed = DisplayState { driver: Driver::Failed, reason: "It sent no picture.".into(), ..display };
    crate::display::write_state(&context, &win, &failed).unwrap();
    let said_now = said(&context, "show win").0;
    assert!(said_now.contains("display-driver taken out, as it failed: It sent no picture.\n"), "{said_now}");
}

#[test]
fn a_machine_can_be_let_start_without_a_jail_and_says_so() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    assert!(said(&context, "show win").0.contains("start-unjailed off\n"));
    let answer = said(&context, "set win start-unjailed on");
    assert_eq!(answer, ("start-unjailed is now on.\n".to_owned(), Ok(())));
    assert!(load(&context, "win").unwrap().start_without_jail);
    assert!(said(&context, "show win").0.contains("start-unjailed on\n"));
    assert_eq!(said(&context, "set win start-unjailed off").1, Ok(()));
    assert!(!load(&context, "win").unwrap().start_without_jail);
    assert_eq!(refused(&context, "set win start-unjailed maybe"), "start-unjailed is on or off.");
}

#[test]
fn remote_desktop_and_ssh_are_chosen_for_windows_and_reach_it_at_the_next_start() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    let show = said(&context, "show win").0;
    assert!(show.contains("remote-desktop not set\n") && show.contains("ssh       not set\n"), "{show}");
    let answer = said(&context, "set win remote-desktop yes");
    let reaches = "remote-desktop is now on.\nWindows gets it at the next start.\n";
    assert_eq!(answer, (reaches.to_owned(), Ok(())));
    let machine = load(&context, "win").unwrap();
    assert_eq!(read_access(&context, &machine), Access { remote_desktop: Some(true), ssh: None });
    let show = said(&context, "show win").0;
    assert!(show.contains("remote-desktop on\n") && show.contains("ssh       not set\n"), "{show}");
    assert_eq!(refused(&context, "set win ssh on"), NO_OPENSSH);
    assert_eq!(said(&context, "set win ssh off").1, Ok(()));
    assert!(said(&context, "show win").0.contains("ssh       off\n"));
    assert_eq!(refused(&context, "set win remote-desktop maybe"), "remote-desktop is on or off.");
}

#[test]
fn a_machine_still_to_install_gets_the_change_at_its_install() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "win", "Win", Kind::Windows);
    machine.installing = true;
    machine.save(&context).unwrap();
    let answer = said(&context, "set win remote-desktop off").0;
    assert_eq!(answer, "remote-desktop is now off.\nWindows gets it when it is installed.\n");
}

#[test]
fn only_windows_has_remote_desktop_and_ssh() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "plain", "Plain", Kind::Plain);
    assert_eq!(refused(&context, "set plain ssh off"), "ssh is only for a Windows machine with GPU-PV.");
    assert!(!said(&context, "show plain").0.contains("remote-desktop"));
}

#[test]
fn app_windows_is_off_until_set_on_and_only_a_windows_machine_has_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    make(&context, "plain", "Plain", Kind::Plain);
    assert!(said(&context, "show win").0.contains("app-windows off\n"));
    assert_eq!(said(&context, "set win app-windows on"), ("app-windows is now on.\n".to_owned(), Ok(())));
    assert!(said(&context, "show win").0.contains("app-windows on\n"));
    let machine = load(&context, "win").unwrap();
    assert!(crate::app_windows::is_on(&context, &machine));
    assert_eq!(said(&context, "set win app-windows no").0, "app-windows is now off.\n");
    assert!(!machine.folder(&context).join(crate::app_windows::SWITCH_FILE).exists());
    assert_eq!(refused(&context, "set win app-windows maybe"), "app-windows is on or off.");
    assert_eq!(
        refused(&context, "set plain app-windows on"),
        "app-windows is only for a Windows machine with GPU-PV."
    );
    assert!(!said(&context, "show plain").0.contains("app-windows"));
}

#[test]
fn a_running_machine_is_told_it_gets_the_way_in_at_its_next_start() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "win", "Win", Kind::Windows);
    running(&context, &machine, 40);
    let (out, result) = said(&context, "set win app-windows on");
    assert_eq!(result, Ok(()));
    assert_eq!(
        out,
        "app-windows is now on.\nA running machine gets the way in that it needs at its next start.\n"
    );
}

#[test]
fn vendor_id_retry_gets_a_machine_kept_on_microsofts_number_tried_again() {
    use crate::gpu_identity::{CHECK_TRIES, FELL_BACK, IdentityState, Shown, read_state, write_state};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    let machine = load(&context, "win").unwrap();
    let stuck = IdentityState {
        failed_script: "abc".into(),
        reason: FELL_BACK.into(),
        failed_checks: CHECK_TRIES,
        ..IdentityState::default()
    };
    write_state(&context, &machine, &stuck).unwrap();
    assert!(said(&context, "status win").0.contains("guesthouse-vm set win vendor-id retry"));
    assert_eq!(
        said(&context, "set win vendor-id retry"),
        ("The next start tries NVIDIA's vendor ID again.\n".to_owned(), Ok(()))
    );
    assert_eq!(read_state(&context, &machine), IdentityState::default());
    assert!(!said(&context, "status win").0.contains("vendor ID"));
    assert_eq!(refused(&context, "set win vendor-id 10de"), "vendor-id takes retry.");
    assert!(refused(&context, "set work vendor-id retry").contains("only for a Windows machine"));

    let settled = IdentityState { shown: Shown::Maker, ..IdentityState::default() };
    write_state(&context, &machine, &settled).unwrap();
    assert_eq!(
        said(&context, "set win vendor-id retry"),
        ("Windows is already shown NVIDIA's vendor ID.\n".to_owned(), Ok(()))
    );
    assert_eq!(read_state(&context, &machine), settled);
}

/// The command reads the machine, looks at a few things and then saves, and a switch of its backend or the
/// app can come to its end between.
#[test]
fn a_setting_changes_nothing_else_the_file_has_got_since_the_command_read_it() {
    use crate::disk_image::format::DiskFormat;
    use crate::extra_disks::remove_virtual_disk;
    use crate::machine::ExtraDisk;
    use crate::network::{Forward, Protocol};
    use crate::network_settings::add_forward;
    use crate::vmm_backend::VmmBackend;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let extra = |path: &str| ExtraDisk { path: path.to_owned(), made: false };
    let mut read = make(&context, "work", "Office PC", Kind::Plain);
    read.extra_disks = vec![extra("/old.qcow2")];
    read.save(&context).unwrap();
    read.clone()
        .change(&context, |machine| {
            (machine.vmm_backend, machine.disk_format) = (VmmBackend::Native, Some(DiskFormat::Raw));
            machine.disk = "/new.raw".into();
            machine.extra_disks = vec![extra("/new-extra.raw")];
            machine.name = "Renamed".into();
            Ok(())
        })
        .unwrap();
    let mut out = Vec::new();
    for (key, value) in [("start-snapshots", "2"), ("network", "none"), ("cores", "3")] {
        super::super::change::set(
            &context,
            read.clone(),
            key,
            value,
            None,
            &mut super::super::json_out::Output::text(&mut out),
        )
        .unwrap();
    }
    for host in [2222, 2223] {
        let item = Forward::new(Protocol::Tcp, host, 22);
        read.clone().change(&context, |machine| add_forward(&context, machine, item)).unwrap();
    }
    let gone = remove_virtual_disk(&context, &mut read.clone(), "/old.qcow2", false).unwrap_err();
    assert!(gone.0.contains("is not attached"), "{gone}");
    Machine { nvme: true, ..read.clone() }.save_disk_place(&context).unwrap();
    let file = load(&context, "work").unwrap();
    assert_eq!(
        (file.vmm_backend, file.disk.as_str(), file.name.as_str()),
        (VmmBackend::Native, "/new.raw", "Renamed")
    );
    assert_eq!(file.extra_disks, [extra("/new-extra.raw")]);
    assert_eq!((file.start_snapshots, file.network_mode, file.cores), (2, Mode::None, 3));
    assert_eq!(file.forwards.len(), 2, "both forwards");
    assert!(file.nvme);
}

/// Another command or the app saves between this one's look at the machine and its own change.
#[test]
fn a_command_sets_all_it_says_whatever_the_machine_was_when_it_was_read() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.meminfo = scratch.write("meminfo", "MemTotal: 100000000 kB\nMemAvailable: 100000000 kB\n");
    let read = Machine { ram_gib: 6, ..make(&context, "win", "Win", Kind::Windows) };
    read.save(&context).unwrap();
    let later = |machine: &mut Machine| {
        (machine.ram_gib, machine.automatic_ram, machine.start_snapshots) = (8, true, 3);
        Ok(())
    };
    crate::machine_save::change_saved(&context, &read.which(), later).unwrap();
    let set = |key: &str, value: &str| {
        super::super::change::set(
            &context,
            read.clone(),
            key,
            value,
            None,
            &mut super::super::json_out::Output::text(&mut Vec::new()),
        )
    };
    // Each is what the command read, and not what the file has.
    set("ram", "6").unwrap();
    set("start-snapshots", "off").unwrap();
    let file = load(&context, "win").unwrap();
    assert_eq!((file.ram_gib, file.automatic_ram, file.start_snapshots), (6, false, 0));
}

#[test]
fn what_a_machine_must_be_for_a_setting_is_asked_of_the_file_and_not_of_the_copy() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let read = make(&context, "win", "Win", Kind::Windows);
    crate::machine_save::change_saved(&context, &read.which(), |machine| {
        machine.installing = true;
        Ok(())
    })
    .unwrap();
    let refused = crate::throwaway::set_throwaway(&context, &mut read.clone(), true).unwrap_err();
    assert!(refused.0.contains("not finished installing"), "{refused}");
    let set = |key: &str, value: &str| {
        super::super::change::set(
            &context,
            read.clone(),
            key,
            value,
            None,
            &mut super::super::json_out::Output::text(&mut Vec::new()),
        )
        .unwrap_err()
        .0
    };
    assert_eq!(set("throwaway", "on"), refused.0);
    crate::machine_save::change_saved(&context, &read.which(), |machine| {
        machine.installing = false;
        machine.kind = Kind::Plain;
        Ok(())
    })
    .unwrap();
    assert!(set("microphone", "on").contains("only for a Windows machine"));
    assert!(!load(&context, "win").unwrap().throwaway);
}

/// A disk built on a file by hand is started once its settings name that file, and only that one.
#[test]
fn the_files_a_disk_is_built_on_are_recorded_only_as_its_header_names_them() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (base, disk) = (scratch.path("bases/base.qcow2"), scratch.path("work/disk.qcow2"));
    for file in [&base, &disk] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    let qemu_img = |words: &[&str]| {
        assert!(std::process::Command::new("qemu-img").args(words).status().unwrap().success());
    };
    qemu_img(&["create", "-q", "-f", "qcow2", base.to_str().unwrap(), "1G"]);
    qemu_img(&[
        "create",
        "-q",
        "-f",
        "qcow2",
        "-F",
        "qcow2",
        "-b",
        "../bases/base.qcow2",
        disk.to_str().unwrap(),
    ]);
    let machine =
        Machine { kind: Kind::Plain, ..Machine::new("work", "Office PC", disk.to_str().unwrap(), "/v") };
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    let other = scratch.write("other.img", vec![0; 4096]);
    let refused_with = |value: &str| refused(&context, &format!("set work backing-files {value}"));
    assert!(refused_with(other.to_str().unwrap()).starts_with("The disk is built on "));
    assert!(refused_with("none").contains("/bases/base.qcow2 (qcow2)"));
    assert!(load(&context, "work").unwrap().backing_files.is_empty(), "a refusal changes nothing");
    let set = said(&context, &format!("set work backing-files {}", base.display()));
    assert_eq!(set.1, Ok(()));
    let machine = load(&context, "work").unwrap();
    let recorded: Vec<(&str, &str)> =
        machine.backing_files.iter().map(|file| (file.path.as_str(), file.format.as_str())).collect();
    assert_eq!(recorded, [(base.canonicalize().unwrap().to_str().unwrap(), "qcow2")]);
    assert_eq!(
        crate::disk_image::backing::checked_chain(&disk, &machine.backing_files).unwrap().len(),
        1,
        "a start takes it"
    );
    assert!(said(&context, "show work").0.contains("backing-files"));
    // All of a raw disk is the guest's, which may have it begin as one that is built on another.
    let raw = disk.with_extension("raw");
    fs::rename(&disk, &raw).unwrap();
    let native = Machine {
        disk: raw.display().to_string(),
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        backing_files: Vec::new(),
        ..machine
    };
    native.save(&context).unwrap();
    assert!(refused_with(base.to_str().unwrap()).contains("raw disks"));
}

#[test]
fn a_shared_folder_can_be_read_only_and_show_gives_its_address() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    let folder = scratch.path("home/shared");
    fs::create_dir_all(&folder).unwrap();
    assert_eq!(said(&context, &format!("set work share {}", folder.display())).1, Ok(()));
    assert!(!load(&context, "work").unwrap().share_read_only, "a share is read-write until set");
    assert_eq!(said(&context, "set work share-read-only on").1, Ok(()));
    let machine = load(&context, "work").unwrap();
    assert!(machine.share_read_only);
    let shown = said(&context, "show work").0;
    let key = fs::read_to_string(machine.share_key_file(&context)).unwrap().trim().to_owned();
    assert!(shown.contains("share-read-only on\n"), "{shown}");
    assert!(shown.contains(&format!("share-address http://10.0.2.4/{key}/\n")), "{shown}");
    assert_eq!(refused(&context, "set work share-read-only maybe"), "share-read-only is on or off.");
}

#[test]
fn allow_mcp_is_off_by_default_and_list_json_reports_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert!(!load(&context, "work").unwrap().allow_mcp);
    assert!(said(&context, "show work").0.contains("allow-mcp off\n"));
    let (before, status) = said(&context, "list --json");
    assert_eq!(status, Ok(()));
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&before).unwrap();
    assert_eq!(parsed[0]["id"], "work");
    assert_eq!(parsed[0]["allow_mcp"], false);

    assert_eq!(said(&context, "set work allow-mcp on"), ("allow-mcp is now on.\n".to_owned(), Ok(())));
    assert!(load(&context, "work").unwrap().allow_mcp);
    let (after, status) = said(&context, "list --json");
    assert_eq!(status, Ok(()));
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&after).unwrap();
    assert_eq!(parsed[0]["allow_mcp"], true);
}

#[test]
fn a_profile_sets_cores_memory_and_pinning_for_this_pc() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    // Sixteen cores that are all alike, and 64 GiB.
    context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 32]);
    context.meminfo = scratch.write("meminfo", "MemTotal: 65000000 kB\nMemAvailable: 60000000 kB\n");
    make(&context, "plain", "Plain", Kind::Plain);
    assert_eq!(said(&context, "set plain profile balanced").0, "profile is now balanced: 8 cores, 16 GiB.\n");
    let saved = load(&context, "plain").unwrap();
    assert_eq!((saved.cores, saved.ram_gib, saved.vcache_pin), (8, 16, false));
    assert!(said(&context, "show plain").0.contains("profile   balanced\n"));
    // A setting changed by hand, and it is nobody's.
    assert_eq!(said(&context, "set plain cores 7").1, Ok(()));
    assert!(said(&context, "show plain").0.contains("profile   custom\n"));
    assert_eq!(said(&context, "set plain profile Light").0, "profile is now light: 4 cores, 8 GiB.\n");
    assert_eq!(refused(&context, "set plain profile fast"), "profile is one of light, balanced, gaming.");
}

#[test]
fn automatic_ram_is_opt_in_and_explicit_sizes_and_profiles_take_priority() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = make(&context, "win", "Windows", Kind::Windows);
    make(&context, "plain", "Plain", Kind::Plain);
    assert!(refused(&context, "set plain ram auto").contains("Windows"));
    assert_eq!(said(&context, "set win ram auto").1, Ok(()));
    assert_eq!(load(&context, "win").unwrap().ram_gib, vm.ram_gib);
    let text = said(&context, "show win").0;
    assert!(text.contains("Automatic RAM") && text.contains("ram-manual"), "{text}");
    assert_eq!(said(&context, "set win ram 6").1, Ok(()));
    let fixed = load(&context, "win").unwrap();
    assert!(!fixed.automatic_ram);
    assert_eq!(fixed.ram_gib, 6);
    assert_eq!(said(&context, "set win ram auto").1, Ok(()));
    assert_eq!(said(&context, "set win profile balanced").1, Ok(()));
    assert!(!load(&context, "win").unwrap().automatic_ram);
}

#[test]
fn the_automatic_preview_counts_another_vm_in_slot_zero_and_reports_the_actual_boot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fs::write(&context.meminfo, "MemTotal: 33554432 kB\nMemAvailable: 26214400 kB\n").unwrap();
    let vm = make(&context, "win", "Windows", Kind::Windows);
    assert_eq!(said(&context, "set win ram auto").1, Ok(()));
    let preview = said(&context, "show win").0;
    assert!(
        preview.contains("ram-start-now 16 GiB") && preview.contains("ram-start-limit 16 GiB"),
        "{preview}"
    );
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    fake_process(&context, 40, &[&qemu, "-qmp", &monitor, "-m", "8G"], &[], "");
    let shared = said(&context, "show win").0;
    assert!(shared.contains("ram-start-now 14 GiB") && shared.contains("ram-start-limit 14 GiB"), "{shared}");
    let cap = if vm.offers_live_ram() { 32 } else { 14 };
    assert!(shared.contains(&format!("ram-ceiling {cap} GiB")), "{shared}");
    let disk = format!("file={},format=qcow2", vm.disk);
    fake_process(&context, 40, &[&qemu, "-qmp", &monitor, "-m", "13G", &disk], &[], "");
    let active = said(&context, "show win").0;
    assert!(active.contains("ram-this-run 13 GiB"), "{active}");
    assert!(!active.contains("ram-start-now") && !active.contains("ram-ceiling"));
}

#[test]
fn with_the_entire_cpu_the_cores_follow_this_pc_and_are_not_set_here() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "work", "Office PC", Kind::Plain);
    machine.cpu_placement.entire_cpu = true;
    machine.save(&context).unwrap();
    for words in ["set work cores 2", "set work profile light"] {
        assert_eq!(
            refused(&context, words),
            "Use the entire CPU is on, so the cores follow this PC. Turn it off first, in the app's Hardware \
             settings under Processor and Memory.",
            "{words}"
        );
    }
    assert_eq!(load(&context, "work").unwrap().cores, 8, "a refusal changes nothing");
    assert_eq!(said(&context, "set work ram 2").1, Ok(()), "RAM is still set here");
    let shown = said(&context, "show work").0;
    assert!(
        shown.contains("cores     follow this PC (Use the entire CPU is on; 8 when it is off)\n"),
        "{shown}"
    );
}

#[test]
fn microphone_is_opt_in_and_follows_sound_for_windows() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "win", "Win", Kind::Windows);
    assert!(said(&context, "show win").0.contains("microphone off\n"));
    assert_eq!(said(&context, "set win microphone on").1, Ok(()));
    assert!(load(&context, "win").unwrap().microphone);
    assert!(said(&context, "show win").0.contains("microphone on\n"));
    assert_eq!(said(&context, "set win sound off").1, Ok(()));
    assert!(said(&context, "show win").0.contains("microphone off\n"));
    assert!(!refused(&context, "set work microphone on").is_empty());
}

/// The work is the task's. Here is what is asked of it, what is refused before, and what is said after.
#[test]
fn a_machines_backend_is_switched_by_a_task_and_its_old_disk_shown_and_forgotten_with_a_yes() {
    use crate::actions::Task;
    use crate::backend_switch::{COPY_TASK as SWITCH_TASK, switch_keeping as switch};
    use crate::vmm_backend::VmmBackend;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    crate::testing::with_native_backend(&scratch, &context);
    let folder = context.paths.machines.join("work");
    fs::create_dir_all(&folder).unwrap();
    let vars = scratch.write("work.fd", "firmware").display().to_string();
    let disk = folder.join("disk.qcow2").display().to_string();
    let machine = Machine { kind: Kind::Plain, tpm: true, ..Machine::new("work", "Office PC", &disk, &vars) };
    machine.save(&context).unwrap();
    crate::library::make_disk(&context, &machine, 1).unwrap();
    assert!(said(&context, "show work").0.contains("\nbackend   qemu\n"));
    assert_eq!(refused(&context, "set work backend auto"), "backend is native or qemu.");
    assert_eq!(
        refused(&context, "old-disk work"),
        "This machine has no disk from before a switch of its backend."
    );
    running(&context, &machine, 40);
    assert_eq!(refused(&context, "set work backend native"), "The VM must be off to change this.");
    fs::remove_dir_all(context.processes.join("40")).unwrap();
    // Said before the work, which this task program doesn't do.
    let warned = |words: &str| said(&context, words).0.starts_with(crate::backend_offer::BITLOCKER);
    assert!(warned("set work backend native"));
    assert_eq!(load(&context, "work").unwrap().vmm_backend, VmmBackend::Qemu);
    let host = crate::vm_host::stand_in::RecordingHost::default();
    let mut task = Task::new(&context, &host, SWITCH_TASK, machine);
    switch(&mut task, VmmBackend::Native).unwrap();
    let shown = said(&context, "show work").0;
    assert!(shown.contains("\nbackend   native\n") && shown.contains(&format!("\nold-disk  {disk}\n")));
    let (old, result) = said(&context, "old-disk work");
    assert_eq!(result, Ok(()));
    assert_eq!(old, format!("Office PC ran on QEMU before, and what it had there is kept: {disk}.\n"));
    let back = refused(&context, "old-disk work go-back");
    assert!(back.contains(&disk) && back.ends_with("Run it again with --yes to go on."), "{back}");
    assert!(warned("old-disk work go-back") && warned("old-disk work go-back --yes"));
    let (listed, forgotten) = said(&context, "old-disk work forget");
    assert!(listed.contains(&format!("  {disk} (0.0 GiB)\n")), "{listed}");
    let why = forgotten.unwrap_err().to_string();
    assert!(why.starts_with("None of them is deleted") && why.ends_with("with --yes to go on."), "{why}");
    assert!(Path::new(&disk).exists());
    assert!(usage_of("old-disk").contains("old-disk needs a machine"));
    assert!(usage_of("old-disk work away").contains("takes go-back or forget"));
    let refused = refused(&context, "command work");
    assert!(refused.contains("runs on the native backend"), "{refused}");
}

#[test]
fn a_windows_disk_is_sent_off_virtio_and_let_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { nvme: true, virtio_disk: true, ..make(&context, "win", "Win", Kind::Windows) };
    machine.save_whole(&context).unwrap();
    let shows = |words: &str| said(&context, "show win").0.contains(&format!("\nvirtio-disk {words}\n"));
    assert!(shows("on"));
    let (out, result) = said(&context, "set win virtio-disk off");
    assert_eq!(result, Ok(()));
    assert!(out.starts_with("Its next start moves its disk to NVMe"), "{out}");
    assert!(shows("on, and off from its next start"));
    assert_eq!(said(&context, "set win virtio-disk on").1, Ok(()));
    assert!(shows("on"));
    Machine { virtio_disk: false, ..machine }.save_whole(&context).unwrap();
    assert!(said(&context, "set win virtio-disk off").0.starts_with("Its disk is not on virtio"));
    assert!(shows("off"));
    make(&context, "work", "Office PC", Kind::Plain);
    assert!(refused(&context, "set work virtio-disk off").contains("only for a Windows machine"));
}

#[test]
fn backend_shows_the_format_and_only_an_explicit_option_keeps_a_copy() {
    use crate::headless::args::{Command, parse};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(said(&context, "backend work"), ("qemu (qcow2)\n".into(), Ok(())));
    for input in ["backend work native --keep-old", "set work backend native --keep-old"] {
        assert!(matches!(
            parse(&words(input)).map(|parsed| parsed.command),
            Ok(Command::Backend { name: "work", to: Some("native"), keep_old: true })
        ));
    }
    assert!(matches!(
        parse(&words("backend work qemu")).map(|parsed| parsed.command),
        Ok(Command::Backend { name: "work", to: Some("qemu"), keep_old: false })
    ));
    for input in ["backend work --keep-old", "set work cores 1 --keep-old", "backend work qemu --copy"] {
        assert!(parse(&words(input)).is_err());
    }
    let disk = scratch.write("disk.raw", [0; 8192]).display().to_string();
    let raw = Machine {
        disk_format: Some(crate::disk_image::format::DiskFormat::Raw),
        disk,
        ..load(&context, "work").unwrap()
    };
    raw.save(&context).unwrap();
    let (shown, done) = said(&context, "backend work");
    assert_eq!(done, Ok(()));
    assert!(shown.contains("qemu (raw)") && shown.contains("MiB on ext4"), "{shown}");
}

/// Reading what a disk is built on takes as long as the drives do, and others want the settings meanwhile.
#[test]
fn the_files_a_disk_is_built_on_are_read_before_the_settings_are_held() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "win", "Win", Kind::Windows);
    let held = fs::File::open(machine.folder(&context).join(crate::machine::MACHINE_FILE)).unwrap();
    held.lock().unwrap();
    let began = std::time::Instant::now();
    let missing = scratch.path("missing.qcow2").display().to_string();
    super::super::change::set(
        &context,
        machine,
        "backing-files",
        &missing,
        None,
        &mut super::super::json_out::Output::text(&mut Vec::new()),
    )
    .unwrap_err();
    assert!(began.elapsed() < std::time::Duration::from_secs(10), "{:?}", began.elapsed());
}

/// The disk is another one by the time the settings are had, which nobody has looked at.
#[test]
fn the_files_a_disk_is_built_on_are_kept_only_for_the_disk_they_were_read_from() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let [base, disk, other] = ["base", "disk", "other"].map(|name| scratch.path(&format!("{name}.qcow2")));
    let create = |words: &[&str]| {
        let words = [&["create", "-q", "-f", "qcow2"], words].concat();
        assert!(std::process::Command::new("qemu-img").args(words).status().unwrap().success());
    };
    let [base_path, disk_path] = [&base, &disk].map(|path| path.to_str().unwrap());
    create(&[base_path, "1G"]);
    create(&["-F", "qcow2", "-b", base_path, disk_path]);
    create(&[other.to_str().unwrap(), "1G"]);
    let machine = Machine { kind: Kind::Plain, ..Machine::new("work", "Work", disk_path, "/v") };
    machine.save(&context).unwrap();
    let held = fs::File::open(machine.folder(&context).join(crate::machine::MACHINE_FILE)).unwrap();
    held.lock().unwrap();
    std::thread::scope(|scope| {
        let set = scope.spawn(|| {
            super::super::change::set(
                &context,
                machine.clone(),
                "backing-files",
                base_path,
                None,
                &mut super::super::json_out::Output::text(&mut Vec::new()),
            )
        });
        // It has read them by then, and waits. Where it is slower it reads the other disk, and refuses too.
        std::thread::sleep(std::time::Duration::from_millis(500));
        fs::rename(&other, &disk).unwrap();
        drop(held);
        set.join().unwrap().unwrap_err();
    });
    assert!(load(&context, "work").unwrap().backing_files.is_empty());
    crate::disk_image::backing::checked_chain(&disk, &[]).unwrap();
}
