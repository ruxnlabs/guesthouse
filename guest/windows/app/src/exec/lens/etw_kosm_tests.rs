use super::*;
use crate::exec::lens::correlate::{RawCapture, RawModule};
use crate::exec::lens::etw_parse::{DxgAllocKind, RawVramEvent, replay_vram_events};
use guesthouse_lens_capture::{AllocHotspot, is_system_frame};

const SYNC: ClockSync = ClockSync {
    guest_start_ns: 0,
    guest_end_ns: 1_000_000_000,
    qpc_freq: 1_000_000_000,
    qpc_start: 0,
    qpc_end: 1_000_000_000,
    counter_start: None,
    counter_end: None,
    counter_freq: None,
};

const MIB: u64 = 1024 * 1024;

fn encode_kosm_payload(pid: u32, open_serial: u32, serial: u32, size: u64, kind: u32, flags: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(KOSM_REGION_EVENT_BYTES);
    buf.extend_from_slice(&pid.to_le_bytes());
    buf.extend_from_slice(&open_serial.to_le_bytes());
    buf.extend_from_slice(&serial.to_le_bytes());
    buf.extend_from_slice(&size.to_le_bytes());
    buf.extend_from_slice(&kind.to_le_bytes());
    buf.extend_from_slice(&flags.to_le_bytes());
    buf
}

#[test]
fn parses_create_and_free_payloads_and_rejects_invalid_inputs() {
    for (raw_kind, expected_kind, counted) in [
        (KOSM_REGION_KIND_GUEST, KosmRegionKind::Guest, true),
        (KOSM_REGION_KIND_WINDOW, KosmRegionKind::Window, true),
        (KOSM_REGION_KIND_SURFACE, KosmRegionKind::Surface, false),
        (KOSM_REGION_KIND_PAGES, KosmRegionKind::Pages, true),
    ] {
        let mut payload = encode_kosm_payload(4242, 7, 99, 64 * MIB, raw_kind, 0x3);
        let created = parse_kosm_region_event(KOSM_ETW_OPCODE_CREATE, &payload).unwrap();
        assert_eq!(
            created,
            ParsedKosmRegionEvent {
                is_create: true,
                pid: 4242,
                open_serial: 7,
                serial: 99,
                size: 64 * MIB,
                kind: expected_kind,
                flags: 0x3,
            }
        );
        assert_eq!(created.kind.is_counted_in_region_bytes(), counted);

        // Trailing bytes from a newer driver remain forward-compatible.
        payload.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        let freed = parse_kosm_region_event(KOSM_ETW_OPCODE_FREE, &payload).unwrap();
        assert!(!freed.is_create);
        assert_eq!(freed.pid, 4242);
        assert_eq!(freed.open_serial, 7);
        assert_eq!(freed.serial, 99);
        assert_eq!(freed.size, 64 * MIB);
        assert_eq!(freed.kind, expected_kind);
    }

    // Free may carry size 0, while create with size 0 is rejected.
    let zero_size = encode_kosm_payload(42, 1, 2, 0, KOSM_REGION_KIND_WINDOW, 0);
    assert!(parse_kosm_region_event(KOSM_ETW_OPCODE_CREATE, &zero_size).is_none());
    assert!(parse_kosm_region_event(KOSM_ETW_OPCODE_FREE, &zero_size).is_some());

    // Invalid opcodes, truncated payloads, zero serial/open_serial, unknown kind, and insane size.
    let valid = encode_kosm_payload(42, 1, 2, 64 * MIB, KOSM_REGION_KIND_PAGES, 0);
    assert!(parse_kosm_region_event(0, &valid).is_none());
    assert!(parse_kosm_region_event(3, &valid).is_none());
    assert!(parse_kosm_region_event(KOSM_ETW_OPCODE_CREATE, &valid[..27]).is_none());
    assert!(
        parse_kosm_region_event(
            KOSM_ETW_OPCODE_CREATE,
            &encode_kosm_payload(42, 0, 2, 64 * MIB, KOSM_REGION_KIND_PAGES, 0),
        )
        .is_none()
    );
    assert!(
        parse_kosm_region_event(
            KOSM_ETW_OPCODE_CREATE,
            &encode_kosm_payload(42, 1, 0, 64 * MIB, KOSM_REGION_KIND_PAGES, 0),
        )
        .is_none()
    );
    assert!(
        parse_kosm_region_event(KOSM_ETW_OPCODE_CREATE, &encode_kosm_payload(42, 1, 2, 64 * MIB, 0, 0),)
            .is_none()
    );
    assert!(
        parse_kosm_region_event(KOSM_ETW_OPCODE_CREATE, &encode_kosm_payload(42, 1, 2, 64 * MIB, 5, 0),)
            .is_none()
    );
    assert!(
        parse_kosm_region_event(
            KOSM_ETW_OPCODE_CREATE,
            &encode_kosm_payload(42, 1, 2, MAX_SANE_ALLOC_BYTES + 1, KOSM_REGION_KIND_PAGES, 0),
        )
        .is_none()
    );
}

