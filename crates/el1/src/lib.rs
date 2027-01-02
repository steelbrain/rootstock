//! What an ARM CPU does between programs and a kernel: system registers, exceptions, interrupts,
//! timers, and the calls to the firmware (PSCI). Pure logic: it touches no hardware, and whoever calls
//! it brings the time and carries out what it says.
//!
//! The CPU has EL0 and EL1, both AArch64, and one security state. There is no EL2 and no EL3, but
//! for PSCI, which answers `hvc`. What it says about itself is in [`identity`].
//!
//! # Where the state is
//!
//! All of it is in [`state::Vcpu`], and each piece has one place:
//!
//! | What | Where |
//! |---|---|
//! | The exception level, and whether FP traps | `private.ctx`, kept here |
//! | PSTATE.PAN | `private.pan` |
//! | N, Z, C, V | `cpu.flags` |
//! | The stack pointer in use | `cpu.sp`; the other one in [`Place::SpEl0`] or [`Place::SpEl1`] |
//! | TPIDR_EL0, TPIDRRO_EL0, TPIDR_EL1, FPCR, FPSR | Their fields |
//! | The rest of PSTATE | [`Place::Pstate`], each bit where SPSR_EL1 has it |
//! | Every other register | Its [`Place`] in `private.regs` |
//! | That the interrupt controller may have something | [`LOOK`] in `private.pending` |
//!
//! # What the monitor does
//!
//! - **`MRS`, `MSR`**, also `MSR DAIFSet, #2` and its like: [`read`] and [`write()`]. An [`Effect`] says
//!   what is left to do. [`Refused`] is an undefined instruction, whose word goes to [`raise`]: it
//!   finds out which exception that is.
//! - **The start of a vCPU**, also by PSCI: [`reset`].
//! - **An exception**: [`raise`] with a [`Trap`], or [`eret`]. Both give the address to go on at, which
//!   is in `cpu.pc` too.
//! - **`hvc`**: [`psci::hvc`].
//! - **Maintenance, `wfi` and `wfe`**: [`allows`] first. If not, [`Trap::Undefined`] with the word.
//! - **After each of these**, and when an interrupt came: if [`due`], then `cpu.pc` is set to where the
//!   vCPU would go on, and [`interrupt()`] says whether it goes elsewhere.
//! - **For a debugger**: [`pstate`], [`stack_pointers`] and [`Place::get`].
//! - **For a machine that was saved** and goes on: [`reset`], then each register that was read by its [`Place`] is written, then
//!   [`set_state`], [`timer::set_lines`] and [`psci::Power::set`]. SPSR_EL1 and ELR_EL1 are written before `set_state`, as a program can't.
//! - **When the deadline** of [`timer::update`] or [`Effect::Deadline`] is over: `timer::update` again.
//!
//! An `MSR`, for example:
//!
//! ```ignore
//! let next = vcpu.cpu.pc + 4;
//! let on = match el1::write(vcpu, &machine, register, value)? {
//!     Effect::Nothing => Next::Resume,
//!     Effect::Reenter => Next::Goto(next),
//!     Effect::Paging => { /* new page tables, by el1::paging */ Next::Goto(next) }
//!     Effect::Deadline(at) => { /* set the timer */ Next::Resume }
//!     Effect::Kicks(others) => { /* interrupt them */ Next::Resume }
//! };
//! if el1::due(vcpu) {
//!     vcpu.cpu.pc = next;
//!     if let Some(pc) = el1::interrupt(vcpu, machine.gic, machine.number) {
//!         return Next::Goto(pc);
//!     }
//! }
//! on
//! ```
//!
//! # Not done
//!
//! - Breakpoints and watchpoints of EL1's own, and those that go by a context or are linked to one: their registers keep what is written, and
//!   [`unmet`] tells of what would turn them on.
//! - A step of EL1's own that is on or off by a change of PSTATE.D alone, without an exception, an `ERET` or a write to MDSCR_EL1 behind it.
//! - The checks that only translated code could make: of a stack pointer that is not aligned
//!   (SCTLR_EL1.SA, SA0) and of every access's alignment (SCTLR_EL1.A).
//! - After an illegal `eret`, the exception for it comes before one for the fetch at the new address.
#![no_std]
#![forbid(unsafe_code)]

mod access;
mod exception;
pub mod identity;
mod interrupt;
mod place;
mod points;
pub mod psci;
mod registers;
mod shown;
#[cfg(test)]
mod tests;
pub mod timer;

pub use access::{Access, Attributes, Fault, Leaf, Level, Reason, Registers};
pub use exception::{
    Trap, allows, at, eret, has_stepped, pstate, raise, reset, returns, set_par, set_state, to_step,
};
pub use identity::{Absent, Identity};
pub use interrupt::{LOOK, due, interrupt, is_quick, is_quick_tlbi, masks_all, quick, wakes};
pub use place::{Place, stack_pointers};
pub use points::{Watchpoint, breakpoints, watched, watchpoints};
pub use registers::{Effect, INTEL_FLAGS, Plain, Refused, Why, paging, plain, read, unmet, write};

pub use shown::{Lacks, SHOWN, Shown};
pub use state::wide;

use gic::Gic;

/// What is around a vCPU.
#[derive(Clone, Copy)]
pub struct Machine<'a> {
    pub identity: &'a Identity,
    pub gic: &'a Gic<'a>,
    /// The vCPU's number.
    pub number: usize,
    /// The counter, which is the virtual and the physical one: without an EL2 there is no offset
    /// between them.
    pub now: u64,
}
