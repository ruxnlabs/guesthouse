//! Tests for `--json` output across script-relevant `guesthouse-vm` commands, `Plain` bypass,
//! stderr progress routing, confirmation refusals, runtime error envelopes, and exception commands.

use super::windows_tests::rig;
use super::*;
use crate::agent::make_token;
use crate::agent::stand_in::ScriptedAgent;
use crate::app_windows::{Caption, Cell, Layout, Point, Rect, Size, State as CellState, answer_line};
use crate::clock::stand_in::Ticking;
use crate::gpu_maker::GpuMaker;
use crate::idle::write_guest_stat;
use crate::old_disk::{OldDisk, RECORD_FILE, Setup};
use crate::setup::cards::stand_in::{NAMES, fake_pci};
use crate::setup::checks::{Check, CheckState, Part};
use crate::setup::driver::stand_in::good_installer;
use crate::vmm_backend::VmmBackend;
use serde_json::Value;
use std::os::unix::fs::symlink;
use std::sync::Arc;

fn parse_only_json(stdout: &str) -> Value {
    let trimmed = stdout.trim_end_matches('\n');
    assert_eq!(trimmed.lines().count(), 1, "expected a single JSON line on stdout, got: {stdout:?}");
    serde_json::from_str(trimmed).unwrap_or_else(|err| panic!("invalid JSON {stdout:?}: {err}"))
}

fn json_ok(context: &Context, command: &str) -> (Value, String) {
    let (out, err, result) = said_io(context, command);
    assert_eq!(result, Ok(()), "command={command:?} stdout={out:?} stderr={err:?}");
    (parse_only_json(&out), err)
}

fn json_err(context: &Context, command: &str) -> (Value, String, String) {
    let (out, err, result) = said_io(context, command);
    let Err(Problem::Failed(failure)) = result else {
        panic!("expected Failure for {command:?}, got {result:?} stdout={out:?} stderr={err:?}");
    };
    (parse_only_json(&out), err, failure.0)
}

#[test]
fn json_bypasses_plain_and_preserves_unicode_controls_while_text_still_sanitizes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let weird = "msg \u{009b}31m \u{202e}rtl \x07 end";
    let machine = make(&context, "lab", "Büro — Lab", Kind::Plain);
    let record = TaskRecord {
        action: "start".into(),
        machine: "lab".into(),
        error: weird.to_owned(),
        ..Default::default()
    };
    write_task(&context, None, &record).unwrap();

    // Non-JSON text output must still pass through Plain and escape hidden/control characters.
    let (text_status, res) = said(&context, "status lab");
    assert_eq!(res, Ok(()));
    assert!(text_status.contains("<9b>31m <202e>rtl <07>"), "{text_status:?}");
    assert!(
        !text_status.contains('\u{009b}')
            && !text_status.contains('\u{202e}')
            && !text_status.contains('\x07')
    );

    // JSON output must bypass Plain so string values parse back verbatim without `<xx>` corruption.
    let (st, _) = json_ok(&context, "status lab --json");
    assert_eq!(st["id"], machine.id);
    assert_eq!(st["name"], "Büro — Lab");
    assert_eq!(st["error"], weird);
    assert!(!st.to_string().contains("<9b>") && !st.to_string().contains("<202e>"));

    // Existing `windows --json` and new `apps --json` also bypass Plain so guest strings stay intact.
    let rig = rig(&scratch, Kind::Windows, true, &[]);
    let weird_app_json = serde_json::to_string(&weird).unwrap();
    rig.helper.respond_with(move |request, _| {
        let n = request["n"].as_u64().unwrap_or(0);
        if request["t"] == "apps" {
            vec![format!(
                r#"{{"t":"answer","re":{n},"ok":true,"apps":[{{"id":"P","name":{weird_app_json},"target":"p.exe","icon":"","minor":false}}]}}"#
            )]
        } else {
            vec![answer_line(n, true, "")]
        }
    });
    let (text_apps, res) = said(&rig.context, "apps work");
    assert_eq!(res, Ok(()));
    assert!(text_apps.contains("<9b>31m <202e>rtl <07>"), "{text_apps:?}");
    let (json_apps, _) = json_ok(&rig.context, "apps work --json");
    assert_eq!(json_apps["apps"][0]["name"], weird);

    rig.helper.with(|inner| {
        inner.layout = Layout {
            seq: 9,
            screen: Size { w: 1920, h: 1080 },
            cells: vec![Cell {
                id: "1".into(),
                pid: 10,
                exe: "notepad.exe".into(),
                app: String::new(),
                name: String::new(),
                cls: "Notepad".into(),
                title: weird.into(),
                cell: Rect { x: 0, y: 0, w: 100, h: 100 },
                frame: Rect { x: 0, y: 0, w: 100, h: 100 },
                popup: false,
                parent: String::new(),
                owner: String::new(),
                rel: Point::default(),
                state: CellState::Shown,
                overflow: false,
                focus: true,
                caption: Caption::default(),
                resizable: true,
                corner: 0,
                maximized: 0,
            }],
        };
    });
    let (win_json, _) = json_ok(&rig.context, "windows work --json");
    assert_eq!(win_json["cells"][0]["title"], weird);
}

#[test]
fn list_json_keeps_exact_existing_field_set() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    let (listed, _) = json_ok(&context, "list --json");
    let obj = listed[0].as_object().unwrap();
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    let expected = [
        "allow_mcp",
        "allow_mcp_admin",
        "allow_mcp_exec",
        "id",
        "mcp_cp_max_mib",
        "mcp_folders",
        "name",
        "os",
        "paused",
        "remote_view",
        "running",
    ];
    assert_eq!(keys, expected);
}