#[test]
fn pairs_create_and_free_handles_out_of_order_qpc_and_excludes_surfaces() {
    let raw_events = vec![
        // Out-of-order free arrives earlier in buffer than its create, but has a higher QPC.
        RawKosmRegionEvent {
            qpc: 300,
            pid: 100,
            open_serial: 1,
            serial: 10,
            size: 64 * MIB,
            kind: KosmRegionKind::Window,
            flags: 0,
            is_create: false,
            addrs: vec![],
        },
        RawKosmRegionEvent {
            qpc: 100,
            pid: 100,
            open_serial: 1,
            serial: 10,
            size: 64 * MIB,
            kind: KosmRegionKind::Window,
            flags: 0,
            is_create: true,
            addrs: vec![0x1010],
        },
        // Second 64 MiB PAGES region overlaps live with the first -> peak 128 MiB, then leaks.
        RawKosmRegionEvent {
            qpc: 200,
            pid: 100,
            open_serial: 1,
            serial: 11,
            size: 64 * MIB,
            kind: KosmRegionKind::Pages,
            flags: 0,
            is_create: true,
            addrs: vec![0x1020],
        },
        // Same-QPC create+free for a transient 16 MiB GUEST region must apply create before free.
        RawKosmRegionEvent {
            qpc: 250,
            pid: 100,
            open_serial: 1,
            serial: 12,
            size: 16 * MIB,
            kind: KosmRegionKind::Guest,
            flags: 0,
            is_create: false,
            addrs: vec![],
        },
        RawKosmRegionEvent {
            qpc: 250,
            pid: 100,
            open_serial: 1,
            serial: 12,
            size: 16 * MIB,
            kind: KosmRegionKind::Guest,
            flags: 0,
            is_create: true,
            addrs: vec![0x1010],
        },
        // SURFACE region must be excluded so swapchains are not double-counted with DxgKrnl.
        RawKosmRegionEvent {
            qpc: 150,
            pid: 100,
            open_serial: 1,
            serial: 13,
            size: 32 * MIB,
            kind: KosmRegionKind::Surface,
            flags: 0,
            is_create: true,
            addrs: vec![0x1010],
        },
        // Unmatched free (region allocated before PID tracking started) must not underflow.
        RawKosmRegionEvent {
            qpc: 400,
            pid: 100,
            open_serial: 1,
            serial: 999,
            size: 64 * MIB,
            kind: KosmRegionKind::Window,
            flags: 0,
            is_create: false,
            addrs: vec![],
        },
    ];

    let summary = replay_kosm_region_events(raw_events, &SYNC, |addrs| match addrs.first().copied() {
        Some(0x1010) => "game.exe!UploadArena".into(),
        Some(0x1020) => "game.exe!BufferPool".into(),
        _ => UNKNOWN_FRAME.into(),
    });

    assert_eq!(summary.live_allocs, 1);
    assert_eq!(summary.live_bytes, 64 * MIB);
    // Peak at qpc=250: 64 (serial 10) + 64 (serial 11) + 16 (serial 12) = 144 MiB (SURFACE excluded).
    assert_eq!(summary.peak_bytes, 144 * MIB);
    assert_eq!(summary.total_allocs, 3);
    assert_eq!(summary.total_frees, 2);
    assert_eq!(
        summary.hotspots,
        vec![AllocHotspot { frame: "game.exe!BufferPool".into(), live_bytes: 64 * MIB, count: 1 }]
    );
}

