//! Starts a command's program in the worker's job, reads what it writes, and writes what it is to read.
//!
//! No shell is ever in between. The program is looked for with the user's rights and in the user's own
//! `PATH`, and a batch file, which only `cmd.exe` could run, is refused with a hint.
//!
//! The new process inherits three handles and no other: its input, which is empty unless the host has one
//! for it, and the ends of its two outputs. Its first instruction runs inside the job.

use super::command::{
    Environment, environment_block, from_folder, merged_environment, path_ext, program_message,
    search_folders, start_folder, variable,
};
use super::flow::{End, Flow};
use super::job::{Job, done, is_error, system_folder};
use super::token::Refusal;
use crate::broker::windows::sys::{Owned, wide};
use guesthouse_guest_exec::windows_cmd::{build_windows_command_line, resolve_windows_program_pure};
use guesthouse_guest_exec::{ExecError, ExecOpen, FrameType, MAX_PAYLOAD_LEN};
use std::io::{Error, Result};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ELEVATION_REQUIRED, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

/// How long the command's processes have to be gone once they are ended. It is shorter than what the
/// agent waits for the worker's word.
const END_FOR: Duration = Duration::from_secs(1);
const NEVER_STARTED: &str = "the command was to end before it started, so it didn't";

pub struct Child {
    process: Arc<Owned>,
    id: u32,
    job: Job,
}

impl Child {
    /// Starts the program, whose output and end go to `flow`. An error means that nothing ran.
    pub fn start(
        open: &ExecOpen,
        flow: &Arc<Flow>,
        time_up: Option<Instant>,
    ) -> std::result::Result<Self, Refusal> {
        let failed = |error: Error| Refusal::from_windows("the command can't be started", &error);
        let start = Start::new(open)?;
        let (stdout, stdout_end) = output_pipe().map_err(failed)?;
        let (stderr, stderr_end) = output_pipe().map_err(failed)?;
        let job = Job::create_kill_on_close().map_err(failed)?;
        let (stdin_end, stdin) = if open.stdin {
            let (end, stdin) = input_pipe().map_err(failed)?;
            (end, Some(stdin))
        } else {
            (empty_input().map_err(failed)?, None)
        };
        let made = start.suspended([stdin_end.raw(), stdout_end.raw(), stderr_end.raw()]);
        let (process, thread, id) = made.map_err(|error| start_refusal(&error))?;
        // The program has its own ends now. With these open, its outputs would never come to their end, and a
        // write to its input would wait for ever once it is gone.
        drop((stdin_end, stdout_end, stderr_end));
        let child = Self { process: Arc::new(process), id, job };
        let ready = child.job.assign(child.process.raw());
        let ready = ready.and_then(|()| child.watch(flow, stdin, stdout, stderr));
        let stopped = flow.has_to_end(time_up);
        let goes = match (ready, stopped) {
            (Err(error), _) => Err(failed(error)),
            (Ok(()), Some(end)) => {
                let error = if let End::Stopped(error) = end { error } else { ExecError::ConnectionLost };
                Err(Refusal { error, message: NEVER_STARTED.to_owned() })
            }
            // SAFETY: the handle is of the new process's one thread, which was made suspended.
            (Ok(()), None) if unsafe { ResumeThread(thread.raw()) } == u32::MAX => {
                Err(failed(Error::last_os_error()))
            }
            (Ok(()), None) => Ok(()),
        };
        if goes.is_err() {
            // It may not be in the job, and would stay as it is for ever.
            // SAFETY: the handle is open.
            unsafe { TerminateProcess(child.process.raw(), 1) };
            flow.stop_stdin();
        }
        goes.map(|()| child)
    }

    /// Reads the outputs, writes the input if there is one, and waits for the program's end, on a thread for
    /// each.
    fn watch(&self, flow: &Arc<Flow>, stdin: Option<Owned>, stdout: Owned, stderr: Owned) -> Result<()> {
        if let Some(stdin) = stdin {
            let flow = flow.clone();
            thread::Builder::new().spawn(move || write_input(stdin, &flow))?;
        }
        for (kind, output) in [(FrameType::Stdout, stdout), (FrameType::Stderr, stderr)] {
            let flow = flow.clone();
            thread::Builder::new().spawn(move || {
                read_output(&output, kind, &flow);
                flow.output_ended();
            })?;
        }
        let (flow, process) = (flow.clone(), self.process.clone());
        thread::Builder::new().spawn(move || {
            // SAFETY: the handle is open as long as this thread has its share of it.
            let waited = unsafe { WaitForSingleObject(process.raw(), INFINITE) };
            // After any other answer it may still run, and its exit code would mean nothing.
            if waited == WAIT_OBJECT_0 { flow.program_ended() } else { flow.program_lost() }
        })?;
        Ok(())
    }

