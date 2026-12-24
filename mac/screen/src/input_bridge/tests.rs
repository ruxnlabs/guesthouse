// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn fast_input_native_coalescer_and_mapping_self_test() {
    assert_eq!(unsafe { crate::ffi::gh_screen_test_fast_input() }, 0);
}

#[test]
fn fast_input_path_gates_motion_and_abs_cleanly() {
    let fast = FastInputPath::new(None, None);
    fast.set_picture_size(Some((1920, 1080)));
    // Safe no-ops with no link attached; state transitions stay clean.
    fast.send_abs_fast(500.0, 500.0, 1000.0, 1000.0);
    assert!(!fast.tap_recently_handled_abs());
    fast.set_pointer_taken(true);
    fast.send_motion(1.5, -2.5);
    fast.set_paused(true);
    fast.send_motion(1.5, -2.5);
    fast.set_pointer_taken(false);
}

#[test]
fn osmose_allows_unfocused_scroll_and_pinch_preserves_ctrl_and_remainder() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = InputState {
        conn: Some(InputConn::open(tmp.path().join("input.sock"))),
        apps_active: true,
        captured: false,
        ..Default::default()
    };
    // Unfocused scroll accumulates trackpad remainder across finger lift (gesture 0)
    // and delivers notches once a full notch builds up.
    state.on_scroll(0.0, 20.0, true, 1);
    state.on_scroll(0.0, 0.0, true, 0);
    // Pinch zoom while unfocused sends Ctrl+wheel without wiping scroll remainder or leaking Ctrl.
    state.on_scroll(0.0, 2.0, false, 3);
    let conn = state.conn.as_mut().unwrap();
    assert!(!conn.input.is_key_held(0x3B));
    // The 20 pt remainder is still intact, so 10 more points finishes the notch.
    assert_eq!(conn.input.scroll_notches(0.0, 10.0, true, Gesture::During).up, 1);
    // If Ctrl was already held by the user, pinch leaves it held.
    conn.key(0x3B, true);
    state.on_scroll(0.0, -1.0, false, 3);
    assert!(state.conn.as_ref().unwrap().input.is_key_held(0x3B));
}

#[test]
fn osmose_releases_capture_even_without_a_pause_notice() {
    let ui = std::ptr::null_mut();
    let tmp = tempfile::tempdir().unwrap();
    let mut state =
        InputState { conn: Some(InputConn::open(tmp.path().join("input.sock"))), ..Default::default() };
    // A cell can become key before the desktop's resign notification.
    state.handle_capture(ui);
    state.on_key(7, true, false);
    state.apps_active = true;
    state.handle_capture(ui);
    assert!(state.captured && unsafe { GHAppsOwnKeyboard() });
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(7));
    state.on_flags_changed(ui, SYNC_MODIFIERS_CODE, crate::chord::MOD_SHIFT);
    state.on_key(123, true, false);
    state.on_button(0, true);
    state.handle_release(ui, false);
    assert!(!state.captured && !unsafe { GHAppsOwnKeyboard() });
    let (keys, buttons) = state.conn.as_mut().unwrap().input.release_all_raw();
    assert!(keys.is_empty() && buttons.is_empty());
}

#[test]
fn osmose_ignores_ctrl_option_release_chord_and_syncs_modifiers() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = InputState {
        conn: Some(InputConn::open(tmp.path().join("input.sock"))),
        apps_active: true,
        captured: true,
        ..Default::default()
    };
    // Tapping Control+Option in Osmose must never silently drop keyboard capture.
    state.on_flags_changed(std::ptr::null_mut(), 0x3B, MOD_CONTROL);
    state.on_flags_changed(std::ptr::null_mut(), 0x3A, MOD_CONTROL | MOD_OPTION);
    state.on_flags_changed(std::ptr::null_mut(), 0x3B, MOD_OPTION);
    state.on_flags_changed(std::ptr::null_mut(), 0x3A, 0);
    assert!(state.captured);
    // Syncing Shift on click-to-focus presses Shift and releasing Right Shift clears Left Shift too.
    state.on_flags_changed(std::ptr::null_mut(), SYNC_MODIFIERS_CODE, crate::chord::MOD_SHIFT);
    assert!(state.conn.as_ref().unwrap().input.is_key_held(0x38));
    state.on_flags_changed(std::ptr::null_mut(), 0x3C, 0);
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(0x38));
}

