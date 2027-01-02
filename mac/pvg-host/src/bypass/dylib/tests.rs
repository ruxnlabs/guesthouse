// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn the_variable_wins_over_the_dylib_beside_and_empty_turns_kosmodrom_off() {
    let beside = || Some(std::path::PathBuf::from("/App/Contents/Helpers/libkosm_host.dylib"));
    assert_eq!(choose(Some("/x/libkosm_host.dylib".into()), beside), Some("/x/libkosm_host.dylib".into()));
    assert_eq!(choose(Some("".into()), beside), None);
    assert_eq!(choose(None, beside), Some("/App/Contents/Helpers/libkosm_host.dylib".into()));
    assert_eq!(choose(None, || None), None);
}

#[test]
fn a_dylib_that_does_not_load_is_not_offered() {
    let why = check(std::ffi::OsStr::new("/nowhere/libkosm_host.dylib")).unwrap_err();
    assert!(why.starts_with("dlopen /nowhere/libkosm_host.dylib"), "{why}");
}

#[test]
fn hdr10_flags_follow_host_flag_and_honor_legacy_opt_in_and_kill_switch() {
    assert_eq!(hdr10_flags_from_env(None, true), KOSM_HOST_OWNED_SCANOUT_HDR10_V2);
    assert_eq!(hdr10_flags_from_env(Some(""), true), KOSM_HOST_OWNED_SCANOUT_HDR10_V2);
    assert_eq!(hdr10_flags_from_env(None, false), 0);
    assert_eq!(hdr10_flags_from_env(Some(""), false), 0);
    assert_eq!(
        hdr10_flags_from_env(Some("1"), false),
        KOSM_HOST_OWNED_SCANOUT_HDR10 | KOSM_HOST_OWNED_SCANOUT_HDR10_V2
    );
    assert_eq!(
        hdr10_flags_from_env(Some("true"), true),
        KOSM_HOST_OWNED_SCANOUT_HDR10 | KOSM_HOST_OWNED_SCANOUT_HDR10_V2
    );
    assert_eq!(
        hdr10_flags_from_env(Some(" ON "), false),
        KOSM_HOST_OWNED_SCANOUT_HDR10 | KOSM_HOST_OWNED_SCANOUT_HDR10_V2
    );
    assert_eq!(hdr10_flags_from_env(Some("0"), true), 0);
    assert_eq!(hdr10_flags_from_env(Some("false"), true), 0);
    assert_eq!(hdr10_flags_from_env(Some(" OFF "), true), 0);
    assert_ne!(KOSM_HOST_OWNED_SCANOUT_HDR10_V2, KOSM_HOST_OWNED_SCANOUT_ZERO_COPY);
}

#[test]
fn k_show_routes_storage_and_transfer_to_matching_slots() {
    assert_eq!(show_format(115), Some(u32::from_be_bytes(*b"RGhA")));
    assert_eq!(show_format(80), Some(u32::from_be_bytes(*b"BGRA")));
    assert_eq!(show_format(0), None);
    for (fmt, pq) in [(90, crate::export::FORMAT_L10B), (94, crate::export::FORMAT_L10R)] {
        assert_eq!(show_format(fmt), Some(crate::export::FORMAT_BGRA));
        assert_eq!(show_format(fmt | (1 << 31)), Some(pq));
    }
    assert_eq!(show_format(80 | (1 << 31)), None);
}