    /// The program's own code. It has to have ended.
    pub fn exit_code(&self) -> Result<u32> {
        let mut code = 0;
        // SAFETY: the handle is open, and the number is written during the call.
        done(unsafe { GetExitCodeProcess(self.process.raw(), &mut code) }).map(|()| code)
    }

    /// Whether anything the program started still runs. If Windows doesn't say, whether anything does.
    pub fn has_left_something(&self) -> bool {
        self.job
            .has_non_conhost_processes(self.id)
            .unwrap_or_else(|_| self.job.active_processes().is_ok_and(|active| active > 0))
    }

    /// Ends all processes of the command, and says whether they are certain to be gone.
    pub fn end_all(&self) -> bool {
        self.job.end_all(END_FOR)
    }
}

fn start_refusal(error: &Error) -> Refusal {
    if is_error(error, ERROR_ELEVATION_REQUIRED) {
        return Refusal::start_failed("the program only starts with admin rights, which --admin gives it");
    }
    Refusal::from_windows("the command can't be started", error)
}

/// Passes an output on until its end, or until none is wanted any more.
fn read_output(output: &Owned, kind: FrameType, flow: &Flow) {
    let mut piece = vec![0u8; MAX_PAYLOAD_LEN];
    loop {
        let mut read = 0;
        // SAFETY: the handle is open, and the buffer has the length given and outlives the call, which
        // only comes back when it is over.
        let is_read = unsafe {
            ReadFile(output.raw(), piece.as_mut_ptr(), piece.len() as u32, &mut read, std::ptr::null_mut())
        };
        // The error is the pipe's end. A write of nothing at the other end comes as a read of nothing.
        if is_read == 0 {
            return;
        }
        let read = &piece[..read as usize];
        if !read.is_empty() && !flow.push(kind, read) {
            return;
        }
    }
}

/// Passes the input on until its end, or until the program takes none any more. This has the only handle for
/// this end of the pipe, so the program reads the input's end once it is closed here.
fn write_input(input: Owned, flow: &Flow) {
    while let Some(piece) = flow.next_stdin() {
        let mut left = &piece[..];
        while !left.is_empty() {
            let mut written = 0;
            // SAFETY: the handle is open, and the buffer has the length given and outlives the call, which
            // only comes back when it is over.
            let is_written = unsafe {
                WriteFile(input.raw(), left.as_ptr(), left.len() as u32, &mut written, std::ptr::null_mut())
            };
            // The error is that nobody has the other end any more, as with a program that ended early.
            if is_written == 0 || written == 0 {
                return flow.stop_stdin();
            }
            flow.stdin_written(written);
            left = &left[written as usize..];
        }
    }
}

/// Everything about a new process but its handles, checked and put as Windows takes it.
struct Start {
    program: Vec<u16>,
    line: Vec<u16>,
    folder: Vec<u16>,
    environment: Vec<u16>,
}

impl Start {
    fn new(open: &ExecOpen) -> std::result::Result<Self, Refusal> {
        let environment = merged_environment(own_environment(), &open.env).map_err(Refusal::start_failed)?;
        let system = system_folder()
            .map_err(|error| Refusal::from_windows("Windows didn't say where its programs are", &error))?;
        let home = variable(&environment, "USERPROFILE").filter(|home| Path::new(home).is_dir());
        let home = home.unwrap_or_else(|| system.clone());
        if open.cwd.as_ref().is_some_and(|folder| folder.contains('\0')) {
            return Err(Refusal::start_failed("the command's folder has a zero character in its name"));
        }
        let named = open.cwd.as_deref().map(|folder| start_folder(&home, folder));
        if named.as_ref().is_some_and(|folder| !Path::new(folder).is_dir()) {
            return Err(Refusal::start_failed("the command can't start in that folder, as there is none"));
        }
        let folders = search_folders(&environment, &system, named.as_deref());
        let folder = named.unwrap_or(home);
        let program = resolve_windows_program_pure(
            &from_folder(&folder, &open.command),
            &folders,
            &path_ext(&environment),
            |path| Path::new(path).is_file(),
        )
        .map_err(|error| Refusal { error: error.error(), message: program_message(&error).to_owned() })?;
        let line = build_windows_command_line(&program, &open.args)
            .map_err(|error| Refusal::start_failed(error.to_string()))?;
        Ok(Self {
            program: wide(&program),
            line: wide(&line),
            folder: wide(&folder),
            environment: environment_block(&environment),
        })
    }

