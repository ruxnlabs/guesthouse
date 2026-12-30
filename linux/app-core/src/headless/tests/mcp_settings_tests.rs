use super::*;
use crate::machine::{McpFolder, McpFolderMode, load};
use serde_json::{Value, json};
use std::os::unix::fs::symlink;
use std::path::Path;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

/// Runs a command that has to go well, and gives what it wrote.
fn done(context: &Context, words: &str) -> String {
    let (out, result) = said(context, words);
    assert_eq!(result, Ok(()), "{words}");
    out
}

/// What `words` print as JSON.
fn read(context: &Context, words: &str) -> Value {
    serde_json::from_str(&done(context, words)).unwrap()
}

fn work(scratch: &Scratch) -> Context {
    let context = scratch_context(scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    context
}

fn folder(scratch: &Scratch, name: &str) -> String {
    let path = scratch.path(name);
    fs::create_dir_all(&path).unwrap();
    path.display().to_string()
}

#[test]
fn commands_and_administrator_rights_are_allowed_one_by_one() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let shown = done(&context, "show work");
    assert!(shown.contains("allow-mcp-exec off\n") && shown.contains("allow-mcp-admin off\n"), "{shown}");
    assert_eq!(done(&context, "set work allow-mcp-exec on"), "allow-mcp-exec is now on.\n");
    let machine = load(&context, "work").unwrap();
    assert!(machine.allow_mcp_exec && !machine.allow_mcp_admin && !machine.allow_mcp);
    done(&context, "set work allow-mcp-admin on");
    done(&context, "set work allow-mcp-exec off");
    let machine = load(&context, "work").unwrap();
    assert!(!machine.allow_mcp_exec && machine.allow_mcp_admin);
    assert!(done(&context, "show work").contains("allow-mcp-admin on\n"));
    assert_eq!(refused(&context, "set work allow-mcp-exec maybe"), "allow-mcp-exec is on or off.");
    assert_eq!(refused(&context, "set work allow-mcp-admin 1"), "allow-mcp-admin is on or off.");
}

#[test]
fn the_size_of_a_copy_is_set_in_its_range_and_goes_back_to_the_default() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    assert!(done(&context, "show work").contains("mcp-cp-max-mib 64 MiB (default)\n"));
    for mib in [1, 128, 512] {
        done(&context, &format!("set work mcp-cp-max-mib {mib}"));
        assert_eq!(load(&context, "work").unwrap().mcp_cp_max_mib, Some(mib));
        assert!(done(&context, "show work").contains(&format!("mcp-cp-max-mib {mib} MiB\n")));
    }
    for wrong in ["0", "513", "-1", "1.5", "64MiB", "99999999999"] {
        let why = refused(&context, &format!("set work mcp-cp-max-mib {wrong}"));
        assert_eq!(why, "mcp-cp-max-mib is default, or a whole number of MiB from 1 to 512.", "{wrong}");
    }
    assert_eq!(load(&context, "work").unwrap().mcp_cp_max_mib, Some(512), "a refusal changes nothing");
    done(&context, "set work mcp-cp-max-mib default");
    assert_eq!(load(&context, "work").unwrap().mcp_cp_max_mib, None);
}

#[test]
fn list_json_says_what_mcp_may_do_and_never_where_a_folder_is() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let list = read(&context, "list --json");
    assert_eq!(list[0]["allow_mcp_exec"], false);
    assert_eq!(list[0]["allow_mcp_admin"], false);
    assert_eq!(list[0]["mcp_cp_max_mib"], 64);
    assert_eq!(list[0]["mcp_folders"], json!([]));

    let path = folder(&scratch, "home/secret-place");
    done(&context, &format!("mcp-folder work add stuff {path} read-write"));
    for words in ["allow-mcp-exec on", "allow-mcp-admin on", "mcp-cp-max-mib 7"] {
        done(&context, &format!("set work {words}"));
    }
    let text = done(&context, "list --json");
    assert!(!text.contains("secret-place"), "{text}");
    let list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(list[0]["mcp_folders"], json!([{"name": "stuff", "mode": "read_write", "hidden": false}]));
    assert_eq!(list[0]["allow_mcp_exec"], true);
    assert_eq!(list[0]["allow_mcp_admin"], true);
    assert_eq!(list[0]["mcp_cp_max_mib"], 7);
}

