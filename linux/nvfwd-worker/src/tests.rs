// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use accounting::Account;
use allow::{AllowSet, Kind, Policy};
use bounce::{Bounce, Slots};
use fds::{Card, Fds};
use forward::Engine;
use guesthouse_frame_socket::sized_buffer;
use guesthouse_gpu_worker_proto::WorkerRamSpan;
use maps::{Map, Maps};
use objects::{Charge, Info, Memory, Objects};
use proto::*;
use rmargs::{Call, Fields};
use runs::{PAGE, Ram, runs_check};
use server::{Frame, Prepared, Proxy, recv_frame, send_frame};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::{
    fs::{FileExt, PermissionsExt},
    net::UnixStream,
};
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use tables::*;
use tempfile::{TempDir, tempdir};
use wake::{Wake, eventfd};

mod calls;
mod memory;
mod proxy;
mod random;

fn buffer(bytes: u64) -> OwnedFd {
    sized_buffer("nvfwd-test", bytes).unwrap()
}
fn read(file: &File, offset: u64, size: usize) -> Vec<u8> {
    let mut b = vec![0; size];
    file.read_exact_at(&mut b, offset).unwrap();
    b
}
fn cfg(dir: &Path) -> Config {
    let allow = dir.join("allow");
    fs::write(&allow, "ioctl 0x4e\nioctl 4f\nioctl 29\nioctl c8\nctrl 0xd01\nemuctrl 101\nuvm 30000001\n")
        .unwrap();
    Config {
        allow,
        sock: dir.join("worker.sock"),
        log: dir.join("calls.log"),
        nogpu: true,
        ..Config::default()
    }
}
fn args(s: &str) -> Result<Config, String> {
    Config::parse(s.split_whitespace().map(str::to_owned))
}
#[test]
fn cli_paths_limits_and_flags() {
    let c=args("--socket s --allow a --log l --detached --nogpu --trace 0 --max-vram 1000 --max-maps 4 --max-call-rate 0 --card 0:2:0.0 --card-minor 1 --show show.sock --require-sandbox 0").unwrap();
    assert!(c.nogpu && c.detached && !c.trace && !c.require_sandbox);
    assert_eq!(c.card.as_deref(), Some("0000:02:00.0"));
    assert_eq!(c.card_path(), "/dev/nvidia1");
    assert_eq!((c.max_vram, c.max_maps, c.max_call_rate), (1000, 4, 0));
    assert_eq!(
        (c.max_sysmem, c.max_uvm, c.max_objects, c.max_call_burst),
        (8 << 30, 32 << 30, 65536, 200000)
    );
    let defaults = args("--sock s --allow a --log l --no-pdeathsig --nogpu 0 --trace").unwrap();
    assert!(defaults.require_sandbox && defaults.detached && defaults.trace && !defaults.nogpu);
    assert_eq!((defaults.max_call_rate, defaults.max_maps), (20000, 7168));
}
#[test]
fn cli_rejects_bad_limits_and_addresses() {
    assert!(args("--allow a --sock s").is_err());
    for tail in [
        "--max-objects -1",
        "--max-maps 8192",
        "--nogpu 2",
        "--trace 10",
        "--card 0:2:20.0",
        "--card 0:2:00.8",
        "--max-vram",
        "--require-sandbox",
        "--bad x",
    ] {
        assert!(args(&format!("--sock s --allow a --log l {tail}")).is_err());
    }
}
#[test]
fn private_socket_log_and_jail_plan() {
    use guesthouse_jail::Grant;

    let d = tempdir().unwrap();
    let mut c = cfg(d.path());
    let listener = jail::bind(&c.sock).unwrap();
    assert_eq!(jail::bind(&c.sock).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    let _peer = UnixStream::connect(&c.sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener.accept().unwrap();
    let _log = jail::private_file(&c.log, false).unwrap();
    for path in [&c.sock, &c.log] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600)
    }
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&c.log, &link).unwrap();
    assert!(jail::private_file(&link, false).is_err());
    assert!(jail::bind(&link).is_err());
    assert_eq!(link.read_link().unwrap(), c.log);
    for entry in d.path().read_dir().unwrap() {
        assert!(!entry.unwrap().file_name().as_encoded_bytes().starts_with(b".nvfwd-"));
    }
    let linked = d.path().join("linked");
    std::os::unix::fs::symlink(d.path(), &linked).unwrap();
    assert!(jail::bind(&linked.join("sock")).is_err());
    assert_eq!(jail::plan(&c).paths.len(), 1);
    c.nogpu = false;
    c.card_minor = 7;
    c.render_node = Some("/dev/dri/renderD129".into());
    c.sensord = Some("/opt/sensord".into());
    c.show = Some(d.path().join("show.sock"));
    let plan = jail::plan(&c);
    assert_eq!(
        plan.paths,
        [
            (Grant::Read, c.allow.clone()),
            (Grant::Device, "/dev/nvidiactl".into()),
            (Grant::Device, "/dev/nvidia7".into()),
            (Grant::Device, "/dev/nvidia-uvm".into()),
            (Grant::Device, "/dev/dri/renderD129".into()),
        ]
    );
}
#[test]
fn guest_header_offsets_and_endianness() {
    let mut req = NvfwdReq {
        op: NVFWD_OP_IOCTL,
        fdid: 11,
        cmd: 0x12345678,
        nfix: 1,
        len: 10,
        ret: -4,
        a0: 9,
        a1: 8,
        a2: 7,
        a3: 6,
        ..Default::default()
    };
    req.fix[0] = fix(NVFWD_FIX_PAGES, 13, 16);
    let b = req.encode();
    assert_eq!(b.len(), 2104);
    assert_eq!(&b[8..12], &[0x78, 0x56, 0x34, 0x12]);
    assert_eq!(u32_at(&b, 20) as i32, -4);
    assert_eq!(u64_at(&b, 48), 6);
    assert_eq!((u32_at(&b, 56), u32_at(&b, 60), u32_at(&b, 64)), (2, 13, 16));
    assert_eq!(NvfwdReq::decode(&b), req);
}
#[test]
fn allow_all_kinds_hex_and_reload() {
    let list = AllowSet::parse(
        "ioctl c9 comment\nctrl 0x3d05\nclass 0\nmemclass 71\nuvm 0X21\nemuctrl 101\nlimit 27\nclient 2b\n# class 1\nwrong 1\nctrl x",
    );
    for (k, v) in [
        (Kind::Ioctl, 201),
        (Kind::Ctrl, 0x3d05),
        (Kind::Class, 0),
        (Kind::Memclass, 0x71),
        (Kind::Uvm, 33),
        (Kind::Emuctrl, 257),
        (Kind::Limit, 0x27),
        (Kind::Client, 43),
    ] {
        assert!(list.has(k, v))
    }
    assert!(!list.has(Kind::Class, 1) && !list.has(Kind::Ctrl, 257));
    let d = tempdir().unwrap();
    let c = cfg(d.path());
    let mut policy = Policy::open(&c.allow, File::create(&c.log).unwrap()).unwrap();
    assert!(policy.allowed(Kind::Ioctl, 0xc8));
    let mut f = File::create(&c.allow).unwrap();
    writeln!(f, "ioctl 0xc9").unwrap();
    f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(123)).unwrap();
    policy.reload().unwrap();
    assert!(policy.allowed(Kind::Ioctl, 0xc9));
    assert!(!policy.allowed(Kind::Ioctl, 0xc8));
    fs::remove_file(&c.allow).unwrap();
    assert!(policy.reload().is_err() && policy.allow.has(Kind::Ioctl, 0xc9));
}
#[test]
fn refusal_dedup_cap_and_whole_lines() {
    let dir = tempdir().unwrap();
    let c = cfg(dir.path());
    let mut policy = Policy::open(&c.allow, File::create(&c.log).unwrap()).unwrap();
    for i in 0..100 {
        for _ in 0..3 {
            policy.note("REFUSED", Kind::Ctrl, i)
        }
    }
    let mut bytes = [0; NVFWD_REFUSED_LINE * NVFWD_REFUSED_MAX];
    let len = policy.refused(&mut bytes) as usize;
    let text = std::str::from_utf8(&bytes[..len]).unwrap();
    assert_eq!(text.lines().count(), 64);
    assert_eq!(text.lines().last(), Some(NVFWD_REFUSED_FULL));
    assert_eq!(fs::read_to_string(c.log).unwrap().lines().count(), 100);
    assert_eq!(policy.refused(&mut [0; 8]), 0);
}
#[test]
fn bucket_reservations_refill_and_disable() {
    let b = callrate::CallRate::new(10, 2);
    assert_eq!((b.wait_ns(0), b.wait_ns(0), b.wait_ns(0)), (0, 0, 100_000_000));
    assert_eq!(b.wait_ns(125_000_000), 75_000_000);
    assert_eq!(b.wait_ns(900_000_000), 0);
    assert_eq!(callrate::CallRate::new(0, 0).wait_ns(0), 0);
}
#[test]
fn concurrent_bucket_charges_are_atomic() {
    let b = callrate::CallRate::new(1, 1);
    let mut waits = thread::scope(|s| {
        let handles: Vec<_> = (0..8).map(|_| s.spawn(|| b.wait_ns(0))).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    waits.sort();
    assert_eq!(waits, (0..8).map(|i| i * 1_000_000_000).collect::<Vec<u64>>());
}

fn run_list(first: u64, runs: &[(u64, u64)]) -> Vec<u8> {
    let mut b = vec![0; 16];
    put32(&mut b, 0, runs.len() as u32);
    put64(&mut b, 8, first);
    for &(gpa, len) in runs {
        b.extend(gpa.to_le_bytes());
        b.extend(len.to_le_bytes())
    }
    b
}
#[test]
fn runs_require_whole_aligned_pages_and_capacity() {
    for b in [
        vec![0; 15],
        run_list(0, &[]),
        run_list(0, &[(0, 0)]),
        run_list(0, &[(1, PAGE)]),
        run_list(0, &[(0, PAGE + 1)]),
        run_list(0, &[(u64::MAX - PAGE + 1, 2 * PAGE)]),
        run_list(0, &[(0, 2 * PAGE), (0, PAGE)]),
        run_list(PAGE, &[(0, PAGE)]),
    ] {
        assert!(runs_check(&b, 2 * PAGE, 1).is_none());
    }
    let mut b = run_list(7, &[(0, PAGE)]);
    assert_eq!(runs_check(&b, PAGE, PAGE - 7).unwrap().total, PAGE);
    assert!(runs_check(&b, PAGE, PAGE - 6).is_none());
    assert!(runs_check(&b, PAGE, 0).is_none());
    put32(&mut b, 0, u32::MAX);
    assert!(runs_check(&b, PAGE, 1).is_none());
}
fn spans() -> Vec<WorkerRamSpan> {
    vec![
        WorkerRamSpan { gpa: 0, mem_offset: 0, size: PAGE },
        WorkerRamSpan { gpa: 1 << 32, mem_offset: PAGE, size: PAGE },
    ]
}
#[test]
fn split_ram_hole_and_partial_failure_refund() {
    let file = File::from(buffer(PAGE * 2));
    file.write_all_at(&[5], 12).unwrap();
    file.write_all_at(&[9], PAGE).unwrap();
    let ram = Ram::new(file.try_clone().unwrap().into(), PAGE * 2, spans(), 2).unwrap();
    assert!(ram.map(&run_list(0, &[(0, PAGE), (PAGE, PAGE)]), 1).is_none());
    let list = run_list(12, &[(0, PAGE), (1 << 32, PAGE)]);
    let pin = ram.map(&list, PAGE).unwrap();
    // SAFETY: pin covers the two pages referenced by these offsets.
    unsafe {
        let ptr = pin.address() as *mut u8;
        assert_eq!(ptr.read_volatile(), 5);
        assert_eq!(ptr.add(PAGE as usize - 12).read_volatile(), 9);
        ptr.add(PAGE as usize - 12).write_volatile(10);
    }
    assert_eq!(read(&file, PAGE, 1), [10]);
    assert!(ram.map(&list, PAGE).is_none());
    drop(pin);
    assert!(ram.map(&list, PAGE).is_some());
}
#[test]
fn invalid_guest_spans_are_rejected() {
    for (start, offset) in [(0, PAGE), (PAGE, 0), (PAGE, 2 * PAGE), (1, PAGE), (u64::MAX - PAGE + 1, PAGE)] {
        let mut v = spans();
        v[1].gpa = start;
        v[1].mem_offset = offset;
        assert!(Ram::new(buffer(PAGE * 2), PAGE * 2, v, 10).is_err());
    }
}
#[test]
fn bounce_is_private_and_restores_patches_before_publication() {
    let file = File::from(buffer(NVFWD_SLOTS_BAR_SIZE));
    let slots = Slots::new(&file).unwrap();
    let req = NvfwdReq { op: NVFWD_OP_IOCTL, len: 16, cmd: 123, ..Default::default() };
    file.write_all_at(&req.encode(), 0).unwrap();
    file.write_all_at(&[1; 16], NVFWD_HDR_SIZE as u64).unwrap();
    let lease = slots.enter(0).unwrap();
    let mut b = Bounce::new().unwrap();
    let mut r = lease.take(&mut b).ok().unwrap();
    file.write_all_at(&[2; 16], NVFWD_HDR_SIZE as u64).unwrap();
    file.write_all_at(&[0; 16], 0).unwrap();
    assert_eq!(r.cmd, 123);
    assert_eq!(b.data(), [1; 16]);
    b.patch(0, &[99; 8]);
    b.patch(4, &[98; 8]);
    b.data_mut()[15] = 8;
    r.ret = 11;
    r.a3 = 21;
    lease.finish(&r, &mut b);
    assert_eq!(read(&file, NVFWD_HDR_SIZE as u64, 12), [1; 12]);
    assert_eq!(read(&file, NVFWD_HDR_SIZE as u64 + 15, 1), [8]);
    assert_eq!(u32_at(&read(&file, 20, 4), 0), 11);
    assert_eq!(u64_at(&read(&file, 48, 8), 0), 21);
}
#[test]
fn busy_slot_and_oversized_copies() {
    let file = File::from(buffer(NVFWD_SLOTS_BAR_SIZE));
    let slots = Slots::new(&file).unwrap();
    let s = slots.enter(0).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            assert!(matches!(slots.enter(0),Err(e) if e==-libc::EBUSY));
            assert!(slots.enter(1).is_ok());
        });
    });
    let mut b = Bounce::new().unwrap();
    for (len, nfix) in [(0, 129), (NVFWD_DATA_SIZE as u32 + 1, 0)] {
        let req = NvfwdReq { op: NVFWD_OP_IOCTL, len, nfix, ..Default::default() };
        file.write_all_at(&req.encode(), 0).unwrap();
        assert!(s.take(&mut b).is_err())
    }
    drop(s);
    assert!(slots.enter(0).is_ok())
}
#[test]
fn window_alignment_coalescing_and_limits() {
    let mut m = Maps::new(8 << 20, 3, 2 * PAGE);
    let left = m.claim(PAGE, None).unwrap();
    let large = m.claim(2 << 20, None).unwrap();
    let uvm = m.claim(PAGE, Some(1 << 32)).unwrap();
    assert_eq!((left.offset, large.offset, uvm.offset), (0, 2 << 20, 4 << 20), "UVM has the upper half");
    assert!(m.claim(PAGE, None).is_none());
    assert!(!m.matches(Map { address: None, ..uvm }));
    m.release(left);
    assert!(m.claim(PAGE * 2, Some(1 << 32)).is_none());
    m.release(large);
    m.release(uvm);
    assert!(m.claim(8 << 20, None).is_none(), "the halves don't become one");
    assert_eq!(m.claim(4 << 20, None).unwrap().offset, 0);
    assert_eq!(m.claim(2 * PAGE, Some(1 << 32)).unwrap().offset, 4 << 20);
}