#[test]
fn list_json_says_on_stderr_what_the_list_leaves_out() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    scratch.write("home/.local/share/guesthouse/machines/broken/machine.json", "{");
    let (listed, err) = json_ok(&context, "list --json");
    assert_eq!(listed, serde_json::json!([]));
    assert!(
        err.starts_with("Could not read ") && err.contains("broken") && err.lines().count() == 1,
        "{err}"
    );
    make(&context, "lab", "Lab", Kind::Plain);
    let (listed, again) = json_ok(&context, "list --json");
    assert_eq!((listed.as_array().unwrap().len(), again), (1, err));
}

#[test]
fn status_and_show_json_cover_state_notes_and_settings() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "win", "Win 11", Kind::Windows);
    let (st, _) = json_ok(&context, "status win --json");
    assert_eq!(st["id"], "win");
    assert_eq!(st["name"], "Win 11");
    assert_eq!(st["kind"], "windows");
    assert_eq!(st["state"], "off");
    assert_eq!(st["busy"], false);
    assert_eq!(st["network_cut"], false);
    assert!(st["slot"].is_null() && st["error"].is_null());

    running(&context, &machine, 40);
    let (st, _) = json_ok(&context, "status win --json");
    assert_eq!(st["state"], "running");
    assert_eq!(st["slot"], 0);

    let (shown, _) = json_ok(&context, "show win --json");
    assert_eq!(shown["id"], "win");
    assert_eq!(shown["kind"], "windows");
    assert_eq!(shown["backend"], "qemu");
    assert_eq!(shown["screen"], "1920x1080");
    assert_eq!(shown["refresh_hz"], 144);
    assert_eq!(shown["vram_gib"], 0);
    assert_eq!(shown["sound"], true);
    assert_eq!(shown["microphone"], false);
    assert_eq!(shown["allow_mcp"], false);
    assert_eq!(shown["network"], "nat");
    assert_eq!(shown["forwards"], serde_json::json!([]));
    assert!(shown["display_driver"].is_string());
    assert!(shown["vendor_id"].is_string());
}

#[test]
fn lifecycle_commands_emit_json_and_route_steps_to_stderr() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);
    make(&context, "lab", "Lab", Kind::Plain);

    // Already off -> stop & off succeed cleanly in JSON.
    let (stopped, _) = json_ok(&context, "stop lab --json");
    assert_eq!(
        (&stopped["state"], &stopped["already_off"], &stopped["forced"]),
        (&"off".into(), &true.into(), &false.into())
    );
    let (forced, _) = json_ok(&context, "off lab --json");
    assert_eq!(
        (&forced["state"], &forced["already_off"], &forced["forced"]),
        (&"off".into(), &true.into(), &true.into())
    );

    // Start --no-wait emits starting JSON.
    scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");
    let (starting, _) = json_ok(&context, "start lab --no-wait --json");
    assert_eq!(starting["state"], "starting");
    assert_eq!((&starting["waited"], &starting["already_running"]), (&false.into(), &false.into()));
    wait_for_the_task(&context);

    // A failing waited start writes task progress to stderr and ONLY JSON error to stdout.
    context.make_run_folder(None).unwrap();
    let file = crate::tasks::task_path(&context, None);
    let record = TaskRecord {
        action: "start".into(),
        machine: "lab".into(),
        error: "Boot failed.".into(),
        ..Default::default()
    };
    scratch.write("record.json", serde_json::to_string(&record).unwrap());
    let script = format!(
        "#!/bin/sh\ni=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{1}' || [ $i -ge 200 ]; do sleep 0.05; i=$((i + 1)); done\necho '10:00:00 start Starting the VM'\nmv '{0}' '{1}'\n",
        scratch.path("record.json").display(),
        file.display()
    );
    scratch.program("program/guesthouse-task", &script);
    let (failed, err, message) = json_err(&context, "start lab --json");
    assert_eq!(failed["error"], "failed");
    assert_eq!(failed["message"], "Boot failed.");
    assert_eq!(message, "Boot failed.");
    assert!(err.contains("Starting the VM"), "steps must route to stderr: {err:?}");

    // Already running & already paused fast-paths (use fake /proc context).
    let scratch2 = Scratch::new();
    let fake_ctx = scratch_context(&scratch2);
    let lab2 = make(&fake_ctx, "lab", "Lab", Kind::Plain);
    fake_ctx.make_run_folder(None).unwrap();
    running(&fake_ctx, &lab2, 40);
    let (already_up, _) = json_ok(&fake_ctx, "start lab --json");
    assert_eq!(already_up["already_running"], true);
    let (cont, _) = json_ok(&fake_ctx, "continue lab --json");
    assert_eq!(cont["already_running"], true);
    crate::pause::write_note(&fake_ctx, &lab2).unwrap();
    let (paused, _) = json_ok(&fake_ctx, "pause lab --json");
    assert_eq!(paused["already_paused"], true);
    assert_eq!(paused["state"], "paused");
}

#[test]
fn idle_json_routes_progress_to_stderr_and_structures_verdict() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(Ticking::default());
    let answer = "sessions ok\ns|0|4|Services\ns|1|1|Console\npower ok\n\
                  p|DISPLAY:\np|None.\np|\np|SYSTEM:\np|None.\np|\np|AWAYMODE:\np|None.\np|\np|EXECUTION:\np|None.\n\
                  input 7200\nnetwork 1500\n";
    context.agent = Arc::new(ScriptedAgent::answering(&[answer, answer]));
    scratch.write("program/guest/idle.ps1", "read it");
    let machine = make(&context, "work", "Office PC", Kind::Windows);
    make_token(&context, &machine).unwrap();
    running(&context, &machine, 40);
    write_guest_stat(&context, 40, 40, 1000);

    let (idle, err) = json_ok(&context, "idle work --json");
    assert!(err.contains("Reading Office PC, which takes a few seconds."), "stderr={err:?}");
    assert_eq!(idle["verdict"], "idle");
    assert_eq!(idle["signals"]["input"]["status"], "seconds");
    assert_eq!(idle["signals"]["input"]["seconds"], 7200);
    assert_eq!(idle["signals"]["remote_sessions"]["count"], 0);
    assert_eq!(idle["signals"]["network"]["bytes_per_second"], 1500);

    let (busy, _) = json_ok(&context, "idle work --minutes 180 --json");
    assert_eq!(busy["verdict"], "busy");
    assert_eq!(busy["busy"][0]["signal"], "input");
}

