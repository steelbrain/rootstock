//! The assembly between Rust and translated code. It moves registers and knows nothing of what they
//! mean.
//!
//! While translated code runs, every register but `rbp` is its own, so all that the way back needs is
//! found through `rbp`: a [`Way`], in the vCPU's [`Private::regs`].

use std::arch::{asm, naked_asm};
use std::mem::offset_of;

use runtime::Frame;
use state::{BIAS, HOST_REGS, Private, Vcpu, host::STATE};

/// What the way back needs, and what the last step in loads.
#[repr(C)]
pub(crate) struct Way {
    /// `iretq` takes these five: with one instruction it goes to `rip` with EFLAGS and `rsp` set. No
    /// other way of setting the trap flag lets exactly one instruction run.
    rip: u64,
    cs: u64,
    eflags: u64,
    rsp: u64,
    ss: u64,
    pub(super) frame: *mut Frame,
    /// `rsp` in [`enter`], where the registers that Rust wants back are.
    host_rsp: u64,
    /// Where `rax` waits while it holds `frame`.
    rax: u64,
    /// Not 0 if units use `xmm16` to `xmm31`.
    wide: u64,
    /// The number of the stub that was reached.
    pub(super) left: u64,
}

/// How many of [`Private::regs`] a [`Way`] takes.
pub(crate) const REGS: usize = size_of::<Way>() / 8;
/// From `rbp` to the [`Way`].
const AT: usize =
    offset_of!(Vcpu, private) + offset_of!(Private, regs) + (HOST_REGS - REGS) * 8 - BIAS;
/// From `rbp` to where a stub writes its number.
pub(crate) const LEFT: i32 = (AT + offset_of!(Way, left)) as i32;
/// No stub's number.
const NOWHERE: u64 = u32::MAX as u64;

/// What `rbp` is while the vCPU runs. It can reach all of it.
pub(crate) fn state(vcpu: &mut Vcpu) -> *mut u8 {
    (&raw mut *vcpu).cast::<u8>().wrapping_add(BIAS)
}

/// The code and stack segments of this process.
pub(crate) fn selectors() -> [u64; 2] {
    let (cs, ss): (u64, u64);
    // SAFETY: it reads two registers.
    unsafe {
        asm!("mov {cs:e}, cs", "mov {ss:e}, ss", cs = out(reg) cs, ss = out(reg) ss,
            options(nomem, nostack, preserves_flags));
    }
    [cs, ss]
}

impl Way {
    /// Writes the way in and back for this frame, and says where it is.
    ///
    /// # Safety
    ///
    /// `state` came from [`state()`], for a vCPU that is borrowed until the thread is back.
    pub(crate) unsafe fn prepare(
        state: *mut u8,
        frame: &mut Frame,
        [cs, ss]: [u64; 2],
        wide: bool,
    ) -> *mut Way {
        let way = state.wrapping_add(AT).cast::<Way>();
        let filled = Way {
            rip: frame.rip,
            cs,
            eflags: frame.eflags,
            rsp: frame.gpr[4],
            ss,
            frame,
            host_rsp: 0,
            rax: 0,
            wide: wide.into(),
            left: NOWHERE,
        };
        // SAFETY: the last of the vCPU's `regs`, aligned to 8.
        unsafe { way.write(filled) };
        way
    }

    /// Makes a way in that is not finished yet end in [`leave`]: nothing of the frame runs. Later it
    /// does nothing.
    ///
    /// # Safety
    ///
    /// `way` came from [`Way::prepare`] for the entry this thread is in.
    pub(crate) unsafe fn turn_back(way: *mut Way) {
        // SAFETY: the caller's word.
        let rip = unsafe { &raw mut (*way).rip };
        // SAFETY: as above. It is volatile as the code it interrupts reads it.
        unsafe { rip.write_volatile(way_back()) };
    }
}