fn root(o: &mut Objects, client: u32, file: u32) {
    assert!(o.claim(Charge::default()));
    o.add(Charge::default(), 0, Info { client, parent: client, object: client, file, ..Default::default() });
}

fn fix(kind: u32, at: u32, target: u32) -> NvfwdFix {
    NvfwdFix { kind, at, target, pad: 0 }
}
fn cmd(nr: u32, bytes: usize) -> u32 {
    0xc0004600 | (bytes as u32) << 16 | nr
}
fn fields(nr: u32, n: usize, d: &[u8], f: &[NvfwdFix]) -> Result<Fields, i32> {
    Call::parse(cmd(nr, n), d)?.fields(d, f, Branch::V615)
}
fn test_engine(c: Config) -> Engine {
    let wake = Wake::new(&buffer(PAGE), eventfd().unwrap()).unwrap();
    let s = sensors::Sensors::new(&c, &Card::default(), tempfile::tempfile().unwrap()).unwrap();
    Engine {
        policy: Mutex::new(Policy::open(&c.allow, File::create(&c.log).unwrap()).unwrap()),
        window: Mutex::new(window::Window::new(c.win_size, c.max_maps, c.max_uvm)),
        rate: callrate::CallRate::new(0, 0),
        fds: Fds::new(wake, Objects::new(c.max_objects, c.max_vram, c.max_sysmem), s),
        card: Card::default(),
        ram: Ram::new(buffer(PAGE * 2), PAGE * 2, spans(), 1).unwrap(),
        show: None,
        driver: |_, _, _| -libc::ENOTTY,
        cfg: c,
    }
}
#[test]
fn a_kernel_that_cant_confine_the_sensors_still_gets_the_card() {
    for (abi, sandbox, kept) in [
        (0, true, false),
        (4, true, false),
        (5, true, false),
        (6, true, true),
        (0, false, true),
        (5, false, false),
    ] {
        let mut c =
            Config { sensord: Some("/bin/true".into()), require_sandbox: sandbox, ..Config::default() };
        c.leave_out(abi);
        assert_eq!((c.sensord.is_some(), c.require_sandbox), (kept, sandbox), "ABI {abi}");
    }
}
#[test]
fn a_render_node_that_isnt_there_costs_only_the_picture() {
    let dir = tempdir().unwrap();
    let mut c = Config { render_node: Some(dir.path().join("renderD128")), ..Config::default() };
    c.leave_out(6);
    assert_eq!(c.render_node, None);
    c.render_node = Some("/dev/null".into());
    c.leave_out(6);
    assert!(c.render_node.is_some(), "one that is there is still looked at");
}
#[test]
fn failed_mmap_keeps_read_only_policy() {
    let dir = tempdir().unwrap();
    let engine = test_engine(Config { max_maps: 0, ..cfg(dir.path()) });
    let (stream, _peer) = UnixStream::pair().unwrap();
    let proxy = Proxy::new(stream);
    let mut b = Bounce::new().unwrap();
    let id = engine.fds.open(&engine.cfg, NVFWD_DEV_GPU.into(), false).unwrap() as u32;
    let file = engine.fds.hold(id).unwrap();
    file.note_mapping(1, NVFWD_MAP_WRITE_COMBINED);
    let mut map = NvfwdReq { a0: PAGE, ..request(NVFWD_OP_MMAP, id) };
    for (prot, expected) in [(0, libc::EINVAL), (1, libc::ENOMEM), (3, libc::EINVAL)] {
        map.a1 = prot;
        assert_eq!(engine.handle(&proxy, &mut map, &mut b), Err(-expected));
    }
    assert_eq!(file.mapping(&map), Err(-libc::EINVAL));
}
#[test]
fn fd_holds_prevent_id_reuse_and_defer_cleanup() {
    let dir = tempdir().unwrap();
    let engine = test_engine(cfg(dir.path()));
    let c = &engine.cfg;
    let table = &engine.fds;
    assert_eq!(table.open(c, 0, false).unwrap(), 1);
    let held = table.hold(1).unwrap();
    root(&mut table.objects.lock().unwrap(), 1, 1);
    held.note_mapping(1, NVFWD_MAP_WRITE_COMBINED);
    assert_eq!(held.mapping(&NvfwdReq { a1: 2, ..Default::default() }), Err(-libc::EINVAL));
    table.close(1);
    assert!(table.hold(1).is_err());
    assert_eq!(table.open(c, 1, false).unwrap(), 2);
    assert!(table.objects.lock().unwrap().has_client(1));
    drop(held);
    assert!(!table.objects.lock().unwrap().has_client(1));
    assert_eq!(table.open(c, 2, true).unwrap(), 1);
}
#[test]
fn wake_arms_once_and_caches_consumed_edge() {
    let page = buffer(PAGE);
    let bits = File::from(page.try_clone().unwrap());
    let event = eventfd().unwrap();
    let notification = event.try_clone().unwrap();
    let wake = Wake::new(&page, event).unwrap();
    wake.set_msi(true);
    let (mut input, mut output) = io::pipe().unwrap();
    let fd = input.as_raw_fd();
    wake.open(71, fd, false);
    assert_eq!(wake.poll(71, fd, 1, true), 0);
    output.write_all(&[1]).unwrap();
    let mut p = libc::pollfd { fd: notification.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: p is a live pollfd for the eventfd.
    assert_eq!(unsafe { libc::poll(&mut p, 1, 2000) }, 1);
    assert_eq!(u64_at(&read(&bits, 8, 8), 0), 1 << 7);
    use std::io::Read;
    input.read_exact(&mut [0]).unwrap();
    assert_eq!(wake.poll(71, fd, 1, false), 1);
    assert_eq!(wake.poll(71, fd, 1, false), 0);
    wake.forget(71, fd);
    wake.reset();
    assert_eq!(u64_at(&read(&bits, 8, 8), 0), 0);
    wake.open(71, fd, true);
    assert_eq!(wake.poll(71, fd, 1, true), -libc::EOPNOTSUPP);
}
fn request(op: u32, fdid: u32) -> NvfwdReq {
    NvfwdReq { op, fdid, ret: -999, ..Default::default() }
}

fn allocation(class: u32, object: u32) -> [u8; 56] {
    let mut a = [0; 56];
    put32(&mut a, 0, 42);
    put32(&mut a, 4, 42);
    put32(&mut a, 8, object);
    put32(&mut a, 12, class);
    put32(&mut a, 40, u32::MAX);
    a
}

fn sensor_fixture(dir: &Path) -> (Config, Card) {
    let mut c = cfg(dir);
    let helper = dir.join("sensord");
    let mut rustc = std::process::Command::new("rustc");
    rustc.args(["--edition=2024", "-Dwarnings", "tests/fixtures/sensord.rs", "-o"]).arg(&helper);
    c.require_sandbox = guesthouse_jail::landlock::abi() != 0;
    if c.require_sandbox {
        rustc.arg("--cfg=landlock");
    }
    assert!(rustc.status().unwrap().success());
    c.sensord = Some(helper);
    c.nogpu = false;
    c.card_minor = 1;
    let mut card = Card::default();
    card.gpu = 0x300;
    card.instance = 2;
    (c, card)
}
#[test]
fn sensor_daemon_protocol_and_zero_fallback_after_disconnect() {
    let d = tempdir().unwrap();
    let (c, card) = sensor_fixture(d.path());
    let mut s = sensors::Sensors::new(&c, &card, tempfile::tempfile().unwrap()).unwrap();
    let mut a = allocation(CLASS_SENSOR_PAGE, 15);
    put32(&mut a, 32, 8);
    put64(&mut a, 48, 0x51);
    let req = request(NVFWD_OP_IOCTL, 1);
    let call = Call { nr: ESC_RM_ALLOC, at: 0, size: 48 };
    let fields = call.fields(&a, &[fix(0, 16, 48)], Branch::V615).unwrap();
    assert!(s.answer(&req, call, &fields, &mut a, false));
    assert_eq!(u32_at(&a, 40), 0);
    assert_eq!(u64_at(&read(&s.page, 0, 8), 0), 0x51);
    s.file_closed(1);
    assert_eq!(read(&s.page, 0, PAGE as usize), vec![0; PAGE as usize]);
}

#[test]
fn sensor_daemon_drop_reaps_unresponsive_child_before_worker_confinement() {
    let d = tempdir().unwrap();
    let (c, mut card) = sensor_fixture(d.path());
    card.instance = 3;
    let s = sensors::Sensors::new(&c, &card, tempfile::tempfile().unwrap()).unwrap();
    let pid = u32_at(&read(&s.page, 0, 4), 0) as libc::pid_t;
    assert!(pid > 0);
    drop(s);
    // SAFETY: check only this fixture's PID and discard the exit status.
    let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(result, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
}

#[test]
fn sensor_daemon_drop_reaps_unresponsive_child_after_worker_confinement() {
    const CHILD_ENV: &str = "NVFWD_TEST_POST_JAIL_SENSORD_REAP";
    if std::env::var_os(CHILD_ENV).is_none() {
        let d = tempdir().unwrap();
        let (c, _) = sensor_fixture(d.path());
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("tests::sensor_daemon_drop_reaps_unresponsive_child_after_worker_confinement")
            .arg("--test-threads=1")
            .env(CHILD_ENV, c.sensord.unwrap())
            .env("NVFWD_TEST_ALLOW_PATH", &c.allow)
            .status()
            .unwrap();
        assert!(status.success(), "post-jail sensord reap subprocess failed: {status}");
        return;
    }

    let sensord = PathBuf::from(std::env::var_os(CHILD_ENV).unwrap());
    let allow = PathBuf::from(std::env::var_os("NVFWD_TEST_ALLOW_PATH").unwrap());
    let mut c = Config {
        allow,
        card_minor: 1,
        sensord: Some(sensord),
        nogpu: false,
        require_sandbox: guesthouse_jail::landlock::abi() != 0,
        ..Config::default()
    };
    // Open a pidfd to the parent test runner BEFORE entering D_1 scope isolation.
    // SAFETY: getppid/pidfd_open take only scalar arguments.
    let parent_pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getppid(), 0) };
    assert!(parent_pidfd >= 0);

    // Rust's libtest harness keeps a coordinator thread even under `--test-threads=1`.
    // Fork once inside this isolated single-test subprocess so `only_thread()` sees 1 thread.
    // SAFETY: no other test is executing in this `--exact --test-threads=1` subprocess.
    let worker_pid = unsafe { libc::fork() };
    assert!(worker_pid >= 0, "fork failed: {}", io::Error::last_os_error());
    if worker_pid > 0 {
        let mut status: libc::c_int = 0;
        // SAFETY: wait for the single forked child.
        assert_eq!(unsafe { libc::waitpid(worker_pid, &mut status, 0) }, worker_pid);
        // SAFETY: close pre-opened pidfd in parent.
        unsafe { libc::close(parent_pidfd as i32) };
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "single-threaded confined worker child failed: status={status:#x}"
        );
        return;
    }

    let exit_code: i32 = (|| {
        jail::isolate_scopes(c.require_sandbox).map_err(|e| format!("isolate_scopes: {e}"))?;
        let mut card = Card::default();
        card.gpu = 0x300;
        card.instance = 3;
        let s = sensors::Sensors::new(&c, &card, tempfile::tempfile().map_err(|e| e.to_string())?)
            .map_err(|e| format!("Sensors::new: {e}"))?;
        let child_pid = u32_at(&read(&s.page, 0, 4), 0) as libc::pid_t;
        if child_pid <= 0 {
            return Err("sensord did not publish child pid".to_string());
        }
        // Keep `nogpu = true` only for worker Landlock paths (no /dev/nvidia1 on CI host).
        c.nogpu = true;
        jail::confine(&c).map_err(|e| format!("jail::confine: {e}"))?;

        // Post-jail: raw `SYS_kill` must be blocked by seccomp (`EPERM`).
        // SAFETY: probe signal 0 on our own child.
        if unsafe { libc::kill(child_pid, 0) } != -1
            || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
        {
            return Err("expected EPERM on raw SYS_kill post-jail".to_string());
        }

        // Post-jail: `pidfd_send_signal` to an external process outside D_1 must be blocked by
        // Landlock `LANDLOCK_SCOPE_SIGNAL` (`EPERM` on ABI >= 6).
        if guesthouse_jail::landlock::abi() >= 6 {
            // SAFETY: probe signal 0 on pre-opened parent pidfd.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    parent_pidfd as i32,
                    0,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
                return Err(format!(
                    "expected EPERM on external pidfd_send_signal, got rc={rc} err={}",
                    io::Error::last_os_error()
                ));
            }
        }

        // Post-jail: dropping `Sensors` must SIGKILL + reap our own unresponsive `sensord` child!
        drop(s);
        // SAFETY: verify child is already reaped (not alive, not zombie).
        let rc = unsafe { libc::waitpid(child_pid, std::ptr::null_mut(), libc::WNOHANG) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::ECHILD) {
            return Err(format!(
                "expected ECHILD after post-jail Daemon::drop, got rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    })()
    .map_or_else(
        |msg| {
            let _ = writeln!(io::stderr(), "post-jail sensord reap failure: {msg}");
            1
        },
        |()| 0,
    );
    // SAFETY: terminate forked child immediately without running libtest destructors.
    unsafe { libc::_exit(exit_code) };
}

#[test]
fn msi_off_suppresses_notifications_and_reopen_forgets_cached_edges() {
    let bits = buffer(PAGE);
    let event = eventfd().unwrap();
    let check = event.try_clone().unwrap();
    let wake = Wake::new(&bits, event).unwrap();
    let (input, mut output) = io::pipe().unwrap();
    let fd = input.as_raw_fd();
    wake.open(1, fd, false);
    assert_eq!(wake.poll(1, fd, 1, true), -libc::EOPNOTSUPP);
    wake.set_msi(true);
    wake.open(1, fd, false);
    assert_eq!(wake.poll(1, fd, 1, true), 0);
    wake.set_msi(false);
    output.write_all(&[1]).unwrap();
    let page = File::from(bits);
    for _ in 0..500 {
        if u64_at(&read(&page, 0, 8), 0) != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(u64_at(&read(&page, 0, 8), 0), 2);
    let mut p = libc::pollfd { fd: check.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: p describes exactly one live file descriptor.
    assert_eq!(unsafe { libc::poll(&mut p, 1, 0) }, 0);
    wake.forget(1, fd);
    let (new_fd, _writer) = io::pipe().unwrap();
    wake.open(1, new_fd.as_raw_fd(), true);
    assert_eq!(wake.poll(1, new_fd.as_raw_fd(), 1, false), 0);
}