#[test]
fn app_apps_and_launcher_emit_valid_json() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, Kind::Windows, true, &[]);
    rig.helper.respond_with(|request, _| {
        let n = request["n"].as_u64().unwrap_or(0);
        if request["t"] == "apps" {
            vec![format!(
                r#"{{"t":"answer","re":{n},"ok":true,"apps":[{{"id":"Accessories/Paint","name":"Paint","target":"C:\\Windows\\mspaint.exe","icon":"","minor":false}}]}}"#
            )]
        } else {
            vec![answer_line(n, true, "")]
        }
    });

    let (started, _) = json_ok(&rig.context, r"app work C:\Windows\notepad.exe --json");
    assert_eq!(started["started"], true);
    assert_eq!(started["start_menu"], false);
    assert_eq!(started["program"], r"C:\Windows\notepad.exe");

    let (listed_apps, _) = json_ok(&rig.context, "apps work --json");
    assert_eq!(listed_apps["apps"][0]["id"], "Accessories/Paint");
    assert_eq!(listed_apps["apps"][0]["name"], "Paint");

    let (added, _) = json_ok(&rig.context, "launcher work add paint --json");
    assert_eq!(added["start_menu"], true);
    assert_eq!(added["program"], "Accessories/Paint");

    let (entries, _) = json_ok(&rig.context, "launcher work list --json");
    assert_eq!(entries["entries"].as_array().unwrap().len(), 1);
    assert_eq!(entries["entries"][0]["program"], "Accessories/Paint");

    let (removed, _) = json_ok(&rig.context, "launcher work remove paint --json");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["program"], "Accessories/Paint");
}

#[test]
fn share_host_ram_recipes_set_forward_disk_and_pci_emit_json() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(Ticking::default());
    context.ram_limit = None;
    context.meminfo = scratch.write("meminfo", "MemTotal: 31457280 kB\nMemAvailable: 26214400 kB\n");

    // share with nothing running
    let (empty_share, _) = json_ok(&context, "share --json");
    assert_eq!(empty_share["cards"], serde_json::json!([]));

    // host-ram get & set
    let (ram_before, _) = json_ok(&context, "host-ram --json");
    assert_eq!(ram_before["mode"], "desktop");
    assert_eq!(ram_before["total_gib"], 30);
    let (ram_after, _) = json_ok(&context, "host-ram server --json");
    assert_eq!(ram_after["mode"], "server");
    assert_eq!(ram_after["limit_gib"], 25);

    // recipes
    scratch.write(
        "program/recipes/games.toml",
        "name = \"Games\"\ndescription = \"Windows for play.\"\nguest = \"windows\"\n",
    );
    scratch.write("home/.config/guesthouse/recipes/broken.toml", "name = 1");
    let (recipes_val, _) = json_ok(&context, "recipes --json");
    assert_eq!(recipes_val["recipes"][0]["key"], "app/games");
    assert_eq!(recipes_val["recipes"][0]["source"], "app");
    assert_eq!(recipes_val["problems"].as_array().unwrap().len(), 1);

    // set + forward + disk list
    let mut win = make(&context, "win", "Win", Kind::Windows);
    win.use_windows_card(GpuMaker::Amd, "0000:14:00.0");
    win.save(&context).unwrap();
    let (set_cores, _) = json_ok(&context, "set win cores 4 --json");
    assert_eq!((&set_cores["setting"], &set_cores["value"]), (&"cores".into(), &"4".into()));
    let (set_rdp, _) = json_ok(&context, "set win remote-desktop on --json");
    assert_eq!(set_rdp["value"], "on");
    assert!(set_rdp["note"].as_str().unwrap().contains("next start"));
    let (set_close, _) = json_ok(&context, "set win on-close pause --json");
    assert_eq!(set_close["value"], "pause");

    let (fwd_add, _) = json_ok(&context, "forward win add tcp 28389 3389 --json");
    assert_eq!(
        (&fwd_add["action"], &fwd_add["protocol"], &fwd_add["host"], &fwd_add["guest"]),
        (&"add".into(), &"tcp".into(), &28389.into(), &3389.into())
    );
    let (fwd_rm, _) = json_ok(&context, "forward win remove tcp 28389 3389 --json");
    assert_eq!(fwd_rm["action"], "remove");

    let (disks, _) = json_ok(&context, "disk win list --json");
    assert_eq!(disks["disks"], serde_json::json!([]));

    // pci list / add / remove
    scratch.write("pci/0000:31:00.3/vendor", "0x1022\n");
    scratch.write("pci/0000:31:00.3/device", "0x149c\n");
    scratch.write("pci/0000:31:00.3/class", "0x0c0330\n");
    let group_dir = scratch.path("iommu_groups/15");
    fs::create_dir_all(group_dir.join("devices")).unwrap();
    symlink(&group_dir, scratch.path("pci/0000:31:00.3/iommu_group")).unwrap();
    symlink(scratch.path("pci/0000:31:00.3"), group_dir.join("devices/0000:31:00.3")).unwrap();

    let (pci_all, _) = json_ok(&context, "pci list --json");
    assert_eq!(pci_all["devices"][0]["bdf"], "0000:31:00.3");
    assert_eq!(pci_all["devices"][0]["status"], "needs_setup");
    let (pci_added, _) = json_ok(&context, "pci add win 0000:31:00.3 --json");
    assert_eq!(pci_added["action"], "add");
    assert_eq!(pci_added["ready"], false);
    assert!(pci_added["setup_commands"].as_str().unwrap().contains("vfio-pci"));
    let (pci_vm, _) = json_ok(&context, "pci list win --json");
    assert_eq!(pci_vm["devices"][0]["bdf"], "0000:31:00.3");
    let (pci_rm, _) = json_ok(&context, "pci remove win 0000:31:00.3 --json");
    assert_eq!(pci_rm["action"], "remove");

    // share with running GPU VM
    running(&context, &win, 40);
    let (shared, _) = json_ok(&context, "share --json");
    assert_eq!(shared["cards"].as_array().unwrap().len(), 1);
    assert_eq!(shared["cards"][0]["maker"], "amd");
    assert_eq!(shared["cards"][0]["machines"][0]["name"], "Win");
}