#[test]
fn filters_by_payload_pid_and_tracks_live_handles_across_teardown() {
    let mut tracked = RawCapture::default();
    tracked.admit(777, 5, 6, 1000);
    let mut live = HashSet::new();

    let other_create = ParsedKosmRegionEvent {
        is_create: true,
        pid: 888,
        open_serial: 1,
        serial: 5,
        size: 64 * MIB,
        kind: KosmRegionKind::Window,
        flags: 0,
    };
    let other_free = ParsedKosmRegionEvent { is_create: false, ..other_create };
    assert!(!accept_kosm_region_event(&other_create, &tracked, 10, &mut live, 1024));
    assert!(!accept_kosm_region_event(&other_free, &tracked, 10, &mut live, 1024));
    assert!(live.is_empty());

    // Surface regions are rejected even for a tracked PID.
    let surface_create = ParsedKosmRegionEvent {
        is_create: true,
        pid: 777,
        open_serial: 1,
        serial: 6,
        size: 16 * MIB,
        kind: KosmRegionKind::Surface,
        flags: 0,
    };
    assert!(!accept_kosm_region_event(&surface_create, &tracked, 10, &mut live, 1024));
    assert!(live.is_empty());

    // Tracked PID create is accepted and recorded in live_kosm_handles.
    let own_create = ParsedKosmRegionEvent {
        is_create: true,
        pid: 777,
        open_serial: 2,
        serial: 10,
        size: 64 * MIB,
        kind: KosmRegionKind::Pages,
        flags: 0,
    };
    assert!(accept_kosm_region_event(&own_create, &tracked, 10, &mut live, 1024));
    assert!(live.contains(&kosm_region_key(2, 10)));

    // Free carrying owner PID 777 is accepted (even if the process is no longer in tracked or
    // the ETW header PID was System PID 4 during D3/teardown).
    tracked.retire(777, 11);
    let own_free = ParsedKosmRegionEvent { is_create: false, ..own_create };
    let foreign = ParsedKosmRegionEvent { serial: 99, ..own_free };
    assert!(!accept_kosm_region_event(&foreign, &tracked, 12, &mut live, 1024));
    assert!(accept_kosm_region_event(&own_free, &tracked, 12, &mut live, 1024));
    assert!(live.is_empty());
}

#[test]
fn separates_keys_across_contexts_and_from_dxgkrnl_handles() {
    // Same 32-bit serial in two different context generations produces distinct keys.
    let k1 = kosm_region_key(1, 42);
    let k2 = kosm_region_key(2, 42);
    assert_ne!(k1, k2);
    // Valid keys always have non-zero upper 32 bits, disjoint from 32-bit WDDM handles.
    assert!(k1 > u64::from(u32::MAX));
    assert!(k2 > u64::from(u32::MAX));

    // Freeing (open_serial=1, serial=42) must not touch (open_serial=2, serial=42).
    let kosm_events = vec![
        RawKosmRegionEvent {
            qpc: 10,
            pid: 50,
            open_serial: 1,
            serial: 42,
            size: 64 * MIB,
            kind: KosmRegionKind::Window,
            flags: 0,
            is_create: true,
            addrs: vec![0x5010],
        },
        RawKosmRegionEvent {
            qpc: 20,
            pid: 50,
            open_serial: 2,
            serial: 42,
            size: 32 * MIB,
            kind: KosmRegionKind::Pages,
            flags: 0,
            is_create: true,
            addrs: vec![0x5020],
        },
        RawKosmRegionEvent {
            qpc: 30,
            pid: 50,
            open_serial: 1,
            serial: 42,
            size: 64 * MIB,
            kind: KosmRegionKind::Window,
            flags: 0,
            is_create: false,
            addrs: vec![],
        },
    ];
    let kosm_summary = replay_kosm_region_events(kosm_events.clone(), &SYNC, |_| "app.exe!Grow".into());
    assert_eq!(kosm_summary.live_allocs, 1);
    assert_eq!(kosm_summary.live_bytes, 32 * MIB);
    assert_eq!(kosm_summary.peak_bytes, 96 * MIB);

    // DxgKrnl events with the exact same numeric handle values (42 and k2) live in an independent
    // tracker and cannot clobber or be clobbered by Kosmodrom region events.
    let dxg_events = vec![
        RawVramEvent {
            qpc: 15,
            pid: 50,
            kind: DxgAllocKind::Adapter,
            event_id: 33,
            handle: 42,
            bytes: 8 * MIB,
            is_create: true,
            addrs: vec![],
        },
        RawVramEvent {
            qpc: 25,
            pid: 50,
            kind: DxgAllocKind::Adapter,
            event_id: 33,
            handle: k2,
            bytes: 12 * MIB,
            is_create: true,
            addrs: vec![],
        },
        RawVramEvent {
            qpc: 35,
            pid: 50,
            kind: DxgAllocKind::Adapter,
            event_id: 34,
            handle: k2,
            bytes: 12 * MIB,
            is_create: false,
            addrs: vec![],
        },
    ];
    let tracked = HashSet::from([50u32]);
    let dxg_summary = replay_vram_events(dxg_events, &tracked, &SYNC, |_| "app.exe!Swapchain".into());
    assert_eq!(dxg_summary.live_bytes, 8 * MIB);
    assert_eq!(dxg_summary.peak_bytes, 20 * MIB);
    assert_eq!(kosm_summary.live_bytes, 32 * MIB);

    // RawCapture::addrs() must include Kosmodrom region stack addresses for PDB symbol lookup.
    let mut raw = RawCapture::default();
    raw.kosm_region_events = kosm_events;
    let addrs = raw.addrs(8);
    assert!(addrs.contains(&0x5010));
    assert!(addrs.contains(&0x5020));
}

