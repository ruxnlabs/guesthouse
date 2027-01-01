//! The calls into the system that std doesn't have, each behind a safe function.
//!
//! [`become_user`], [`start_own_session`], [`change_folder`] and [`become_program`] are for the child
//! between its fork and its program's start, so they only make system calls: memory and locks belong to
//! threads that the child doesn't have.

use crate::account::Identity;
use std::ffi::{CStr, CString, NulError, OsString, c_char};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The text of a user's entry is short, but some directories keep long ones.
const FIRST_ENTRY_BYTES: usize = 1024;
const MOST_ENTRY_BYTES: usize = 1024 * 1024;
/// As many as a Linux process can have.
const MOST_GROUPS: usize = 65_536;

fn check(answer: libc::c_int) -> io::Result<()> {
    if answer < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn check_call(answer: libc::c_long) -> io::Result<()> {
    if answer < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Ends another thread's [`wait`]. Raised before that thread waits, it ends the wait at once, so
/// nothing is missed between a look at the state and the wait for it to change.
pub struct Wake(File);

impl Wake {
    pub fn new() -> io::Result<Self> {
        // SAFETY: it takes two numbers and answers with one.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        check(fd)?;
        // SAFETY: the kernel has just made this descriptor, and nobody else has it.
        Ok(Self(File::from(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    pub fn raise(&self) {
        // It only fails once it was raised 2^64 times, and then it is still raised.
        let _ = (&self.0).write(&1_u64.to_ne_bytes());
    }

    pub fn is_raised(&self) -> bool {
        wait(&[self.as_fd()], Some(Instant::now()))[0]
    }

    pub fn clear(&self) {
        // It fails if it wasn't raised.
        let _ = (&self.0).read(&mut [0; 8]);
    }
}

impl AsFd for Wake {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Waits until one can be read or has ended, or it is `until`, and says which are ready. It may come
/// back early with none.
pub fn wait(fds: &[BorrowedFd<'_>], until: Option<Instant>) -> Vec<bool> {
    let fds: Vec<_> = fds.iter().map(|fd| (*fd, For::Reading)).collect();
    wait_for(&fds, until)
}

/// What a descriptor is waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum For {
    Reading,
    Writing,
    Either,
}

/// The same for descriptors that are written to as well. One that has ended is always ready.
pub fn wait_for(fds: &[(BorrowedFd<'_>, For)], until: Option<Instant>) -> Vec<bool> {
    let watched = |(fd, what): &(BorrowedFd<'_>, For)| {
        let events = match what {
            For::Reading => libc::POLLIN,
            For::Writing => libc::POLLOUT,
            For::Either => libc::POLLIN | libc::POLLOUT,
        };
        libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 }
    };
    let mut watched: Vec<_> = fds.iter().map(watched).collect();
    let timeout = until.map_or(-1, |until| {
        // A part of a millisecond counts as a whole one, so the wait doesn't spin at its end.
        let left = until.saturating_duration_since(Instant::now()) + Duration::from_micros(999);
        i32::try_from(left.as_millis()).unwrap_or(i32::MAX)
    });
    // SAFETY: the pointer and the length are those of a vector that outlives the call.
    let answer = unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as libc::nfds_t, timeout) };
    if answer < 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            // The kernel is out of memory, which asking again at once doesn't help.
            std::thread::sleep(Duration::from_millis(10));
        }
        return vec![false; fds.len()];
    }
    watched.iter().map(|watched| watched.revents != 0).collect()
}

/// Whether nobody is at the other end, as it was closed or the port is gone, whatever may still be there to
/// be read.
pub fn has_hung_up(fd: BorrowedFd<'_>) -> bool {
    // These are told of without being asked for.
    let mut asked = libc::pollfd { fd: fd.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: the pointer is to one of them, which outlives the call, and it doesn't wait.
    let answer = unsafe { libc::poll(&raw mut asked, 1, 0) };
    answer > 0 && asked.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Raised for good by the first signal that asks this program to end, after [`Asked::by_signals`].
static STOP: OnceLock<Arc<Wake>> = OnceLock::new();
/// The same for the one that asks it to give way to a newer one.
static GIVE_WAY: OnceLock<Arc<Wake>> = OnceLock::new();
/// `exec-agent.sh` sends it, to an agent that has something to run at it.
const GIVE_WAY_SIGNAL: libc::c_int = libc::SIGUSR1;

/// Runs on any thread and at any moment, so it does nothing but what is allowed there: it looks at a value
/// that is set before there is such a signal, and makes one system call.
extern "C" fn on_signal(signal: libc::c_int) {
    // SAFETY: the place of a thread's own error number is there as long as the thread.
    let error = unsafe { *libc::__errno_location() };
    let asked = if signal == GIVE_WAY_SIGNAL { &GIVE_WAY } else { &STOP };
    if let Some(asked) = asked.get() {
        asked.raise();
    }
    // SAFETY: as above. The call that the signal came into still finds its own error.
    unsafe { *libc::__errno_location() = error };
}

/// What the guest's system can ask the agent for.
#[derive(Clone)]
pub struct Asked {
    /// To end now, with all that runs.
    pub stop: Arc<Wake>,
    /// To end as soon as nothing runs, so that a newer one can start.
    pub give_way: Arc<Wake>,
}

impl Asked {
    pub fn new() -> io::Result<Self> {
        Ok(Self { stop: Arc::new(Wake::new()?), give_way: Arc::new(Wake::new()?) })
    }

    /// Has SIGTERM and SIGINT ask to end, and SIGUSR1 to give way. They end nothing by themselves then. A
    /// program that this one starts has them as they usually are.
    pub fn by_signals() -> io::Result<Self> {
        let new = Self::new()?;
        let asked = Self {
            stop: STOP.get_or_init(|| new.stop).clone(),
            give_way: GIVE_WAY.get_or_init(|| new.give_way).clone(),
        };
        // SAFETY: it is plain numbers and pointers, of which any may be zero.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        for signal in [libc::SIGTERM, libc::SIGINT, GIVE_WAY_SIGNAL] {
            // SAFETY: the action is whole, with no signal in its mask, and outlives the call. Its function only
            // does what a signal's may.
            check(unsafe { libc::sigaction(signal, &raw const action, ptr::null_mut()) })?;
        }
        Ok(asked)
    }

    /// Whether an agent that runs nothing has to end.
    pub fn to_end(&self) -> bool {
        self.stop.is_raised() || self.give_way.is_raised()
    }
}

pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: the descriptor is open, and the call only reads its flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    check(flags)?;
    // SAFETY: the descriptor is open, and the call only sets its flags.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) })
}

/// Room for what comes beside the bytes on a socket: a header, and more than the one descriptor that has a
/// place there. In words, as that header has to be aligned.
type Beside = [u64; 4];
const _: () = assert!(align_of::<libc::cmsghdr>() <= align_of::<Beside>());

/// The rest of it is nothing: no address, and nothing beside the bytes as long as no length is set for it.
fn message(piece: &mut libc::iovec, beside: &mut Beside) -> libc::msghdr {
    // SAFETY: it is plain numbers and pointers, of which any may be zero.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = piece;
    message.msg_iovlen = 1;
    message.msg_control = beside.as_mut_ptr().cast();
    message
}

/// Writes to a socket as `write` does, and gives the other end a descriptor of its own for `passed`, which
/// comes with the first of the bytes. There has to be one at least.
pub fn send_with(socket: BorrowedFd<'_>, bytes: &[u8], passed: BorrowedFd<'_>) -> io::Result<usize> {
    const ONE: libc::c_uint = size_of::<RawFd>() as libc::c_uint;
    // SAFETY: both only work out a length.
    let (length, space) = unsafe { (libc::CMSG_LEN(ONE), libc::CMSG_SPACE(ONE)) };
    let mut piece = libc::iovec { iov_base: bytes.as_ptr().cast_mut().cast(), iov_len: bytes.len() };
    let mut beside = Beside::default();
    assert!(space as usize <= size_of_val(&beside));
    let mut message = message(&mut piece, &mut beside);
    message.msg_controllen = space as _;
    // SAFETY: the room beside is aligned for the header, and was just found to be long enough for it and one
    // descriptor. So the header is there, and the descriptor's place behind it is in the same room.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = length as _;
        libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(passed.as_raw_fd());
    }
    // SAFETY: both descriptors are open, and all that the message points to outlives the call, which only
    // reads it.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, libc::MSG_NOSIGNAL) };
    usize::try_from(sent).map_err(|_| io::Error::last_os_error())
}

/// Reads from a socket as `read` does, and takes the descriptor that came with the bytes, if one did. No
/// program started meanwhile gets it. More than one at a time is an error, and none of them stays open.
pub fn receive(socket: BorrowedFd<'_>, bytes: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut piece = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() };
    let mut beside = Beside::default();
    let room = size_of_val(&beside);
    let mut message = message(&mut piece, &mut beside);
    message.msg_controllen = room as _;
    // SAFETY: the socket is open. All that the message points to outlives the call, and has the lengths
    // that it says.
    let read = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
    let read = usize::try_from(read).map_err(|_| io::Error::last_os_error())?;
    let mut passed = Vec::new();
    // SAFETY: the kernel wrote whole headers into the room beside, which is aligned for them, and set its
    // length to what it wrote. The two calls that find the headers keep to that length.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    while !header.is_null() {
        // SAFETY: as above. A header of this kind has as many descriptors behind it as its length says. The
        // kernel has just made them for this process, and nobody else has them, so each is owned once.
        unsafe {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let length = ((*header).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                let first = libc::CMSG_DATA(header).cast::<RawFd>();
                for at in 0..length / size_of::<RawFd>() {
                    passed.push(OwnedFd::from_raw_fd(first.add(at).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    if passed.len() > 1 || message.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "more descriptors came than one"));
    }
    Ok((read, passed.pop()))
}

/// Whether a descriptor only stands for a place, so that nothing can be read or written by it. Only the
/// descriptor is asked, and not the file system behind it, which can be one that never answers.
pub fn is_only_a_place(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: the descriptor is open, and the call only reads its flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    flags >= 0 && flags & libc::O_PATH != 0
}

/// How many bytes a pipe holds that weren't read yet.
pub fn bytes_waiting(pipe: BorrowedFd<'_>) -> io::Result<usize> {
    let mut waiting: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int, to a place that outlives the call.
    check(unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut waiting) })?;
    Ok(usize::try_from(waiting).unwrap_or(0))
}

pub fn is_cgroup2(folder: &Path) -> io::Result<bool> {
    let folder = CString::new(folder.as_os_str().as_bytes())?;
    let mut told = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path ends with a zero byte, and there is room for all the call writes.
    check(unsafe { libc::statfs(folder.as_ptr(), told.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it filled this in.
    let told = unsafe { told.assume_init() };
    Ok(told.f_type == libc::CGROUP2_SUPER_MAGIC)
}

pub fn effective_uid() -> u32 {
    // SAFETY: it takes nothing and can't fail.
    unsafe { libc::geteuid() }
}

/// A user's entry in the guest's user list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub name: OsString,
    pub uid: u32,
    pub gid: u32,
    pub home: OsString,
    pub shell: OsString,
}

pub fn user_by_name(name: &str) -> io::Result<Option<User>> {
    let name = CString::new(name)?;
    find_user(|entry, text, length, found| {
        // SAFETY: the name ends with a zero byte, and `find_user` says how the rest is.
        unsafe { libc::getpwnam_r(name.as_ptr(), entry, text, length, found) }
    })
}

pub fn user_by_uid(uid: u32) -> io::Result<Option<User>> {
    find_user(|entry, text, length, found| {
        // SAFETY: `find_user` says how the pointers are.
        unsafe { libc::getpwuid_r(uid, entry, text, length, found) }
    })
}

/// `look_up` gets room for the entry, room for its text with its length, and a place for the answer. All
/// of them are valid until it returns.
fn find_user(
    look_up: impl Fn(*mut libc::passwd, *mut c_char, usize, *mut *mut libc::passwd) -> libc::c_int,
) -> io::Result<Option<User>> {
    let mut text: Vec<c_char> = vec![0; FIRST_ENTRY_BYTES];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut found = ptr::null_mut();
        match look_up(entry.as_mut_ptr(), text.as_mut_ptr(), text.len(), &raw mut found) {
            0 if found.is_null() => return Ok(None),
            0 => {
                // SAFETY: with an answer that isn't null, the entry was filled in.
                let entry = unsafe { entry.assume_init() };
                // SAFETY: its texts are in `text`, end with a zero byte, and are copied here.
                let copy = |text: *const c_char| unsafe { copy_text(text) };
                return Ok(Some(User {
                    name: copy(entry.pw_name),
                    uid: entry.pw_uid,
                    gid: entry.pw_gid,
                    home: copy(entry.pw_dir),
                    shell: copy(entry.pw_shell),
                }));
            }
            libc::ERANGE if text.len() < MOST_ENTRY_BYTES => text.resize(text.len() * 2, 0),
            libc::EINTR => {}
            error => return Err(io::Error::from_raw_os_error(error)),
        }
    }
}

/// # Safety
///
/// `text` is null, or points to a text that ends with a zero byte.
unsafe fn copy_text(text: *const c_char) -> OsString {
    if text.is_null() {
        return OsString::new();
    }
    // SAFETY: as the caller promises.
    OsString::from_vec(unsafe { CStr::from_ptr(text) }.to_bytes().to_vec())
}

/// All the groups a user is in, with the user's own.
pub fn groups_of(user: &User) -> io::Result<Vec<u32>> {
    let name = CString::new(user.name.as_bytes())?;
    let mut groups: Vec<libc::gid_t> = vec![0; 64];
    loop {
        let mut count = groups.len() as libc::c_int;
        // SAFETY: the name ends with a zero byte, and `count` says how much room there is.
        let answer =
            unsafe { libc::getgrouplist(name.as_ptr(), user.gid, groups.as_mut_ptr(), &raw mut count) };
        if answer >= 0 {
            groups.truncate(usize::try_from(count).unwrap_or(0));
            return Ok(groups);
        }
        if groups.len() >= MOST_GROUPS {
            return Err(io::Error::other("the user is in too many groups"));
        }
        groups.resize(groups.len() * 2, 0);
    }
}

// The calls below go by these names. On a 32-bit system they are older ones, for 16-bit numbers.
#[cfg(not(target_pointer_width = "64"))]
compile_error!("the agent changes its user with system calls that only 64-bit Linux has by these names");

/// Gives up root for good. The order matters: only root may change its groups.
///
/// The C library's own functions of these names have every thread of the process change with them, and
/// take a lock for that. After a fork that lock can be held by a thread the child doesn't have. So the
/// kernel is asked directly, which changes the calling thread, and the child has no other.
pub fn become_user(to: &Identity) -> io::Result<()> {
    let Identity { uid, gid, groups } = to;
    // SAFETY: the kernel reads as many numbers as the list has, and takes no lock of this process.
    check_call(unsafe { libc::syscall(libc::SYS_setgroups, groups.len(), groups.as_ptr()) })?;
    // SAFETY: it takes three numbers, and no lock of this process.
    check_call(unsafe { libc::syscall(libc::SYS_setresgid, *gid, *gid, *gid) })?;
    // SAFETY: as above.
    check_call(unsafe { libc::syscall(libc::SYS_setresuid, *uid, *uid, *uid) })?;
    // SAFETY: these take nothing and can't fail.
    let now = unsafe { [libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()] };
    if now == [*uid, *uid, *gid, *gid] { Ok(()) } else { Err(io::Error::from_raw_os_error(libc::EPERM)) }
}

pub fn start_own_session() -> io::Result<()> {
    // SAFETY: it takes nothing.
    check(unsafe { libc::setsid() })
}

pub fn change_folder(to: &CStr) -> io::Result<()> {
    // SAFETY: the path ends with a zero byte.
    check(unsafe { libc::chdir(to.as_ptr()) })
}

/// Texts as C takes a list of them: pointers to each, and a null one at the end.
struct TextList {
    pointers: Vec<*const c_char>,
    /// What the pointers point to.
    _texts: Vec<CString>,
}

// SAFETY: the texts are the list's own, aren't changed as long as it lives, and stay where they are in
// memory when it is moved. So any thread may read them through it.
unsafe impl Send for TextList {}
// SAFETY: as above.
unsafe impl Sync for TextList {}

impl TextList {
    fn new(texts: impl IntoIterator<Item = Vec<u8>>) -> Result<Self, NulError> {
        let texts = texts.into_iter().map(CString::new).collect::<Result<Vec<_>, _>>()?;
        let pointers = texts.iter().map(|text| text.as_ptr()).chain([ptr::null()]).collect();
        Ok(Self { pointers, _texts: texts })
    }
}

/// All that a program's start takes. It is made before the fork, as it takes memory.
pub struct Program {
    /// Where it may be. The first that is there counts.
    paths: Vec<CString>,
    args: TextList,
    environment: TextList,
}

impl Program {
    /// `args` begin with the program's own name, and `environment` has a `NAME=value` in each text.
    pub fn new(
        paths: impl IntoIterator<Item = Vec<u8>>,
        args: impl IntoIterator<Item = Vec<u8>>,
        environment: impl IntoIterator<Item = Vec<u8>>,
    ) -> Result<Self, NulError> {
        Ok(Self {
            paths: paths.into_iter().map(CString::new).collect::<Result<_, _>>()?,
            args: TextList::new(args)?,
            environment: TextList::new(environment)?,
        })
    }
}

/// Becomes the program, or says why not. The kernel looks at each path with the rights the process has
/// by then, and refuses what isn't a regular file that they let it run.
///
/// It is `execve`, as `execvp` and its like hand a file the kernel can't run to `/bin/sh`.
pub fn become_program(program: &Program) -> io::Error {
    let mut why = libc::ENOENT;
    for path in &program.paths {
        // SAFETY: the path ends with a zero byte, as does all in the two lists, which end with a null.
        unsafe {
            libc::execve(path.as_ptr(), program.args.pointers.as_ptr(), program.environment.pointers.as_ptr())
        };
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EACCES) => why = libc::EACCES,
            // It isn't there, so it may be at the next. One that was there and refused says more.
            Some(
                absent @ (libc::ENOENT
                | libc::ENOTDIR
                | libc::ENAMETOOLONG
                | libc::ESTALE
                | libc::ENODEV
                | libc::ETIMEDOUT),
            ) => {
                if why != libc::EACCES {
                    why = absent;
                }
            }
            _ => return error,
        }
    }
    io::Error::from_raw_os_error(why)
}

/// The program's standard input and output, for the caller alone: its own two lead nowhere from then on.
/// So the connection they are closes with the files, however long the program still runs.
pub fn take_input_and_output() -> io::Result<(File, File)> {
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let nowhere = File::options().read(true).write(true).open("/dev/null")?;
    for taken in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        // SAFETY: both are open, and std has no owner for its standard ones that this would take from.
        check(unsafe { libc::dup2(nowhere.as_raw_fd(), taken) })?;
    }
    Ok((input, output))
}

/// What a name in a folder stands for, a link being one whatever is behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// With its permission bits, without the set-user, set-group and sticky ones.
    File {
        permissions: u32,
    },
    Folder,
    Link,
    /// A pipe, a socket or a device.
    Special,
}