/// Goes to the frame's `rip` with its registers, and returns once a stub or a signal handler
/// went to [`leave`].
///
/// # Safety
///
/// [`Way::prepare`] was called with this `state`, and the code at the frame's `rip` keeps to
/// docs/interfaces/state.md with the registers in it.
#[unsafe(naked)]
pub(crate) unsafe extern "sysv64" fn enter(state: *mut u8) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rax",
        "stmxcsr [rsp]",
        "mov rbp, rdi",
        "mov [rbp + {host_rsp}], rsp",
        "mov rsi, [rbp + {frame}]",
        "ldmxcsr [rsi + {mxcsr}]",
        "vmovaps xmm0, [rsi + {v}]",
        "vmovaps xmm1, [rsi + {v} + 16]",
        "vmovaps xmm2, [rsi + {v} + 32]",
        "vmovaps xmm3, [rsi + {v} + 48]",
        "vmovaps xmm4, [rsi + {v} + 64]",
        "vmovaps xmm5, [rsi + {v} + 80]",
        "vmovaps xmm6, [rsi + {v} + 96]",
        "vmovaps xmm7, [rsi + {v} + 112]",
        "vmovaps xmm8, [rsi + {v} + 128]",
        "vmovaps xmm9, [rsi + {v} + 144]",
        "vmovaps xmm10, [rsi + {v} + 160]",
        "vmovaps xmm11, [rsi + {v} + 176]",
        "vmovaps xmm12, [rsi + {v} + 192]",
        "vmovaps xmm13, [rsi + {v} + 208]",
        "vmovaps xmm14, [rsi + {v} + 224]",
        "vmovaps xmm15, [rsi + {v} + 240]",
        "cmp qword ptr [rbp + {wide}], 0",
        "je 2f",
        ".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31",
        "vmovdqa64 xmm\\n, [rsi + {v} + \\n * 16]",
        ".endr",
        "2:",
        "mov rax, [rsi + {gpr}]",
        "mov rcx, [rsi + {gpr} + 8]",
        "mov rdx, [rsi + {gpr} + 16]",
        "mov rbx, [rsi + {gpr} + 24]",
        "mov rdi, [rsi + {gpr} + 56]",
        "mov r8, [rsi + {gpr} + 64]",
        "mov r9, [rsi + {gpr} + 72]",
        "mov r10, [rsi + {gpr} + 80]",
        "mov r11, [rsi + {gpr} + 88]",
        "mov r12, [rsi + {gpr} + 96]",
        "mov r13, [rsi + {gpr} + 104]",
        "mov r14, [rsi + {gpr} + 112]",
        "mov r15, [rsi + {gpr} + 120]",
        "mov rsi, [rsi + {gpr} + 48]",
        // The way holds what is left, as if an interrupt had pushed it.
        "lea rsp, [rbp + {way}]",
        "iretq",
        host_rsp = const AT + offset_of!(Way, host_rsp),
        frame = const AT + offset_of!(Way, frame),
        wide = const AT + offset_of!(Way, wide),
        way = const AT,
        v = const offset_of!(Frame, v),
        gpr = const offset_of!(Frame, gpr),
        mxcsr = const offset_of!(Frame, mxcsr),
    )
}

/// Where a stub that was called goes on: the address after the call is the frame's `rip`.
#[unsafe(naked)]
unsafe extern "sysv64" fn called() {
    naked_asm!(
        "mov [rbp + {rax}], rax",
        "mov rax, [rbp + {frame}]",
        "pop qword ptr [rax + {rip}]",
        "jmp {save}",
        rax = const AT + offset_of!(Way, rax),
        frame = const AT + offset_of!(Way, frame),
        rip = const offset_of!(Frame, rip),
        save = sym save,
    )
}

/// Where a stub that was jumped to goes on.
#[unsafe(naked)]
unsafe extern "sysv64" fn jumped() {
    naked_asm!(
        "mov [rbp + {rax}], rax",
        "mov rax, [rbp + {frame}]",
        "jmp {save}",
        rax = const AT + offset_of!(Way, rax),
        frame = const AT + offset_of!(Way, frame),
        save = sym save,
    )
}

