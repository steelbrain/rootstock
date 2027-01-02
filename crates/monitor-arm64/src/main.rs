//! The program that runs an arm64e system in a virtual machine on a plain arm64 host: guest code runs on the
//! CPU as it is, in copies of its pages where the words that this CPU can't do are replaced
//! (docs/arm64-host/README.md).
//!
//! Both of the guest's levels run at EL0, and the monitor alone at EL1.
//!
//! - `start`: from the first instruction to Rust, on the monitor's own page tables.
//! - `way`: into guest code and out of it; the registers of floating point; the CPU's system registers.
//! - `vcpu`: the loop of one vCPU: runs it, and answers what it stopped for.
//! - `memory`: the guest's memory as its instructions see it, for what is done by hand.
//! - `tables`: the page tables that guest code runs on, filled from the guest's own.
//! - `copies`: the pages of code, with their words replaced.
//! - `regions`: the stubs that some of these words branch to, and where they are among the system's addresses.
//! - `system`: what a kernel sees of its CPU, by `el1` and `gic`; the machine's interrupts and timer.
//! - `apart`: what the heap that both monitors share asks of each.
//! - `patience`: how a vCPU waits for a lock.
//! - `log`: lines on the serial port, and the end after a fault of our own.
//!
//! Built for any other target it is an empty program, so that the workspace's checks run anywhere.
#![cfg_attr(all(target_os = "none", target_arch = "aarch64"), no_std, no_main)]

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
extern crate alloc;

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod apart;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod copies;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod log;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod memory;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod patience;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod regions;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod start;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod system;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod tables;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod vcpu;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod way;

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[path = "../../monitor/src/frames.rs"]
mod frames;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[expect(dead_code, reason = "the other monitor has a use for the rest")]
#[path = "../../monitor/src/heap.rs"]
mod heap;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[expect(dead_code, reason = "the other monitor has a use for the rest")]
#[path = "../../monitor/src/lock.rs"]
mod lock;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[path = "../../monitor/src/sizes.rs"]
mod sizes;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[path = "../../monitor/src/slabs.rs"]
mod slabs;

#[cfg(not(all(target_os = "none", target_arch = "aarch64")))]
fn main() {
    eprintln!("the monitor runs without a system: build it for aarch64-unknown-none-softfloat");
    std::process::exit(2);
}

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    log::crash(format_args!("{info}"))
}
