//! A small virtual machine for the monitor, without QEMU: memory, vCPUs, a serial port, interrupt
//! lines, and an end that is always reached. The monitor's tests run in it.
//!
//! It keeps `abi`'s side of the start and the calls. [`flat`] makes the monitor's file from the
//! linker's. [`Linux`] is a kernel with its first programs, put into memory as arm64's boot protocol
//! asks, with a device tree of this machine. With `ROOTSTOCK_QEMU` in the environment,
//! the same machine runs in QEMU.
#[cfg_attr(
    not(all(any(target_os = "linux", windows), target_arch = "x86_64")),
    allow(dead_code, reason = "only its tests run without the machine")
)]
mod calls;
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code, reason = "only its tests run without the machine")
)]
mod clock;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod exits;
mod image;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kvm;
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code, reason = "only its tests run without the machine")
)]
mod linux;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod machine;
#[cfg(all(windows, target_arch = "x86_64"))]
#[path = "windows.rs"]
mod machine;
#[cfg_attr(
    not(all(windows, target_arch = "x86_64")),
    allow(
        dead_code,
        reason = "only its tests run where another hypervisor does this"
    )
)]
mod mov;
mod places;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod qemu;
#[cfg_attr(
    not(all(any(target_os = "linux", windows), target_arch = "x86_64")),
    allow(dead_code, reason = "only its tests run without the machine")
)]
mod serial;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod sleep;
#[cfg(all(any(target_os = "linux", windows), target_arch = "x86_64"))]
mod start;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod stored;
mod tree;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

pub use calls::End;
pub use image::flat;
pub use linux::{Linux, Placed};
#[cfg(all(any(target_os = "linux", windows), target_arch = "x86_64"))]
pub use machine::{Control, Machine, Outcome};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use machine::{Saved, Wide};

/// The device tree that a kernel gets in this machine, without first programs or random bytes.
#[must_use]
pub fn device_tree(cpus: u32, ram: abi::Span, command_line: &str) -> Vec<u8> {
    tree::of_machine((cpus, abi::CPUS_BY_16), ram, command_line, None, &[])
}

/// What was attempted, and why it failed.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    fn new(text: impl Into<String>) -> Error {
        Error(text.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
