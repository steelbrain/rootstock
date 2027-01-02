//! The vCPU's local interrupt controller, in x2APIC mode: registers are MSRs, and no page of it is
//! mapped.
//!
//! Where the CPU doesn't do the controller itself for a virtual machine, as most AMD CPUs in PCs, KVM does, and each
//! access leaves the machine for some 0.8 us. So the end of an interrupt is told in memory where KVM looks for it there
//! ([its documentation](https://docs.kernel.org/virt/kvm/x86/msr.html), under `MSR_KVM_EOI_EN`), and the timer is set
//! no more often than it must be: [`deadline_by`](crate::rest::deadline_by).
//!
//! The timer is set by the time-stamp counter's value at which it is to come. KVM has that for any CPU. Windows has it only where the CPU
//! itself does, so not on AMD's. There the timer counts down at a rate of its own, from what [`count`] makes of that value.
use core::arch::asm;
use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicU32, AtomicU64};

use crate::counts::{self, Exit, Them, What};
use crate::hearing;
use crate::percpu::me;
use crate::x86::{self, MSR_APIC_BASE, MSR_TSC_DEADLINE, rdmsr, wrmsr};

/// Another vCPU wants something.
pub(crate) const REQUEST: u8 = 0xe1;
pub(crate) const TIMER: u8 = 0xe2;
/// Something waits for this vCPU in the ARM interrupt controller, or it is switched on.
pub(crate) const LOOK: u8 = 0xe3;
pub(crate) const SPURIOUS: u8 = 0xff;

const TASK_PRIORITY: u32 = 0x808;
/// The first of eight registers with a bit for each vector that waits to be taken.
#[cfg(feature = "selftest")]
const WAITING: u32 = 0x820;
const END: u32 = 0x80b;
const SPURIOUS_VECTOR: u32 = 0x80f;
const COMMAND: u32 = 0x830;
const TIMER_ENTRY: u32 = 0x832;
const DEADLINE_MODE: u64 = 2 << 17;
/// The count that the timer begins with once this is written, and how far it is.
const COUNT: u32 = 0x838;
const LEFT: u32 = 0x839;
const DIVIDE: u32 = 0x83e;
const BY_ONE: u64 = 0b1011;
#[cfg(feature = "selftest")]
const PERIODIC: u64 = 1 << 17;

/// How far the timer counts while the time-stamp counter goes on by 2^32, or 0 where the timer goes by that counter itself.
static RATE: AtomicU64 = AtomicU64::new(0);

/// Whether the timer can be set by the time-stamp counter.
pub(crate) fn has_deadline() -> bool {
    x86::cpuid(1, 0).ecx & 1 << 24 != 0
}

/// Decides by which timer the vCPUs go. For the first one, before any has its controller on.
pub(crate) fn choose(boot: &abi::Boot) {
    if !has_deadline() {
        RATE.store(rate(boot.apic_hz, boot.tsc_hz), Relaxed);
    }
}

const fn rate(apic_hz: u64, tsc_hz: u64) -> u64 {
    ((apic_hz as u128) << 32).div_ceil(tsc_hz as u128) as u64
}

/// What the timer has to count so that it comes when the time-stamp counter reaches `at`, or at most a count later. It has 32 bits: a time further
/// off than they reach is asked for as the furthest, so the timer comes too early, and whoever is told looks at the clock and asks again.
const fn count(now: u64, at: u64, rate: u64) -> u64 {
    let counts = ((at - now) as u128 * rate as u128) >> 32;
    if counts < u32::MAX as u128 {
        counts as u64 + 1
    } else {
        u32::MAX as u64
    }
}

/// Turns the controller on. Its number stays the vCPU's own, which the VMM gave it.
pub(crate) fn init() {
    // SAFETY: every x86-64 CPU has the register.
    let base = unsafe { rdmsr(MSR_APIC_BASE) };
    let mode = if RATE.load(Relaxed) == 0 {
        DEADLINE_MODE
    } else {
        0
    };
    for (register, value) in [
        (MSR_APIC_BASE, base | 1 << 11 | 1 << 10),
        (TASK_PRIORITY, 0),
        (SPURIOUS_VECTOR, 1 << 8 | u64::from(SPURIOUS)),
        (TIMER_ENTRY, mode | u64::from(TIMER)),
        (DIVIDE, BY_ONE),
    ] {
        // SAFETY: the VMM promises the controller and x2APIC mode, which the first write turns on. The CPU has the
        // deadline timer if that is asked for; the vectors are ours and set up.
        unsafe { wrmsr(register, value) };
    }
}

