//! Unwinding one thread's stack, of a process that runs or from a dump.
//!
//! Live thread capture (`Registers::of_thread`) uses the host/guest native architecture (`GetThreadContext`).
//! On Windows ARM64, `Wow64GetThreadContext` only supports 32-bit x86 (`WOW64_CONTEXT`), not Prism/CHPE
//! x64 emulation, so cross-architecture live hang capture is left for a dedicated follow-up. Minidump
//! unwinding (`Registers::from_dump`) dynamically supports both AMD64 and ARM64 contexts.

use super::super::ask::MAX_FRAMES;
#[cfg(target_arch = "x86_64")]
use super::super::minidump::{
    CONTEXT_AMD64_FLAG, CONTEXT_AMD64_FLAGS_OFFSET, CONTEXT_AMD64_RBP_OFFSET, CONTEXT_AMD64_RIP_OFFSET,
    CONTEXT_AMD64_RSP_OFFSET,
};
use super::super::minidump::{CONTEXT_AMD64_SIZE, DumpArch, extract_initial_registers};
#[cfg(target_arch = "aarch64")]
use super::super::minidump::{
    CONTEXT_ARM64_FLAG, CONTEXT_ARM64_FLAGS_OFFSET, CONTEXT_ARM64_FP_OFFSET, CONTEXT_ARM64_PC_OFFSET,
    CONTEXT_ARM64_SIZE, CONTEXT_ARM64_SP_OFFSET,
};
use super::dbghelp::Symbols;
use std::mem::offset_of;
use windows_sys::Win32::Foundation::{FALSE, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    ADDRESS64, AddrModeFlat, CONTEXT, GetThreadContext, PFUNCTION_TABLE_ACCESS_ROUTINE64,
    PGET_MODULE_BASE_ROUTINE64, PREAD_PROCESS_MEMORY_ROUTINE64, STACKFRAME64,
};
#[cfg(target_arch = "x86_64")]
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT_AMD64 as NATIVE_CONTEXT_ARCH, CONTEXT_FULL_AMD64 as FULL_CONTEXT,
};
#[cfg(target_arch = "aarch64")]
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT_ARM64 as NATIVE_CONTEXT_ARCH, CONTEXT_FULL_ARM64 as FULL_CONTEXT,
};
use windows_sys::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64};

const _: () = assert!(DumpArch::Amd64.machine() == IMAGE_FILE_MACHINE_AMD64);
const _: () = assert!(DumpArch::Arm64.machine() == IMAGE_FILE_MACHINE_ARM64);

#[cfg(target_arch = "x86_64")]
const NATIVE_ARCH: DumpArch = DumpArch::Amd64;
#[cfg(target_arch = "aarch64")]
const NATIVE_ARCH: DumpArch = DumpArch::Arm64;

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(size_of::<CONTEXT>() == CONTEXT_AMD64_SIZE);
    assert!(NATIVE_CONTEXT_ARCH == CONTEXT_AMD64_FLAG);
    assert!(offset_of!(CONTEXT, ContextFlags) == CONTEXT_AMD64_FLAGS_OFFSET);
    assert!(offset_of!(CONTEXT, Rsp) == CONTEXT_AMD64_RSP_OFFSET);
    assert!(offset_of!(CONTEXT, Rbp) == CONTEXT_AMD64_RBP_OFFSET);
    assert!(offset_of!(CONTEXT, Rip) == CONTEXT_AMD64_RIP_OFFSET);
};

#[cfg(target_arch = "aarch64")]
const _: () = {
    assert!(size_of::<CONTEXT>() == CONTEXT_ARM64_SIZE);
    assert!(NATIVE_CONTEXT_ARCH == CONTEXT_ARM64_FLAG);
    assert!(offset_of!(CONTEXT, ContextFlags) == CONTEXT_ARM64_FLAGS_OFFSET);
    assert!(offset_of!(CONTEXT, Anonymous) + 29 * size_of::<u64>() == CONTEXT_ARM64_FP_OFFSET);
    assert!(offset_of!(CONTEXT, Sp) == CONTEXT_ARM64_SP_OFFSET);
    assert!(offset_of!(CONTEXT, Pc) == CONTEXT_ARM64_PC_OFFSET);
};

/// 16-byte aligned storage large enough for either an AMD64 (1232 B) or ARM64 (912 B) `CONTEXT`.
#[repr(C, align(16))]
struct AlignedContext([u8; CONTEXT_AMD64_SIZE]);

/// A thread's registers, laid out as Windows wants them for either AMD64 or ARM64.
pub struct Registers {
    arch: DumpArch,
    raw: AlignedContext,
}

impl Registers {
    /// Of a live thread that is suspended (native process architecture).
    pub fn of_thread(thread: HANDLE) -> Option<Self> {
        #[repr(C, align(16))]
        struct Native(CONTEXT);

        let mut native = Native(CONTEXT::default());
        native.0.ContextFlags = FULL_CONTEXT;
        // SAFETY: the structure is 16-byte aligned and says which parts of it are to be written.
        if unsafe { GetThreadContext(thread, &mut native.0) } == FALSE {
            return None;
        }
        let mut raw = AlignedContext([0; CONTEXT_AMD64_SIZE]);
        // SAFETY: `CONTEXT` is plain register bytes and `size_of::<CONTEXT>() <= CONTEXT_AMD64_SIZE`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const native.0).cast::<u8>(),
                raw.0.as_mut_ptr(),
                size_of::<CONTEXT>(),
            );
        }
        Some(Self { arch: NATIVE_ARCH, raw })
    }

    /// As a dump has them, interpreted according to `arch`. `None` if there are too few bytes.
    pub fn from_dump(arch: DumpArch, bytes: &[u8]) -> Option<Self> {
        let src = bytes.get(..arch.context_size())?;
        let mut raw = AlignedContext([0; CONTEXT_AMD64_SIZE]);
        raw.0[..src.len()].copy_from_slice(src);
        Some(Self { arch, raw })
    }

    fn first_frame(&self) -> Option<STACKFRAME64> {
        let init = extract_initial_registers(self.arch, &self.raw.0[..self.arch.context_size()])?;
        Some(frame_at(init.pc, init.frame, init.stack))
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
    let Some(mut frame) = registers.first_frame() else {
        return Vec::new();
    };
    let (api, machine) = (symbols.api, u32::from(registers.arch.machine()));
    let from = over.unwrap_or(ProcessOver {
        read: None,
        function: Some(api.sym_function_table_access64),
        module_base: Some(api.sym_get_module_base64),
    });
    let mut addrs = Vec::new();
    while addrs.len() < MAX_FRAMES {
        // SAFETY: `frame` and the 16-byte-aligned `registers.raw` live across the call, `machine`
        // matches the `CONTEXT` layout stored in `registers.raw`, and the session is open.
        let is_there = unsafe {
            (api.stack_walk64)(
                machine,
                symbols.process,
                thread,
                &mut frame,
                registers.raw.0.as_mut_ptr().cast(),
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
