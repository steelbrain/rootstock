//! From a vCPU's first instruction to Rust, and from an exception to Rust and back.
use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::mem::offset_of;
use core::sync::atomic::Ordering::SeqCst;

use bare::{CASES, PROGRAMS};

use crate::cpu::{Frame, raised};
use crate::{cases, mmu, programs, psci};

/// A case has the times of eight parts on it, 2 KiB each, and moves them about.
const STACK: usize = 1 << STACK_BITS;
const STACK_BITS: u32 = 16;
/// The most vCPUs that a case has. No program has as many.
pub(crate) const CPUS: usize = 14;
const _: () = {
    let mut n = 0;
    while n < CASES.len() {
        assert!(CASES[n].cpus as usize <= CPUS, "its vCPUs have no stacks");
        n += 1;
    }
};

/// A stack for each vCPU. Aligned, so that a stack pointer tells whose it is.
#[repr(C, align(0x10000))]
struct Stacks(UnsafeCell<[[u8; STACK]; CPUS]>);
// SAFETY: each vCPU uses its own.
unsafe impl Sync for Stacks {}
static STACKS: Stacks = Stacks(UnsafeCell::new([[0; STACK]; CPUS]));

/// This vCPU's number, from 0. It is not in a system register, as the programs use those.
pub(crate) fn number() -> usize {
    let sp: usize;
    // SAFETY: only reads a register.
    unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack)) };
    (sp - 1 - STACKS.0.get() as usize) / STACK
}

global_asm!(
    // The first vCPU starts with the program's number in x0.
    ".section .text.start, \"ax\"",
    ".global _start",
    "_start:",
    "mov x1, xzr",
    "bl {set_up}",
    "bl {first}",
    // The others start here by PSCI, with their number in x0 and the MMU off.
    ".global other_start",
    "other_start:",
    "mrs x3, sctlr_el1",
    "mrs x4, daif",
    "mrs x5, currentel",
    "mrs x6, spsel",
    "mov x1, x0",
    "bl {set_up}",
    "sub sp, sp, #32",
    "stp x3, x4, [sp]",
    "stp x5, x6, [sp, #16]",
    "mov x1, sp",
    "bl {other}",
    ".text",
    // x1: the vCPU's number. Keeps x0.
    ".global set_up",
    "set_up:",
    "adrp x2, {stacks}",
    "add x2, x2, :lo12:{stacks}",
    "add x1, x1, #1",
    "add x2, x2, x1, lsl #{stack_bits}",
    "msr spsel, #1",
    "mov sp, x2",
    // The bits that Armv8.0 has as one, no MMU, no caches, no alignment check but the stack's.
    "ldr x2, =0x30d00998",
    "msr sctlr_el1, x2",
    "adrp x2, vectors",
    "msr vbar_el1, x2",
    // Floating-point instructions raise an exception, at both levels.
    "msr cpacr_el1, xzr",
    "msr mdscr_el1, xzr",
    "isb",
    "ret",
    stacks = sym STACKS,
    stack_bits = const STACK_BITS,
    set_up = sym set_up,
    first = sym first,
    other = sym mmu::other,
);

unsafe extern "C" {
    fn set_up();
    /// Where [`psci`](crate::psci) starts the others.
    pub(crate) fn other_start();
}

extern "C" fn first(asked: u64) -> ! {
    let program = asked as u32 as usize;
    programs::EFFORT.store((asked >> 32 & 0xffff).max(1), SeqCst);
    let case = program.wrapping_sub(PROGRAMS.len());
    match (PROGRAMS.get(program), CASES.get(case)) {
        (Some(of), _) => programs::run(program, of.name),
        (_, Some(of)) => cases::run(program, of.name),
        _ => say!("there is no program {program}"),
    }
    psci::off()
}

/// The registers of a vCPU that PSCI has started, before it changed them.
#[repr(C)]
pub(crate) struct Started {
    pub(crate) sctlr: u64,
    pub(crate) daif: u64,
    pub(crate) level: u64,
    pub(crate) spsel: u64,
}