#[test]
fn region_stack_attribution_skips_kosm_driver_dlls_without_changing_global_system_frames() {
    let mut raw = RawCapture::default();
    raw.pids = HashSet::from([1]);
    raw.modules = vec![
        RawModule { pid: 1, base: 0x1000, size: 0x1000, path: r"C:\Windows\System32\win32u.dll".into() },
        RawModule { pid: 1, base: 0x2000, size: 0x1000, path: r"C:\Windows\System32\gdi32.dll".into() },
        RawModule { pid: 1, base: 0x3000, size: 0x1000, path: r"C:\Windows\System32\winemetal.dll".into() },
        RawModule { pid: 1, base: 0x4000, size: 0x1000, path: r"C:\Windows\System32\ruxnd3d12.dll".into() },
        RawModule { pid: 1, base: 0x5000, size: 0x1000, path: r"C:\game\Wicked.exe".into() },
    ];
    let mut names = Names::of(raw.module_map());
    names.add(
        &[0x1010, 0x2010, 0x3010, 0x4010, 0x5010],
        vec![
            Some("win32u.dll!NtGdiDdDDIEscape".into()),
            Some("gdi32.dll!D3DKMTEscape".into()),
            Some("winemetal.dll!wm_kosm_region_alloc_guest".into()),
            Some("ruxnd3d12.dll!CreateCommittedResource".into()),
            Some("Wicked.exe!AllocUploadArena".into()),
        ],
    );

    // Global `is_system_frame` stays false for Kosmodrom DLLs (CPU/crash profiling unchanged).
    assert!(!is_system_frame("winemetal.dll!wm_kosm_region_alloc_guest"));
    assert!(!is_system_frame("ruxnd3d12.dll!CreateCommittedResource"));
    assert!(!is_system_frame("ruxnvk.dll+0x40"));

    // Kosm region stack attribution skips past OS and Kosmodrom driver frames to the app caller.
    let mut kosm_stacks = KosmStackNames::of(&names);
    assert_eq!(
        &*kosm_stacks.frame_of(&[0x1010, 0x2010, 0x3010, 0x4010, 0x5010]),
        "Wicked.exe!AllocUploadArena"
    );
    // Pure driver-internal thread falls back to innermost Kosm driver frame (not win32u.dll).
    assert_eq!(&*kosm_stacks.frame_of(&[0x1010, 0x2010, 0x3010]), "winemetal.dll!wm_kosm_region_alloc_guest");
    // Pure system stack falls back to innermost system frame.
    assert_eq!(&*kosm_stacks.frame_of(&[0x1010, 0x2010]), "win32u.dll!NtGdiDdDDIEscape");
    assert_eq!(&*kosm_stacks.frame_of(&[]), UNKNOWN_FRAME);
}

