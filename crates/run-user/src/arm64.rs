//! The arm64 host: guest code runs on the CPU as it is, and the words the CPU lacks are replaced when
//! it first meets them (docs/arm64-host/guest.md, section 5).
//!
//! [`cpu`] is the way into guest code and out of it, by signals, and [`vm`] another one, by a virtual
//! machine. [`patches`] replaces words and keeps the stubs; [`by_other_means`] does in Rust what is left. [`program`]
//! runs a program and [`tester`] an instruction case.

mod by_other_means;
mod cpu;
mod patches;
mod program;
mod tester;
mod vm;

pub use cpu::Interrupter;
pub use program::{RunError, run};
pub use tester::Tester;
