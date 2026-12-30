use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn a_wake_before_the_wait_still_ends_it() {
    let wake = Wake::new().unwrap();
    wake.raise();
    wake.raise();
    assert_eq!(wait(&[wake.as_fd()], None), [true]);
    wake.clear();
    assert_eq!(wait(&[wake.as_fd()], Some(Instant::now())), [false]);
}

#[test]
fn a_wait_ends_at_its_time_and_not_before() {
    let wake = Wake::new().unwrap();
    let until = Instant::now() + Duration::from_millis(30);
    wait(&[wake.as_fd()], Some(until));
    assert!(Instant::now() >= until);
    // Long gone, and further off than poll can count.
    wait(&[wake.as_fd()], Some(until));
    wake.raise();
    wait(&[wake.as_fd()], Some(until + Duration::from_secs(u64::from(u32::MAX))));
}

#[test]
fn a_pipe_says_how_much_is_in_it() {
    let (reader, mut writer) = io::pipe().unwrap();
    assert_eq!(bytes_waiting(reader.as_fd()).unwrap(), 0);
    writer.write_all(b"12345").unwrap();
    assert_eq!(bytes_waiting(reader.as_fd()).unwrap(), 5);
}

#[test]
fn a_descriptor_goes_over_a_socket_with_the_bytes_and_only_one_at_a_time() {
    use std::os::unix::net::UnixStream;
    let (here, there) = UnixStream::pair().unwrap();
    let folder = open_start(Path::new("/proc")).unwrap();
    assert_eq!(send_with(here.as_fd(), b"12345", folder.as_fd()).unwrap(), 5);
    (&here).write_all(b"67").unwrap();
    let mut bytes = [0; 3];
    let (read, passed) = receive(there.as_fd(), &mut bytes).unwrap();
    let passed = passed.unwrap();
    assert_eq!((read, &bytes), (3, b"123"));
    assert_ne!(passed.as_raw_fd(), folder.as_raw_fd());
    assert_eq!(look_at(passed.as_fd(), c"self").unwrap(), Kind::Link);
    // SAFETY: the descriptor is open, and this only reads its flags.
    let flags = unsafe { libc::fcntl(passed.as_raw_fd(), libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    assert!(is_only_a_place(passed.as_fd()) && !is_only_a_place(there.as_fd()));
    // The rest comes without one.
    let mut left = Vec::new();
    while left.len() < 4 {
        let (read, passed) = receive(there.as_fd(), &mut bytes).unwrap();
        assert!(read > 0 && passed.is_none());
        left.extend_from_slice(&bytes[..read]);
    }
    assert_eq!(left, b"4567");

    send_all_with(&here, &[folder.as_fd(), folder.as_fd()]);
    assert_eq!(receive(there.as_fd(), &mut bytes).unwrap_err().kind(), io::ErrorKind::InvalidData);
    // More than there is room for.
    send_all_with(&here, &[folder.as_fd(); 20]);
    assert_eq!(receive(there.as_fd(), &mut bytes).unwrap_err().kind(), io::ErrorKind::InvalidData);
    drop(here);
    assert!(matches!(receive(there.as_fd(), &mut bytes), Ok((0, None))));
    assert!(receive(folder.as_fd(), &mut bytes).is_err());
}

/// One byte with so many descriptors.
fn send_all_with(socket: &std::os::unix::net::UnixStream, passed: &[BorrowedFd<'_>]) {
    let (mut byte, mut beside) = ([1_u8], [0_u64; 16]);
    let length = size_of_val(passed) as libc::c_uint;
    let mut piece = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: it only works out a length.
    let (whole, space) = unsafe { (libc::CMSG_LEN(length), libc::CMSG_SPACE(length)) };
    assert!(space as usize <= size_of_val(&beside));
    // SAFETY: it is plain numbers and pointers. Then as in `send_with`.
    let sent = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        (message.msg_iov, message.msg_iovlen) = (&raw mut piece, 1);
        (message.msg_control, message.msg_controllen) = (beside.as_mut_ptr().cast(), space as _);
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = whole as _;
        for (at, fd) in passed.iter().enumerate() {
            libc::CMSG_DATA(header).cast::<RawFd>().add(at).write_unaligned(fd.as_raw_fd());
        }
        libc::sendmsg(socket.as_raw_fd(), &raw const message, 0)
    };
    assert_eq!(sent, 1);
}

#[test]
fn users_are_found_by_name_and_number() {
    let root = user_by_name("root").unwrap().unwrap();
    assert_eq!((root.uid, root.gid), (0, 0));
    assert_eq!(user_by_uid(0).unwrap(), Some(root.clone()));
    assert!(groups_of(&root).unwrap().contains(&0));
    assert_eq!(user_by_name("nobody-has-this-name").unwrap(), None);
}

#[test]
fn only_a_folder_of_cgroups_is_one() {
    assert!(!is_cgroup2(Path::new("/proc")).unwrap());
    assert!(is_cgroup2(Path::new("/there/is/no/such/folder")).is_err());
}

/// Has the C library change every thread's user to the one it has, for which it takes its lock.
pub fn change_nothing_in_all_threads() {
    // SAFETY: it takes three numbers, and -1 stands for the user there is.
    check(unsafe { libc::setresuid(u32::MAX, u32::MAX, u32::MAX) }).unwrap();
}

#[test]
fn a_program_that_isnt_there_or_cant_run_says_so() {
    let error = |paths: &[&str]| {
        let paths = paths.iter().map(|path| path.as_bytes().to_vec());
        become_program(&Program::new(paths, [b"x".to_vec()], []).unwrap()).raw_os_error()
    };
    assert_eq!(error(&["/no/such/program"]), Some(libc::ENOENT));
    assert_eq!(error(&["/etc/passwd/x"]), Some(libc::ENOTDIR));
    // A folder, and a file nobody may run. That it is there says more than that another isn't.
    assert_eq!(error(&["/usr"]), Some(libc::EACCES));
    assert_eq!(error(&["/etc/passwd", "/no/such/program"]), Some(libc::EACCES));
    assert!(Program::new([], [b"a\0b".to_vec()], []).is_err());
}

/// A device with two ends that passes bytes on as they are, which is as near to a port as a test can come:
/// it has a path as long as its other end is open, and reading it fails once that is closed.
pub struct Device {
    pub host: File,
    pub path: std::path::PathBuf,
    /// Its settings are only kept as long as somebody has it open.
    _open: File,
}

impl Device {
    pub fn new() -> Self {
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        // SAFETY: it takes flags and answers with a number.
        let host = unsafe { libc::posix_openpt(flags) };
        check(host).unwrap();
        // SAFETY: the kernel has just made this descriptor, and nobody else has it.
        let host = File::from(unsafe { OwnedFd::from_raw_fd(host) });
        let mut path = [0 as c_char; 64];
        // SAFETY: the descriptor is open, and the length is that of the room for the path.
        let answers = unsafe {
            let host = host.as_raw_fd();
            [libc::grantpt(host), libc::unlockpt(host), libc::ptsname_r(host, path.as_mut_ptr(), path.len())]
        };
        assert_eq!(answers, [0; 3]);
        // SAFETY: the call succeeded, so the path ends with a zero byte.
        let path = std::path::PathBuf::from(unsafe { copy_text(path.as_ptr()) });
        let open = open_port(&path).unwrap();
        let mut settings = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: the descriptor is open, and there is room for all that the first call writes. If it went
        // well, the other two have whole settings.
        unsafe {
            check(libc::tcgetattr(open.as_raw_fd(), settings.as_mut_ptr())).unwrap();
            libc::cfmakeraw(settings.as_mut_ptr());
            check(libc::tcsetattr(open.as_raw_fd(), libc::TCSANOW, settings.as_ptr())).unwrap();
        }
        Self { host, path, _open: open }
    }
}

/// A file that nobody can make one to run, not even root, and that lets all else be done with it.
pub fn never_to_be_run() -> File {
    // SAFETY: the name is a text that ends with a zero byte and is only read.
    let fd = unsafe { libc::memfd_create(c"unfinished".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_NOEXEC_SEAL) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: it was just made for this process, and nobody else has it.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    assert!(file.as_raw_fd() == fd && file.set_permissions(std::fs::Permissions::from_mode(0o755)).is_err());
    file
}

#[test]
fn who_is_gone_is_seen_even_with_something_left_to_be_read() {
    let (one, mut other) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(!has_hung_up(one.as_fd()));
    other.write_all(b"x").unwrap();
    assert!(!has_hung_up(one.as_fd()));
    // A child that another test starts has a copy of it until its program runs, so it is shut down.
    other.shutdown(std::net::Shutdown::Both).unwrap();
    drop(other);
    assert!(has_hung_up(one.as_fd()));
}

#[test]
fn directory_wrappers_list_chmod_and_rename_noreplace_safely() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("exec-agent-{}-sys-dir", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir(&root).unwrap();

    let root_fd = open_start_dir(&root).unwrap();
    mkdir_at(root_fd.as_fd(), c"stage", 0o700).unwrap();
    let stage_fd = open_dir_at(root_fd.as_fd(), c"stage").unwrap();
    create_file_at(stage_fd.as_fd(), c"b.txt").unwrap();
    create_file_at(stage_fd.as_fd(), c"a.txt").unwrap();

    let mut listed = read_dir_names(stage_fd.as_fd()).unwrap();
    listed.sort();
    assert_eq!(listed, vec![CString::new("a.txt").unwrap(), CString::new("b.txt").unwrap()]);
    // Re-reading the same fd rewinds and returns all entries again.
    let mut listed_again = read_dir_names(stage_fd.as_fd()).unwrap();
    listed_again.sort();
    assert_eq!(listed_again, listed);
    // Bounded enumeration stops at the requested cap.
    assert_eq!(read_dir_names_capped(stage_fd.as_fd(), 0).unwrap().len(), 0);
    assert_eq!(read_dir_names_capped(stage_fd.as_fd(), 1).unwrap().len(), 1);
    assert_eq!(read_dir_names_capped(stage_fd.as_fd(), 5).unwrap().len(), 2);

    // Unsupported RENAME_NOREPLACE (ENOSYS/EINVAL) never silently degrades to racy renameat.
    assert_eq!(
        check_rename_noreplace(Err(io::Error::from_raw_os_error(libc::ENOSYS))).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        check_rename_noreplace(Err(io::Error::from_raw_os_error(libc::EINVAL))).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        check_rename_noreplace(Err(io::Error::from_raw_os_error(libc::EEXIST))).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );

    // Chmod via fd and read back via fstat.
    chmod_fd(stage_fd.as_fd(), 0o555).unwrap();
    assert_eq!(fd_permissions(stage_fd.as_fd()).unwrap(), 0o555);
    sync_fd(stage_fd.as_fd()).unwrap();
    chmod_fd(stage_fd.as_fd(), 0o700).unwrap();

    // Symlink is never opened by open_dir_at or chmod_dir_at_owner_rwx.
    symlink(root.join("stage"), root.join("link")).unwrap();
    assert!(open_dir_at(root_fd.as_fd(), c"link").is_err());
    assert!(chmod_dir_at_owner_rwx(root_fd.as_fd(), c"link").is_err());

    // An inaccessible 0o000 directory can be restored to 0o700 via its pinned O_PATH inode.
    mkdir_at(root_fd.as_fd(), c"locked", 0o700).unwrap();
    let locked_fd = open_dir_at(root_fd.as_fd(), c"locked").unwrap();
    chmod_fd(locked_fd.as_fd(), 0o000).unwrap();
    drop(locked_fd);
    if effective_uid() != 0 {
        assert_eq!(
            open_dir_at(root_fd.as_fd(), c"locked").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    chmod_dir_at_owner_rwx(root_fd.as_fd(), c"locked").unwrap();
    let unlocked = open_dir_at(root_fd.as_fd(), c"locked").unwrap();
    assert_eq!(fd_permissions(unlocked.as_fd()).unwrap(), 0o700);
    drop(unlocked);
    remove_dir_at(root_fd.as_fd(), c"locked").unwrap();

    // rename_noreplace_at refuses to overwrite an existing target and succeeds when absent.
    mkdir_at(root_fd.as_fd(), c"existing", 0o700).unwrap();
    assert_eq!(
        rename_noreplace_at(root_fd.as_fd(), c"stage", c"existing").unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        rename_noreplace_at(root_fd.as_fd(), c"stage", c"link").unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    drop(stage_fd);
    rename_noreplace_at(root_fd.as_fd(), c"stage", c"published").unwrap();
    assert!(!root.join("stage").exists() && root.join("published/a.txt").exists());

    fs::remove_dir_all(&root).unwrap();
}
