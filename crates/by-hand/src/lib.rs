//! What a unit leaves to Rust (docs/interfaces, sections 5 and 6), and the translator as the runtime asks for it.
//!
//! - `soft`: instructions done in Rust, where host code would be long or its answer another one.
//! - `memory`: loads and stores done in Rust, where the unit must not do them.
//! - `translator`: both, and `xlate`, as `runtime` asks for them.
//!
//! Nothing here has a say in what a unit is: `xlate` does not know this crate.
#![no_std]
#![forbid(unsafe_code)]

mod memory;
mod soft;
mod translator;

pub use memory::{Plain, access};
pub use soft::{TAGS, operate};
pub use translator::{Translator, reach};
pub use xlate::MadeBy;