#[test]
fn confirmation_refusals_emit_structured_json_and_exit_code_one() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    // 1. Create a native/raw machine with owned disk inside its machine folder.
    let folder = context.paths.machines.join("raw");
    fs::create_dir_all(&folder).unwrap();
    let disk = folder.join("disk.raw");
    let vars = folder.join("vars.fd");
    fs::write(&disk, "").unwrap();
    fs::write(&vars, "fw").unwrap();
    let mut machine = Machine::new("raw", "Raw VM", disk.to_str().unwrap(), vars.to_str().unwrap());
    machine.kind = Kind::Windows;
    machine.vmm_backend = VmmBackend::Native;
    machine.save(&context).unwrap();

    // 2. snapshots list + go-back + delete-snapshot without --yes (raw snapshots need no qemu-img)
    let snap_dir = machine.folder(&context).join("snapshots");
    fs::create_dir_all(&snap_dir).unwrap();
    fs::write(snap_dir.join("guesthouse-01234567.raw"), "").unwrap();
    fs::write(snap_dir.join("guesthouse-01234567.fd"), "").unwrap();
    fs::write(
        snap_dir.join("guesthouse-01234567.json"),
        r#"{"name":"Mine","automatic":false,"taken_us":1700000000000000}"#,
    )
    .unwrap();

    let (snaps, _) = json_ok(&context, "snapshots raw --json");
    assert_eq!(snaps["snapshots"][0]["tag"], "guesthouse-01234567");
    assert_eq!(snaps["snapshots"][0]["name"], "Mine");

    let (gb_conf, _, _) = json_err(&context, "go-back raw Mine --json");
    assert_eq!(gb_conf["error"], "confirmation_required");
    assert_eq!(gb_conf["snapshot"]["tag"], "guesthouse-01234567");

    let (del_conf, _, _) = json_err(&context, "delete-snapshot raw Mine --json");
    assert_eq!(del_conf["error"], "confirmation_required");
    assert_eq!(del_conf["snapshot"]["tag"], "guesthouse-01234567");

    // 3. old-disk show / go-back / forget without --yes
    let old_disk_file = scratch.write("machines/raw/disk.qcow2", "old");
    let old_dir = machine.folder(&context).join("old-disk");
    fs::create_dir_all(&old_dir).unwrap();
    let record = serde_json::json!({
        "kept": {
            "backend": "qemu",
            "disk": old_disk_file.to_str().unwrap(),
            "extra_disks": [],
            "backing_files": [],
        },
        "now": {
            "backend": "native",
            "disk": machine.disk,
            "extra_disks": [],
            "backing_files": [],
        },
        "copied": [],
    });
    let _: OldDisk = serde_json::from_value(record.clone()).unwrap();
    fs::write(old_dir.join(RECORD_FILE), record.to_string()).unwrap();
    let _ = Setup::of(&machine);

    let (old_show, _) = json_ok(&context, "old-disk raw --json");
    assert_eq!(old_show["backend"], "qemu");
    assert_eq!(old_show["disks"][0], old_disk_file.to_str().unwrap());

    let (old_gb, _, _) = json_err(&context, "old-disk raw go-back --json");
    assert_eq!(old_gb["error"], "confirmation_required");
    assert_eq!(old_gb["backend"], "qemu");

    let (old_forget, _, _) = json_err(&context, "old-disk raw forget --json");
    assert_eq!(old_forget["error"], "confirmation_required");
    assert_eq!(old_forget["files"][0]["path"], old_disk_file.to_str().unwrap());

    // 4. plugins install / enable (confirm with sha256 + permissions) / set / disable / remove (confirm)
    let watcher_toml = "api = 1\nid = \"watcher\"\nname = \"Watcher\"\nversion = \"1.0.0\"\n\
                        run = \"external\"\ncapabilities = [\"events\"]\n\
                        [[setting]]\nkey = \"level\"\nlabel = \"Level\"\nkind = \"number\"\nmin = 1\nmax = 9\ndefault = 3\n";
    scratch.write("download/watcher/plugin.toml", watcher_toml);
    let plugin_dir = scratch.path("download/watcher");
    let (installed, _) = json_ok(&context, &format!("plugins install {} --json", plugin_dir.display()));
    assert_eq!(installed["id"], "watcher");
    assert_eq!(installed["replaced"], false);

    let (enable_conf, _, _) = json_err(&context, "plugins enable raw watcher --json");
    assert_eq!(enable_conf["error"], "confirmation_required");
    assert_eq!(enable_conf["changed_since_sha256"], false);
    let sha = enable_conf["sha256"].as_str().unwrap().to_owned();
    assert_eq!(sha.len(), 64);
    assert!(!enable_conf["permissions"].as_array().unwrap().is_empty());

    let (enabled, _) = json_ok(&context, &format!("plugins enable raw watcher --yes --sha256 {sha} --json"));
    assert_eq!(enabled["enabled"], true);

    let (pset, _) = json_ok(&context, "plugins set raw watcher level 5 --json");
    assert_eq!(
        (&pset["key"], &pset["value"], &pset["scope"]),
        (&"level".into(), &5.into(), &"machine".into())
    );

    let (disabled, _) = json_ok(&context, "plugins disable raw watcher --json");
    assert_eq!(disabled["enabled"], false);

    let (prem_conf, _, _) = json_err(&context, "plugins remove watcher --json");
    assert_eq!(prem_conf["error"], "confirmation_required");
    assert_eq!(prem_conf["plugin"], "watcher");

    let (prem_ok, _) = json_ok(&context, "plugins remove watcher --yes --json");
    assert_eq!(prem_ok["removed"], true);

    // 5. custom recipe confirmation refusal (via recipes::pick)
    scratch.write(
        "home/.config/guesthouse/recipes/mine.toml",
        "name = \"Mine\"\ndescription = \"Custom\"\nguest = \"windows\"\n[steps]\nscript = \"Write-Output 1\"\n",
    );
    let mut out = Vec::new();
    let mut err = Vec::new();
    let res = {
        let mut sink = json_out::Output::new(true, &mut out, &mut err);
        recipes::pick(&context, Kind::Windows, "yours/mine", false, &mut sink)
    };
    assert!(res.is_err());
    let recipe_conf = parse_only_json(&String::from_utf8(out).unwrap());
    assert_eq!(recipe_conf["error"], "confirmation_required");
    assert_eq!(recipe_conf["recipe"]["key"], "yours/mine");
    assert_eq!(recipe_conf["recipe"]["source"], "yours");
    assert!(String::from_utf8(err).unwrap().contains("Write-Output 1"));

    // 6. remove confirmation refusal & confirmed removal
    let (rm_conf, _, _) = json_err(&context, "remove raw --json");
    assert_eq!(rm_conf["error"], "confirmation_required");
    assert_eq!(rm_conf["id"], "raw");

    let (rm_ok, _) = json_ok(&context, "remove raw --yes --json");
    assert_eq!(rm_ok["removed"], true);
    assert_eq!(rm_ok["id"], "raw");
}

