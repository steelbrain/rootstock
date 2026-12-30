//! The guest CPU as translated code sees it (docs/interfaces.md, section 3): its place in memory, the
//! host register each ARM register has while code runs, and the forms NZCV takes on the way.
#![no_std]

extern crate alloc;

mod flags;
mod plan;
mod vcpu;
pub mod wide;

pub use flags::{ARITHMETIC, Flags, INTEL, Nzcv, holds, of_operands, of_values, to_arm, to_eflags};
pub use plan::{Features, Plan, host};
pub use vcpu::{BIAS, Cpu, HOST_REGS, Private, Ready, Shown, Vcpu, Work};