#[test]
fn user_click_key_or_shortcut_trips_unsettled_drop_watch() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = InputState {
        conn: Some(InputConn::open(tmp.path().join("input.sock"))),
        apps_active: true,
        captured: true,
        machine_kind: "windows".into(),
        ..Default::default()
    };
    // Mouse button down trips the drop target watch; button up does not.
    state.transfers.arm_drop_watch_for_test();
    state.on_button(0, false);
    assert!(!state.transfers.target_changed_for_test());
    state.on_button(0, true);
    assert!(state.transfers.target_changed_for_test());
    // Escape cancels normally without tripping the target-changed watch; other key-downs trip it.
    state.transfers.arm_drop_watch_for_test();
    state.on_key(53, true, false);
    assert!(!state.transfers.target_changed_for_test());
    state.on_key(0x30, true, false);
    assert!(state.transfers.target_changed_for_test());
    // Key equivalents and Send Keys menu items also trip the watch.
    state.transfers.arm_drop_watch_for_test();
    state.pointer_taken = true;
    assert!(state.on_key_equivalent(0x0D, MOD_COMMAND, "w"));
    assert!(state.transfers.target_changed_for_test());
    state.transfers.arm_drop_watch_for_test();
    state.on_send_keys_index(0);
    assert!(state.transfers.target_changed_for_test());
}

#[test]
fn desktop_input_settings_remap_modifiers_and_release_cleanly_across_toggles() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = InputState {
        conn: Some(InputConn::open(tmp.path().join("input.sock"))),
        captured: true,
        machine_kind: "windows".into(),
        input_settings_override: Some(InputSettings {
            cmd_sends_ctrl: true,
            right_cmd_altgr: true,
            pc_keyboard: false,
            natural_scroll: false,
            scroll_speed_pct: 200,
        }),
        ..Default::default()
    };
    let ui = std::ptr::null_mut();

    // Left Cmd -> Left Ctrl; Right Cmd -> AltGr (Right Alt).
    state.on_flags_changed(ui, 0x37, MOD_COMMAND);
    assert!(state.conn.as_ref().unwrap().input.is_key_held(0x3B));
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(0x37));

    state.on_flags_changed(ui, 0x36, MOD_COMMAND);
    assert!(state.conn.as_ref().unwrap().input.is_key_held(0x3D));

    // Even if the user toggles settings mid-hold, releasing physical keys releases what went down.
    state.input_settings_override = Some(InputSettings::default());
    state.on_flags_changed(ui, 0x37, MOD_COMMAND);
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(0x3B));
    state.on_flags_changed(ui, 0x36, 0);
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(0x3D));

    // PC keyboard preset: Left Option -> Left Meta, Left Cmd -> Left Alt, Right Option -> Right Ctrl.
    state.input_settings_override = Some(InputSettings { pc_keyboard: true, ..Default::default() });
    state.on_flags_changed(ui, 0x3A, MOD_OPTION);
    assert!(state.conn.as_ref().unwrap().input.is_key_held(0x37));
    state.on_flags_changed(ui, 0x3A, 0);
    assert!(!state.conn.as_ref().unwrap().input.is_key_held(0x37));

    // Natural scroll OFF + 200% speed inverts and doubles notches.
    state.input_settings_override =
        Some(InputSettings { natural_scroll: false, scroll_speed_pct: 200, ..Default::default() });
    let (dx, dy) = state.input_settings().transform_scroll(0.0, 15.0);
    assert_eq!((dx, dy), (0.0, -30.0));
    let notches = state.conn.as_mut().unwrap().input.scroll_notches(dx, dy, true, Gesture::During);
    assert_eq!(notches.up, -1);
}

