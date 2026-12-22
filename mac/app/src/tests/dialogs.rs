// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The snapshots' order, which Overview counts on.

use std::sync::Arc;

use super::{make_test_app, write_test_machine};
use crate::shell::native::MockShell;

#[test]
fn the_newest_snapshot_is_the_first_row() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "work", "Work", "linux");
    let kept = tmp.path().join("Machines/work/Snapshots");
    std::fs::create_dir_all(&kept).unwrap();
    let taken =
        |id: u64, name: &str, taken: u64| serde_json::json!({ "id": id, "name": name, "taken": taken });
    let index = [taken(1, "Second", 2_000), taken(2, "First", 1_000), taken(3, "Third", 3_000)];
    std::fs::write(kept.join("index.json"), serde_json::json!({ "snapshots": index }).to_string()).unwrap();
    let app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    let snaps = app.build_model().machines[0].areas.storage.snapshots.clone().unwrap().snapshots.unwrap();
    let names: Vec<&str> = snaps.iter().map(|snap| snap.name.as_str()).collect();
    assert_eq!(names, ["Third", "Second", "First"]);
}
