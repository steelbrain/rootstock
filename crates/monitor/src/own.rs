//! A vCPU beside the ARM system's, which that is never told of. The monitor asks for none, but QEMU up to now and VMMs of that time make one for
//! it all the same ([`abi::ImageHeader::own_cpus`]). It looks for the log whether a [`minute`] is over: where all of the system's vCPUs go on
//! without any interrupt, as in a loop with interrupts off, nobody else does. And it does what the VMM and the other vCPUs ask of each.
//!
//! It has an [area](crate::percpu) and stacks as the others have, and nothing else that is by vCPU.
use crate::rest::Cpu;
use crate::start::boot;
use crate::{apart, apic, host, minute, patience, percpu, system};

/// How many vCPUs run, with this one.
pub(crate) fn all() -> u32 {
    boot().cpus + boot().own_cpus
}

/// Whether this vCPU is the one.
pub(crate) fn is_it() -> bool {
    percpu::me().number >= boot().cpus
}

/// All that this vCPU does. Interrupts are off, but for its sleep.
pub(crate) fn run() -> ! {
    loop {
        // What an interrupt may have come for. Another one from here on ends the sleep.
        percpu::me().way.take_noted();
        percpu::me().marks.set(0);
        // It never comes to `patience::rest`, which does that for the others.
        apart::pass();
        while let Some(park) = system::park() {
            host::park_own(park);
        }
        minute::look();
        if percpu::me().way.is_noted() {
            continue;
        }
        let next = minute::next();
        if patience::Own.timer() != next {
            apic::deadline(next);
        }
        patience::Own.halt();
    }
}
