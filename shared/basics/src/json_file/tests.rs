use super::*;
use std::collections::BTreeMap;

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("guesthouse-basics-json-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    folder
}

/// What is in the folder, by name.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[test]
fn the_text_is_pretty_json_and_a_line_end() {
    let folder = folder("text");
    let path = folder.join("deeper").join("machine.json");
    let value = serde_json::json!({"name": "a \"b\"\n", "cores": 4, "shares": [], "on": true});
    write_json(&path, &value).unwrap();
    let text = "{\n  \"cores\": 4,\n  \"name\": \"a \\\"b\\\"\\n\",\n  \"on\": true,\n  \"shares\": []\n}\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert_eq!(names(&folder.join("deeper")), ["machine.json"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_size_limit_includes_the_newline_and_preserves_the_previous_file() {
    let folder = folder("limit");
    let path = folder.join("settings.json");
    write_json_bounded(&path, &true, 5).unwrap();
    assert!(write_json_bounded(&path, &false, 5).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "true\n");
    assert_eq!(names(&folder), ["settings.json"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_file_there_is_replaced_whole() {
    let folder = folder("replace");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("prefs.json");
    fs::write(&path, "a much longer file than the one that replaces it\n").unwrap();
    write_json(&path, &serde_json::json!([1])).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[\n  1\n]\n");
    assert_eq!(names(&folder), ["prefs.json"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn what_json_cannot_hold_is_refused_before_anything_is_made() {
    let folder = folder("refused");
    let not_json: BTreeMap<(u8, u8), u8> = [((1, 2), 3)].into();
    let error = write_json(&folder.join("machine.json"), &not_json).unwrap_err();
    assert_eq!(error.to_string(), "key must be a string");
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert!(!folder.exists());
}

#[test]
fn a_write_that_fails_leaves_nothing_beside_the_file() {
    let folder = folder("folder-for-file");
    let path = folder.join("machine.json");
    fs::create_dir_all(path.join("inside")).unwrap();
    assert!(write_json(&path, &serde_json::json!({})).is_err());
    assert_eq!(names(&folder), ["machine.json"]);
    fs::remove_dir_all(folder).unwrap();
}

/// As when a machine's page saves two settings at once, each on a thread of its own, while the app reads
/// the file.
#[test]
fn writes_at_the_same_time_all_go_through_and_the_file_is_whole_at_every_look() {
    const WRITERS: usize = 4;
    const EACH: usize = 40;
    let folder = folder("together");
    let path = folder.join("machine.json");
    let value = |writer: usize| serde_json::json!({ "text": "x".repeat(1 + writer * 9000) });
    write_json(&path, &value(0)).unwrap();
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let path = &path;
                scope.spawn(move || (0..EACH).try_for_each(|_| write_json(path, &value(writer))))
            })
            .collect();
        while writers.iter().any(|writer| !writer.is_finished()) {
            // Windows has no name to open for a moment while a file is replaced.
            let Ok(text) = fs::read_to_string(&path) else { continue };
            let read: serde_json::Value = serde_json::from_str(&text).expect("a whole file");
            assert!((0..WRITERS).any(|writer| read == value(writer)));
        }
        // Windows lets one of two replace the file at a time and refuses the other.
        for writer in writers {
            let done = writer.join().unwrap();
            assert!(cfg!(windows) || done.is_ok(), "{done:?}");
        }
    });
    assert_eq!(names(&folder), ["machine.json"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_new_file_a_crash_left_is_neither_taken_nor_written() {
    let folder = folder("left");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("task.json");
    let next = WRITES.load(Ordering::Relaxed);
    // Other tests write meanwhile, so it is one of the next few this write comes to, or none.
    let left: Vec<PathBuf> =
        (next..next + 50).map(|at| with_suffix(&path, &format!(".{}-{at}.new", process::id()))).collect();
    for file in &left {
        fs::write(file, "half a fi").unwrap();
    }
    write_json(&path, &serde_json::json!(7)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "7\n");
    assert!(left.iter().all(|file| fs::read_to_string(file).unwrap() == "half a fi"));
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_new_file_is_told_from_any_other() {
    let path = std::env::temp_dir().join(format!("guesthouse-basics-json-{}-told.json", process::id()));
    let (new, _file) = new_beside(&path).unwrap();
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    fs::remove_file(&new).unwrap();
    assert!(is_unfinished(&name(&new), &name(&path)));
    assert!(is_unfinished("a.json.12-0.new", "a.json"));
    for other in
        ["a.json", "a.json.new", "a.json.12.new", "a.json.x-1.new", "a.json.1-.new", "b.json.1-1.new"]
    {
        assert!(!is_unfinished(other, "a.json"), "{other}");
    }
}

#[test]
fn a_drive_that_knows_no_sync_is_no_reason_to_refuse_a_write() {
    assert!(cannot_sync(&io::ErrorKind::Unsupported.into()));
    assert!(!cannot_sync(&io::ErrorKind::StorageFull.into()));
    const FAILED: i32 = 5;
    assert!(!cannot_sync(&io::Error::from_raw_os_error(FAILED)));
    #[cfg(unix)]
    assert!(CANNOT_SYNC.iter().all(|code| cannot_sync(&io::Error::from_raw_os_error(*code))));
}

#[test]
fn the_suffix_goes_after_the_whole_name() {
    assert_eq!(with_suffix(Path::new("a/machine.json"), ".new"), Path::new("a/machine.json.new"));
    assert_eq!(with_suffix(Path::new("disc.iso"), ".part"), Path::new("disc.iso.part"));
    assert_eq!(with_suffix(Path::new("plain"), ".new"), Path::new("plain.new"));
}

#[test]
fn a_new_file_is_looked_at_before_it_takes_the_old_ones_place() {
    let folder = folder("ready");
    let path = folder.join("a.json");
    write_json(&path, &1).unwrap();
    let old = || fs::read_to_string(&path).unwrap();
    write_json_ready(&path, &2, |new| {
        assert_eq!((fs::read_to_string(new).unwrap().as_str(), old().as_str()), ("2\n", "1\n"));
        Ok(())
    })
    .unwrap();
    assert_eq!(old(), "2\n");
    write_json_ready(&path, &3, |_| Err(io::Error::other("no"))).unwrap_err();
    assert_eq!(old(), "2\n");
    assert_eq!(names(&folder), ["a.json"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_text_is_written_just_as_it_is_and_in_one_step() {
    let folder = folder("plain-text");
    let path = folder.join("mark");
    for text in ["guesthouse-0a1b2c3d", ""] {
        write_text(&path, text).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(names(&folder), ["mark"]);
    }
    fs::remove_dir_all(folder).unwrap();
}