#[test]
fn config_is_kosm_host_config() {
    // kosm_host.h (ABI 2) on aarch64 and x86_64 macOS: retain_surface at 120 ends what every
    // dylib reads (128 bytes), show at 128 is the display's, display at 136 the rest of it,
    // owned_scanout_flags at 144, show_wait at 152, and hostmem_bytes at 160.
    assert_eq!(std::mem::size_of::<Config>(), 168);
    assert_eq!(std::mem::offset_of!(Config, hostmem_bytes), 160);
    assert_eq!(std::mem::offset_of!(Config, show_wait), 152);
    assert_eq!(std::mem::offset_of!(Config, owned_scanout_flags), 144);
    assert_eq!(std::mem::offset_of!(Config, display), 136);
    assert_eq!(std::mem::size_of::<DisplayEvent>(), 48);
    assert_eq!(std::mem::offset_of!(DisplayEvent, glyph), 40);
    assert_eq!(std::mem::offset_of!(Config, archive_path), 112);
    assert_eq!(std::mem::offset_of!(Config, retain_surface), 120);
    assert_eq!(std::mem::offset_of!(Config, show), 128);
    assert_eq!(std::mem::offset_of!(Config, user), 48);
    assert_eq!(std::mem::size_of::<Stats>(), 15 * 8);
    assert_eq!(std::mem::size_of::<HostPipelineCounts>(), 11 * 8);
    assert_eq!(std::mem::offset_of!(HostPipelineCounts, archive_open_ns), 80);
    use guesthouse_helper_mac::lens_ask::KosmLensRow;
    assert_eq!(std::mem::size_of::<KosmLensRow>(), 96);
    assert_eq!(std::mem::align_of::<KosmLensRow>(), 8);
    assert_eq!(std::mem::offset_of!(KosmLensRow, commit_no), 16);
    assert_eq!(std::mem::offset_of!(KosmLensRow, t), 24);
    assert_eq!(std::mem::offset_of!(KosmLensRow, a), 64);
    assert_eq!(std::mem::offset_of!(KosmLensRow, b), 72);
    assert_eq!(std::mem::offset_of!(KosmLensRow, what), 80);
    assert_eq!(std::mem::offset_of!(KosmLensRow, op), 84);
    assert_eq!(std::mem::offset_of!(KosmLensRow, pad), 88);
}

#[test]
fn map_callback_handles_region_window_and_region_guest_hostmem_fallback() {
    let memory = guesthouse_helper_mac::ram::for_test(0x1_0000_0000, 2 * HOST_PAGE);
    let hostmem = HostMem::for_test(4 * HOST_PAGE);
    let gate = Arc::new(Gate::default());
    let shared = Box::new(Shared {
        memory: memory.clone(),
        hostmem: Some(hostmem.clone()),
        raise: Arc::new(|| {}),
        export: None,
        told: gate_told(&gate),
        gate,
        zero_copy_enabled: false,
        taken: Arc::new(Taken::new()),
        lens: LensHandle::disabled(),
    });
    let user = &*shared as *const Shared as *mut c_void;

    // REGION_WINDOW maps 16 KiB-aligned slices inside hostmem.
    // SAFETY: `user` points to `shared` for the duration of the calls.
    unsafe {
        let p0 = map(user, 0, 0, REGION_WINDOW, 0, HOST_PAGE);
        let p2 = map(user, 0, 0, REGION_WINDOW, 2 * HOST_PAGE, 2 * HOST_PAGE);
        assert!(!p0.is_null());
        assert!(!p2.is_null());
        assert_eq!(p2 as usize - p0 as usize, (2 * HOST_PAGE) as usize);

        // Reject unaligned, zero-size, out-of-bounds, and overflow REGION_WINDOW requests.
        assert!(map(user, 0, 0, REGION_WINDOW, 0, 0).is_null());
        assert!(map(user, 0, 0, REGION_WINDOW, 4096, HOST_PAGE).is_null());
        assert!(map(user, 0, 0, REGION_WINDOW, 0, 4096).is_null());
        assert!(map(user, 0, 0, REGION_WINDOW, 3 * HOST_PAGE, 2 * HOST_PAGE).is_null());
        assert!(map(user, 0, 0, REGION_WINDOW, u64::MAX - HOST_PAGE + 1, HOST_PAGE).is_null());
        assert!(map(user, 0, 0, 99, 0, HOST_PAGE).is_null());

        // REGION_GUEST resolves guest RAM first, and falls back to hostmem when GPA is set.
        let ram = map(user, 0, 0, REGION_GUEST, 0x1_0000_0000, HOST_PAGE);
        assert!(!ram.is_null());
        assert_ne!(ram, p0);

        let bar_gpa = 0x80_0000_0000;
        assert!(map(user, 0, 0, REGION_GUEST, bar_gpa, HOST_PAGE).is_null());
        hostmem.set_gpa(bar_gpa);
        let via_gpa = map(user, 0, 0, REGION_GUEST, bar_gpa + HOST_PAGE, HOST_PAGE);
        assert_eq!(via_gpa as usize - p0 as usize, HOST_PAGE as usize);
        assert!(map(user, 0, 0, REGION_GUEST, bar_gpa + 3 * HOST_PAGE, 2 * HOST_PAGE).is_null());

        // Unmapping BAR 2 GPA (0) immediately disables the GPA fallback.
        hostmem.set_gpa(0);
        assert!(map(user, 0, 0, REGION_GUEST, bar_gpa, HOST_PAGE).is_null());
    }

    // Without hostmem, REGION_WINDOW returns null.
    let gate_without = Arc::new(Gate::default());
    let without = Box::new(Shared {
        memory,
        hostmem: None,
        raise: Arc::new(|| {}),
        export: None,
        told: gate_told(&gate_without),
        gate: gate_without,
        zero_copy_enabled: false,
        taken: Arc::new(Taken::new()),
        lens: LensHandle::disabled(),
    });
    let user_without = &*without as *const Shared as *mut c_void;
    // SAFETY: `user_without` points to `without` for the duration of the call.
    assert!(unsafe { map(user_without, 0, 0, REGION_WINDOW, 0, HOST_PAGE) }.is_null());
}

