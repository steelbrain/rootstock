//! The monitor: the one program of the virtual machine an ARM system runs in. It runs in ring 0, holds the x86 page
//! tables, and answers what translated ARM code cannot do for itself.
//!
//! - `start`: from the VMM's first instruction to every vCPU on the monitor's own page tables.
//! - `layout`: where things are in the one top-level slot of addresses the monitor keeps to itself.
//! - `frames`, `slabs`, `sizes`, `heap`: the monitor's memory. `joined`: its large pieces whose frames don't lie together, and `apart`: where they are on this machine. `shares`: who may take how much of it. `paging`: its own
//!   x86 page tables. `copies`: `memcpy` and its kin.
//! - `vcpus`: the ARM registers and return stacks, as each ring reaches them.
//! - `code`: the memory for translated code, and its stubs. `way`: into translated code and out of it. `codes`: which of
//!   it a vCPU may run.
//! - `host`: what the runtime asks of the machine around translated code. `system`: the part of it that an ARM kernel
//!   sees of its CPU, by the crate `el1`: system registers, interrupts, timers.
//! - `guest`: the ARM system's memory, as the monitor reaches it. `tables`: each vCPU's shadow page tables, by which
//!   ARM code does.
//! - `store`: the translation file, as the VMM reads and writes it. `suspend`: a machine that stops here and goes on in another monitor.
//! - `percpu`: a vCPU's stacks, descriptor tables and data. `traps`: every exception and interrupt.
//! - `meltdown`: whether the CPU has the fault that lets a program read its kernel. It is tested on any other machine too.
//! - `alone`: keeps other vCPUs out of ARM code for a moment. `patience`: how a vCPU waits for another, which the host may not be running. `rest`: how it waits for work.
//!   `kicks`: how one that waits for a lock is told that it has it.
//!   `waits`: how the CPU does that without running.
//! - `x86`: the instructions Rust has no word for. `apic`: interrupts between vCPUs, and the timer.
//! - `idle`: what is done while a vCPU has no work. `hot`: samples of where vCPUs are. `calls`: who calls whom, by these samples.
//!   `follow`: asks the pages with the most samples which ways their code takes. `walk`: goes along these. `path`: makes one path of that.
//!   `better`: has a second version of the code made along it, and puts it in place.
//! - `own`: a vCPU that does nothing else, if the VMM has one for it. `budget`: how much of the time it may.
//! - `log`: text for the VMM, and the end after a fault of our own. `counts`: where the time goes. `hearing`:
//!   for how long a vCPU let no interrupt in. `late`: what a halted vCPU saw late. `quiet`: what stands when no vCPU has had work for seconds. `exits`: what leaving the
//!   virtual machine costs.
//!
//! Built for any other target than the bare machine it is an empty program, so that the workspace's checks run anywhere;
//! `frames`, `slabs`, `sizes`, `joined`, `copies`, `spaces`, `calls`, `said`, `walk` and `path` are tested there.
//! So are `alone` and `budget`.
#![cfg_attr(target_os = "none", no_std, no_main)]

#[cfg(any(target_os = "none", test))]
extern crate alloc;

#[cfg(any(target_os = "none", all(test, target_arch = "x86_64")))]
mod alone;
#[cfg(any(target_os = "none", test))]
mod budget;
#[cfg(any(target_os = "none", test))]
#[cfg_attr(test, expect(dead_code, reason = "its users are not in the tests"))]
mod calls;
#[cfg(any(target_os = "none", test))]
mod codes;
#[cfg(any(target_os = "none", all(test, target_arch = "x86_64")))]
mod copies;
#[cfg(any(all(target_os = "none", feature = "counts"), test))]
mod deaf;
#[cfg(any(target_os = "none", test))]
mod frames;
#[cfg(any(target_os = "none", test))]
#[cfg_attr(test, expect(dead_code, reason = "its users are not in the tests"))]
mod kicks;
#[cfg(any(target_os = "none", test))]
#[cfg_attr(test, expect(dead_code, reason = "its users are not in the tests"))]
mod lock;
#[cfg(any(target_os = "none", test))]
mod meltdown;
#[cfg(any(target_os = "none", test))]
mod rest;
#[cfg(any(all(target_os = "none", feature = "checks"), test))]
mod said;
#[cfg(any(target_os = "none", test))]
mod shares;
#[cfg(any(target_os = "none", test))]
mod sizes;
#[cfg(any(target_os = "none", test))]
mod slabs;
#[cfg(any(target_os = "none", test))]
mod spaces;
#[cfg(any(all(target_os = "none", feature = "counts"), test))]
#[cfg_attr(test, expect(dead_code, reason = "its users are not in the tests"))]
mod timeline;