/// Opens a folder to go on from, by a path whose links are followed. It takes no right to list it.
pub fn open_start(folder: &Path) -> io::Result<OwnedFd> {
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    File::options().read(true).custom_flags(flags).open(folder).map(OwnedFd::from)
}

/// Opens a starting folder for listing, by a path whose links are followed.
pub fn open_start_dir(folder: &Path) -> io::Result<OwnedFd> {
    File::options().read(true).custom_flags(libc::O_DIRECTORY).open(folder).map(OwnedFd::from)
}

/// Opens the folder of that name in `folder`. A link isn't one.
pub fn open_folder_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    open_at(folder, name, libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// Opens the folder of that name in `folder` for listing and metadata operations. A link isn't one.
pub fn open_dir_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    open_at(folder, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// Lists all entry names in an open directory, excluding `.` and `..`.
pub fn read_dir_names(dir: BorrowedFd<'_>) -> io::Result<Vec<CString>> {
    read_dir_names_capped(dir, usize::MAX)
}

/// Lists at most `max_entries` entry names in an open directory, excluding `.` and `..`.
pub fn read_dir_names_capped(dir: BorrowedFd<'_>, max_entries: usize) -> io::Result<Vec<CString>> {
    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful `fdopendir` and is closed once here.
            unsafe { libc::closedir(self.0) };
        }
    }

    if max_entries == 0 {
        return Ok(Vec::new());
    }
    let dup = dir.try_clone_to_owned()?;
    let raw = dup.into_raw_fd();
    // SAFETY: `raw` is a valid duplicated descriptor owned by this call. On success `fdopendir`
    // takes ownership and `DirGuard` closes it; on failure we reclaim and close it below.
    let dirp = unsafe { libc::fdopendir(raw) };
    if dirp.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so ownership of `raw` stayed with us.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
        return Err(error);
    }
    let guard = DirGuard(dirp);
    // SAFETY: `guard.0` is an open `DIR` owned exclusively by this call.
    unsafe { libc::rewinddir(guard.0) };

    let mut names = Vec::new();
    while names.len() < max_entries {
        // SAFETY: the thread's errno location is valid for the life of the thread.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `guard.0` is open and not shared across threads.
        let entry = unsafe { libc::readdir(guard.0) };
        if entry.is_null() {
            // SAFETY: as above.
            let error = unsafe { *libc::__errno_location() };
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            break;
        }
        // SAFETY: `entry` is non-null from `readdir`, and `d_name` ends with a zero byte.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

/// Makes a directory of that name in `folder` with the given permission bits.
pub fn mkdir_at(folder: BorrowedFd<'_>, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: the folder is open and the name ends with a zero byte.
    check(unsafe { libc::mkdirat(folder.as_raw_fd(), name.as_ptr(), (mode & 0o777) as libc::mode_t) })
}

/// Removes an empty directory from `folder`.
pub fn remove_dir_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    // SAFETY: the folder is open and the name ends with a zero byte.
    check(unsafe { libc::unlinkat(folder.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) })
}