#[test]
fn setup_json_reports_checks_failures_and_success() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.pci_devices = scratch.path("pci");
    context.pci_names = scratch.write("pci.ids", NAMES);
    fake_pci(&scratch, "0000:01:00.0", 0x2B85, "0x10de", "0x030000");

    let ok_check = Check {
        title: "KVM".into(),
        state: CheckState::Ok,
        text: "fine".into(),
        fix: String::new(),
        part: Part::Pc,
    };
    let bad_check = Check {
        title: "Card".into(),
        state: CheckState::Failed,
        text: "missing".into(),
        fix: "Plug one in.".into(),
        part: Part::Pc,
    };

    // Failed checks produce JSON with checks array and error="failed".
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let res = {
        let mut sink = json_out::Output::new(true, &mut out, &mut err);
        setup::setup_after_out(&context, &[ok_check.clone(), bad_check], None, None, &mut sink)
    };
    assert!(res.is_err());
    let failed = parse_only_json(&String::from_utf8(out).unwrap());
    assert_eq!(failed["error"], "failed");
    assert_eq!(failed["checks"].as_array().unwrap().len(), 2);
    assert_eq!(failed["checks"][1]["state"], "failed");

    // Successful NVIDIA setup routes progress to stderr and emits structured JSON on stdout.
    let installer = good_installer(&scratch);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    {
        let mut sink = json_out::Output::new(true, &mut out, &mut err);
        setup::setup_after_out(&context, &[ok_check], Some(&installer), None, &mut sink).unwrap();
    }
    let ready = parse_only_json(&String::from_utf8(out).unwrap());
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["card"]["pci"], "0000:01:00.0");
    assert!(ready["driver"]["folder"].as_str().is_some());
    assert!(String::from_utf8(err).unwrap().contains("Copying the driver's files"));
}

#[test]
fn runtime_failures_emit_json_error_and_exceptions_reject_json_flag() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);

    // Unknown machine still emits JSON error on stdout.
    let (missing, _, msg) = json_err(&context, "status missing --json");
    assert_eq!(missing["error"], "failed");
    assert_eq!(missing["message"], msg);

    // Runtime refusal on existing command (`windows --json` with switch off) emits JSON error too.
    let rig = rig(&scratch, Kind::Windows, false, &[]);
    let (off_err, _, msg) = json_err(&rig.context, "windows work --json");
    assert_eq!(off_err["error"], "failed");
    assert_eq!(off_err["message"], msg);

    // Validation failures in other newly-JSON-enabled commands.
    for cmd in [
        "set work cores 0 --json",
        "pause work --json",
        "install work --json",
        "new Tiny --json",
        "recipe work --json",
        "lean work --json",
        "scan-all work --json",
        "import /does/not/exist.guesthouse --json",
    ] {
        let (val, _, _) = json_err(&context, cmd);
        assert_eq!(val["error"], "failed", "{cmd}");
        assert!(!val["message"].as_str().unwrap_or_default().is_empty(), "{cmd}");
    }

    // Documented exception commands strictly reject --json as a usage error (exit 2) with empty stdout.
    for cmd in [
        &["help", "--json"][..],
        &["-h", "--json"][..],
        &["--help", "--json"][..],
        &["log", "work", "--json"][..],
        &["command", "work", "--json"][..],
        &["pci", "setup", "0000:31:00.3", "--json"][..],
        &["plugins", "logs", "work", "watcher", "--json"][..],
        &["mcp-screen", "work", "--json"][..],
        &["mcp-pair", "work", "--json"][..],
        &["mcp-agent", "work", "--json"][..],
    ] {
        let (out, _, res) = said_args(&context, cmd);
        assert!(out.is_empty(), "usage error must write nothing to stdout for {cmd:?}: {out:?}");
        let Err(Problem::Usage(msg)) = res else {
            panic!("expected Usage error for {cmd:?}, got {res:?}");
        };
        assert!(msg.contains("has no option --json."), "cmd={cmd:?} msg={msg:?}");
    }

    // Plain help aliases without --json keep working unchanged.
    for word in ["help", "-h", "--help"] {
        let (out, err, res) = said_args(&context, &[word]);
        assert_eq!(res, Ok(()), "{word}");
        assert_eq!(out, format!("{USAGE}\n"), "{word}");
        assert!(err.is_empty(), "{word}: {err:?}");
    }
}