    /// Makes the process, which gets exactly these handles, the first as its input and the others as its
    /// outputs. It waits for its thread to be resumed.
    fn suspended(mut self, handles: [HANDLE; 3]) -> Result<(Owned, Owned, u32)> {
        let mut attributes = Attributes::with_handles(&handles)?;
        let [input, output, error] = handles;
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: input,
                hStdOutput: output,
                hStdError: error,
                ..Default::default()
            },
            lpAttributeList: attributes.raw(),
        };
        let mut made = PROCESS_INFORMATION::default();
        // SAFETY: every text and the environment end as Windows wants them to and live until after the
        // call, as do the handles and the list of them. `cb` says that the startup is the longer kind,
        // which starts with the shorter one the call is declared with.
        done(unsafe {
            CreateProcessW(
                self.program.as_ptr(),
                self.line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                self.environment.as_ptr().cast(),
                self.folder.as_ptr(),
                (&raw const startup).cast(),
                &mut made,
            )
        })?;
        Ok((Owned::new(made.hProcess)?, Owned::new(made.hThread)?, made.dwProcessId))
    }
}

/// The worker's variables, which are the user's own: the agent had Windows make them for this user.
fn own_environment() -> Environment {
    let own = std::env::vars_os();
    own.map(|(name, value)| (name.encode_wide().collect(), value.encode_wide().collect())).collect()
}

/// The list that says which handles a new process inherits, and that it inherits no others.
struct Attributes<'a> {
    /// In usizes, for what Windows keeps there to lie where it should.
    list: Vec<usize>,
    /// Windows only keeps where they are.
    _handles: &'a [HANDLE; 3],
}

impl<'a> Attributes<'a> {
    fn with_handles(handles: &'a [HANDLE; 3]) -> Result<Self> {
        let mut size = 0;
        // SAFETY: without a list the call only writes the size one takes, and fails, as it is documented.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(Error::last_os_error());
        }
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the list has at least the size given.
        done(unsafe { InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), 1, 0, &mut size) })?;
        // From here on the drop takes it down.
        let mut attributes = Self { list, _handles: handles };
        // SAFETY: the list is made for one attribute, and the handles stay where they are for as long as
        // it is there.
        done(unsafe {
            UpdateProcThreadAttribute(
                attributes.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })?;
        Ok(attributes)
    }

    /// For Windows to write to, so it takes the list as one that can be changed.
    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list.as_mut_ptr().cast()
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was made whole, and is taken down once.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

/// A pipe for an output: the end to read, which nobody inherits, and the one to write, which the new
/// process does.
fn output_pipe() -> Result<(Owned, Owned)> {
    let (read, write) = pipe()?;
    let_inherit(&write)?;
    Ok((read, write))
}

/// A pipe for the input: the end to read, which the new process inherits, and the one to write, which nobody
/// does. If the program had that too, its input would never come to an end.
fn input_pipe() -> Result<(Owned, Owned)> {
    let (read, write) = pipe()?;
    let_inherit(&read)?;
    Ok((read, write))
}

fn let_inherit(handle: &Owned) -> Result<()> {
    // SAFETY: the handle is open.
    done(unsafe { SetHandleInformation(handle.raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })
}

/// The end to read and the one to write, neither of which a new process inherits.
fn pipe() -> Result<(Owned, Owned)> {
    let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: both handles are written during the call.
    done(unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), MAX_PAYLOAD_LEN as u32) })?;
    Ok((Owned::new(read)?, Owned::new(write)?))
}

/// An input that is at its end from the start.
fn empty_input() -> Result<Owned> {
    let inherited = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let name = wide("NUL");
    // SAFETY: the name ends with a nul, and it and the attributes live until after the call.
    Owned::new(unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &inherited,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    })
}