/// A word of each vCPU's in which KVM says, by bit 0, that taking the bit out ends the interrupt being handled.
#[repr(align(64))]
struct Ending(AtomicU32);

static ENDING: [Ending; abi::MAX_CPUS as usize] =
    [const { Ending(AtomicU32::new(0)) }; abi::MAX_CPUS as usize];

/// Has KVM look for the end of an interrupt in memory, if it does.
pub(crate) fn end_in_memory() {
    const IN_MEMORY: u32 = 1 << 6;
    const MSR_END: u32 = 0x4b56_4d04;
    const ON: u64 = 1;
    if x86::kvm_features() & IN_MEMORY != 0 {
        let at = crate::start::physical(&raw const ENDING[me().number as usize]);
        // SAFETY: the feature is there. The memory is a static of the image, aligned to 4 bytes as KVM wants it, and
        // nothing else ever is there.
        unsafe { wrmsr(MSR_END, at | ON) };
    }
}

/// The interrupt being handled is done.
pub(crate) fn end() {
    let word = ENDING[me().number as usize].0.as_ptr();
    let told: u8;
    // SAFETY: the word is this vCPU's. KVM changes it only while the vCPU doesn't run, so one instruction is one step
    // to it, as its documentation says.
    unsafe {
        asm!("btr dword ptr [{}], 0", "setc {}", in(reg) word, out(reg_byte) told, options(nostack));
    }
    if told != 0 {
        return;
    }
    // SAFETY: the register takes 0 at any time.
    counts::exit(Exit::End, || unsafe { wrmsr(END, 0) });
}

/// Interrupts vCPU `cpu` with `vector`. What was written before is seen by its handler.
pub(crate) fn send(cpu: u32, vector: u8) {
    order();
    let command = u64::from(cpu) << 32 | 1 << 14 | u64::from(vector);
    // SAFETY: a fixed interrupt on a vector of ours; a vCPU that isn't there gets none.
    counts::sends(
        kind(vector),
        |other| other == cpu,
        || counts::exit(Exit::Send, || unsafe { wrmsr(COMMAND, command) }),
    );
}

/// The same for each of `cpus`, a bit each by number, with one exit for up to 16 of them: x2APIC mode
/// gives a vCPU the logical address of its number's group of 16, in the high half, and a bit below. Newer Intel CPUs send
/// one to a single vCPU without an exit, but only by its number.
pub(crate) fn send_set(cpus: u64, vector: u8) {
    const LOGICAL: u64 = 1 << 11;
    if cpus.count_ones() < 2 {
        if cpus != 0 {
            send(cpus.trailing_zeros(), vector);
        }
        return;
    }
    order();
    let send = || {
        for group in 0..4 {
            let members = cpus >> (16 * group) & 0xffff;
            if members != 0 {
                let to = group << 16 | members;
                // SAFETY: as in `send`.
                counts::exit(Exit::Send, || unsafe {
                    wrmsr(COMMAND, to << 32 | LOGICAL | 1 << 14 | u64::from(vector))
                });
            }
        }
    };
    counts::sends(kind(vector), |other| cpus >> other & 1 != 0, send);
}

/// The same for every other vCPU.
pub(crate) fn send_others(vector: u8) {
    const ALL_BUT_SELF: u64 = 3 << 18;
    order();
    let command = ALL_BUT_SELF | 1 << 14 | u64::from(vector);
    // SAFETY: as in `send`.
    counts::sends(
        kind(vector),
        |_| true,
        || counts::exit(Exit::Send, || unsafe { wrmsr(COMMAND, command) }),
    );
}

const fn kind(vector: u8) -> fn(Them) -> What {
    if vector == LOOK {
        What::Call
    } else {
        What::Ask
    }
}

/// A write to an x2APIC register serializes nothing, and MFENCE alone lets it overtake what was written before, or be overtaken by a load
/// behind it: MFENCE is about loads and stores alone. LFENCE begins once all before it is done on this CPU, and nothing behind it begins before.
pub(crate) fn order() {
    // SAFETY: every x86-64 CPU has both, and they only order memory accesses.
    unsafe { asm!("mfence", "lfence", options(nostack, preserves_flags)) };
}