#[test]
fn valued_options_do_not_swallow_json_or_known_flags_and_duplicate_json_is_idempotent() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);

    for (cmd, expected_flag) in [
        (&["duplicate", "work", "--name", "--json"][..], "--name"),
        (&["duplicate", "work", "--name", "--throwaway"][..], "--name"),
        (&["idle", "work", "--minutes", "--json"][..], "--minutes"),
        (&["disk", "work", "add", "10", "--folder", "--json"][..], "--folder"),
        (&["plugins", "enable", "work", "watcher", "--yes", "--sha256", "--json"][..], "--sha256"),
        (&["new", "Tiny", "--iso", "--json"][..], "--iso"),
        (&["new", "Tiny", "--iso", "--cores", "2"][..], "--iso"),
        (&["setup", "--driver", "--json"][..], "--driver"),
    ] {
        let (out, _, res) = said_args(&context, cmd);
        assert!(out.is_empty(), "usage error must write nothing to stdout for {cmd:?}: {out:?}");
        let Err(Problem::Usage(msg)) = res else {
            panic!("expected Usage error for {cmd:?}, got {res:?}");
        };
        assert!(msg.contains(&format!("{expected_flag} needs a value.")), "cmd={cmd:?} msg={msg:?}");
    }

    // Passing --json more than once is idempotent.
    let (listed, _) = json_ok(&context, "list --json --json");
    assert_eq!(listed[0]["id"], "work");
    let (st, _) = json_ok(&context, "status work --json --json");
    assert_eq!(st["id"], "work");
}

#[test]
fn duplicate_and_export_json_handle_no_wait_sweeps_and_replanned_copy_ids() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);
    let source = crate::library::create(
        &context,
        &crate::library::NewMachine {
            name: "Office PC".into(),
            iso: scratch.write("disc.iso", "disc").display().to_string(),
            kind: Kind::Plain,
            windows_disc: false,
            cores: 1,
            ram_gib: 1,
            disk_gib: 1,
            refresh_hz: None,
            user: String::new(),
            password: String::new(),
            amd_gpu: None,
            disk_place: String::new(),
            gpu_maker: None,
            access: crate::remote_access::Access::NEW,
        },
    )
    .unwrap();

    // Abandoned staging folder for `spare` is swept before planning, and --no-wait marks id provisional.
    let abandoned = crate::duplicate::staging_root(&context).join("spare");
    fs::create_dir_all(&abandoned).unwrap();
    fs::write(abandoned.join("lock"), "").unwrap();
    scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");

    let (no_wait, err) = json_ok(&context, "duplicate office-pc --name Spare --no-wait --json");
    assert!(!abandoned.exists(), "abandoned duplicate staging should be swept");
    assert_eq!(no_wait["source_id"], source.id);
    assert_eq!(no_wait["provisional_copy_id"], "spare");
    assert!(no_wait.get("copy_id").is_none());
    assert_eq!((no_wait["copy_name"].as_str(), &no_wait["throwaway"]), (Some("Spare"), &false.into()));
    assert_eq!(no_wait["waited"], false);
    assert!(err.contains("This copies ") || err.contains("Its disk of "), "stderr={err:?}");
    wait_for_the_task(&context);

    // Waited duplicate resolves the actual created machine id even when the task replans to another id.
    context.make_run_folder(None).unwrap();
    let record = crate::tasks::task_path(&context, None);
    let log_file = context.paths.log_file();
    let dup_task = |body: &str| {
        format!(
            "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{r}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
             sleep 0.05\n  tries=$((tries + 1))\ndone\n{body}\n\
             echo '{{\"action\":\"duplicate\",\"machine\":\"office-pc\"}}' > '{r}.new'\nmv '{r}.new' '{r}'\n",
            r = record.display(),
        )
    };
    let stage_copy = |id: &str, name: &str, throwaway: bool| -> String {
        let mut machine = Machine::new(id, name, &format!("/d/{id}"), "/v");
        machine.throwaway = throwaway;
        let src = scratch.write(&format!("{id}.json"), serde_json::to_string(&machine).unwrap());
        let dir = context.paths.machines.join(id);
        format!("mkdir -p '{}'\ncp '{}' '{}/machine.json'", dir.display(), src.display(), dir.display())
    };
    let body = format!(
        "{}\necho '10:00:00 office-pc was copied to spare-2' >> '{}'",
        stage_copy("spare-2", "Spare", false),
        log_file.display(),
    );
    scratch.program("program/guesthouse-task", &dup_task(&body));

    let (waited, err) = json_ok(&context, "duplicate office-pc --name Spare --json");
    assert_eq!(waited["copy_id"], "spare-2");
    assert!(waited.get("provisional_copy_id").is_none());
    assert_eq!((waited["copy_name"].as_str(), &waited["throwaway"]), (Some("Spare"), &false.into()));
    assert_eq!(waited["waited"], true);
    assert!(err.contains("This copies ") || err.contains("Its disk of "), "stderr={err:?}");

    // Missing created copy or ambiguous copies fail with a JSON error instead of falling back.
    scratch.program("program/guesthouse-task", &dup_task(":"));
    let (missing, _, msg) = json_err(&context, "duplicate office-pc --name Missing --json");
    assert_eq!((&missing["error"], msg.contains("Missing")), (&"failed".into(), true));

    let ambig_log = format!(
        "{}\n{}\necho '10:00:00 office-pc was copied to twin-1' >> '{l}'\n\
         echo '10:00:01 office-pc was copied to twin-2' >> '{l}'",
        stage_copy("twin-1", "Twin", false),
        stage_copy("twin-2", "Twin", false),
        l = log_file.display(),
    );
    scratch.program("program/guesthouse-task", &dup_task(&ambig_log));
    let (ambig, _, msg) = json_err(&context, "duplicate office-pc --name Twin --json");
    assert_eq!((&ambig["error"], msg.contains("2 new copies")), (&"failed".into(), true));

    let ambig_scan = format!("{}\n{}", stage_copy("duo-1", "Duo", false), stage_copy("duo-2", "Duo", false));
    scratch.program("program/guesthouse-task", &dup_task(&ambig_scan));
    let (ambig2, _, msg) = json_err(&context, "duplicate office-pc --name Duo --json");
    assert_eq!((&ambig2["error"], msg.contains("2 new copies")), (&"failed".into(), true));

    // Inherited throwaway=true from source without --throwaway is reported for --no-wait and waited.
    let source = Machine { throwaway: true, ..source };
    source.save(&context).unwrap();
    scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");
    let (ta_nowait, _) = json_ok(&context, "duplicate office-pc --name Ephemeral --no-wait --json");
    assert_eq!(
        (&ta_nowait["provisional_copy_id"], &ta_nowait["throwaway"]),
        (&"ephemeral".into(), &true.into())
    );
    wait_for_the_task(&context);

    let ta_body = format!(
        "{}\necho '10:00:00 office-pc was copied to ephemeral-2' >> '{}'",
        stage_copy("ephemeral-2", "Ephemeral", true),
        log_file.display(),
    );
    scratch.program("program/guesthouse-task", &dup_task(&ta_body));
    let (ta_waited, _) = json_ok(&context, "duplicate office-pc --name Ephemeral --json");
    assert_eq!(
        (&ta_waited["copy_id"], &ta_waited["copy_name"], &ta_waited["throwaway"], &ta_waited["waited"]),
        (&"ephemeral-2".into(), &"Ephemeral".into(), &true.into(), &true.into())
    );

    // Export --no-wait and waited both route cost text to stderr and emit structured JSON.
    let export_file = scratch.path("office.guesthouse");
    let export_script = format!(
        "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{record}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
         sleep 0.05\n  tries=$((tries + 1))\ndone\necho '{{\"action\":\"export\",\"machine\":\"office-pc\"}}' > '{record}.new'\nmv '{record}.new' '{record}'\n",
        record = record.display(),
    );
    scratch.program("program/guesthouse-task", &export_script);
    let (exp_nowait, err) =
        json_ok(&context, &format!("export office-pc {} --no-wait --json", export_file.display()));
    assert_eq!((&exp_nowait["id"], &exp_nowait["waited"]), (&"office-pc".into(), &false.into()));
    assert_eq!(exp_nowait["file"], export_file.display().to_string());
    assert!(!err.is_empty(), "export cost should route to stderr");
    wait_for_the_task(&context);

    let (exp_wait, _) = json_ok(&context, &format!("export office-pc {} --json", export_file.display()));
    assert_eq!((&exp_wait["id"], &exp_wait["waited"]), (&"office-pc".into(), &true.into()));
    assert_eq!(exp_wait["file"], export_file.display().to_string());
}

