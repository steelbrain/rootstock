//! What a VMM does so that a guest's counter stands still while the host sleeps, and a host that has slept without having done so:
//! docs/suspend.md, section 2.6.
use crate::Error;
use crate::kvm::Fd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// For how long no vCPU runs.
const STANDS: Duration = Duration::from_millis(300);

/// Which vCPUs stand still for it.
#[derive(Default)]
pub(crate) struct Stop {
    asked: AtomicBool,
    out: AtomicU32,
}

impl Stop {
    /// Every vCPU's thread comes by here before each KVM_RUN, and stays until it is over.
    pub(crate) fn wait(&self, is_over: impl Fn() -> bool) {
        if !self.asked.load(SeqCst) {
            return;
        }
        self.out.fetch_add(1, SeqCst);
        while self.asked.load(SeqCst) && !is_over() {
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Has the host sleep once no vCPU is in KVM_RUN, which `interrupt` ends for all. It is ahead by `by` then, which wraps around for one that has gone back.
    pub(crate) fn sleep(
        &self,
        vcpus: &[Fd],
        by: u64,
        kept: Option<&Kept>,
        interrupt: impl Fn(),
        is_over: impl Fn() -> bool,
    ) -> Result<(), Error> {
        self.asked.store(true, SeqCst);
        while self.out.load(SeqCst) != vcpus.len() as u32 {
            if is_over() {
                return Ok(());
            }
            interrupt();
            std::thread::sleep(Duration::from_millis(1));
        }
        around(vcpus, by, kept)?;
        self.asked.store(false, SeqCst);
        Ok(())
    }
}

/// The host's counter, which is `ahead` of what the CPU says since the sleep that never was.
struct Host {
    ahead: u64,
}

impl Host {
    fn counter(&self) -> u64 {
        // SAFETY: every CPU has the instruction.
        unsafe { core::arch::x86_64::_rdtsc() }.wrapping_add(self.ahead)
    }

    /// KVM adds it to the CPU's own counter.
    fn set_offset(&self, vcpu: &Fd, offset: u64) -> Result<(), Error> {
        vcpu.set_tsc_offset(offset.wrapping_add(self.ahead))
    }
}

/// Where the vCPUs' counters are, on a host whose CPUs' own stand apart: as KVM has them there, by the kernel's clock from when they were set. An offset says
/// nothing there: KVM makes it anew each time the vCPU's thread gets to a CPU, and that of one CPU is wrong by seconds on another.
pub(crate) struct Kept {
    khz: u64,
    from: u64,
    at: Instant,
}

impl Kept {
    /// Sets them, before the vCPUs run.
    pub(crate) fn begin(vcpus: &[Fd], khz: u64) -> Result<Kept, Error> {
        let from = khz * 1000;
        set_all(vcpus, khz, from)?;
        Ok(Kept {
            khz,
            from,
            at: Instant::now(),
        })
    }

    fn now(&self) -> u64 {
        let ticks = self.at.elapsed().as_nanos() * u128::from(self.khz) / 1_000_000;
        self.from + ticks as u64
    }
}

/// Has all go on from there, and agree. KVM takes a value for the one that it has already, and keeps that, if they are less than a second apart. So the
/// first vCPU is sent far away before. What the others are given is taken for the first one's, and the time since then is added.
fn set_all(vcpus: &[Fd], khz: u64, value: u64) -> Result<(), Error> {
    const FAR: u64 = 100;
    if let Some(first) = vcpus.first() {
        first.set_tsc(value + FAR * khz * 1000)?;
    }
    vcpus.iter().try_for_each(|vcpu| vcpu.set_tsc(value))
}

/// The VMM's part, before and behind the sleep.
fn around(vcpus: &[Fd], by: u64, kept: Option<&Kept>) -> Result<(), Error> {
    let mut host = Host { ahead: 0 };
    let counted = kept.map(|kept| (kept.khz, kept.now()));
    let before = host.counter();
    let offsets = vcpus
        .iter()
        .map(|vcpu| Ok((vcpu, vcpu.tsc_offset()?, vcpu.deadline()?)))
        .collect::<Result<Vec<_>, Error>>()?;

    host.ahead = by;
    for &(vcpu, offset, _) in &offsets {
        host.set_offset(vcpu, offset)?;
    }
    std::thread::sleep(STANDS);

    // One difference for all vCPUs, so that they agree as before.
    let slept = host.counter().wrapping_sub(before);
    if let Some((khz, value)) = counted {
        set_all(vcpus, khz, value)?;
    }
    for (vcpu, offset, deadline) in offsets {
        if counted.is_none() {
            host.set_offset(vcpu, offset.wrapping_sub(slept))?;
        }
        // KVM's own timer for it was set by another offset, and nothing says that it goes with that. An early one is no
        // matter: the monitor looks what is due.
        vcpu.set_deadline(deadline)?;
    }
    Ok(())
}