#[test]
fn kosm_info_struct_layout_matches_ruxnwddm_escape_h() {
    assert_eq!(size_of::<RuxnwddmEscapeHeader>(), 16);
    assert_eq!(size_of::<RuxnwddmEscapeKosmInfo>(), 304);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, header), 0);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, ready), 16);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, helper_gone), 20);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, pool_bytes), 40);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, pool_used_bytes), 48);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, contexts_open), 56);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, regions), 128);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, region_bytes), 136);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, region_fails), 144);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, event_signalled), 176);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, surfaces_enabled), 184);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, owned_fp16_regions), 264);
    assert_eq!(offset_of!(RuxnwddmEscapeKosmInfo, shows_wait), 296);

    let req = RuxnwddmEscapeKosmInfo::new_request();
    assert_eq!(req.header.magic, RUXNWDDM_ESCAPE_MAGIC);
    assert_eq!(req.header.version, RUXNWDDM_ESCAPE_VERSION);
    assert_eq!(req.header.command, RUXNWDDM_ESCAPE_KOSM_INFO);
    assert_eq!(req.header.status, RUXNWDDM_STATUS_NOT_SUPPORTED);
    // Untouched buffer from a foreign driver must not pass validation.
    assert!(!req.is_valid_reply());

    let mut reply = req;
    reply.header.status = 0;
    assert!(reply.is_valid_reply());
    reply.header.magic = 0;
    assert!(!reply.is_valid_reply());
}

type EscapeResponder = Box<dyn FnMut(u32, &mut RuxnwddmEscapeKosmInfo) -> bool>;

struct FakeBackend {
    adapters: Vec<u32>,
    enum_calls: usize,
    query_calls: usize,
    closed: Vec<u32>,
    responder: EscapeResponder,
}

impl FakeBackend {
    fn new(
        adapters: Vec<u32>,
        responder: impl FnMut(u32, &mut RuxnwddmEscapeKosmInfo) -> bool + 'static,
    ) -> Self {
        Self { adapters, enum_calls: 0, query_calls: 0, closed: Vec::new(), responder: Box::new(responder) }
    }
}

impl KosmEscapeBackend for FakeBackend {
    fn enum_adapters(&mut self) -> Vec<u32> {
        self.enum_calls += 1;
        self.adapters.clone()
    }

    fn query_kosm_info(&mut self, adapter: u32, info: &mut RuxnwddmEscapeKosmInfo) -> bool {
        self.query_calls += 1;
        (self.responder)(adapter, info)
    }

    fn close_adapter(&mut self, adapter: u32) {
        self.closed.push(adapter);
    }
}

#[test]
fn poller_degrades_cleanly_when_no_ruxnwddm_adapter_exists() {
    // Case 1: zero adapters (or D3DKMT unavailable).
    let mut empty = KosmAdapterPoller::new(FakeBackend::new(vec![], |_, _| false));
    assert_eq!(empty.poll(), None);
    assert_eq!(empty.poll(), None);
    assert_eq!(empty.backend.enum_calls, 1, "absent adapter must not re-enumerate");
    assert_eq!(empty.backend.query_calls, 0);

    // Case 2: foreign adapters only (one rejects escape, one returns success without clearing status).
    let mut foreign = KosmAdapterPoller::new(FakeBackend::new(vec![10, 20], |adapter, _| adapter == 20));
    assert_eq!(foreign.poll(), None);
    assert_eq!(foreign.poll(), None);
    assert_eq!(foreign.backend.enum_calls, 1);
    assert_eq!(foreign.backend.query_calls, 2);
    assert_eq!(foreign.backend.closed, vec![10, 20], "every non-matching adapter handle must be closed");
}