#[test]
fn a_folder_is_added_listed_shown_and_removed() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    assert_eq!(done(&context, "mcp-folder work list"), "Office PC has no MCP folders.\n");
    assert_eq!(read(&context, "mcp-folder work list --json"), json!([]));
    assert!(done(&context, "show work").contains("mcp-folders none\n"));

    let (one, two) = (folder(&scratch, "home/one"), folder(&scratch, "home/two"));
    let added = done(&context, &format!("mcp-folder work add in {one}/ read"));
    assert_eq!(added, format!("Added in (read): {one}.\n"));
    let added = read(&context, &format!("mcp-folder work add out_2 {two} read_write --json"));
    assert_eq!(added, json!({"name": "out_2", "mode": "read_write", "path": two, "hidden": false}));
    assert_eq!(
        load(&context, "work").unwrap().mcp_folders,
        [
            McpFolder { name: "in".into(), path: one.clone(), mode: McpFolderMode::Read, hidden: false },
            McpFolder {
                name: "out_2".into(),
                path: two.clone(),
                mode: McpFolderMode::ReadWrite,
                hidden: false,
            },
        ]
    );
    let listed = done(&context, "mcp-folder work list");
    assert!(listed.contains(&format!("read       {one}\n")), "{listed}");
    let listed = read(&context, "mcp-folder work list --json");
    assert_eq!(listed[0], json!({"name": "in", "mode": "read", "path": one, "hidden": false}));
    let shown = done(&context, "show work");
    assert!(shown.contains(&format!("mcp-folders in (read): {one}, out_2 (read-write): {two}\n")), "{shown}");

    // One that is gone from the disk can still be taken off.
    fs::remove_dir(&one).unwrap();
    assert!(done(&context, "mcp-folder work remove in").starts_with("Removed in (read): "));
    assert_eq!(read(&context, "mcp-folder work remove out_2 --json")["name"], "out_2");
    assert!(load(&context, "work").unwrap().mcp_folders.is_empty());
    assert!(Path::new(&two).is_dir());
    assert_eq!(refused(&context, "mcp-folder work remove in"), "Office PC has no MCP folder called in.");
}

#[test]
fn show_and_set_say_the_same_as_json() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let shown = read(&context, "show work --json");
    assert_eq!(shown["allow_mcp_exec"], false);
    assert_eq!(shown["allow_mcp_admin"], false);
    assert_eq!((&shown["mcp_cp_max_mib"], &shown["mcp_cp_max_mib_is_default"]), (&json!(64), &json!(true)));
    assert_eq!(shown["mcp_folders"], json!([]));

    let path = folder(&scratch, "home/one");
    done(&context, &format!("mcp-folder work add in {path} read"));
    for (setting, value) in [("allow-mcp-exec", "on"), ("allow-mcp-admin", "on"), ("mcp-cp-max-mib", "7")] {
        let said = read(&context, &format!("set work {setting} {value} --json"));
        let expected =
            json!({"id": "work", "name": "Office PC", "setting": setting, "value": value, "note": null});
        assert_eq!(said, expected);
    }
    let shown = read(&context, "show work --json");
    assert_eq!(shown["allow_mcp_exec"], true);
    assert_eq!(shown["allow_mcp_admin"], true);
    assert_eq!((&shown["mcp_cp_max_mib"], &shown["mcp_cp_max_mib_is_default"]), (&json!(7), &json!(false)));
    assert_eq!(shown["mcp_folders"], json!([{"name": "in", "mode": "read", "path": path, "hidden": false}]));
}

#[test]
fn a_folder_with_hidden_allowed_is_stored_and_shown_everywhere() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let (plain, dots) = (folder(&scratch, "home/plain"), folder(&scratch, "home/dots"));
    done(&context, &format!("mcp-folder work add plain {plain} read"));
    let added = done(&context, &format!("mcp-folder work add dots {dots} read-write --hidden"));
    assert_eq!(added, format!("Added dots (read-write, hidden): {dots}.\n"));
    let folders = load(&context, "work").unwrap().mcp_folders;
    assert_eq!((folders[0].hidden, folders[1].hidden), (false, true));

    let listed = done(&context, "mcp-folder work list");
    assert!(listed.contains(&format!("read       {plain}\n")), "{listed}");
    assert!(listed.contains(&format!("read-write, hidden {dots}\n")), "{listed}");
    let listed_json = read(&context, "mcp-folder work list --json");
    assert_eq!(listed_json[0], json!({"name": "plain", "mode": "read", "path": plain, "hidden": false}));
    assert_eq!(listed_json[1], json!({"name": "dots", "mode": "read_write", "path": dots, "hidden": true}));

    let machines_json = done(&context, "list --json");
    assert!(!machines_json.contains(&dots), "{machines_json}");
    let machines: Value = serde_json::from_str(&machines_json).unwrap();
    assert_eq!(
        machines[0]["mcp_folders"],
        json!([
            {"name": "plain", "mode": "read", "hidden": false},
            {"name": "dots", "mode": "read_write", "hidden": true},
        ])
    );

    let shown = done(&context, "show work");
    assert!(
        shown.contains(&format!("mcp-folders plain (read): {plain}, dots (read-write, hidden): {dots}\n")),
        "{shown}"
    );
    let shown_json = read(&context, "show work --json");
    assert_eq!(shown_json["mcp_folders"], listed_json);

    let removed = read(&context, "mcp-folder work remove dots --json");
    assert_eq!(removed, json!({"name": "dots", "mode": "read_write", "path": dots, "hidden": true}));
}

#[test]
fn a_folder_command_that_fails_writes_nothing_to_stdout() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    for words in ["mcp-folder nobody list --json", "mcp-folder work remove none --json"] {
        let (out, _, result) = said_io(&context, words);
        assert!(out.is_empty() && matches!(result, Err(Problem::Failed(_))), "{words}: {out:?}");
    }
}