/// Gives an entry in `folder` another name there without replacing anything already at `to`.
///
/// Fails with [`io::ErrorKind::Unsupported`] if the kernel or filesystem does not support atomic
/// `RENAME_NOREPLACE`, rather than falling back to a racy non-atomic rename.
pub fn rename_noreplace_at(folder: BorrowedFd<'_>, from: &CStr, to: &CStr) -> io::Result<()> {
    let dir = folder.as_raw_fd();
    // SAFETY: the folder is open, and both names end with a zero byte.
    let answer = unsafe {
        libc::syscall(libc::SYS_renameat2, dir, from.as_ptr(), dir, to.as_ptr(), libc::RENAME_NOREPLACE)
    };
    check_rename_noreplace(check_call(answer))
}

pub(crate) fn check_rename_noreplace(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "atomic no-replace rename (RENAME_NOREPLACE) is not supported on this filesystem",
            ))
        }
        Err(error) => Err(error),
    }
}

/// Sets the permission bits (`mode & 0o777`) on an open file or directory descriptor.
pub fn chmod_fd(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    // SAFETY: the descriptor is open and the call only changes its permission bits.
    check(unsafe { libc::fchmod(fd.as_raw_fd(), (mode & 0o777) as libc::mode_t) })
}

/// Changes owner and group on an open file or directory descriptor.
pub fn chown_fd(fd: BorrowedFd<'_>, uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: the descriptor is open and the call only changes its owner and group IDs.
    check(unsafe { libc::fchown(fd.as_raw_fd(), uid as libc::uid_t, gid as libc::gid_t) })
}