#[test]
fn poller_selects_ruxnwddm_tracks_peaks_and_handles_drop_and_disconnect() {
    let mut step = 0usize;
    let backend = FakeBackend::new(vec![1, 2, 3], move |adapter, info| {
        if adapter != 2 {
            return false;
        }
        step += 1;
        match step {
            1 => {
                // First poll: adapter is ours, ready=0 (e.g. D3/starting).
                info.header.status = 0;
                info.ready = 0;
                true
            }
            2 => {
                info.header.status = 0;
                info.ready = 1;
                info.region_bytes = 256 * MIB;
                info.pool_used_bytes = 16 * MIB;
                info.region_fails = 1;
                true
            }
            3 => {
                info.header.status = 0;
                info.ready = 1;
                info.region_bytes = 128 * MIB;
                info.pool_used_bytes = 8 * MIB;
                info.region_fails = 3;
                true
            }
            _ => false, // Simulate device removal / escape error on poll 4.
        }
    });

    let mut poller = KosmAdapterPoller::new(backend);
    let mut acc = KosmAdapterAccumulator::default();

    assert_eq!(poller.poll(), None);
    assert_eq!(poller.backend.enum_calls, 1);
    assert_eq!(poller.backend.closed, vec![1, 3], "foreign adapters closed immediately");

    acc.record(poller.poll().unwrap());
    acc.record(poller.poll().unwrap());
    assert_eq!(poller.backend.enum_calls, 1, "subsequent polls reuse open adapter handle");

    // Fourth poll fails: adapter handle is closed and future polls become no-ops.
    assert_eq!(poller.poll(), None);
    assert_eq!(poller.poll(), None);
    assert_eq!(poller.backend.closed, vec![1, 3, 2]);

    let summary = acc.summary().unwrap();
    assert_eq!(summary.region_bytes, 128 * MIB);
    assert_eq!(summary.peak_region_bytes, 256 * MIB);
    assert_eq!(summary.pool_used_bytes, 8 * MIB);
    assert_eq!(summary.peak_pool_used_bytes, 16 * MIB);
    assert_eq!(summary.region_fails, 3);
    assert_eq!(summary.region_fails_delta, 2);
    assert_eq!(summary.samples, 2);

    // Dropping an open poller closes its cached adapter handle.
    let closed_on_drop = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let closed_ref = closed_on_drop.clone();
    struct DropSpy(std::rc::Rc<std::cell::RefCell<Vec<u32>>>);
    impl KosmEscapeBackend for DropSpy {
        fn enum_adapters(&mut self) -> Vec<u32> {
            vec![99]
        }
        fn query_kosm_info(&mut self, _: u32, info: &mut RuxnwddmEscapeKosmInfo) -> bool {
            info.header.status = 0;
            info.ready = 1;
            true
        }
        fn close_adapter(&mut self, adapter: u32) {
            self.0.borrow_mut().push(adapter);
        }
    }
    {
        let mut p = KosmAdapterPoller::new(DropSpy(closed_ref));
        assert!(p.poll().is_some());
    }
    assert_eq!(*closed_on_drop.borrow(), vec![99]);
}

#[test]
fn kosm_regions_report_json_has_process_and_adapter_scopes() {
    let empty = KosmRegionsReport {
        process: VramTracker::new(None).summary(),
        allocs_without_stack: 0,
        adapter: None,
    };
    assert!(!empty.has_data());

    let mut tracker = VramTracker::new(None);
    tracker.on_alloc(10, kosm_region_key(1, 1), 64 * MIB, 100, "Wicked.exe!GrowArena".into());
    let mut acc = KosmAdapterAccumulator::default();
    acc.record(KosmInfoSample { region_bytes: 192 * MIB, pool_used_bytes: 0, region_fails: 2 });

    let report =
        KosmRegionsReport { process: tracker.summary(), allocs_without_stack: 1, adapter: acc.summary() };
    assert!(report.has_data());
    let data = report.to_event_data();
    assert_eq!(data["scope"], "process");
    assert_eq!(data["live_allocs"], 1);
    assert_eq!(data["live_bytes"], 64 * MIB);
    assert_eq!(data["peak_bytes"], 64 * MIB);
    assert_eq!(data["total_allocs"], 1);
    assert_eq!(data["allocs_without_stack"], 1);
    assert_eq!(data["total_frees"], 0);
    assert_eq!(data["hotspots"][0]["frame"], "Wicked.exe!GrowArena");
    assert_eq!(data["hotspots"][0]["mb"], 64);
    assert_eq!(data["adapter"]["scope"], "adapter");
    assert_eq!(data["adapter"]["region_bytes"], 192 * MIB);
    assert_eq!(data["adapter"]["peak_region_bytes"], 192 * MIB);
    assert_eq!(data["adapter"]["pool_used_bytes"], 0);
    assert_eq!(data["adapter"]["region_fails"], 2);
    assert_eq!(data["adapter"]["region_fails_delta"], 0);
    assert_eq!(data["adapter"]["samples"], 1);
}

#[test]
fn counts_only_creations_without_a_stack() {
    let event = |is_create, kind, addrs: &[u64]| RawKosmRegionEvent {
        qpc: 1,
        pid: 10,
        open_serial: 1,
        serial: 1,
        size: MIB,
        kind,
        flags: 0,
        is_create,
        addrs: addrs.to_vec(),
    };
    let events = [
        event(true, KosmRegionKind::Pages, &[]),
        event(true, KosmRegionKind::Window, &[0x1000]),
        event(true, KosmRegionKind::Surface, &[]),
        event(false, KosmRegionKind::Pages, &[]),
    ];
    assert_eq!(count_without_stack(&events), 1);
}
