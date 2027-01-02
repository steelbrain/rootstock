//! A unit as bytes, as the cache keeps it and the translation file has it, and several units as one
//! (docs/interfaces/translation-file.md, section 7).
//!
//! What is here decides what the file means. So it depends on `unit` alone, and whoever changes it has the file begin anew.
#![no_std]
extern crate alloc;

pub mod entered;
mod image;
mod join;
pub mod lows;
pub mod maps;
pub mod reader;
pub mod sha256;
pub mod side;
pub mod source;

pub use image::*;
pub use join::join;

include!(concat!(env!("OUT_DIR"), "/made_of.rs"));

/// The largest ARM page.
pub const PAGE: u64 = 16384;
/// Everything is placed at a multiple of this and takes a multiple of it: a cache line.
pub const GRAIN: u32 = 64;
