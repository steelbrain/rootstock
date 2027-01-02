//! A machine that is suspended, and one that goes on from another's state (docs/suspend.md, section 2.5). The crate [`suspend`](::suspend) knows the form.
//!
//! **Out.** Each vCPU that parks writes its own part, and the last one the rest, when nothing changes any more. So nobody waits for
//! anybody, and once all have called the VMM the state is whole. It is written for every park, also one for a debugger: that is some
//! hundred words for each vCPU, and nobody has to say beforehand what the park is for.
//!
//! **In.** The first vCPU does all of it, before another one has anything to do.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::*};

use ::suspend::{Image, Parked, Promises, Refusal, Saved, Stopped, switches, words};
use el1::Identity;
use state::Vcpu;

use crate::frames::FRAME;
use crate::lock::Once;
use crate::vcpus::El;
use crate::{aes, heap, host, log, start, system, vcpus, x86};

struct Out {
    image: Image<'static>,
    promises: Promises,
}

static OUT: Once<Out> = Once::new();
static STOPPED: Stopped = Stopped::new();

fn promises(identity: &Identity) -> Promises {
    Promises::new(start::boot(), system::spis(), identity)
}

/// Makes room for the state, and tells the VMM where that is. The first vCPU calls it once, before it is [`Ready`](abi::Call::Ready).
pub(crate) fn make() {
    let cpus = start::boot().cpus as usize;
    let len = words(cpus, system::spis());
    let frames = (len as u64 * 8).div_ceil(FRAME).next_power_of_two();
    let Some(at) = heap::zeroed(frames.ilog2() as usize) else {
        log::crash(format_args!("no memory for the machine's state"))
    };
    // SAFETY: the frames are new and stay for good, zeros are numbers, and all use is by atomics.
    let memory = unsafe { core::slice::from_raw_parts(heap::reach(at).cast::<AtomicU64>(), len) };
    let Some(image) = Image::new(memory, cpus, system::spis()) else {
        log::crash(format_args!("no {len} words for the machine's state"))
    };
    OUT.set(Out {
        image,
        promises: promises(system::identity()),
    });
    let shared = log::shared();
    shared.state_len.store(len as u64 * 8, Relaxed);
    shared.state_at.store(at, Release);
}

/// vCPU `number` has stopped for the park with this number, and changes nothing until it has called the VMM.
pub(crate) fn stopped(number: u32, park: u32, how: Parked<'_>) {
    let Some(out) = OUT.try_get() else {
        return;
    };
    out.image.vcpu(number as usize, how);
    if STOPPED.is_last(number as usize, park, start::boot().cpus) {
        last(out);
    }
}

/// All others have stopped, or did, for a park that the VMM has given up: then they are on their way again, and it takes nothing of this.
fn last(out: &Out) {
    // What a command of the engine's has left is done to memory, which the VMM saves behind this.
    aes::finish();
    let Some(engine) = aes::state() else {
        // Somebody has given it work since.
        return out.image.spoil();
    };
    let vcpus = switches(system::power(), host::is_kicked);
    out.image.machine(
        &out.promises,
        system::counter(x86::rdtsc()),
        &engine,
        system::gic(),
        vcpus,
    );
}

/// The state that the machine is to go on from, if there is one.
pub(crate) fn state() -> Option<Saved<'static>> {
    let span = start::boot().state;
    if span.len == 0 {
        return None;
    }
    let from = heap::reach(span.at).cast::<AtomicU64>();
    // SAFETY: the start has mapped the whole pages, and has them for the monitor alone. All bytes are numbers.
    let shown = unsafe { core::slice::from_raw_parts(from, span.len as usize / 8) };
    // A copy, so that what is checked is what is used.
    let copy = shown.iter().map(|word| word.load(Relaxed));
    let words: &'static [u64] = Vec::leak(copy.collect());
    match Saved::check(words, &promises(&system::own_identity())) {
        Ok(saved) => Some(saved),
        Err(refusal) => refuse(refusal),
    }
}

/// Makes this machine, whose vCPUs all wait for [`host::make`] to let them go on, the one that was saved. Where the VMM only asks whether that
/// works, it hears so, and nothing goes on.
pub(crate) fn resume(saved: &Saved<'_>) {
    if let Err(refusal) = give(saved) {
        refuse(refusal);
    }
    if start::boot().looks_only != 0 {
        x86::call_vmm(abi::Call::Fits);
        x86::halt()
    }
    log::log!(
        "monitor: the machine goes on from a state, at {:#x} of its counter",
        saved.counter()
    );
}

fn give(saved: &Saved<'_>) -> Result<(), Refusal> {
    let mut owns = Vec::new();
    for (number, power) in system::power().iter().enumerate() {
        // SAFETY: that vCPU waits until all may go on, or it is this one, which has no other reference either.
        let vcpu: &mut Vcpu = unsafe { &mut *vcpus::vcpu(number as u32, El::El1) };
        let machine = system::machine_of(number, vcpu);
        saved.vcpu(vcpu, &machine)?;
        host::set_kicked(number, saved.is_kicked(number)?);
        power.set(saved.power(number)?);
        owns.push(gic::Own::default());
    }
    saved.gic(system::gic(), &mut owns)?;
    if !aes::set_state(&saved.engine()?) {
        return Err(Refusal::Engine);
    }
    Ok(())
}

fn refuse(refusal: Refusal) -> ! {
    log::log!("monitor: the machine can't go on from its state: {refusal}");
    x86::call_vmm(abi::Call::NoState);
    x86::halt()
}