global_asm!(
    // An exception at EL1: all registers onto the stack, to Rust, and back with what Rust made of
    // them.
    ".macro at_el1 offset",
    ".balign 128",
    "sub sp, sp, #{frame}",
    "stp x0, x1, [sp]",
    "mov x0, #\\offset",
    "b 1f",
    ".endm",
    // An exception at EL0: all registers to the frame `cpu::enter` was called with, and back to its
    // caller. The frame's address lies on top of the stack.
    ".macro at_el0 offset",
    ".balign 128",
    "stp x0, x1, [sp, #-16]!",
    "ldr x0, [sp, #16]",
    "mov x1, #\\offset",
    "b 2f",
    ".endm",
    ".macro save",
    "stp x2, x3, [x0, #16]",
    "stp x4, x5, [x0, #32]",
    "stp x6, x7, [x0, #48]",
    "stp x8, x9, [x0, #64]",
    "stp x10, x11, [x0, #80]",
    "stp x12, x13, [x0, #96]",
    "stp x14, x15, [x0, #112]",
    "stp x16, x17, [x0, #128]",
    "stp x18, x19, [x0, #144]",
    "stp x20, x21, [x0, #160]",
    "stp x22, x23, [x0, #176]",
    "stp x24, x25, [x0, #192]",
    "stp x26, x27, [x0, #208]",
    "stp x28, x29, [x0, #224]",
    "str x30, [x0, #240]",
    "str x1, [x0, #{vector}]",
    "mrs x2, sp_el0",
    "mrs x3, elr_el1",
    "stp x2, x3, [x0, #{sp}]",
    "mrs x2, spsr_el1",
    "mrs x3, esr_el1",
    "stp x2, x3, [x0, #{spsr}]",
    "mrs x2, far_el1",
    "str x2, [x0, #{far}]",
    // What the exception made of the state, as SPSR_EL1 would have it.
    "mrs x2, daif",
    "mrs x3, currentel",
    "orr x2, x2, x3",
    "mrs x3, spsel",
    "orr x2, x2, x3",
    "mrs x3, s3_0_c4_c2_3", // PAN
    "orr x2, x2, x3",
    "mrs x3, s3_3_c4_c2_5", // DIT
    "orr x2, x2, x3",
    "str x2, [x0, #{state}]",
    ".endm",
    ".macro load",
    "ldp x2, x3, [x0, #{sp}]",
    "msr sp_el0, x2",
    "msr elr_el1, x3",
    "ldr x2, [x0, #{spsr}]",
    "msr spsr_el1, x2",
    "ldp x2, x3, [x0, #16]",
    "ldp x4, x5, [x0, #32]",
    "ldp x6, x7, [x0, #48]",
    "ldp x8, x9, [x0, #64]",
    "ldp x10, x11, [x0, #80]",
    "ldp x12, x13, [x0, #96]",
    "ldp x14, x15, [x0, #112]",
    "ldp x16, x17, [x0, #128]",
    "ldp x18, x19, [x0, #144]",
    "ldp x20, x21, [x0, #160]",
    "ldp x22, x23, [x0, #176]",
    "ldp x24, x25, [x0, #192]",
    "ldp x26, x27, [x0, #208]",
    "ldp x28, x29, [x0, #224]",
    "ldr x30, [x0, #240]",
    ".endm",
    ".balign 4096",
    ".global vectors",
    "vectors:",
    ".irp offset, 0x000, 0x080, 0x100, 0x180, 0x200, 0x280, 0x300, 0x380",
    "at_el1 \\offset",
    ".endr",
    ".irp offset, 0x400, 0x480, 0x500, 0x580, 0x600, 0x680, 0x700, 0x780",
    "at_el0 \\offset",
    ".endr",
    ".balign 128",
    "1:",
    "mov x1, x0",
    "mov x0, sp",
    "save",
    "bl {raised}",
    "mov x0, sp",
    "load",
    "ldp x0, x1, [x0]",
    "add sp, sp, #{frame}",
    "eret",
    "2:",
    "save",
    "ldp x2, x3, [sp], #16",
    "stp x2, x3, [x0]",
    "ldp x19, x20, [sp, #16]",
    "ldp x21, x22, [sp, #32]",
    "ldp x23, x24, [sp, #48]",
    "ldp x25, x26, [sp, #64]",
    "ldp x27, x28, [sp, #80]",
    "ldp x29, x30, [sp, #96]",
    "add sp, sp, #112",
    "ret",
    // x0: the frame. Returns at the next exception.
    ".global enter_el0",
    "enter_el0:",
    "sub sp, sp, #112",
    "str x0, [sp]",
    "stp x19, x20, [sp, #16]",
    "stp x21, x22, [sp, #32]",
    "stp x23, x24, [sp, #48]",
    "stp x25, x26, [sp, #64]",
    "stp x27, x28, [sp, #80]",
    "stp x29, x30, [sp, #96]",
    "load",
    "ldp x0, x1, [x0]",
    "eret",
    frame = const size_of::<Frame>(),
    sp = const offset_of!(Frame, sp),
    spsr = const offset_of!(Frame, spsr),
    far = const offset_of!(Frame, far),
    vector = const offset_of!(Frame, vector),
    state = const offset_of!(Frame, state),
    raised = sym raised,
);

unsafe extern "C" {
    /// Runs the frame's code, at EL0 by its SPSR, until its next exception, whose state the frame then
    /// has.
    pub(crate) fn enter_el0(frame: *mut Frame);
}
