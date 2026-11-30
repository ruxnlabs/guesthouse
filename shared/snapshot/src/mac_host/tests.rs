use super::*;

fn entry(id: u64, name: &str, taken: u64) -> Entry {
    Entry { id, name: name.to_owned(), taken }
}

#[test]
fn names_and_the_count_are_the_other_hosts_rules() {
    assert_eq!(MAX_SNAPSHOT_NAME, crate::linux_host::MAX_SNAPSHOT_NAME);
    assert_eq!(MOST, crate::windows_host::MOST);
    assert_eq!(checked_name("  Before the update "), Ok("Before the update"));
}

#[test]
fn a_snapshot_is_added_with_the_next_id_and_its_name_trimmed() {
    let mut index = Index::default();
    assert_eq!(add(&mut index, "Windows 11", " Clean ", 100), Ok(0));
    assert_eq!(add(&mut index, "Windows 11", "Drivers", 200), Ok(1));
    assert_eq!(index.snapshots, [entry(0, "Clean", 100), entry(1, "Drivers", 200)]);
    assert_eq!(index.next_id, 2);
    remove(&mut index, 1);
    assert_eq!(add(&mut index, "Windows 11", "Again", 300), Ok(2), "an ID is never given twice");
}

#[test]
fn an_id_already_in_use_is_never_given_even_by_an_index_written_by_hand() {
    let mut index = Index { snapshots: vec![entry(7, "a", 1)], next_id: 3, going_back: None };
    assert_eq!(add(&mut index, "M", "b", 2), Ok(8));
    assert_eq!(index.next_id, 9);
}

#[test]
fn a_name_that_is_not_one_or_is_taken_and_one_too_many_are_refused() {
    let mut index = Index::default();
    add(&mut index, "M", "Clean", 1).unwrap();
    assert_eq!(add(&mut index, "M", " Clean", 2), Err(NAME_TAKEN.to_owned()));
    assert_eq!(add(&mut index, "M", "clean", 2), Ok(1), "names differ by case");
    assert!(add(&mut index, "M", " ", 2).unwrap_err().contains("up to 60 characters"));
    assert!(add(&mut index, "M", &"x".repeat(61), 2).is_err());
    while index.snapshots.len() < MOST {
        let name = format!("n{}", index.snapshots.len());
        add(&mut index, "M", &name, 3).unwrap();
    }
    let before = index.clone();
    assert_eq!(add(&mut index, "M", "one more", 4), Err(count_refusal("M", MOST).unwrap()));
    assert_eq!(index, before, "a refused snapshot changes nothing");
}

#[test]
fn snapshots_are_shown_oldest_first_and_in_the_order_taken_within_a_second() {
    let index = Index {
        snapshots: vec![entry(4, "late", 50), entry(2, "same b", 10), entry(1, "same a", 10)],
        next_id: 5,
        going_back: None,
    };
    let names: Vec<String> = shown(&index).into_iter().map(|entry| entry.name).collect();
    assert_eq!(names, ["same a", "same b", "late"]);
}

#[test]
fn removing_gives_the_entry_back_or_none() {
    let mut index =
        Index { snapshots: vec![entry(1, "a", 1), entry(2, "b", 2)], next_id: 3, going_back: None };
    assert_eq!(remove(&mut index, 1), Some(entry(1, "a", 1)));
    assert_eq!(remove(&mut index, 1), None);
    assert_eq!(index.snapshots, [entry(2, "b", 2)]);
}

#[test]
fn the_index_is_read_with_what_it_lacks_empty_and_written_without_a_going_back_when_there_is_none() {
    let index = read_index(r#"{"snapshots": [{"id": 3, "name": "x", "taken": 9, "extra": 1}]}"#).unwrap();
    assert_eq!(index, Index { snapshots: vec![entry(3, "x", 9)], next_id: 0, going_back: None });
    let text = serde_json::to_string(&index).unwrap();
    assert_eq!(text, r#"{"snapshots":[{"id":3,"name":"x","taken":9}],"next_id":0}"#);
    let back = Index { going_back: Some(3), ..index };
    assert!(serde_json::to_string(&back).unwrap().contains(r#""going_back":3"#));
    assert!(read_index("not json").is_err());
}

#[test]
fn leftovers_are_unlisted_snapshot_folders_and_half_made_ones() {
    let index = Index { snapshots: vec![entry(1, "a", 1)], next_id: 3, going_back: None };
    let names = ["1", "2", "3.taking", "1.taking", INDEX, LOCK, "index.json.new", "notes", "", ".taking"];
    assert_eq!(leftovers(&index, names), ["2", "3.taking", "1.taking"]);
    assert_eq!(folder_name(12), "12");
}