/// Saves the registers in the frame, which `rax` points at. Nothing before `pushfq`, the stub
/// included, changes a flag.
#[unsafe(naked)]
unsafe extern "sysv64" fn save() {
    naked_asm!(
        "mov [rax + {gpr} + 32], rsp",
        "mov rsp, [rbp + {host_rsp}]",
        "pushfq",
        "pop qword ptr [rax + {eflags}]",
        "mov [rax + {gpr} + 8], rcx",
        "mov rcx, [rbp + {rax}]",
        "mov [rax + {gpr}], rcx",
        "mov [rax + {gpr} + 16], rdx",
        "mov [rax + {gpr} + 24], rbx",
        "mov [rax + {gpr} + 40], rbp",
        "mov [rax + {gpr} + 48], rsi",
        "mov [rax + {gpr} + 56], rdi",
        "mov [rax + {gpr} + 64], r8",
        "mov [rax + {gpr} + 72], r9",
        "mov [rax + {gpr} + 80], r10",
        "mov [rax + {gpr} + 88], r11",
        "mov [rax + {gpr} + 96], r12",
        "mov [rax + {gpr} + 104], r13",
        "mov [rax + {gpr} + 112], r14",
        "mov [rax + {gpr} + 120], r15",
        "stmxcsr [rax + {mxcsr}]",
        "vmovaps [rax + {v}], xmm0",
        "vmovaps [rax + {v} + 16], xmm1",
        "vmovaps [rax + {v} + 32], xmm2",
        "vmovaps [rax + {v} + 48], xmm3",
        "vmovaps [rax + {v} + 64], xmm4",
        "vmovaps [rax + {v} + 80], xmm5",
        "vmovaps [rax + {v} + 96], xmm6",
        "vmovaps [rax + {v} + 112], xmm7",
        "vmovaps [rax + {v} + 128], xmm8",
        "vmovaps [rax + {v} + 144], xmm9",
        "vmovaps [rax + {v} + 160], xmm10",
        "vmovaps [rax + {v} + 176], xmm11",
        "vmovaps [rax + {v} + 192], xmm12",
        "vmovaps [rax + {v} + 208], xmm13",
        "vmovaps [rax + {v} + 224], xmm14",
        "vmovaps [rax + {v} + 240], xmm15",
        "cmp qword ptr [rbp + {wide}], 0",
        "je 2f",
        ".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31",
        "vmovdqa64 [rax + {v} + \\n * 16], xmm\\n",
        ".endr",
        "2:",
        // Rust's instructions of vectors are of the form from before VEX: docs/interfaces/state.md, section 3.
        "vzeroupper",
        "jmp {leave}",
        host_rsp = const AT + offset_of!(Way, host_rsp),
        rax = const AT + offset_of!(Way, rax),
        wide = const AT + offset_of!(Way, wide),
        v = const offset_of!(Frame, v),
        gpr = const offset_of!(Frame, gpr),
        eflags = const offset_of!(Frame, eflags),
        mxcsr = const offset_of!(Frame, mxcsr),
        leave = sym leave,
    )
}

/// Returns from [`enter`]. It needs `rbp` alone.
#[unsafe(naked)]
unsafe extern "sysv64" fn leave() {
    naked_asm!(
        "mov rsp, [rbp + {host_rsp}]",
        "ldmxcsr [rsp]",
        "pop rax",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        // Rust counts on it, and a frame may have had it set.
        "cld",
        "ret",
        host_rsp = const AT + offset_of!(Way, host_rsp),
    )
}

/// Where a stub that is called jumps to.
pub(crate) fn way_from_call() -> u64 {
    called as *const () as u64
}

/// Where a stub that is jumped to jumps to.
pub(crate) fn way_from_jump() -> u64 {
    jumped as *const () as u64
}

/// The end of the way out, for signal handlers.
pub(crate) fn way_back() -> u64 {
    leave as *const () as u64
}

const _: () = assert!(STATE == 5, "the assembly says rbp");
const _: () = assert!(offset_of!(Way, left) == (REGS - 1) * 8);
