use crate::*;
use serde_json::json;

const MIB: u64 = 1024 * 1024;

#[test]
fn budget_packer_enforces_item_and_total_caps_and_priority_pruning() {
    let mut events = Vec::new();
    // 200 low-priority proc events (~300 B each -> ~60 KiB > 49_152 B).
    for i in 0..200u64 {
        events.push(make_v1_event(
            format!("g1-p{i}"),
            i,
            Some(i),
            "guest",
            "win11",
            "proc.start",
            Some(100 + i as u32),
            Some("worker.exe"),
            json!({ "detail": "x".repeat(220) }),
        ));
    }
    // 2 medium-priority events.
    events.push(make_v1_event(
        "g1-fp",
        500,
        Some(500),
        "guest",
        "win11",
        "frame.profile",
        Some(42),
        Some("game.exe"),
        json!({ "spikes": 3 }),
    ));
    events.push(make_v1_event(
        "g1-vram",
        501,
        Some(501),
        "guest",
        "win11",
        "vram.alloc",
        Some(42),
        Some("game.exe"),
        json!({ "live_bytes": 100 * MIB }),
    ));
    events.push(make_v1_event(
        "g1-kosm",
        502,
        Some(502),
        "guest",
        "win11",
        "vram.kosm_regions",
        None,
        None,
        json!({ "scope": "process", "live_bytes": 256 * MIB }),
    ));
    // 2 high-priority events placed at the very end.
    events.push(make_v1_event(
        "g1-crash",
        999,
        Some(999),
        "guest",
        "win11",
        "crash.dump",
        Some(42),
        Some("game.exe"),
        json!({ "exception": "0xC0000005", "frames": (0..300).map(|i| format!("game.exe!fn_{i}_{}", "a".repeat(30))).collect::<Vec<_>>() }),
    ));
    events.push(make_v1_event(
        "g1-hang",
        1000,
        Some(1000),
        "guest",
        "win11",
        "hang.stacks",
        Some(42),
        Some("game.exe"),
        json!({ "threads": 8 }),
    ));

    let (kept, dropped) = pack_events(events);
    let raw = serde_json::to_vec(&kept).unwrap();
    assert!(raw.len() <= MAX_LENS_EVENTS_BYTES, "packed {} > {MAX_LENS_EVENTS_BYTES}", raw.len());
    assert!(dropped.unwrap_or(0) > 0, "expected low-priority proc events to be pruned");
    for item in &kept {
        let item_len = serde_json::to_vec(item).unwrap().len();
        assert!(item_len <= MAX_EVENT_LINE_BYTES, "item {item_len} > {MAX_EVENT_LINE_BYTES}");
    }
    let kinds: Vec<&str> = kept.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"crash.dump"), "crash.dump must survive pruning");
    assert!(kinds.contains(&"hang.stacks"), "hang.stacks must survive pruning");
    assert!(kinds.contains(&"frame.profile"), "frame.profile must survive pruning");
    assert!(kinds.contains(&"vram.alloc"), "vram.alloc must survive pruning");
    assert!(kinds.contains(&"vram.kosm_regions"), "vram.kosm_regions must survive pruning");
    // Relative chronological order is preserved.
    let ts: Vec<u64> = kept.iter().filter_map(|e| e["ts_ns"].as_u64()).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]), "kept events must stay ordered: {ts:?}");
}

#[test]
fn a_present_token_is_never_cut_in_half() {
    // The budget never halves the numeric `[u64; 3]` `data.token` on `gpu.present`.
    let oversized_present = json!({
        "id": "h1-9",
        "ts_ns": 123,
        "guest_ts_ns": null,
        "source": "host",
        "vm": "win11",
        "kind": "gpu.present",
        "pid": null,
        "proc": null,
        "data": {
            "layer": "present_token",
            "token": [111, 222, 333],
            "extra_list": (0..40).map(|i| format!("entry_{i}_padding")).collect::<Vec<_>>(),
            "note": "x".repeat(500),
        }
    });
    let (kept, dropped) = pack_events_with_limits(vec![oversized_present], 512, 4096);
    assert_eq!(dropped, None);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["data"]["token"], json!([111, 222, 333]));
}
