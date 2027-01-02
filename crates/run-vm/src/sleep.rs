//! What a VMM does so that a guest's counter stands still while the host sleeps, and a host that has slept without having done so:
//! docs/suspend.md, section 2.6.
use crate::Error;
use crate::kvm::Fd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::time::Duration;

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
        around(vcpus, by)?;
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

/// The VMM's part, before and behind the sleep.
fn around(vcpus: &[Fd], by: u64) -> Result<(), Error> {
    let mut host = Host { ahead: 0 };
    let before = host.counter();
    let kept = vcpus
        .iter()
        .map(|vcpu| Ok((vcpu, vcpu.tsc_offset()?, vcpu.deadline()?)))
        .collect::<Result<Vec<_>, Error>>()?;

    host.ahead = by;
    for &(vcpu, offset, _) in &kept {
        host.set_offset(vcpu, offset)?;
    }
    std::thread::sleep(STANDS);

    // One difference for all vCPUs, so that they agree as before.
    let slept = host.counter().wrapping_sub(before);
    for (vcpu, offset, deadline) in kept {
        host.set_offset(vcpu, offset.wrapping_sub(slept))?;
        // KVM's own timer for it was set by another offset, and nothing says that it goes with that. An early one is no
        // matter: the monitor looks what is due.
        vcpu.set_deadline(deadline)?;
    }
    Ok(())
}