#[test]
fn disk_and_snapshot_mutations_emit_structured_json() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let disk = context.paths.machines.join("win/disk.qcow2");
    let vars = context.paths.machines.join("win/vars.fd");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    Machine::new("win", "Win", &disk.to_string_lossy(), &vars.to_string_lossy()).save(&context).unwrap();

    let (added, _) = json_ok(&context, "disk win add 1 --json");
    let extra = context.paths.machines.join("win/disk-2.qcow2");
    assert_eq!(added["action"], "add");
    assert_eq!(added["size_gib"], 1);
    assert_eq!(added["path"], extra.display().to_string());

    let (grew, _) = json_ok(&context, &format!("disk win grow {} 2 --json", extra.display()));
    assert_eq!(grew["action"], "grow");
    assert_eq!(grew["size_gib"], 2);
    assert_eq!(grew["path"], extra.display().to_string());

    let (detached, _) = json_ok(&context, &format!("disk win remove {} --json", extra.display()));
    assert_eq!(detached["action"], "remove");
    assert_eq!(detached["deleted"], false);
    assert!(extra.exists());

    let (attached, _) = json_ok(&context, &format!("disk win attach {} --json", extra.display()));
    assert_eq!(attached["action"], "attach");
    assert_eq!(attached["path"], extra.display().to_string());

    let (deleted, _) = json_ok(&context, &format!("disk win remove {} --delete --json", extra.display()));
    assert_eq!(deleted["action"], "remove");
    assert_eq!(deleted["deleted"], true);
    assert!(!extra.exists());

    // Snapshots mutations: take-snapshot, go-back --yes, delete-snapshot --yes.
    watching_real_tasks(&mut context);
    let raw_dir = context.paths.machines.join("raw");
    fs::create_dir_all(&raw_dir).unwrap();
    let raw_disk = raw_dir.join("disk.raw");
    let raw_vars = raw_dir.join("vars.fd");
    fs::write(&raw_disk, "").unwrap();
    fs::write(&raw_vars, "fw").unwrap();
    let mut raw = Machine::new("raw", "Raw VM", raw_disk.to_str().unwrap(), raw_vars.to_str().unwrap());
    raw.kind = Kind::Windows;
    raw.vmm_backend = VmmBackend::Native;
    raw.save(&context).unwrap();

    context.make_run_folder(None).unwrap();
    let record = crate::tasks::task_path(&context, None);
    let snap_dir = raw.folder(&context).join("snapshots");
    let snap_script = format!(
        "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{record}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
         sleep 0.05\n  tries=$((tries + 1))\ndone\ncase \"$1\" in\n\
         take_snapshot)\n  mkdir -p '{snap_dir}'\n  : > '{snap_dir}/guesthouse-abcdef01.raw'\n  \
         : > '{snap_dir}/guesthouse-abcdef01.fd'\n  \
         printf '{{\"name\":\"%s\",\"automatic\":false,\"taken_us\":1700000000000000}}' \"$3\" > '{snap_dir}/guesthouse-abcdef01.json'\n  ;;\n\
         delete_snapshot)\n  rm -f '{snap_dir}/'\"$3\".*\n  ;;\nesac\n\
         echo '{{\"action\":\"'\"$1\"'\",\"machine\":\"raw\"}}' > '{record}'\n",
        record = record.display(),
        snap_dir = snap_dir.display(),
    );
    scratch.program("program/guesthouse-task", &snap_script);

    let (taken, _) = json_ok(&context, "take-snapshot raw Before --json");
    assert_eq!(taken["id"], "raw");
    assert_eq!(taken["snapshot"], "Before");
    assert_eq!(taken["tag"], "guesthouse-abcdef01");

    let (went_back, _) = json_ok(&context, "go-back raw Before --yes --json");
    assert_eq!(went_back["id"], "raw");
    assert_eq!(went_back["snapshot"]["tag"], "guesthouse-abcdef01");
    assert_eq!(went_back["snapshot"]["name"], "Before");

    let (del_snap, _) = json_ok(&context, "delete-snapshot raw guesthouse-abcdef01 --yes --json");
    assert_eq!(del_snap["id"], "raw");
    assert_eq!(del_snap["deleted"], true);
    assert_eq!(del_snap["snapshot"]["tag"], "guesthouse-abcdef01");
}