#[cfg(any(target_os = "none", test))]
mod path;
#[cfg(any(target_os = "none", test))]
mod walk;

#[cfg(target_os = "none")]
mod aes;
#[cfg(target_os = "none")]
mod apart;
#[cfg(target_os = "none")]
mod apic;
#[cfg(target_os = "none")]
mod better;
#[cfg(all(target_os = "none", feature = "checks"))]
mod checks;
#[cfg(target_os = "none")]
mod code;
#[cfg(target_os = "none")]
mod counts;
#[cfg(all(target_os = "none", feature = "counts"))]
mod exits;
#[cfg(target_os = "none")]
mod follow;
#[cfg(target_os = "none")]
mod guest;
#[cfg(target_os = "none")]
mod heap;
#[cfg(target_os = "none")]
mod hearing;
#[cfg(target_os = "none")]
mod host;
#[cfg(target_os = "none")]
mod hot;
#[cfg(target_os = "none")]
mod idle;
#[cfg(any(target_os = "none", test))]
mod joined;
#[cfg(all(target_os = "none", feature = "counts"))]
mod late;
#[cfg(target_os = "none")]
mod layout;
#[cfg(target_os = "none")]
mod log;
#[cfg(any(target_os = "none", test))]
mod minute;
#[cfg(target_os = "none")]
mod noted;
#[cfg(test)]
#[cfg(not(target_os = "none"))]
mod orders;
#[cfg(target_os = "none")]
mod own;
#[cfg(target_os = "none")]
mod paging;
#[cfg(any(all(target_os = "none", feature = "checks"), test))]
#[cfg_attr(test, expect(dead_code, reason = "`checks` is not in the tests"))]
mod parts;
#[cfg(target_os = "none")]
mod patience;
/// For the locks of what is tested anywhere: there a test says who goes on.
#[cfg(all(test, not(target_os = "none")))]
mod patience {
    pub(crate) fn name() -> u32 {
        regret::locks::ANYBODY
    }
    pub(crate) fn pause_for_holder(_: u32) {
        crate::orders::wait();
    }
    pub(crate) fn waited(_: &regret::locks::Waited) {}
}
#[cfg(target_os = "none")]
mod percpu;
#[cfg(all(target_os = "none", feature = "selftest", feature = "checks"))]
mod plant;
#[cfg(all(target_os = "none", feature = "counts"))]
mod quiet;
#[cfg(all(target_os = "none", feature = "counts"))]
mod samples;
#[cfg(all(target_os = "none", feature = "selftest"))]
mod selftest;
#[cfg(any(target_os = "none", test))]
#[cfg_attr(test, expect(dead_code, reason = "its users are not in the tests"))]
mod stands;
#[cfg(target_os = "none")]
mod start;
#[cfg(target_os = "none")]
mod store;
#[cfg(target_os = "none")]
mod suspend;
#[cfg(target_os = "none")]
mod system;
#[cfg(target_os = "none")]
mod tables;
#[cfg(target_os = "none")]
mod traps;
#[cfg(any(target_os = "none", test))]
mod tried;
#[cfg(target_os = "none")]
mod vcpus;
#[cfg(target_os = "none")]
mod waits;
#[cfg(target_os = "none")]
mod way;
#[cfg(target_os = "none")]
mod x86;

#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("the monitor runs in a virtual machine: build it for x86_64-unknown-none");
    std::process::exit(2);
}

// Rust's own vector instructions would be of the form from before VEX: docs/interfaces.md, section 3.
#[cfg(target_os = "none")]
const _: () = assert!(!cfg!(target_feature = "sse"));

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    log::crash(format_args!(
        "{info}, {}; frames left, pages joined and pages waiting: {:?}",
        percpu::Callers(percpu::callers()),
        apart::told()
    ))
}
