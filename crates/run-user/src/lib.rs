//! Runs ARM code in an ordinary process (docs/interfaces, sections 2 and 6): translated on an x86-64
//! host, Linux or macOS, and in place on arm64 Linux (docs/arm64-host/README.md).
//!
//! On x86-64, `Code` is the memory units are placed in, with the stubs they call. A `Thread` enters them
//! and says why they left. On arm64 there are no units, and the module `arm64` has what is there
//! instead. On both, `Tester` runs the instruction tests, and `run` a whole program, which
//! `run-user PROGRAM [ARGS...]` starts.
//!
//! On any other host the crate is empty.

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
mod arm64;
#[cfg(target_arch = "x86_64")]
mod code;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
mod end;
#[cfg(target_arch = "x86_64")]
mod features;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
mod guest;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
mod limit;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
mod memory;
#[cfg(target_arch = "x86_64")]
mod misled;
#[cfg(target_arch = "x86_64")]
mod program;
#[cfg(all(test, target_arch = "x86_64"))]
mod small;
#[cfg(target_arch = "x86_64")]
mod store;
#[cfg(target_arch = "x86_64")]
mod tester;
#[cfg(target_arch = "x86_64")]
mod thread;
#[cfg(all(test, target_arch = "x86_64"))]
mod words;

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
pub use arm64::{Interrupter, RunError, Tester, run};
#[cfg(target_arch = "x86_64")]
pub use code::Code;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
pub use end::End;
#[cfg(target_arch = "x86_64")]
pub use features::features;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "linux")
))]
pub use memory::Error;
#[cfg(target_arch = "x86_64")]
pub use misled::Misled;
#[cfg(target_arch = "x86_64")]
pub use program::{HWCAP, RunError, run, run_then};
#[cfg(target_arch = "x86_64")]
pub use store::{StoreFile, identity};
#[cfg(target_arch = "x86_64")]
pub use tester::Tester;
#[cfg(target_arch = "x86_64")]
pub use thread::{Interrupter, Thread};