/// Makes an unreadable subdirectory owned by the caller `0o700` without following symlinks.
///
/// Opens the target with `O_PATH | O_DIRECTORY | O_NOFOLLOW` to pin its directory inode, then
/// applies `chmod` through `/proc/self/fd/<fd>` so no path lookup or symlink traversal occurs.
pub fn chmod_dir_at_owner_rwx(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    let pinned = open_folder_at(folder, name)?;
    let proc_path =
        CString::new(format!("/proc/self/fd/{}", pinned.as_raw_fd())).expect("decimal fd has no zero byte");
    // SAFETY: `proc_path` ends with a zero byte and refers directly to the pinned directory inode.
    check(unsafe { libc::chmod(proc_path.as_ptr(), 0o700) })
}

/// Flushes buffered data and metadata of an open file or directory descriptor to disk.
pub fn sync_fd(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: the descriptor is open.
    check(unsafe { libc::fsync(fd.as_raw_fd()) })
}

/// Permission bits (`st_mode & 0o777`) of an open file or directory descriptor.
pub fn fd_permissions(fd: BorrowedFd<'_>) -> io::Result<u32> {
    let mut told = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, and there is room for all the call writes.
    check(unsafe { libc::fstat(fd.as_raw_fd(), told.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it filled this in.
    Ok(unsafe { told.assume_init() }.st_mode & 0o777)
}

/// Opens the file of that name in `folder` for reading. It fails for a link, and doesn't wait for the
/// other end of a pipe. What it opened may still be something else than a file.
pub fn open_file_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    open_at(folder, name, flags).map(File::from)
}

/// Makes a file of that name in `folder`, which only its owner can open. It fails if anything has the
/// name already, a link too.
pub fn create_file_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    open_at(folder, name, flags).map(File::from)
}

fn open_at(folder: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    const OWNER_ONLY: libc::c_uint = 0o600;
    // SAFETY: the folder is open and the name ends with a zero byte. The mode only counts for a new file.
    let fd = unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC, OWNER_ONLY) };
    check(fd)?;
    // SAFETY: the kernel has just made this descriptor, and nobody else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What has that name in `folder`.
