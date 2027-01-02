//! What takes the place of an instruction that the host's arm64 CPU can't do, or does otherwise than
//! the guest's (docs/arm64-host/README.md). The host has ARMv8.0 with CRC32 and is asked for nothing more.
//!
//! [`vet`] gives each word its [`Fate`]. A [`Stub`] is a few words that do one instruction; whoever
//! owns memory near the guest's page places it there ([`Stub::word`]) and puts a [`branch`] to it in
//! the instruction's place. When the CPU stops inside a stub, [`Stub::leave`] says how to come to
//! the state before the instruction, or the one behind it: the guest never sees one in between.
//! [`loop_around`] puts a whole small loop into one stub.
//!
//! In a process a system call has a stub too ([`call`]), as the exception that it raises is dear there.
//!
//! A load that finds a page of code whose copy runs gets a stub that reads the page itself ([`load_through`]).
//!
//! What is too long or too rare for a stub traps, and [`operate`] does it in Rust.
//!
//! Pointer authentication never refuses: signing and checking leave the pointer as it is.
//!
//! No guest memory is touched here and nothing is allocated. The crate runs on any host.
#![no_std]
#![forbid(unsafe_code)]

mod asm;
mod bodies;
mod calls;
mod done;
mod fate;
mod kernel;
mod loops;
mod stub;
#[cfg(test)]
mod tests;
mod through;

pub use asm::branch;
pub use calls::call;
pub use done::operate;
pub use fate::{Fate, Guest, PAGE_WORDS, Tags, Thread, can_stay, is_check, silent, vet, vet_page};
pub use kernel::{Kernel, Register};
pub use loops::{LOOP_WORDS, Loop, is_as_program, loop_around};
pub use stub::{Place, Restore, Stub, Way, save};
pub use through::{EDGE, OTHER, load_through};