#[test]
fn running_set_clock_calls_optional_symbol_and_handles_absence() {
    use std::sync::atomic::{AtomicI64, AtomicUsize};

    static STOPPED: AtomicUsize = AtomicUsize::new(0);
    static LAST_OFFSET: AtomicI64 = AtomicI64::new(0);

    unsafe extern "C" fn fake_stop(_host: *mut c_void) {
        STOPPED.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn fake_set_clock(_host: *mut c_void, offset: i64) {
        LAST_OFFSET.store(offset, Ordering::SeqCst);
    }

    let memory = guesthouse_helper_mac::ram::for_test(0x1_0000_0000, 32768);
    let make_running = |set_clock: Option<SetClockFn>| {
        let gate = Arc::new(Gate::default());
        let shared = Box::new(Shared {
            memory: memory.clone(),
            hostmem: None,
            raise: Arc::new(|| {}),
            export: None,
            told: gate_told(&gate),
            gate: Arc::clone(&gate),
            zero_copy_enabled: false,
            taken: Arc::new(Taken::new()),
            lens: LensHandle::disabled(),
        });
        Running {
            host: ptr::dangling_mut(),
            stop: fake_stop,
            gpu_busy: None,
            modes: None,
            set_clock,
            _shared: shared,
            _doorbell: None,
            _archive: None,
            reporter: None,
            lens_drainer: None,
            gate,
        }
    };

    let with_sym = make_running(Some(fake_set_clock));
    assert!(with_sym.set_clock(0x55aa_1234_5678_9abc));
    assert_eq!(LAST_OFFSET.load(Ordering::SeqCst), 0x55aa_1234_5678_9abcu64 as i64);
    drop(with_sym);

    let without_sym = make_running(None);
    assert!(!without_sym.set_clock(0x1111_2222_3333_4444));
    assert_eq!(LAST_OFFSET.load(Ordering::SeqCst), 0x55aa_1234_5678_9abcu64 as i64);
    drop(without_sym);

    assert_eq!(STOPPED.load(Ordering::SeqCst), 2);
}

#[test]
fn per_vm_pipeline_archive_isolation_traversal_fallback_and_dev_override() {
    use std::ffi::OsStr;

    let support = Path::new("/tmp/support-root");
    let gpu_key = "apple10-m4-27d12-a1b2c3d4";
    let other_gpu_key = "apple9-m4-26e01-55667788";

    // Two distinct VMs receive distinct per-VM archive files and writable folders.
    let (arc_a, dir_a) = resolve_archive_with_key(None, Some(support), "lane1", gpu_key);
    let (arc_b, dir_b) = resolve_archive_with_key(None, Some(support), "lane2", gpu_key);
    let (arc_a_other, dir_a_other) = resolve_archive_with_key(None, Some(support), "lane1", other_gpu_key);
    assert_eq!(dir_a, Some(support.join("kosm/machines/lane1")));
    assert_eq!(dir_b, Some(support.join("kosm/machines/lane2")));
    assert_eq!(dir_a_other, dir_a);
    assert_eq!(
        arc_a.unwrap().to_str().unwrap(),
        format!("/tmp/support-root/kosm/machines/lane1/{gpu_key}/kosm-pipelines.mtl4archive")
    );
    assert_eq!(
        arc_b.unwrap().to_str().unwrap(),
        format!("/tmp/support-root/kosm/machines/lane2/{gpu_key}/kosm-pipelines.mtl4archive")
    );
    assert_eq!(
        arc_a_other.unwrap().to_str().unwrap(),
        format!("/tmp/support-root/kosm/machines/lane1/{other_gpu_key}/kosm-pipelines.mtl4archive")
    );

    // Path-traversal and unusual VM IDs hash deterministically to distinct `vm-<16hex>` folders
    // strictly inside `kosm/machines/` rather than colliding on `default` (`SEC-W3D-04`).
    let (arc_trav_a, dir_trav_a) = resolve_archive_with_key(None, Some(support), "../../etc", gpu_key);
    let (arc_trav_b, dir_trav_b) = resolve_archive_with_key(None, Some(support), "../../var", gpu_key);
    let dir_trav_a = dir_trav_a.expect("hashed traversal dir A");
    let dir_trav_b = dir_trav_b.expect("hashed traversal dir B");
    assert_eq!(dir_trav_a.parent(), Some(support.join("kosm/machines").as_path()));
    assert_eq!(dir_trav_b.parent(), Some(support.join("kosm/machines").as_path()));
    assert_ne!(dir_trav_a, dir_trav_b);
    assert!(dir_trav_a.file_name().unwrap().to_str().unwrap().starts_with("vm-"));
    assert_eq!(
        arc_trav_a.unwrap().to_str().unwrap(),
        dir_trav_a.join(gpu_key).join("kosm-pipelines.mtl4archive").to_str().unwrap()
    );
    assert_eq!(
        arc_trav_b.unwrap().to_str().unwrap(),
        dir_trav_b.join(gpu_key).join("kosm-pipelines.mtl4archive").to_str().unwrap()
    );

    // Only a completely empty VM ID falls back to `default`.
    let (arc_empty, dir_empty) = resolve_archive_with_key(None, Some(support), "", gpu_key);
    assert_eq!(dir_empty, Some(support.join("kosm/machines/default")));
    assert_eq!(
        arc_empty.unwrap().to_str().unwrap(),
        format!("/tmp/support-root/kosm/machines/default/{gpu_key}/kosm-pipelines.mtl4archive")
    );

    // Explicit GUESTHOUSE_KOSM_ARCHIVE dev override wins; empty disables archive without dir.
    let (arc_ov, dir_ov) = resolve_archive_with_key(
        Some(OsStr::new("/tmp/dev-override/custom.mtl4archive")),
        Some(support),
        "lane1",
        gpu_key,
    );
    assert_eq!(dir_ov, Some(PathBuf::from("/tmp/dev-override")));
    assert_eq!(arc_ov.unwrap().to_str().unwrap(), "/tmp/dev-override/custom.mtl4archive");

    let (arc_off, dir_off) = resolve_archive_with_key(Some(OsStr::new("")), Some(support), "lane1", gpu_key);
    assert_eq!(dir_off, None);
    assert_eq!(arc_off.unwrap().to_str().unwrap(), "");
}

#[test]
fn canonicalize_best_effort_resolves_symlinked_support_dir_even_before_subdirs_exist() {
    let base = std::env::temp_dir().join(format!("gh-pvg-sym-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let real_support = base.join("real-volume/Guesthouse");
    let link_support = base.join("Application Support/Guesthouse");
    std::fs::create_dir_all(&real_support).unwrap();
    std::fs::create_dir_all(link_support.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real_support, &link_support).unwrap();

    let canon_support = canonicalize_best_effort(link_support.clone());
    let expected_support = std::fs::canonicalize(&real_support).unwrap();
    assert_eq!(canon_support, expected_support);

    let nested = link_support.join("kosm/machines/vm1/apple10-m4-26b123-d948e7ba/kosm-pipelines.mtl4archive");
    let canon_nested = canonicalize_best_effort(nested);
    assert_eq!(
        canon_nested,
        expected_support.join("kosm/machines/vm1/apple10-m4-26b123-d948e7ba/kosm-pipelines.mtl4archive")
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn log_callback_forwards_actionable_lines_to_lens_and_ignores_null_user() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_log::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};

    let dir = std::env::temp_dir().join(format!("gh-pvg-dylib-log-lens-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let memory = guesthouse_helper_mac::ram::for_test(0x1_0000_0000, HOST_PAGE);
        let gate = Arc::new(Gate::default());
        let shared = Box::new(Shared {
            memory,
            hostmem: None,
            raise: Arc::new(|| {}),
            export: None,
            told: gate_told(&gate),
            gate,
            zero_copy_enabled: false,
            taken: Arc::new(Taken::new()),
            lens: session.handle(),
        });
        let user = &*shared as *const Shared as *mut c_void;
        // SAFETY: both string literals are NUL-terminated and `user` points to `shared`.
        unsafe {
            log(ptr::null_mut(), 0, c"ignored null user".as_ptr());
            log(user, 0, c"ctx 2: out of memory".as_ptr());
            log(user, 1, c"ctx 5 (app): refused, error 9".as_ptr());
            log(user, 2, c"info ignored".as_ptr());
        }
    }

    let text = std::fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("\"space\":2,\"stopped\":false,\"reason\":\"kosm_out_of_memory\""));
    assert!(
        lines[1].contains("\"space\":5,\"stopped\":false,\"reason\":\"kosm_context_refused\",\"code\":9")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn map_and_raise_irq_callbacks_monitor_guest_metal_faults_via_lens() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_log::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};
    use std::sync::atomic::AtomicUsize;

    const BASE: u64 = 0x1_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;
    const HDR_BASE: u64 = BASE + KBLOCK_BYTES;
    const GLYPH_GPA: u64 = HDR_BASE + 6 * HOST_PAGE;

    let dir = std::env::temp_dir().join(format!("gh-pvg-dylib-monitor-lens-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let irqs = Arc::new(AtomicUsize::new(0));
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let memory = guesthouse_helper_mac::ram::for_test(BASE, 0x4_0000);
        let kb = memory::Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
        let glyph = memory::Window::new(&memory, GLYPH_GPA, HOST_PAGE).unwrap();
        glyph.word(0).unwrap().store(0x1122_3344, Ordering::Release);

        // Prepare valid kosm_ctx_headers for ctx 1..=6 covering all Metal 4 queue error codes.
        for ctx in 1u32..=6 {
            let hdr_gpa = HDR_BASE + u64::from(ctx - 1) * HOST_PAGE;
            let hdr = memory::Window::new(&memory, hdr_gpa, HOST_PAGE).unwrap();
            hdr.word(0).unwrap().store(0x3152_4b4b, Ordering::Release);
            hdr.word(8).unwrap().store(ctx, Ordering::Release);
        }

        let lens = session.handle();
        lens.attach_kosm_kernel_block(&memory, KBLOCK_GPA, KBLOCK_BYTES);

        let irqs_c = Arc::clone(&irqs);
        let gate = Arc::new(Gate::default());
        let shared = Box::new(Shared {
            memory: memory.clone(),
            hostmem: None,
            raise: Arc::new(move || {
                irqs_c.fetch_add(1, Ordering::Relaxed);
            }),
            export: None,
            told: gate_told(&gate),
            gate,
            zero_copy_enabled: false,
            taken: Arc::new(Taken::new()),
            lens,
        });
        let user = &*shared as *const Shared as *mut c_void;

        // SAFETY: `user` points to `shared` for the duration of these callback invocations.
        unsafe {
            for ctx in 1u32..=6 {
                let hdr_gpa = HDR_BASE + u64::from(ctx - 1) * HOST_PAGE;
                assert!(!map(user, ctx, 0, REGION_GUEST, hdr_gpa, HOST_PAGE).is_null());
            }
            assert!(!map(user, 1, 0, REGION_GUEST, GLYPH_GPA, HOST_PAGE).is_null());

            // Simulate literal Metal 4 `enum mtl_command_queue_error` codes 1..=6.
            for detail in 1u32..=6 {
                let hdr_gpa = HDR_BASE + u64::from(detail - 1) * HOST_PAGE;
                let hdr = memory::Window::new(&memory, hdr_gpa, HOST_PAGE).unwrap();
                hdr.word(276).unwrap().store(8, Ordering::Release);
                hdr.word(292).unwrap().store(detail, Ordering::Release);
                hdr.word(272).unwrap().store(2, Ordering::Release);
                kb.word(1408 + detail as usize * 256 + 160).unwrap().store(2, Ordering::Release);
            }

            raise_irq(user);
        }
        shared.lens.detach_kosm();
    }

    assert_eq!(irqs.load(Ordering::Relaxed), 1);
    let text = std::fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "{text}");
    assert!(lines[0].contains("\"kind\":\"gpu.queue_stall\""), "{}", lines[0]);
    assert!(
        lines[0]
            .contains("\"queue\":null,\"fence_value\":null,\"reason\":\"guest_metal_timeout\",\"space\":1"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1]
            .contains("\"space\":2,\"stopped\":false,\"reason\":\"guest_metal_not_permitted\",\"code\":2"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2]
            .contains("\"space\":3,\"stopped\":false,\"reason\":\"guest_metal_out_of_memory\",\"code\":3"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3]
            .contains("\"space\":4,\"stopped\":true,\"reason\":\"guest_metal_device_removed\",\"code\":4"),
        "{}",
        lines[3]
    );
    assert!(
        lines[4]
            .contains("\"space\":5,\"stopped\":true,\"reason\":\"guest_metal_access_revoked\",\"code\":5"),
        "{}",
        lines[4]
    );
    assert!(
        lines[5].contains("\"space\":6,\"stopped\":false,\"reason\":\"guest_metal_internal\",\"code\":6"),
        "{}",
        lines[5]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn running_drop_polls_final_kosm_fault_and_detaches_monitor() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_log::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};

    unsafe extern "C" fn noop_stop(_host: *mut c_void) {}

    const BASE: u64 = 0x1_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;

    let dir = std::env::temp_dir().join(format!("gh-pvg-dylib-drop-lens-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let memory = guesthouse_helper_mac::ram::for_test(BASE, KBLOCK_BYTES);
    let kb = memory::Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let lens = session.handle();
        lens.attach_kosm_kernel_block(&memory, KBLOCK_GPA, KBLOCK_BYTES);
        let gate = Arc::new(Gate::default());
        let shared = Box::new(Shared {
            memory: memory.clone(),
            hostmem: None,
            raise: Arc::new(|| {}),
            export: None,
            told: gate_told(&gate),
            gate: Arc::clone(&gate),
            zero_copy_enabled: false,
            taken: Arc::new(Taken::new()),
            lens: lens.clone(),
        });
        let running = Running {
            host: ptr::dangling_mut(),
            stop: noop_stop,
            gpu_busy: None,
            modes: None,
            set_clock: None,
            _shared: shared,
            _doorbell: None,
            _archive: None,
            reporter: None,
            lens_drainer: None,
            gate,
        };
        // Fault occurs with no IRQ before `Running` drops.
        kb.word(1408 + 7 * 256 + 160).unwrap().store(2, Ordering::Release);
        drop(running);
        // After drop, monitor is detached so further transitions emit nothing.
        kb.word(1408 + 8 * 256 + 160).unwrap().store(2, Ordering::Release);
        lens.poll_kosm_faults();
    }

    let text = std::fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains("\"space\":7,\"stopped\":false,\"reason\":\"guest_context_lost\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sibling_vk_dylib_path_matches_host_loader_resolution() {
    use std::ffi::OsStr;

    let req = Path::new("/tmp/helpers/libkosm_host.dylib");
    let loaded = Path::new("/private/tmp/helpers/libkosm_host.dylib");
    // Explicit override wins over loaded and requested paths.
    assert_eq!(
        resolve_sibling_vk_path(Some(OsStr::new("/opt/custom/vk.dylib")), Some(loaded), req),
        Some(PathBuf::from("/opt/custom/vk.dylib"))
    );
    // Empty override falls back to sibling beside dladdr's loaded host dylib.
    assert_eq!(
        resolve_sibling_vk_path(Some(OsStr::new("")), Some(loaded), req),
        Some(PathBuf::from("/private/tmp/helpers/libvulkan_kosmickrisp.dylib"))
    );
    assert_eq!(
        resolve_sibling_vk_path(None, Some(loaded), req),
        Some(PathBuf::from("/private/tmp/helpers/libvulkan_kosmickrisp.dylib"))
    );
    // Without dladdr path, falls back to sibling beside requested host path.
    assert_eq!(
        resolve_sibling_vk_path(None, None, req),
        Some(PathBuf::from("/tmp/helpers/libvulkan_kosmickrisp.dylib"))
    );
    // Bare filename resolves to bare sibling filename.
    assert_eq!(
        resolve_sibling_vk_path(None, None, Path::new("libkosm_host.dylib")),
        Some(PathBuf::from(SIBLING_VK))
    );
}

#[test]
fn lens_drainer_keeps_up_past_5000_commits_per_sec_and_stops_before_kosm_host_stop() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_ask::{
        AskDepth, GpuRingBody, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_LIGHT,
        KOSM_HOST_LENS_OFF, KosmLensRow, read_lens_gpu_ring,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    struct FakeKosmHost {
        level: AtomicUsize,
        pid: AtomicUsize,
        stopped_host: AtomicBool,
        drainer_saw_stopped_host: AtomicBool,
        queue: Mutex<VecDeque<KosmLensRow>>,
        lost: AtomicUsize,
        set_history: Mutex<Vec<(u32, u32)>>,
    }

    unsafe extern "C" fn fake_lens_set(host: *mut c_void, level: u32, pid: u32) {
        // SAFETY: `host` points to `FakeKosmHost` until after `Running` stops the drainer.
        let fake = unsafe { &*(host as *const FakeKosmHost) };
        if fake.stopped_host.load(Ordering::Acquire) {
            fake.drainer_saw_stopped_host.store(true, Ordering::Release);
        }
        fake.level.store(level as usize, Ordering::Release);
        fake.pid.store(pid as usize, Ordering::Release);
        fake.set_history.lock().unwrap().push((level, pid));
    }

    unsafe extern "C" fn fake_lens_read(
        host: *mut c_void,
        rows: *mut KosmLensRow,
        most: u32,
        lost: *mut u64,
    ) -> u32 {
        // SAFETY: `host` points to `FakeKosmHost` and `rows` has space for `most` elements.
        let fake = unsafe { &*(host as *const FakeKosmHost) };
        if fake.stopped_host.load(Ordering::Acquire) {
            fake.drainer_saw_stopped_host.store(true, Ordering::Release);
        }
        let mut q = fake.queue.lock().unwrap();
        let take = q.len().min(most as usize);
        for i in 0..take {
            let row = q.pop_front().unwrap();
            // SAFETY: `i < most`, so `rows.add(i)` is within the caller's buffer.
            unsafe { rows.add(i).write(row) };
        }
        if !lost.is_null() {
            // SAFETY: `lost` is valid writable storage when non-null.
            unsafe { *lost = fake.lost.load(Ordering::Acquire) as u64 };
        }
        take as u32
    }

    unsafe extern "C" fn fake_stop(host: *mut c_void) {
        // SAFETY: `host` points to `FakeKosmHost`.
        let fake = unsafe { &*(host as *const FakeKosmHost) };
        fake.stopped_host.store(true, Ordering::Release);
    }

    let dir = std::env::temp_dir().join(format!("gh-pvg-lens-drainer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let fake = Box::new(FakeKosmHost {
        level: AtomicUsize::new(0),
        pid: AtomicUsize::new(0),
        stopped_host: AtomicBool::new(false),
        drainer_saw_stopped_host: AtomicBool::new(false),
        queue: Mutex::new(VecDeque::with_capacity(4096)),
        lost: AtomicUsize::new(0),
        set_history: Mutex::new(Vec::new()),
    });
    let host_ptr = &*fake as *const FakeKosmHost as *mut c_void;

    let session = LensSession::open_for_gpu_ring_test(&dir, "vm", false, 8192).unwrap();
    let lens = session.handle();
    lens.set_counter_offset(-123_456);

    let memory = guesthouse_helper_mac::ram::for_test(0x1_0000_0000, HOST_PAGE);
    let gate = Arc::new(Gate::default());
    let shared = Box::new(Shared {
        memory,
        hostmem: None,
        raise: Arc::new(|| {}),
        export: None,
        told: gate_told(&gate),
        gate: Arc::clone(&gate),
        zero_copy_enabled: false,
        taken: Arc::new(Taken::new()),
        lens: lens.clone(),
    });
    let drainer = LensDrainer::start(Handle(host_ptr), fake_lens_set, fake_lens_read, lens.clone());
    assert!(drainer.is_some());
    let running = Running {
        host: host_ptr,
        stop: fake_stop,
        gpu_busy: None,
        modes: None,
        set_clock: None,
        _shared: shared,
        _doorbell: None,
        _archive: None,
        reporter: None,
        lens_drainer: drainer,
        gate,
    };

    // Turn on Light, then push 1,500 commits in ~150 ms (~10,000 commits/sec) while a concurrent
    // reader continuously parses `lens-gpu.bin` from another thread.
    lens.set_ask_for_test(AskDepth::Light, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while fake.level.load(Ordering::Acquire) != KOSM_HOST_LENS_LIGHT as usize {
        assert!(Instant::now() < deadline, "drainer did not call kosm_host_lens_set(LIGHT)");
        std::thread::sleep(Duration::from_millis(2));
    }

    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_stop_bg = Arc::clone(&reader_stop);
    let reader_dir = dir.clone();
    let reader = std::thread::spawn(move || {
        let mut checks = 0usize;
        while !reader_stop_bg.load(Ordering::Acquire) {
            if let Ok(Some(parsed)) = read_lens_gpu_ring(&reader_dir) {
                for rec in &parsed.records {
                    if let GpuRingBody::Row(row) = rec.body {
                        assert_eq!(row.kind, KOSM_HOST_LENS_COMMIT);
                        assert_eq!(row.pid, 4242);
                        assert!((1..=1500).contains(&row.commit_no));
                    }
                }
                checks += 1;
            }
            std::thread::yield_now();
        }
        checks
    });

    const TOTAL_COMMITS: u64 = 1500;
    for batch in 0..30u64 {
        {
            let mut q = fake.queue.lock().unwrap();
            for j in 1..=50u64 {
                let commit_no = batch * 50 + j;
                q.push_back(KosmLensRow {
                    kind: KOSM_HOST_LENS_COMMIT,
                    pid: 4242,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no,
                    t: [
                        commit_no * 10,
                        commit_no * 10 + 1,
                        commit_no * 10 + 2,
                        commit_no * 10 + 3,
                        commit_no * 10 + 5,
                    ],
                    ..KosmLensRow::default()
                });
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Upgrade to Deep with pid filter, verify level update and lost count reporting.
    lens.set_ask_for_test(AskDepth::Deep, 4242);
    let deadline = Instant::now() + Duration::from_secs(2);
    while fake.level.load(Ordering::Acquire) != KOSM_HOST_LENS_DEEP as usize {
        assert!(Instant::now() < deadline, "drainer did not switch to DEEP");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(fake.pid.load(Ordering::Acquire), 4242);
    fake.lost.store(7, Ordering::Release);

    // Wait until the drainer has emptied the fake dylib queue.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fake.queue.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "drainer did not empty queue");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Drop Running: drainer must finish and set OFF strictly before fake_stop runs.
    drop(running);
    reader_stop.store(true, Ordering::Release);
    assert!(reader.join().unwrap() > 0);
    assert!(fake.stopped_host.load(Ordering::Acquire));
    assert!(!fake.drainer_saw_stopped_host.load(Ordering::Acquire));
    let history = fake.set_history.lock().unwrap().clone();
    assert_eq!(
        history,
        vec![(KOSM_HOST_LENS_LIGHT, 0), (KOSM_HOST_LENS_DEEP, 4242), (KOSM_HOST_LENS_OFF, 0)]
    );

    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    let mut seen_commits = Vec::new();
    let mut saw_clock_with_offset = false;
    let mut max_lost = 0u64;
    for rec in &parsed.records {
        match rec.body {
            GpuRingBody::Row(row) => seen_commits.push(row.commit_no),
            GpuRingBody::Clock(clock) => {
                assert!(clock.mach_ns > 0 && clock.wall_ns > 0);
                if clock.has_counter_offset() && clock.counter_offset == -123_456 {
                    saw_clock_with_offset = true;
                }
                max_lost = max_lost.max(clock.lost_total);
            }
        }
    }
    let expected: Vec<u64> = (1..=TOTAL_COMMITS).collect();
    assert_eq!(seen_commits, expected);
    assert!(saw_clock_with_offset);
    assert_eq!(max_lost, 7);
    assert_eq!(parsed.torn_slots, 0);

    std::fs::remove_dir_all(&dir).unwrap();
}