#[test]
fn a_folder_needs_a_name_of_its_own_and_a_mode() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let path = folder(&scratch, "home/one");
    let longest = "a".repeat(64);
    for name in ["a", "A-b_9", longest.as_str()] {
        done(&context, &format!("mcp-folder work add {name} {path} write"));
    }
    for name in ["-a", "a.b", "a/b", "ä", "a:b", &"a".repeat(65)] {
        let why = refused(&context, &format!("mcp-folder work add {name} {path} read"));
        assert!(why.starts_with("A folder's name is 1 to 64"), "{name}: {why}");
    }
    let empty = ["mcp-folder", "work", "add", "", &path, "read"].map(str::to_owned);
    assert!(run(&context, &empty, &mut Vec::new()).is_err());
    assert_eq!(
        refused(&context, &format!("mcp-folder work add a {path} read")),
        "Office PC already has an MCP folder called a."
    );
    assert_eq!(
        refused(&context, &format!("mcp-folder work add new {path} rw")),
        "A folder's mode is read, write or read-write."
    );
    assert_eq!(load(&context, "work").unwrap().mcp_folders.len(), 3);
}

#[test]
fn a_folder_has_to_be_there_and_be_no_link() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    let real = folder(&scratch, "home/deep/real");
    let home = scratch.path("home").display().to_string();
    symlink(&real, scratch.path("home/link")).unwrap();
    symlink(scratch.path("home/deep"), scratch.path("home/way")).unwrap();
    scratch.write("home/file", "x");
    let why = |path: &str| refused(&context, &format!("mcp-folder work add x {path} read"));
    for link in ["link", "link/"] {
        assert!(why(&format!("{home}/{link}")).contains("is a symbolic link"));
    }
    assert_eq!(why(&format!("{home}/file")), "That is not a folder.");
    assert_eq!(why(&format!("{home}/none")), "There is no folder at that path.");
    for path in ["deep/real", "", "./x", &format!("{home}/link/."), &format!("{home}/deep/../deep/real")] {
        let words = ["mcp-folder", "work", "add", "x", path, "read"].map(str::to_owned);
        let why = run(&context, &words, &mut Vec::new()).unwrap_err().to_string();
        assert!(why.starts_with("Give the folder's full path"), "{path}: {why}");
    }
    // A link on the way is followed now, once, and what is kept is where it led.
    done(&context, &format!("mcp-folder work add x {home}/way/real read"));
    assert_eq!(load(&context, "work").unwrap().mcp_folders[0].path, real);
}

#[test]
fn a_folder_that_holds_a_machine_or_is_in_one_is_refused() {
    let scratch = Scratch::new();
    let context = work(&scratch);
    context.make_run_folder(None).unwrap();
    let machines = context.paths.machines.clone();
    let run = context.run_folder(None);
    let mut never = vec![
        machines.clone(),
        machines.join("work"),
        machines.parent().unwrap().to_owned(),
        context.paths.runtime.clone(),
        run.clone(),
        run.parent().unwrap().to_owned(),
        context.paths.home.clone(),
        "/".into(),
    ];
    let hidden = scratch.path("home/.ssh");
    fs::create_dir_all(&hidden).unwrap();
    never.push(hidden);
    // A disk elsewhere makes its folder the machine's too, whoever's machine it is.
    let disks = folder(&scratch, "home/disks/deep");
    let disk = scratch.write("home/disks/deep/big.qcow2", "").display().to_string();
    let other = Machine { kind: Kind::Plain, ..Machine::new("other", "Other", &disk, "/v") };
    fs::create_dir_all(other.folder(&context)).unwrap();
    other.save(&context).unwrap();
    never.extend([disks.into(), scratch.path("home/disks")]);
    for path in never {
        let why = refused(&context, &format!("mcp-folder work add x {} read", path.display()));
        assert!(why.contains("folder") || why.contains("Guesthouse"), "{}: {why}", path.display());
        assert!(load(&context, "work").unwrap().mcp_folders.is_empty(), "{}", path.display());
    }
}

#[test]
fn the_words_of_both_commands_are_checked() {
    for words in [
        "mcp-folder",
        "mcp-folder work",
        "mcp-folder work add x /a",
        "mcp-folder work add x /a read more",
        "mcp-folder work remove",
        "mcp-folder work list all",
        "mcp-folder work list --hidden",
        "mcp-folder work remove x --hidden",
        "mcp-folder work move x",
    ] {
        assert!(usage_of(words).starts_with("guesthouse-vm: mcp-folder needs a machine"), "{words}");
    }
    assert!(usage_of("mcp-folder work list --all").contains("mcp-folder has no option --all."));
    assert!(usage_of("mcp-agent").contains("mcp-agent needs a machine."));
    assert!(usage_of("mcp-agent a b").contains("mcp-agent takes only a machine."));
    assert!(usage_of("mcp-agent a --json").contains("mcp-agent has no option --json."));
    for word in
        ["mcp-agent MACHINE", "mcp-folder MACHINE", "allow-mcp-exec", "allow-mcp-admin", "mcp-cp-max-mib"]
    {
        assert!(USAGE.contains(word), "{word}");
    }
}
