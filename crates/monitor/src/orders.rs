//! Whether a vCPU ever runs code that an ARM CPU could not run there any more, in every order of the vCPUs' steps, or
//! in as many as there is time for.
//!
//! The runtime, the code cache, [`codes`](crate::codes), and `spaces` are the real ones. Around them are a
//! guest with a few pages and programs, where a unit does nothing but say what comes next in its vCPU's list
//! ([`guest`]); the order, by [`turns`]; and what each CPU's TLB may hold, by [`tlb`], which knows nothing of all the
//! rest. What the vCPUs do is in [`histories`]: each that once was wrong, and random ones. One that goes wrong is made
//! smaller and printed.
//!
//! A named history also fails if none of its orders has what it is about ([`guest::Event`]): that a vCPU runs other code at
//! an address than before, that a `dsb` waits for one, that a change comes as one looks for its code. What a history lacks
//! by its nature it says itself, with the reason.
//!
//! After a change to spaces, drops, moments or the runtime's way to a unit, try each history in other orders than
//! the last time, and random ones for ten minutes:
//!
//! ```sh
//! ORDERS_FIRST=1 cargo test --release -p monitor orders::histories
//! ORDERS_SECONDS=600 ORDERS_FIRST=1 cargo test --release -p monitor random_histories -- --nocapture
//! ```
//!
//! `ORDERS_FIRST` is another number each time, so that short runs add up; what goes wrong says which it was. `ORDERS` is how many
//! random orders each named history gets, 3,000 without it. With
//! `ORDERS_SECONDS` each history gets so many as well. That finds more: most faults went wrong within the first few hundred orders,
//! but others only at the 1,820th or the 6,242nd of a history that was right until then. Whoever adds
//! a step that others may see, a load or a store of what vCPUs share, puts a `step()` before it, and has a history for it
//! that goes wrong without it.
//!
//! What it can't show:
//! - Stores that others see late or in another order: here each step is seen by all at once. The barriers are up to
//!   `cache`'s race model, `mmu`'s, and the race programs of `bare`, on real CPUs.
//! - The machine code of `way`, of stubs and of real units: [`guest`] does their steps in Rust.
//! - The shadow tables, which only `mmu`'s race model has, pages of 4 KiB, and blocks of more than 32 MiB.
//! - What takes more than three vCPUs, or more than two stops at just the right steps that no history sets by hand.
//!
//! [`pages`] is a model by itself, of the design in docs/interfaces/page-marks.md, section 12, also of what has no code yet. It does have
//! stores that others see late. Each of the design's steps can be left out there, to see what goes wrong without it:
//!
//! ```sh
//! ORDERS_SECONDS=600 ORDERS_FIRST=1 cargo test --release -p monitor random_histories_of_pages -- --nocapture
//! cargo test --release -p monitor each_step_of -- --ignored --nocapture
//! ```
mod guest;
mod histories;
mod pages;
mod tlb;
pub(crate) mod turns;

pub(crate) use turns::{step, wait};
