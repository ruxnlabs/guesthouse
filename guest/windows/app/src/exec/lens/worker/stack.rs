//! Unwinding one thread's stack, of a process that runs or from a dump.

use super::super::ask::MAX_FRAMES;
use super::dbghelp::Symbols;
use windows_sys::Win32::Foundation::{FALSE, HANDLE};
#[cfg(target_arch = "x86_64")]
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_FULL_AMD64 as FULL_CONTEXT;
#[cfg(target_arch = "aarch64")]
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_FULL_ARM64 as FULL_CONTEXT;
use windows_sys::Win32::System::Diagnostics::Debug::{
    ADDRESS64, AddrModeFlat, CONTEXT, GetThreadContext, PFUNCTION_TABLE_ACCESS_ROUTINE64,
    PGET_MODULE_BASE_ROUTINE64, PREAD_PROCESS_MEMORY_ROUTINE64, STACKFRAME64,
};
#[cfg(target_arch = "x86_64")]
use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_AMD64 as MACHINE;
#[cfg(target_arch = "aarch64")]
use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_ARM64 as MACHINE;

/// A thread's registers, laid out as Windows wants them on both kinds of PC.
#[repr(C, align(16))]
pub struct Registers(CONTEXT);

impl Registers {
    /// Of a thread that is suspended.
    pub fn of_thread(thread: HANDLE) -> Option<Self> {
        let mut registers = Self(CONTEXT::default());
        registers.0.ContextFlags = FULL_CONTEXT;
        // SAFETY: the structure is aligned and says which parts of it are to be written.
        (unsafe { GetThreadContext(thread, &mut registers.0) } != FALSE).then_some(registers)
    }

    /// As a dump has them. `None` if there are too few bytes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<CONTEXT>())?;
        let mut registers = Self(CONTEXT::default());
        // SAFETY: both are that long and don't overlap, and any bytes make a CONTEXT, which is plain numbers.
        unsafe {
            let to = (&raw mut registers.0).cast::<u8>();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
        }
        Some(registers)
    }

    #[cfg(target_arch = "x86_64")]
    fn first_frame(&self) -> STACKFRAME64 {
        frame_at(self.0.Rip, self.0.Rbp, self.0.Rsp)
    }

    #[cfg(target_arch = "aarch64")]
    fn first_frame(&self) -> STACKFRAME64 {
        // SAFETY: both sides of the union are the same general registers.
        let frame = unsafe { self.0.Anonymous.Anonymous.Fp };
        frame_at(self.0.Pc, frame, self.0.Sp)
    }
}

fn frame_at(code: u64, frame: u64, stack: u64) -> STACKFRAME64 {
    let flat = |address| ADDRESS64 { Offset: address, Segment: 0, Mode: AddrModeFlat };
    STACKFRAME64 { AddrPC: flat(code), AddrFrame: flat(frame), AddrStack: flat(stack), ..Default::default() }
}

/// What Windows can't ask a process that is over: its memory, its functions and where its images were.
pub struct ProcessOver {
    pub read: PREAD_PROCESS_MEMORY_ROUTINE64,
    pub function: PFUNCTION_TABLE_ACCESS_ROUTINE64,
    pub module_base: PGET_MODULE_BASE_ROUTINE64,
}

/// The code addresses of the stack, innermost first. Nothing is named here and no file is opened, so a thread
/// is held for no longer than reading its stack takes.
///
/// `over` is for a process that is over. Windows reads a live one itself.
pub fn walk(
    symbols: &Symbols<'_>,
    thread: HANDLE,
    mut registers: Registers,
    over: Option<ProcessOver>,
) -> Vec<u64> {
    let (api, mut frame) = (symbols.api, registers.first_frame());
    let from = over.unwrap_or(ProcessOver {
        read: None,
        function: Some(api.sym_function_table_access64),
        module_base: Some(api.sym_get_module_base64),
    });
    let mut addrs = Vec::new();
    while addrs.len() < MAX_FRAMES {
        // SAFETY: the frame and the registers live across the call, and the session is open.
        let is_there = unsafe {
            (api.stack_walk64)(
                u32::from(MACHINE),
                symbols.process,
                thread,
                &mut frame,
                (&raw mut registers.0).cast(),
                from.read,
                from.function,
                from.module_base,
                None,
            )
        };
        if is_there == FALSE || frame.AddrPC.Offset == 0 {
            break;
        }
        addrs.push(frame.AddrPC.Offset);
    }
    addrs
}
