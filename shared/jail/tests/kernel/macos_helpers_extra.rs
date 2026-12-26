// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

/// Real macOS kernel Seatbelt verification of `plans::net_helper_bridged`:
/// - Positive: `kern.ipc.maxrecvmsgx`/`kern.ipc.maxsendmsgx` sysctl reads, batched `sendmsg_x`/
///   `recvmsg_x` over an already-opened datagram socket (matching `vmnet_read`/`vmnet_write`),
///   pre-bound `net-sup.sock` `accept` + `SCM_RIGHTS`, and unlinking `net-sup.sock`.
/// - Negative: `/etc/passwd`, `/etc/resolv.conf`, `$HOME`, arbitrary file create/unlink, ALL
///   new IP/Unix networking (`connect`, `bind`, outbound IPv4 UDP), `fork`, `posix_spawn`, and
///   Mach lookups (`com.apple.FSEvents`, `com.apple.WindowServer`).
pub(crate) fn net_helper_bridged_boundaries() {
    let folder = folder();
    let own_sock = folder.join("net-sup.sock");
    let other_file = folder.join("sibling.txt");
    let own_listener = UnixListener::bind(&own_sock).unwrap();
    fs::write(&other_file, "keep").unwrap();
    fs::write(folder.join("scm-payload"), "from-vmm").unwrap();
    let scm_file = fs::File::open(folder.join("scm-payload")).unwrap();
    let outside = Outside::make(&folder);

    // Pre-open a connected datagram socketpair before Seatbelt (mirrors pre-opened vmnet channel)
    // and pre-connect a client stream to `net-sup.sock` to exercise `accept` + `SCM_RIGHTS`.
    let mut sp = [-1 as libc::c_int; 2];
    // SAFETY: `sp` is a valid 2-element array for `socketpair`.
    assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sp.as_mut_ptr()) }, 0);
    // SAFETY: descriptors returned by `socketpair`.
    let (ch_tx, ch_rx) = unsafe { (OwnedFd::from_raw_fd(sp[0]), OwnedFd::from_raw_fd(sp[1])) };
    let client_end = UnixStream::connect(&own_sock).unwrap();
    send_files(&client_end, &[scm_file.as_raw_fd()]);
    drop(scm_file);

    let plan = plans::net_helper_bridged(&[own_sock.as_path()]).unwrap();
    let applied = macos::apply(&plan).unwrap();
    assert_eq!(applied.otherwise, Otherwise::Refused);
    assert!(!applied.network && !applied.programs && applied.services == 0);

    // Positive: vmnet batch sysctls succeed.
    for name in [c"kern.ipc.maxrecvmsgx", c"kern.ipc.maxsendmsgx"] {
        let mut val: libc::c_int = 0;
        let mut sz = mem::size_of::<libc::c_int>();
        // SAFETY: valid NUL-terminated sysctl name and writable stack int.
        let rc = unsafe {
            libc::sysctlbyname(name.as_ptr(), (&raw mut val).cast(), &raw mut sz, std::ptr::null_mut(), 0)
        };
        assert_eq!(rc, 0, "sysctl {:?} must succeed in net_helper_bridged", name);
        assert!(val > 0);
    }

    // Positive: batched `sendmsg_x` + `recvmsg_x` over pre-opened channel succeeds.
    let mut p0 = *b"frame001";
    let mut p1 = *b"frame002";
    let mut tiov = [
        libc::iovec { iov_base: p0.as_mut_ptr().cast(), iov_len: p0.len() },
        libc::iovec { iov_base: p1.as_mut_ptr().cast(), iov_len: p1.len() },
    ];
    // SAFETY: zero-initialized `MsghdrX` structs with valid iov pointers.
    let mut tmsg: [MsghdrX; 2] = unsafe { mem::zeroed() };
    tmsg[0].msg_iov = &raw mut tiov[0];
    tmsg[0].msg_iovlen = 1;
    tmsg[1].msg_iov = &raw mut tiov[1];
    tmsg[1].msg_iovlen = 1;
    // SAFETY: `ch_tx` is open and `tmsg` has 2 valid entries.
    assert_eq!(unsafe { sendmsg_x(ch_tx.as_raw_fd(), tmsg.as_ptr(), 2, 0) }, 2);

    let mut r0 = [0u8; 16];
    let mut r1 = [0u8; 16];
    let mut riov = [
        libc::iovec { iov_base: r0.as_mut_ptr().cast(), iov_len: r0.len() },
        libc::iovec { iov_base: r1.as_mut_ptr().cast(), iov_len: r1.len() },
    ];
    // SAFETY: zero-initialized `MsghdrX` structs with valid writable iov pointers.
    let mut rmsg: [MsghdrX; 2] = unsafe { mem::zeroed() };
    rmsg[0].msg_iov = &raw mut riov[0];
    rmsg[0].msg_iovlen = 1;
    rmsg[1].msg_iov = &raw mut riov[1];
    rmsg[1].msg_iovlen = 1;
    // SAFETY: `ch_rx` is open and `rmsg` has 2 valid entries.
    assert_eq!(unsafe { recvmsg_x(ch_rx.as_raw_fd(), rmsg.as_mut_ptr(), 2, 0) }, 2);
    assert_eq!(&r0[..rmsg[0].msg_datalen], b"frame001");
    assert_eq!(&r1[..rmsg[1].msg_datalen], b"frame002");

    // Positive: pre-bound `net-sup.sock` accept + SCM_RIGHTS works.
    let (accepted, _) = own_listener.accept().expect("accept on pre-bound net-sup.sock");
    let got_fds = receive_files(&accepted);
    assert_eq!(read_all(got_fds.into_iter().next().unwrap()), "from-vmm");
    drop(accepted);
    drop(client_end);
    drop(own_listener);

    // Negative: arbitrary files, /etc/resolv.conf, all new networking, fork/exec, Mach lookups.
    assert!(refused(fs::read("/etc/passwd")), "reading /etc/passwd");
    assert!(refused(fs::read("/etc/resolv.conf")), "bridged helper must not read /etc/resolv.conf");
    if let Some(home) = env::var_os("HOME") {
        assert!(refused(fs::read_dir(PathBuf::from(home))), "listing $HOME");
    }
    assert!(refused(fs::write(folder.join("created"), "x")), "creating a file");
    assert!(refused(fs::remove_file(&other_file)), "unlinking sibling file");
    assert!(refused(TcpListener::bind(("127.0.0.1", 0))), "binding TCP");
    assert!(refused(UdpSocket::bind(("127.0.0.1", 0))), "binding UDP");
    let dgram = raw_socket(libc::AF_INET, libc::SOCK_DGRAM).expect("socket AF_INET SOCK_DGRAM");
    assert!(
        refused(raw_connect_v4(&dgram, SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 53))),
        "outbound IPv4 UDP connect must fail with EPERM in bridged profile"
    );
    outside.refused();
    assert_posix_spawn_eperm();
    assert_eq!(look_up_status("com.apple.FSEvents"), BOOTSTRAP_NOT_PRIVILEGED);
    assert_eq!(look_up_status("com.apple.WindowServer"), BOOTSTRAP_NOT_PRIVILEGED);

    // Positive: unlinking permitted `net-sup.sock`.
    fs::remove_file(&own_sock).expect("unlinking permitted net-sup.sock");
}