/// Has [`TIMER`] wait to be taken, as interrupts are off.
#[cfg(feature = "selftest")]
#[expect(
    clippy::disallowed_methods,
    reason = "for this vCPU's own timer, in a test"
)]
pub(crate) fn timer_waits() {
    deadline(x86::rdtsc());
    let (register, bit) = (WAITING + u32::from(TIMER) / 32, TIMER % 32);
    // SAFETY: only reads which interrupts wait.
    while unsafe { rdmsr(register) } >> bit & 1 == 0 {
        core::hint::spin_loop();
    }
}

/// Has [`TIMER`] come again and again, some milliseconds apart, or no more. A single one may come before the
/// vCPU sleeps that it is to wake.
#[cfg(feature = "selftest")]
pub(crate) fn ticks(on: bool) {
    let (mode, count) = if on {
        (PERIODIC, 5_000_000)
    } else if RATE.load(Relaxed) == 0 {
        (DEADLINE_MODE, 0)
    } else {
        (0, 0)
    };
    for (register, value) in [
        (COUNT, 0),
        (TIMER_ENTRY, mode | u64::from(TIMER)),
        (COUNT, count),
    ] {
        // SAFETY: the registers of the timer, whose vector is ours and set up.
        unsafe { wrmsr(register, value) };
    }
    order();
}

/// How much later the timer comes, in turns of the time-stamp counter. With `late` it is as on Windows, whose shortest count takes 100 us: whatever asks for a moment is
/// long past it by then.
const LATE: u64 = if cfg!(feature = "late") { 300_000 } else { 0 };

/// Asks for [`TIMER`] when the time-stamp counter reaches `at`; 0 takes the wish back. It leaves the machine.
pub(crate) fn deadline(at: u64) {
    me().timer.set(at);
    hearing::set();
    let at = if at == 0 { 0 } else { at.saturating_add(LATE) };
    let rate = RATE.load(Relaxed);
    if rate != 0 {
        return count_down(at, rate);
    }
    // SAFETY: the register takes any value.
    counts::exit(Exit::Timer, || unsafe { wrmsr(MSR_TSC_DEADLINE, at) });
}

#[cold]
fn count_down(at: u64, rate: u64) {
    let now = x86::rdtsc();
    let counts = if at <= now { 0 } else { count(now, at, rate) };
    // SAFETY: the register takes any value of 32 bits; 0 takes back what it was set to.
    counts::exit(Exit::Timer, || unsafe { wrmsr(COUNT, counts) });
    // Windows has the shortest count take 100 us.
    if at != 0 && counts == 0 {
        order();
        let command = u64::from(me().number) << 32 | 1 << 14 | u64::from(TIMER);
        // SAFETY: a fixed interrupt on a vector of ours, for this vCPU itself.
        counts::exit(Exit::Timer, || unsafe { wrmsr(COMMAND, command) });
    }
}

/// What the CPU itself has the timer set to, for the log: 0 once it has come.
pub(crate) fn set_to() -> u64 {
    if RATE.load(Relaxed) == 0 {
        // SAFETY: the CPU has the timer, so the register can be read.
        return unsafe { rdmsr(MSR_TSC_DEADLINE) };
    }
    // SAFETY: the register can always be read.
    let left = unsafe { rdmsr(LEFT) };
    if left == 0 { 0 } else { me().timer.get() }
}

#[cfg(test)]
mod tests {
    use super::{count, rate};

    /// The timer comes no earlier than it is to, and at most by a count later, at the rates of real machines.
    #[test]
    fn a_count_reaches_the_time_and_no_further_than_the_next() {
        for (apic_hz, tsc_hz) in [
            (200_000_000, 2_445_433_403),
            (200_000_000, 3_192_000_000),
            (1_000_000_000, 4_491_000_000),
            (1_000_000_000, 999_000_000),
        ] {
            let rate = rate(apic_hz, tsc_hz);
            for n in 0..2000 {
                let (now, wait) = (1 << 62 | n, n * n * n);
                let counts = u128::from(count(now, now + wait, rate));
                let (ends, due) = (
                    counts * u128::from(tsc_hz),
                    u128::from(wait) * u128::from(apic_hz),
                );
                assert!(ends >= due, "{wait} at {apic_hz} and {tsc_hz}: too early");
                // One for the part of a count, and one as 0 isn't a count.
                assert!(ends <= due + 2 * u128::from(tsc_hz), "{wait}: too late");
            }
        }
    }

    #[test]
    fn a_time_out_of_reach_is_asked_for_in_parts() {
        let rate = rate(1_000_000_000, 3_000_000_000);
        for at in [1 << 40, u64::MAX] {
            assert_eq!(count(0, at, rate), u32::MAX.into());
        }
    }
}