#[test]
fn macos_install_json_reports_manual_completion_and_remote_access_warns_to_stderr() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);

    // macOS machine waiting for install: installed must stay false and manual_completion_required true.
    let mac_folder = context.paths.machines.join("mac");
    fs::create_dir_all(&mac_folder).unwrap();
    let mut mac = Machine::new(
        "mac",
        "My Mac",
        mac_folder.join("disk.qcow2").to_str().unwrap(),
        mac_folder.join("OVMF_VARS.fd").to_str().unwrap(),
    );
    mac.kind = Kind::Plain;
    mac.installing = true;
    mac.opencore = mac_folder.join("opencore.qcow2").to_string_lossy().into_owned();
    mac.save(&context).unwrap();

    scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");
    let (mac_nowait, _) = json_ok(&context, "install mac --no-wait --json");
    assert_eq!(mac_nowait["installed"], false);
    assert_eq!(mac_nowait["manual_completion_required"], true);
    assert_eq!(mac_nowait["macos"], true);
    assert_eq!((&mac_nowait["waited"], &mac_nowait["state"]), (&false.into(), &"installing".into()));
    wait_for_the_task(&context);

    context.make_run_folder(None).unwrap();
    let record = crate::tasks::task_path(&context, None);
    let mac_done = Machine { installing: false, ..mac.clone() };
    let mac_done_json = scratch.write("mac-done.json", serde_json::to_string(&mac_done).unwrap());
    let install_script = format!(
        "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{record}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
         sleep 0.05\n  tries=$((tries + 1))\ndone\ncp '{done}' '{target}'\n\
         echo '{{\"action\":\"install\",\"machine\":\"mac\"}}' > '{record}.new'\nmv '{record}.new' '{record}'\n",
        record = record.display(),
        done = mac_done_json.display(),
        target = mac_folder.join("machine.json").display(),
    );
    scratch.program("program/guesthouse-task", &install_script);

    let (mac_waited, _) = json_ok(&context, "install mac --json");
    assert_eq!(mac_waited["installed"], false);
    assert_eq!(mac_waited["manual_completion_required"], true);
    assert_eq!(mac_waited["macos"], true);
    assert_eq!(mac_waited["waited"], true);

    // Non-macOS install reports installed: true and manual_completion_required: false.
    let mut win = make(&context, "win-inst", "Win Inst", Kind::Windows);
    win.installing = true;
    win.save(&context).unwrap();
    let win_done = Machine { installing: false, ..win.clone() };
    let win_done_json = scratch.write("win-done.json", serde_json::to_string(&win_done).unwrap());
    let win_script = format!(
        "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{record}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
         sleep 0.05\n  tries=$((tries + 1))\ndone\ncp '{done}' '{target}'\n\
         echo '{{\"action\":\"install\",\"machine\":\"win-inst\"}}' > '{record}'\n",
        record = record.display(),
        done = win_done_json.display(),
        target = win.folder(&context).join("machine.json").display(),
    );
    scratch.program("program/guesthouse-task", &win_script);

    let (win_waited, _) = json_ok(&context, "install win-inst --json");
    assert_eq!(win_waited["installed"], true);
    assert_eq!(win_waited["manual_completion_required"], false);
    assert_eq!(win_waited["macos"], false);
    assert_eq!(win_waited["waited"], true);

    // Remote-access apply warning on a running Windows VM routes to stderr and stays in JSON note.
    let scratch2 = Scratch::new();
    let fake_ctx = scratch_context(&scratch2);
    let running_win = make(&fake_ctx, "win", "Win", Kind::Windows);
    running(&fake_ctx, &running_win, 40);
    fake_ctx.make_run_folder(None).unwrap();
    let rec2 = crate::tasks::task_path(&fake_ctx, None);
    let apply_script = format!(
        "#!/bin/sh\ntries=0\nuntil grep -Eq '\"pid\": ?'$$'[,}}]' '{rec2}' 2>/dev/null || [ $tries -ge 100 ]; do\n  \
         sleep 0.05\n  tries=$((tries + 1))\ndone\n\
         echo '{{\"action\":\"remote_access\",\"machine\":\"win\",\"error\":\"Guest agent did not answer.\"}}' > '{rec2}'\n",
        rec2 = rec2.display(),
    );
    scratch2.program("program/guesthouse-task", &apply_script);

    let (rdp_res, rdp_err) = json_ok(&fake_ctx, "set win remote-desktop on --json");
    assert_eq!(rdp_res["setting"], "remote-desktop");
    assert_eq!(rdp_res["value"], "on");
    assert_eq!(rdp_res["note"], "Guest agent did not answer.");
    assert!(rdp_err.contains("Note: Guest agent did not answer."), "stderr={rdp_err:?}");
}