/// Real macOS kernel Seatbelt verification of `plans::usb_helper`:
/// - Positive: `IOKit` `IOServiceGetMatchingServices` for `"IOUSBHostDevice"` & `"IOUSBDevice"`,
///   `CFPlugInCreate` + `CFBundleLoadExecutable` + `IOUSBLibFactory` resolution on Apple's
///   `IOUSBLib.bundle`, reading `--vmm-pid-file` + watching its PID via `EVFILT_PROC`, and
///   unlinking `usb-sup.sock`.
/// - Negative: `/etc/passwd`, `$HOME`, arbitrary file create/unlink, TCP/UDP/Unix networking,
///   `fork`, `posix_spawn("/usr/bin/true")`, and foreign Mach services (`com.apple.FSEvents`,
///   `com.apple.WindowServer`).
pub(crate) fn usb_helper_boundaries() {
    type IOServiceMatchingFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type IOServiceGetMatchingServicesFn = unsafe extern "C" fn(u32, *mut c_void, *mut u32) -> i32;
    type IOObjectReleaseFn = unsafe extern "C" fn(u32) -> i32;
    type CFURLCreateFromFSRepFn =
        unsafe extern "C" fn(*const c_void, *const u8, libc::c_long, u8) -> *const c_void;
    type CFPlugInCreateFn = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
    type CFPlugInGetBundleFn = unsafe extern "C" fn(*const c_void) -> *const c_void;
    type CFBundleLoadExecFn = unsafe extern "C" fn(*const c_void) -> u8;
    type CFStringCreateFn = unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void;
    type CFBundleGetFnPtrFn = unsafe extern "C" fn(*const c_void, *const c_void) -> *mut c_void;
    type CFReleaseFn = unsafe extern "C" fn(*const c_void);

    let folder = folder();
    let own_sock = folder.join("usb-sup.sock");
    let pid_file = folder.join("vmm.pid");
    let other_file = folder.join("sibling.txt");
    let _own_listener = UnixListener::bind(&own_sock).unwrap();
    fs::write(&other_file, "keep").unwrap();
    let outside = Outside::make(&folder);

    // Spawn a short-lived dummy VMM process to verify `vmm.pid` read + `EVFILT_PROC` watch.
    let mut fake_vmm = Command::new("/bin/sleep").arg("10").spawn().expect("spawn sleep");
    fs::write(&pid_file, format!("{}\n", fake_vmm.id())).unwrap();

    // Load IOKit + CoreFoundation before entering Seatbelt (just as `guesthouse-bus-helper` links them).
    // SAFETY: loading Apple system frameworks with stable C ABIs.
    let (iokit_h, cf_h) = unsafe {
        let iokit = libc::dlopen(
            c"/System/Library/Frameworks/IOKit.framework/IOKit".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        let cf = libc::dlopen(
            c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        assert!(!iokit.is_null() && !cf.is_null(), "dlopen IOKit/CoreFoundation failed");
        (iokit, cf)
    };
    // SAFETY: standard Apple framework symbols.
    let (
        io_matching,
        io_get_services,
        io_release,
        cf_url_from_fs,
        cf_plugin_create,
        cf_plugin_bundle,
        cf_bundle_load,
        cf_str_create,
        cf_bundle_get_fn,
        cf_release,
    ) = unsafe {
        (
            mem::transmute::<*mut c_void, IOServiceMatchingFn>(libc::dlsym(
                iokit_h,
                c"IOServiceMatching".as_ptr(),
            )),
            mem::transmute::<*mut c_void, IOServiceGetMatchingServicesFn>(libc::dlsym(
                iokit_h,
                c"IOServiceGetMatchingServices".as_ptr(),
            )),
            mem::transmute::<*mut c_void, IOObjectReleaseFn>(libc::dlsym(
                iokit_h,
                c"IOObjectRelease".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFURLCreateFromFSRepFn>(libc::dlsym(
                cf_h,
                c"CFURLCreateFromFileSystemRepresentation".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFPlugInCreateFn>(libc::dlsym(cf_h, c"CFPlugInCreate".as_ptr())),
            mem::transmute::<*mut c_void, CFPlugInGetBundleFn>(libc::dlsym(
                cf_h,
                c"CFPlugInGetBundle".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFBundleLoadExecFn>(libc::dlsym(
                cf_h,
                c"CFBundleLoadExecutable".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFStringCreateFn>(libc::dlsym(
                cf_h,
                c"CFStringCreateWithCString".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFBundleGetFnPtrFn>(libc::dlsym(
                cf_h,
                c"CFBundleGetFunctionPointerForName".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFReleaseFn>(libc::dlsym(cf_h, c"CFRelease".as_ptr())),
        )
    };

    let plan = plans::usb_helper(&[own_sock.as_path()], Some(pid_file.as_path())).unwrap();
    let applied = macos::apply(&plan).unwrap();
    assert_eq!(applied.otherwise, Otherwise::Refused);
    assert!(!applied.network && !applied.programs && applied.services == 0);

    // Positive 1: real IOKit USB service matching succeeds.
    for class in [c"IOUSBHostDevice", c"IOUSBDevice"] {
        let mut iter: u32 = 0;
        // SAFETY: `IOServiceMatching` consumes/returns a matching dict consumed by `IOServiceGetMatchingServices`.
        unsafe {
            let dict = io_matching(class.as_ptr());
            assert!(!dict.is_null(), "IOServiceMatching({class:?}) returned null");
            let kr = io_get_services(0, dict, &raw mut iter);
            assert_eq!(kr, 0, "IOServiceGetMatchingServices({class:?}) failed with 0x{kr:x}");
            if iter != 0 {
                io_release(iter);
            }
        }
    }

    // Positive 2: loading IOUSBLib.bundle (used by `IOCreatePlugInInterfaceForService`) succeeds.
    let usblib_bundle = b"/System/Library/Extensions/IOUSBHostFamily.kext/Contents/PlugIns/IOUSBLib.bundle";
    // SAFETY: valid path bytes and CoreFoundation C APIs.
    unsafe {
        let url =
            cf_url_from_fs(std::ptr::null(), usblib_bundle.as_ptr(), usblib_bundle.len() as libc::c_long, 1);
        assert!(!url.is_null(), "CFURLCreateFromFileSystemRepresentation(IOUSBLib.bundle) failed");
        let plugin = cf_plugin_create(std::ptr::null(), url);
        cf_release(url);
        assert!(!plugin.is_null(), "CFPlugInCreate(IOUSBLib.bundle) must succeed inside usb_helper Seatbelt");
        let bundle = cf_plugin_bundle(plugin);
        assert!(!bundle.is_null());
        assert_ne!(cf_bundle_load(bundle), 0, "CFBundleLoadExecutable(IOUSBLib) must succeed");
        let sym = cf_str_create(std::ptr::null(), c"IOUSBLibFactory".as_ptr(), 0x0800_0100);
        assert!(!sym.is_null());
        let factory = cf_bundle_get_fn(bundle, sym);
        cf_release(sym);
        assert!(!factory.is_null(), "IOUSBLibFactory must resolve inside usb_helper Seatbelt");
        cf_release(plugin);
    }

    // Positive 3: reading `--vmm-pid-file` and registering `EVFILT_PROC` on the VMM PID succeeds.
    let read_pid: libc::pid_t = fs::read_to_string(&pid_file)
        .expect("reading allowed vmm.pid")
        .trim()
        .parse()
        .expect("parse vmm pid");
    assert_eq!(read_pid, fake_vmm.id() as libc::pid_t);
    // SAFETY: valid kqueue creation and EVFILT_PROC registration on live PID.
    unsafe {
        let kq = libc::kqueue();
        assert!(kq >= 0);
        let kev = libc::kevent {
            ident: read_pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        assert_eq!(libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null()), 0);
        libc::close(kq);
    }

    // Negative: /etc/passwd, $HOME, file write/unlink, networking, fork/exec, foreign Mach services.
    assert!(refused(fs::read("/etc/passwd")), "reading /etc/passwd");
    if let Some(home) = env::var_os("HOME") {
        assert!(refused(fs::read_dir(PathBuf::from(home))), "listing $HOME");
    }
    assert!(refused(fs::write(folder.join("created"), "x")), "creating a file");
    assert!(refused(fs::remove_file(&other_file)), "unlinking sibling file");
    assert!(refused(fs::write(&pid_file, "999\n")), "writing vmm.pid must be refused");
    outside.refused();
    assert_posix_spawn_eperm();
    assert_eq!(look_up_status("com.apple.FSEvents"), BOOTSTRAP_NOT_PRIVILEGED);
    assert_eq!(look_up_status("com.apple.WindowServer"), BOOTSTRAP_NOT_PRIVILEGED);

    // Positive 4: unlinking permitted `usb-sup.sock`.
    fs::remove_file(&own_sock).expect("unlinking permitted usb-sup.sock");
    let _ = fake_vmm.kill();
    let _ = fake_vmm.wait();
}

static FSEV_EVENTS_SEEN: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn test_fsev_cb(
    _stream: *const c_void,
    _info: *mut c_void,
    num_events: usize,
    _paths: *mut c_void,
    _flags: *const u32,
    _ids: *const u64,
) {
    FSEV_EVENTS_SEEN.fetch_add(num_events, Ordering::AcqRel);
}

/// Dispatches child stage spawned by [`fs_supervisor_boundaries`]:
/// - `"touch"`: waits for a trigger byte on stdin, creates a file in `share_dir`, and exits.
pub(crate) fn run_fs_sup_stage(stage: &str) {
    match stage {
        "touch" => {
            let target = PathBuf::from(env::var_os(FS_SUP_TOUCH_VAR).unwrap());
            let mut b = [0u8; 1];
            let _ = io::stdin().read_exact(&mut b);
            fs::write(&target, b"live-fsevent-trigger").unwrap();
        }
        other => panic!("unknown fs_supervisor test stage: {other}"),
    }
}

/// Real macOS kernel Seatbelt verification of `plans::fs_supervisor`:
/// - Positive: live `CoreServices` `FSEventStreamCreate`/`FSEventStreamStart` delivering a real
///   file creation event from `share_dir`, `/kfs_` POSIX SHM create/ftruncate/mmap/unlink,
///   pre-opened launcher socketpair IPC, and unlinking `fsd-sup.sock`.
/// - Negative: `/etc/passwd`, `$HOME`, reading or writing files inside `share_dir`, arbitrary
///   POSIX SHM names, unlinking sibling files, TCP/UDP/Unix networking, ALL `posix_spawn`
///   (both `/usr/bin/true` and any helper binary — zero `process-fork`/`process-exec`!),
///   signaling non-self processes, and foreign Mach services (`com.apple.WindowServer`).
pub(crate) fn fs_supervisor_boundaries() {
    #[repr(C)]
    struct FSEventStreamContext {
        version: libc::c_long,
        info: *mut c_void,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
    }
    type FSEventStreamCallback =
        unsafe extern "C" fn(*const c_void, *mut c_void, usize, *mut c_void, *const u32, *const u64);
    type CFStringCreateFn = unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void;
    type CFArrayCreateFn = unsafe extern "C" fn(
        *const c_void,
        *const *const c_void,
        libc::c_long,
        *const c_void,
    ) -> *const c_void;
    type CFReleaseFn = unsafe extern "C" fn(*const c_void);
    type FSEventStreamCreateFn = unsafe extern "C" fn(
        *const c_void,
        FSEventStreamCallback,
        *mut FSEventStreamContext,
        *const c_void,
        u64,
        f64,
        u32,
    ) -> *mut c_void;
    type FSEventStreamSetQueueFn = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type FSEventStreamStartFn = unsafe extern "C" fn(*mut c_void) -> u8;
    type FSEventStreamVoidFn = unsafe extern "C" fn(*mut c_void);
    type DispatchQueueCreateFn = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
    type DispatchSyncFFn = unsafe extern "C" fn(*mut c_void, *mut c_void, unsafe extern "C" fn(*mut c_void));
    type DispatchReleaseFn = unsafe extern "C" fn(*mut c_void);

    unsafe extern "C" fn drain_noop(_: *mut c_void) {}

    let folder = folder();
    let share_dir = folder.join("share");
    fs::create_dir_all(&share_dir).unwrap();
    fs::write(share_dir.join("secret.txt"), "inside-share").unwrap();
    let own_sock = folder.join("fsd-sup.sock");
    let other_file = folder.join("sibling.txt");
    let _own_listener = UnixListener::bind(&own_sock).unwrap();
    fs::write(&other_file, "keep").unwrap();
    let outside = Outside::make(&folder);
    let exe = resolve(&env::current_exe().unwrap()).unwrap();

    // Pre-spawn an external toucher (runs outside Seatbelt) to create a file inside `share_dir`
    // while our sandboxed FSEvents stream is running.
    let mut toucher = Command::new(&exe)
        .env(FS_SUP_STAGE_VAR, "touch")
        .env(FS_SUP_TOUCH_VAR, share_dir.join("live-event.txt"))
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn fsevent toucher");

    // Pre-load CoreServices + CoreFoundation + libdispatch symbols before Seatbelt.
    // SAFETY: Apple system frameworks with stable C ABIs.
    let (cs_h, cf_h) = unsafe {
        let cs = libc::dlopen(
            c"/System/Library/Frameworks/CoreServices.framework/CoreServices".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        let cf = libc::dlopen(
            c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        assert!(!cs.is_null() && !cf.is_null(), "dlopen CoreServices/CoreFoundation failed");
        (cs, cf)
    };
    // SAFETY: standard Apple framework symbols.
    let (
        cf_str_create,
        cf_arr_create,
        cf_arr_cbs,
        cf_release,
        fsev_create,
        fsev_set_q,
        fsev_start,
        fsev_stop,
        fsev_inval,
        fsev_release,
        dq_create,
        dq_sync_f,
        dq_release,
    ) = unsafe {
        (
            mem::transmute::<*mut c_void, CFStringCreateFn>(libc::dlsym(
                cf_h,
                c"CFStringCreateWithCString".as_ptr(),
            )),
            mem::transmute::<*mut c_void, CFArrayCreateFn>(libc::dlsym(cf_h, c"CFArrayCreate".as_ptr())),
            libc::dlsym(cf_h, c"kCFTypeArrayCallBacks".as_ptr()) as *const c_void,
            mem::transmute::<*mut c_void, CFReleaseFn>(libc::dlsym(cf_h, c"CFRelease".as_ptr())),
            mem::transmute::<*mut c_void, FSEventStreamCreateFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamCreate".as_ptr(),
            )),
            mem::transmute::<*mut c_void, FSEventStreamSetQueueFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamSetDispatchQueue".as_ptr(),
            )),
            mem::transmute::<*mut c_void, FSEventStreamStartFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamStart".as_ptr(),
            )),
            mem::transmute::<*mut c_void, FSEventStreamVoidFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamStop".as_ptr(),
            )),
            mem::transmute::<*mut c_void, FSEventStreamVoidFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamInvalidate".as_ptr(),
            )),
            mem::transmute::<*mut c_void, FSEventStreamVoidFn>(libc::dlsym(
                cs_h,
                c"FSEventStreamRelease".as_ptr(),
            )),
            mem::transmute::<*mut c_void, DispatchQueueCreateFn>(libc::dlsym(
                libc::RTLD_DEFAULT,
                c"dispatch_queue_create".as_ptr(),
            )),
            mem::transmute::<*mut c_void, DispatchSyncFFn>(libc::dlsym(
                libc::RTLD_DEFAULT,
                c"dispatch_sync_f".as_ptr(),
            )),
            mem::transmute::<*mut c_void, DispatchReleaseFn>(libc::dlsym(
                libc::RTLD_DEFAULT,
                c"dispatch_release".as_ptr(),
            )),
        )
    };

    let (mut pair_a, mut pair_b) = UnixStream::pair().unwrap();

    let plan = plans::fs_supervisor(Some(&share_dir), &[own_sock.as_path()]).unwrap();
    let applied = macos::apply(&plan).unwrap();
    assert_eq!(applied.otherwise, Otherwise::Refused);
    assert!(!applied.network && !applied.programs && applied.services == 0);

    // Positive 1: `/kfs_` POSIX SHM create + ftruncate + mmap + unlink works; other names get EPERM.
    let ok_name = CString::new(format!("/kfs_{:012x}", std::process::id())).unwrap();
    // SAFETY: NUL-terminated POSIX shm name under `/kfs_`.
    let sfd = unsafe {
        libc::shm_open(ok_name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint)
    };
    assert!(sfd >= 0, "shm_open('/kfs_...') failed: {}", io::Error::last_os_error());
    // SAFETY: `sfd` is an owned shm fd created above.
    unsafe {
        assert_eq!(libc::shm_unlink(ok_name.as_ptr()), 0);
        assert_eq!(libc::ftruncate(sfd, 16384), 0);
        let mapped = libc::mmap(
            std::ptr::null_mut(),
            16384,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            sfd,
            0,
        );
        assert_ne!(mapped, libc::MAP_FAILED);
        libc::munmap(mapped, 16384);
        libc::close(sfd);
    }
    let bad_name = CString::new(format!("/evil_{}", std::process::id())).unwrap();
    // SAFETY: expected to fail with EPERM.
    let bad_fd = unsafe {
        libc::shm_open(bad_name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint)
    };
    assert!(denied(bad_fd), "shm_open outside '/kfs_' must fail with EPERM");

    // Positive 2: live FSEvents stream creation, start, and real file-event delivery.
    FSEV_EVENTS_SEEN.store(0, Ordering::Release);
    let c_share = CString::new(share_dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: CoreServices FSEvents lifecycle with valid CFString/CFArray/dispatch queue.
    unsafe {
        let cf_root = cf_str_create(std::ptr::null(), c_share.as_ptr(), 0x0800_0100);
        assert!(!cf_root.is_null());
        let cf_paths = cf_arr_create(std::ptr::null(), &cf_root, 1, cf_arr_cbs);
        cf_release(cf_root);
        assert!(!cf_paths.is_null());
        let mut ctx = FSEventStreamContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        let stream = fsev_create(
            std::ptr::null(),
            test_fsev_cb,
            &raw mut ctx,
            cf_paths,
            0xffff_ffff_ffff_ffff,
            0.005,
            0x12, // FileEvents | NoDefer
        );
        cf_release(cf_paths);
        assert!(!stream.is_null(), "FSEventStreamCreate must succeed inside fs_supervisor Seatbelt");
        let q = dq_create(c"gh.jail.fsev".as_ptr(), std::ptr::null());
        assert!(!q.is_null());
        fsev_set_q(stream, q);
        assert_ne!(fsev_start(stream), 0, "FSEventStreamStart must succeed");

        // Trigger the outside toucher to write `share_dir/live-event.txt`.
        toucher.stdin.take().unwrap().write_all(b"g").unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while FSEV_EVENTS_SEEN.load(Ordering::Acquire) == 0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(20));
        }
        fsev_stop(stream);
        fsev_inval(stream);
        fsev_release(stream);
        dq_sync_f(q, std::ptr::null_mut(), drain_noop);
        dq_release(q);
    }
    assert!(toucher.wait().unwrap().success());
    assert!(
        FSEV_EVENTS_SEEN.load(Ordering::Acquire) > 0,
        "FSEventStream must deliver real host events inside fs_supervisor Seatbelt"
    );

    // Positive 3: pre-opened launcher socketpair IPC stays usable inside Seatbelt while ALL
    // process spawning (even spawning `exe` itself!) is kernel-denied with EPERM.
    pair_a.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    pair_b.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");

    let exe_c = CString::new(exe.as_os_str().as_bytes()).unwrap();
    let argv: [*mut c_char; 2] = [exe_c.as_ptr().cast_mut(), std::ptr::null_mut()];
    let envp: [*mut c_char; 1] = [std::ptr::null_mut()];
    let mut spawned_pid: libc::pid_t = -1;
    // SAFETY: NUL-terminated path and argv/envp arrays.
    let spawn_rc = unsafe {
        libc::posix_spawn(
            &raw mut spawned_pid,
            exe_c.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(spawn_rc, libc::EPERM, "fs_supervisor must deny spawning any binary (got {spawn_rc})");

    // Negative: /etc/passwd, $HOME, reading/writing files INSIDE share_dir, sibling unlink,
    // networking, foreign exec, signaling unrelated processes, foreign Mach services.
    assert!(refused(fs::read("/etc/passwd")), "reading /etc/passwd");
    if let Some(home) = env::var_os("HOME") {
        assert!(refused(fs::read_dir(PathBuf::from(home))), "listing $HOME");
    }
    assert!(
        refused(fs::read(share_dir.join("secret.txt"))),
        "fs-supervisor must NOT read file contents inside share_dir"
    );
    assert!(
        refused(fs::write(share_dir.join("tamper.txt"), "x")),
        "fs-supervisor must NOT write inside share_dir"
    );
    assert!(refused(fs::remove_file(&other_file)), "unlinking sibling file");
    assert!(refused(TcpStream::connect(outside.tcp.local_addr().unwrap())), "TCP connect");
    assert!(refused(UdpSocket::bind(("127.0.0.1", 0))), "UDP bind");
    assert!(refused(UnixStream::connect(&outside.unix)), "Unix connect");
    assert_posix_spawn_eperm();
    assert_eq!(look_up_status("com.apple.WindowServer"), BOOTSTRAP_NOT_PRIVILEGED);

    // Signaling a non-child process (our parent `getppid()`) must fail with EPERM.
    // SAFETY: `getppid` is always safe; `SIGCONT` probe expects EPERM without affecting parent.
    let ppid = unsafe { libc::getppid() };
    // SAFETY: expected to fail with EPERM without affecting parent.
    assert!(denied(unsafe { libc::kill(ppid, libc::SIGCONT) }), "signaling non-child parent must fail EPERM");

    // Positive 4: unlinking permitted `fsd-sup.sock`.
    fs::remove_file(&own_sock).expect("unlinking permitted fsd-sup.sock");
}