pub fn look_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<Kind> {
    let mut told = MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: the name ends with a zero byte, and there is room for all the call writes.
    check(unsafe { libc::fstatat(folder.as_raw_fd(), name.as_ptr(), told.as_mut_ptr(), flags) })?;
    // SAFETY: the call succeeded, so it filled this in.
    let mode = unsafe { told.assume_init() }.st_mode;
    Ok(match mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File { permissions: mode & 0o777 },
        libc::S_IFDIR => Kind::Folder,
        libc::S_IFLNK => Kind::Link,
        _ => Kind::Special,
    })
}

/// Opens a port to talk on, whose path may be a link, as udev's names for them are. No read or write of it
/// waits, and it doesn't become this program's terminal.
pub fn open_port(path: &Path) -> io::Result<File> {
    File::options().read(true).write(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(path)
}

/// Gives a file in `folder` another name there, in one step in place of the file that has it.
pub fn rename_at(folder: BorrowedFd<'_>, from: &CStr, to: &CStr) -> io::Result<()> {
    let folder = folder.as_raw_fd();
    // SAFETY: the folder is open, and both names end with a zero byte.
    check(unsafe { libc::renameat(folder, from.as_ptr(), folder, to.as_ptr()) })
}

/// Removes a file from `folder`.
pub fn remove_at(folder: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    // SAFETY: the folder is open, and the name ends with a zero byte.
    check(unsafe { libc::unlinkat(folder.as_raw_fd(), name.as_ptr(), 0) })
}

/// The permission bits that a new file of this process usually has. Only for a process that makes no
/// file on another thread meanwhile.
pub fn usual_permissions() -> u32 {
    // SAFETY: it takes a number and can't fail.
    let withheld = unsafe { libc::umask(0o077) };
    // SAFETY: as above.
    unsafe { libc::umask(withheld) };
    0o666 & !withheld
}

/// The permission bits that a new directory of this process usually has. Only for a process that makes
/// no file on another thread meanwhile.
pub fn usual_dir_permissions() -> u32 {
    // SAFETY: it takes a number and can't fail.
    let withheld = unsafe { libc::umask(0o077) };
    // SAFETY: as above.
    unsafe { libc::umask(withheld) };
    0o777 & !withheld
}

/// Has the signals that ask a process to end do nothing. One that has something to clean up when its
/// other end goes would be gone too early otherwise, as when the agent's whole service is stopped.
pub fn outlive_polite_signals() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a signal that is ignored runs no code.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
}

#[cfg(test)]
#[path = "sys_tests.rs"]
pub mod tests;