#[test]
fn input_conn_scroll_routes_hi_res_and_falls_back_to_coarse() {
    use guesthouse_core::input_ring::{
        KIND_WHEEL, KIND_WHEEL_HI_RES, KOSM_BUS_INPUT_DEFAULT_CAPACITY, KOSM_BUS_INPUT_DESC_OFFSET,
        KOSM_BUS_INPUT_SHM_FILE, KOSM_BUS_INPUT_WAKE_FILE, KOSM_BUS_RING_MAGIC, KOSM_BUS_RING_VERSION,
        KOSM_BUS_SVC_INPUT, KOSM_INPUT_CAP_HI_RES_WHEEL, KOSM_INPUT_CAP_TABLET, KOSM_INPUT_ENTRY_SIZE,
        KOSM_INPUT_WHEEL_HORIZONTAL, KOSM_INPUT_WHEEL_VERTICAL, KOSM_IRQ_ARMED, KosmRingHdr, RingEvent,
    };
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let tmp = tempfile::tempdir().unwrap();
    let shm_path = tmp.path().join(KOSM_BUS_INPUT_SHM_FILE);
    let wake_path = tmp.path().join(KOSM_BUS_INPUT_WAKE_FILE);
    let cap = KOSM_BUS_INPUT_DEFAULT_CAPACITY;
    let size = KOSM_BUS_INPUT_DESC_OFFSET + (cap as usize) * KOSM_INPUT_ENTRY_SIZE;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&shm_path)
        .unwrap();
    file.set_len(size as u64).unwrap();
    let c_wake = CString::new(wake_path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_wake.as_ptr(), 0o600) }, 0);
    let raw_wake = unsafe { libc::open(c_wake.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    assert!(raw_wake >= 0);
    let _wake_fd = unsafe { OwnedFd::from_raw_fd(raw_wake) };

    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(mapped, libc::MAP_FAILED);
    let hdr = unsafe { &*(mapped as *const KosmRingHdr) };
    hdr.version.store(KOSM_BUS_RING_VERSION, Ordering::Relaxed);
    hdr.service_id.store(KOSM_BUS_SVC_INPUT, Ordering::Relaxed);
    hdr.capacity.store(cap, Ordering::Relaxed);
    hdr.entry_size.store(KOSM_INPUT_ENTRY_SIZE as u32, Ordering::Relaxed);
    hdr.desc_offset.store(KOSM_BUS_INPUT_DESC_OFFSET as u32, Ordering::Relaxed);
    hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Relaxed);
    hdr.caps.store(KOSM_INPUT_CAP_TABLET | KOSM_INPUT_CAP_HI_RES_WHEEL, Ordering::Relaxed);
    hdr.magic.store(KOSM_BUS_RING_MAGIC, Ordering::Release);

    let read_events = || {
        let head = hdr.head.load(Ordering::Acquire);
        let tail = hdr.tail.load(Ordering::Acquire);
        let mut out = Vec::new();
        for i in tail..head {
            let slot = (i as u32 & (cap - 1)) as usize;
            let ptr = unsafe {
                (mapped as *const u8).add(KOSM_BUS_INPUT_DESC_OFFSET).cast::<RingEvent>().add(slot)
            };
            out.push(unsafe { std::ptr::read(ptr) });
        }
        hdr.tail.store(head, Ordering::Release);
        out
    };

    let mut conn = InputConn::open(tmp.path().join("input.sock"));
    assert!(conn.link.supports_hi_res_wheel());

    // Precise scroll emits KIND_WHEEL_HI_RES directly.
    conn.scroll(1.0, 2.5, true, Gesture::Start);
    let evs = read_events();
    assert_eq!(evs.len(), 2);
    assert_eq!((evs[0].kind, evs[0].code, evs[0].value), (KIND_WHEEL_HI_RES, KOSM_INPUT_WHEEL_VERTICAL, 10));
    assert_eq!(
        (evs[1].kind, evs[1].code, evs[1].value),
        (KIND_WHEEL_HI_RES, KOSM_INPUT_WHEEL_HORIZONTAL, -4)
    );

    // Non-precise (mouse wheel) still emits coarse KIND_WHEEL.
    conn.scroll(0.0, -2.0, false, Gesture::During);
    let evs = read_events();
    assert_eq!(evs.len(), 1);
    assert_eq!((evs[0].kind, evs[0].code, evs[0].value), (KIND_WHEEL, KOSM_INPUT_WHEEL_VERTICAL, -2));

    // Dropping hi-res cap mid-gesture falls back immediately to coarse KIND_WHEEL.
    hdr.caps.store(KOSM_INPUT_CAP_TABLET, Ordering::Release);
    conn.scroll(0.0, 30.0, true, Gesture::During);
    let evs = read_events();
    assert_eq!(evs.len(), 1);
    assert_eq!((evs[0].kind, evs[0].code, evs[0].value), (KIND_WHEEL, KOSM_INPUT_WHEEL_VERTICAL, 1));

    drop(conn);
    unsafe { libc::munmap(mapped, size) };
}
