//! Waiting for another vCPU.
//!
//! It takes about a microsecond while both run. But the host may have put the other one off its CPU, and then a waiter
//! that spins keeps a CPU from the very vCPU it waits for, for as long as the host lets a thread run: milliseconds. KVM
//! marks the vCPUs that could run but have no CPU, in memory each of them names ("steal time": its documentation, under
//! `virt/kvm/x86`). So a waiter [naps](nap) when whom it waits for has no CPU, and so does one that has just done what it
//! was asked for, when the waiter has none: it would keep its own as long as the host lets it. A nap takes the vCPU off
//! its CPU for certain. KVM's hypercall that asks the host to run another one often does nothing.
//!
//! While each vCPU has a CPU, all this is a look at the marks at every 16th turn of a wait. Where KVM does not mark,
//! waiters spin.
use core::cell::UnsafeCell;
use core::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64,
    Ordering::{Relaxed, SeqCst},
};

use crate::counts::{self, What};
use crate::percpu::{me, taken, taken_all};
use crate::rest::{self, Cpu, Word};
use crate::start::{boot, physical};
use crate::waits;
use crate::x86::{self, rdtsc, wrmsr};
use crate::{apart, apic, hearing, hot, idle, minute, own, stands};

pub(crate) use stands::waited;

/// Of a waiting loop, how many turns pass between two looks at who does not run.
const TURNS: u32 = 16;

/// What KVM keeps about a vCPU, at the place and in the form it documents.
#[repr(C, align(64))]
struct StealTime {
    /// The ns for which the vCPU could have run but had no CPU.
    stolen: AtomicU64,
    /// Two more each time that the vCPU's thread has come back to a CPU and into the guest.
    version: AtomicU32,
    _flags: UnsafeCell<u32>,
    /// Not 0 while the host has taken its CPU from a vCPU that could go on. One that has halted isn't marked: whether it sleeps
    /// is for `asleep` to say.
    preempted: AtomicU8,
    _rest: UnsafeCell<[u8; 47]>,
}

/// For how many ns the host had no CPU for this vCPU so far.
pub(crate) fn stolen() -> u64 {
    own().kvm.stolen.load(Relaxed)
}

/// How often this vCPU's thread has left its CPU so far, and come back. If it did in a stretch in which the host had a CPU for it, it waited for
/// something in the host: for memory of the machine's that has to be read from the disk, say.
pub(crate) fn left() -> u32 {
    own().kvm.version.load(Relaxed) / 2
}

/// As [`stolen`], for any vCPU.
pub(crate) fn stolen_from(cpu: u32) -> u64 {
    ALL[cpu as usize].kvm.stolen.load(Relaxed)
}

// SAFETY: what is no atomic is KVM's alone, and nobody here reads it.
unsafe impl Sync for StealTime {}
// SAFETY: as above, but for `empties`, which its own vCPU alone writes, and KVM reads for it.
unsafe impl Sync for Seen {}

#[repr(C)]
pub(crate) struct Seen {
    kvm: StealTime,
    /// It waits for work, and needs no CPU for that.
    asleep: AtomicBool,
    /// It waits for others to do something.
    waiting: AtomicBool,
    word: Word,
    /// For [`is_out`]: since when it waits, and until when it asks early.
    since: AtomicU64,
    early: AtomicU64,
    /// Which bit of the call is this vCPU's, or 0 while it has none.
    bit: AtomicU64,
    empties: UnsafeCell<x86::Empties>,
}

impl Seen {
    fn is_put_off(&self) -> bool {
        self.kvm.preempted.load(Relaxed) != 0 && !self.asleep.load(Relaxed)
    }

    #[cfg(feature = "counts")]
    pub(crate) fn them(&self) -> counts::Them {
        if self.asleep.load(Relaxed) {
            counts::Them::Asleep
        } else if self.kvm.preempted.load(Relaxed) != 0 {
            counts::Them::PutOff
        } else {
            counts::Them::Runs
        }
    }
}

static ALL: [Seen; abi::MAX_CPUS as usize] = [const {
    Seen {
        kvm: StealTime {
            stolen: AtomicU64::new(0),
            version: AtomicU32::new(0),
            _flags: UnsafeCell::new(0),
            preempted: AtomicU8::new(0),
            _rest: UnsafeCell::new([0; 47]),
        },
        asleep: AtomicBool::new(false),
        waiting: AtomicBool::new(false),
        word: Word::new(),
        since: AtomicU64::new(0),
        early: AtomicU64::new(0),
        bit: AtomicU64::new(0),
        empties: UnsafeCell::new(x86::Empties([0; 3])),
    }
}; abi::MAX_CPUS as usize];

/// Whether a vCPU waits for work.
pub(crate) fn is_asleep(cpu: usize) -> bool {
    ALL[cpu].asleep.load(Relaxed)
}

/// Whether a vCPU has something to do but no CPU, as far as KVM tells.
pub(crate) fn is_put_off(cpu: u32) -> bool {
    ALL[cpu as usize].is_put_off()
}

/// Has KVM mark this vCPU whenever it could run but has no CPU, and let it sleep at once when it halts: [`rest()`] has waited by then.
pub(crate) fn init() {
    const STEAL_TIME: u32 = 1 << 5;
    const YIELD: u32 = 1 << 13;
    const MSR_STEAL_TIME: u32 = 0x4b56_4d03;
    const ON: u64 = 1;
    if x86::as_hyperv() {
        let how = if x86::calls_as_intel() { INTEL } else { AMD };
        THROWS_OUT.store(how, Relaxed);
        // SAFETY: it has one, as the VMM says.
        let number = unsafe { x86::number_for_kvm() };
        let bit = u32::try_from(number)
            .ok()
            .and_then(|number| 1u64.checked_shl(number));
        own().bit.store(bit.unwrap_or(0), Relaxed);
    }
    if x86::kvm_features() & STEAL_TIME == 0 {
        return;
    }
    IS_TOLD.store(true, Relaxed);
    let at = physical(&raw const own().kvm);
    // SAFETY: the feature is there. The memory is a static of the image, laid out as KVM wants it, and nothing else ever
    // is there, as the monitor stays for as long as the vCPU does.
    unsafe { wrmsr(MSR_STEAL_TIME, at | ON) };
    if x86::kvm_features() & YIELD != 0 {
        let how = if x86::calls_as_intel() { INTEL } else { AMD };
        YIELDS.store(how, Relaxed);
    }
    const POLL_CONTROL: u32 = 1 << 12;
    const MSR_POLL_CONTROL: u32 = 0x4b56_4d05;
    // Only another vCPU writes to the word: one alone has nothing from it, and KVM's own watching is as good.
    if boot().cpus > 1 && x86::kvm_features() & POLL_CONTROL != 0 {
        // SAFETY: the feature is there, and 0 only has KVM let a vCPU sleep at once.
        unsafe { wrmsr(MSR_POLL_CONTROL, 0) };
    }
}

/// The host tells which vCPUs have no CPU.
static IS_TOLD: AtomicBool = AtomicBool::new(false);

/// Whether vCPUs find out by themselves how late [kicks](crate::kicks) are. The tests with `checks` have it always, as their hosts tell.
pub(crate) fn measures_kicks() -> bool {
    cfg!(feature = "checks") || !IS_TOLD.load(Relaxed)
}

fn own() -> &'static Seen {
    &ALL[me().number as usize]
}

/// Whoever takes a lock or waits for a vCPU says so here: a wait may [nap](nap_for) with interrupts let in, so it is not for the handler
/// of an interrupt, whose frame the next one would write over. The host seldom takes its CPU from a vCPU that is waited for, so tests
/// ask at each lock and not at each nap, and wherever a lock may be needed.
pub(crate) fn may_wait() {
    #[cfg(any(feature = "selftest", feature = "checks"))]
    assert!(
        !me().handles_interrupt(x86::stack()),
        "an interrupt's handler may have to wait"
    );
}

/// The vCPU's number and 1, or what is no vCPU's before all have an area to read it from.
pub(crate) fn name() -> u32 {
    if ALL_THERE.load(Relaxed) {
        may_wait();
        me().number + 1
    } else {
        regret::locks::ANYBODY
    }
}

static ALL_THERE: AtomicBool = AtomicBool::new(false);

/// From here on every vCPU has its area.
pub(crate) fn all_there() {
    ALL_THERE.store(true, Relaxed);
}

/// One turn of a loop that waits until those of the other vCPUs that are `wanted` have answered a request. The next
/// [`done`] ends the wait.
pub(crate) fn pause_for(wanted: impl Fn(u32) -> bool) {
    counts::waits_for(&wanted, || {
        if turn() {
            own().waiting.store(true, Relaxed);
            nap_for(|cpu, _| wanted(cpu));
        }
    });
}

/// Whether vCPU `cpu`, which this one has sent an interrupt, is off its CPU. Then it runs nothing before that interrupt
/// if it takes interrupts: KVM marks it only once it is out of the guest, takes the mark away before it looks for
/// interrupts, and delivers those as it lets it in. `sti` and `iretq` with one waiting run no instruction of a unit either.
///
/// `turns`: how often this wait has gone round so far.
pub(crate) fn is_held(cpu: usize, turns: u32) -> bool {
    #[cfg(feature = "checks")]
    if crate::checks::held_back::has_to_ask(cpu) {
        return false;
    }
    // The interrupt is there for KVM to see before the mark is read. Most sends leave the machine, and KVM has done them before it comes back.
    // But some CPUs send by themselves, in a WRMSR that no later load waits for: Intel's with IPI virtualization to a single vCPU, AMD's with
    // x2AVIC to any. That sets the vector's bit in the memory that KVM or the CPU looks at before it lets the vCPU in, and doing so is a part of
    // the instruction (Intel's manual, volume 3C, "IPI Virtualization Using Virtual-Interrupt Posting"; AMD's, volume 2, "Interprocessor
    // Interrupts" of the AVIC). So what is needed is that the WRMSR is done. That takes an LFENCE on Intel's, and on AMD's an MFENCE does it.
    apic::order();
    ALL[cpu].kvm.preempted.load(SeqCst) != 0 || is_out(cpu, turns)
}

/// How to have KVM throw a vCPU out of the guest, or 0 if it can't.
static THROWS_OUT: AtomicU8 = AtomicU8::new(0);
/// How often that was done.
pub(crate) static THROWN_OUT: AtomicU64 = AtomicU64::new(0);

/// The same for one that doesn't answer. KVM marks no vCPU whose memory the host has to fetch from a disk first, and that takes it
/// milliseconds to seconds, for which all would wait. So whoever has waited for longer than an answer takes has KVM [throw it
/// out](x86::leaves_guest), which doesn't wait for such a one either. From then on it is where a marked one is: the interrupt was there before
/// it was out, so it comes before anything of a unit runs. That its TLB is emptied too isn't needed. So this is for no vCPU that wasn't sent
/// the interrupt, and not for an access that a vCPU does by hand, which goes on behind it.
pub(crate) fn is_out(cpu: usize, turns: u32) -> bool {
    // In microseconds. An answer takes a few, but the host may have more to do than to run this vCPU. Tests do it at once, as nobody is late there.
    const UNANSWERED: u64 = if cfg!(feature = "checks") { 0 } else { 100 };
    // Where one was late a moment ago the next is likely to be.
    const SOON: u64 = 10;
    let own = own();
    if turns == 0 {
        own.since.store(rdtsc(), Relaxed);
    }
    if turns == 0 || !turns.is_multiple_of(TURNS) {
        return false;
    }
    let (how, bit) = (THROWS_OUT.load(Relaxed), ALL[cpu].bit.load(Relaxed));
    // No bit at all would be every vCPU.
    if how == 0 || bit == 0 {
        return false;
    }
    let (now, us) = (rdtsc(), boot().tsc_hz / 1_000_000);
    let waited = now - own.since.load(Relaxed);
    let is_long = waited > UNANSWERED * us;
    if !is_long && (waited < SOON * us || now > own.early.load(Relaxed)) {
        return false;
    }
    const ALL_SPACES: u64 = 2;
    let empties = own.empties.get();
    // SAFETY: it is this vCPU's own.
    unsafe { *empties = x86::Empties([0, ALL_SPACES, bit]) };
    let call = || {
        // SAFETY: it is there as `how` isn't 0, and the order was just written.
        unsafe { x86::leaves_guest(physical(empties), how == INTEL) }
    };
    let is_out = counts::part(What::ThrowsOut, call);
    THROWN_OUT.fetch_add(1, Relaxed);
    if is_out && is_long {
        own.early.store(now + 1000 * us, Relaxed);
    }
    is_out
}

/// This vCPU is about to wait for no longer than [`is_out`] gives others to answer, so that asks early.
pub(crate) fn is_in_a_hurry() {
    let soon = rdtsc() + boot().tsc_hz / 10_000;
    own().early.store(soon, Relaxed);
}

/// Whether KVM does that here.
#[cfg(feature = "selftest")]
pub(crate) fn can_throw_out() -> bool {
    THROWS_OUT.load(Relaxed) != 0
}

/// How often a `dsb` left a vCPU behind that [had no CPU](is_held) and might be in old code.
#[cfg(feature = "selftest")]
pub(crate) static LEFT: AtomicU64 = AtomicU64::new(0);

/// Whatever this vCPU waited for, it goes on.
pub(crate) fn done() {
    if own().waiting.load(Relaxed) {
        own().waiting.store(false, Relaxed);
    }
}

/// One turn of a loop that waits for a lock, whose holder has that [`name`]. While that one runs this is no more than a pause,
/// whoever else has no CPU: it is done sooner than a nap is.
#[expect(clippy::disallowed_methods, reason = "some, before a nap")]
pub(crate) fn pause_for_holder(holder: u32) {
    let is_it = |cpu, _: &Seen| cpu + 1 == holder;
    counts::waits(holder, || {
        if turn() && has_no_cpu(is_it) {
            // It may just be coming back.
            (0..TURNS).for_each(|_| core::hint::spin_loop());
            nap_for(is_it);
        }
    });
}

/// How vCPUs wait for the cache's locks.
pub(crate) const WAITS: cache::Waits = cache::Waits {
    // There is no cache before all have an area.
    name: || {
        may_wait();
        me().number + 1
    },
    pause: |holder| match holder {
        0 => pause_for_lock(),
        holder => pause_for_holder(holder),
    },
    waited,
    #[cfg(feature = "counts")]
    at_work: || {
        let mhz = (boot().tsc_hz / 1_000_000).max(1);
        (rdtsc() / mhz * 1000).saturating_sub(stolen())
    },
    #[cfg(feature = "counts")]
    is_spare: hearing::is_spare,
};

/// The same where nobody knows who holds it.
pub(crate) fn pause_for_lock() {
    counts::waits(0, pause_for_unknown);
}

/// One turn of a loop that waits for some vCPU, which does not wait itself.
pub(crate) fn pause_for_unknown() {
    if turn() {
        nap_for_unknown();
    }
}

/// Naps if some vCPU that does not wait itself has something to do but no CPU, for one that has already waited for an
/// unknown one.
pub(crate) fn nap_for_unknown() {
    nap_for(|_, seen| !seen.waiting.load(Relaxed));
}

/// Whether it is time to see who runs.
#[expect(
    clippy::disallowed_methods,
    reason = "this is what every wait is made of"
)]
fn turn() -> bool {
    may_wait();
    #[cfg(feature = "checks")]
    crate::checks::held_back::turn();
    core::hint::spin_loop();
    let turns = me().turns.get().wrapping_add(1);
    me().turns.set(turns);
    let is_time = turns.is_multiple_of(TURNS);
    if is_time {
        // Others may wait for that, and this one for them.
        apart::flush();
        stands::look();
    }
    is_time
}

/// Every vCPU but this one, by number, the monitor's [own](own) too.
pub(crate) fn others() -> impl Iterator<Item = (u32, &'static Seen)> {
    let own = me().number;
    let all = (0..).zip(&ALL).take(own::all() as usize);
    all.filter(move |&(cpu, _)| cpu != own)
}

/// Those of them that the ARM system has. What the monitor's own does can wait, so where the host has no CPU for it, nobody gives his up;
/// but for whoever waits for what it holds.
fn guests() -> impl Iterator<Item = &'static Seen> {
    (others().filter(|&(cpu, _)| cpu < boot().cpus)).map(|(_, seen)| seen)
}

/// Whether some vCPU waits for others and does not run.
pub(crate) fn is_waited_for() -> bool {
    others().any(|(_, seen)| {
        seen.waiting.load(Relaxed)
            && (seen.kvm.preempted.load(Relaxed) != 0 || seen.asleep.load(Relaxed))
    })
}

/// [`rest::nap`], also for the [work](idle) that lets interrupts in. The timer's own could come between setting it and the sleep,
/// if the host has no CPU for this one there, and nothing would end that sleep. Where [no interrupt may come in](may_wait) it does
/// nothing, and the wait spins.
pub(crate) fn nap() {
    if me().handles_interrupt(x86::stack()) {
        return;
    }
    let nap = || hearing::within(hearing::What::Nap, || rest::nap(&Own));
    x86::without_interrupts(nap);
}

/// Naps, again and again until those run that wait for others. The host may have other programs to run in place of them,
/// so it is not for long.
pub(crate) fn nap_until_waiters_run() {
    let end = rdtsc() + 8 * Own.moment();
    loop {
        nap();
        if !is_waited_for() || rdtsc() >= end {
            return;
        }
    }
}

/// Whether one of the vCPUs that are `wanted` has something to do but no CPU.
fn has_no_cpu(wanted: impl Fn(u32, &Seen) -> bool) -> bool {
    others().any(|(cpu, seen)| seen.is_put_off() && wanted(cpu, seen))
}

/// Naps if so.
fn nap_for(wanted: impl Fn(u32, &Seen) -> bool) {
    if has_no_cpu(wanted) {
        nap();
    }
}

/// Tells those of `cpus`, a bit each by number, that watch for work that there is some. Gives those that need an
/// interrupt.
pub(crate) fn call(cpus: u64) -> u64 {
    rest::call(
        cpus,
        ALL.iter().take(boot().cpus as usize).map(|seen| &seen.word),
    )
}

/// Whether some other vCPU has something to do but no CPU, or had none a moment ago: then there are fewer CPUs than
/// vCPUs that need one, and the next to lose its CPU is any of them.
pub(crate) fn lacks_a_cpu() -> bool {
    /// Until when it counts that one was seen without a CPU.
    static LACKING: AtomicU64 = AtomicU64::new(0);
    let now = rdtsc();
    if now < LACKING.load(Relaxed) {
        return true;
    }
    let lacks = guests().any(|seen| seen.is_put_off());
    if lacks {
        // 5 milliseconds: some turns of the host's scheduler.
        LACKING.store(now + boot().tsc_hz / 200, Relaxed);
    }
    lacks
}

/// How to ask KVM to run a vCPU in place of the one that asks, or 0 if it doesn't do that.
static YIELDS: AtomicU8 = AtomicU8::new(0);
const INTEL: u8 = 1;
const AMD: u8 = 2;
/// Whether it does that here.
#[cfg(feature = "selftest")]
pub(crate) fn can_yield() -> bool {
    YIELDS.load(Relaxed) != 0
}

/// Until when it counts that a vCPU which was [woken](woken) had no CPU at first.
static LATE: AtomicU64 = AtomicU64::new(0);

/// A sleep of this vCPU that another one ends, who has what this one waits for and wants it to go on at once.
pub(crate) fn woken(sleep: impl FnOnce()) {
    // In ns. More than any way out of a sleep takes, and far less than a turn on a host whose CPUs are all taken.
    const LONG: u64 = 30_000;
    let before = stolen();
    sleep();
    if stolen() - before > LONG {
        // 10 milliseconds: whoever is woken meanwhile isn't late, so one now and then has to find out anew.
        LATE.store(rdtsc() + boot().tsc_hz / 100, Relaxed);
    }
}

/// Has the host run `cpu`, which this vCPU has just [woken], if such have had to wait for a CPU lately.
///
/// A lock that goes from one to the next stands still until the next has a CPU, and on a host whose CPUs are all taken that is half a
/// millisecond, for a lock held for 2 us. Then more come than go, and the queue never ends: a menu of 0.15 s took 6. The host has
/// a CPU for him at once if it is told that he is the one to run. It gives nobody a larger share for that, and this one's turn is over instead.
pub(crate) fn run_next(cpu: usize) {
    // Tests have it always, as their host may never be full.
    let is_late =
        cfg!(any(feature = "checks", feature = "selftest")) || rdtsc() < LATE.load(Relaxed);
    let how = YIELDS.load(Relaxed);
    if is_late && how != 0 {
        counts::part(What::RunNext, || x86::yield_to(cpu as u32, how == INTEL));
    }
}

/// Whether the host has too few CPUs for its vCPUs: they waited for one for more than an eighth of the time lately. For work that nobody
/// waits for, and for a wait that is longer on a host that has enough. [`lacks_a_cpu`] is no rule for these: KVM marks a vCPU as well while the VMM does something for it, and with a few thousand
/// such exits a second, as a desktop's devices have, some look finds one marked every few microseconds, though half of the CPUs are idle.
pub(crate) fn is_crowded() -> bool {
    /// When to look again, when the last look was, what it saw of the time without a CPU, and whether that was much.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    static CROWDED: AtomicBool = AtomicBool::new(false);
    let (now, second) = (rdtsc(), boot().tsc_hz);
    // One does it, and the others go by what it saw.
    let next = NEXT.load(Relaxed);
    let is_mine = || NEXT.compare_exchange(next, now + second / 200, Relaxed, Relaxed);
    if now < next || is_mine().is_err() {
        return CROWDED.load(Relaxed);
    }
    let all = ALL.iter().take(own::all() as usize);
    let stolen: u64 = all.map(|seen| seen.kvm.stolen.load(Relaxed)).sum();
    let [since, before] = LAST.each_ref().map(|last| last.load(Relaxed));
    LAST[0].store(now, Relaxed);
    LAST[1].store(stolen, Relaxed);
    let took = u128::from(now.saturating_sub(since)) * 1_000_000_000 / u128::from(second);
    let is_crowded = u128::from(stolen.saturating_sub(before)) * 8 > took;
    CROWDED.store(is_crowded, Relaxed);
    is_crowded
}

/// Waits until `look` has found something: [`rest::rest`]. `spare` does a little of what can wait, and says whether there was any.
pub(crate) fn rest<T>(look: impl FnMut() -> Result<T, u64>, spare: impl FnMut() -> bool) -> T {
    rest_behind(0, look, spare)
}

/// The same behind a watch of at least so many cycles.
pub(crate) fn rest_behind<T>(
    least: u64,
    mut look: impl FnMut() -> Result<T, u64>,
    mut spare: impl FnMut() -> bool,
) -> T {
    let look = || {
        apart::pass();
        look()
    };
    let spare = || {
        hearing::say();
        minute::look();
        let spare = || counts::part(What::Spare, &mut spare);
        if hearing::during(hearing::What::Spare, spare) {
            x86::interrupts_for_a_moment();
            counts::listens(What::Spare);
            return true;
        }
        let mut worked = false;
        without_work(|| worked = hearing::within(hearing::What::Spare, idle::go_on));
        worked
    };
    let found = minute::resting(|| rest::rest(&Own, (&own().word, least), look, spare));
    hot::go_on();
    found
}

/// For so many cycles every vCPU does nothing right before it halts, as if the host had no CPU for it there.
#[cfg(feature = "selftest")]
pub(crate) static GAP: AtomicU64 = AtomicU64::new(0);

/// Does a little of the work of those that rest, for one that does not: while all have something to do nobody else would, and it makes
/// what they do faster. With interrupts off, as they are again behind it.
pub(crate) fn lend() {
    let work = || idle::go_on_for(boot().tsc_hz / LENT);
    without_work(|| _ = hearing::within(hearing::What::Spare, work));
}
/// The part of a second that is lent at one time: 200 us, which no program notices in a tick of the kernel's.
const LENT: u64 = 5000;

/// This vCPU's CPU.
pub(crate) struct Own;

impl Cpu for Own {
    const LOOK: u32 = 1 << (apic::LOOK - 0xe0);

    fn now(&self) -> u64 {
        rdtsc()
    }

    fn timer(&self) -> u64 {
        me().timer.get()
    }

    fn set_timer(&self, at: u64) {
        apic::deadline(at);
    }

    fn taken(&self) -> (u64, u64) {
        (taken_all(), taken(apic::TIMER))
    }

    fn marks(&self) -> u32 {
        me().marks.get()
    }

    fn set_marks(&self, marks: u32) {
        me().marks.set(marks);
    }

    fn note(&self) {
        me().way.note();
    }

    fn take_noted(&self) -> bool {
        me().way.take_noted()
    }

    fn wait(&self, word: &AtomicU32, value: u32, end: u64) {
        without_work(|| counts::part(What::Watches, || waits::until(word, value, end)));
    }

    fn halt(&self) {
        #[cfg(feature = "selftest")]
        #[expect(clippy::disallowed_methods, reason = "for a time, in a test")]
        {
            let end = rdtsc() + GAP.load(Relaxed);
            while rdtsc() < end {
                core::hint::spin_loop();
            }
        }
        without_work(x86::sleep);
    }

    fn sleep(&self) {
        let sleep = || counts::part(What::Asleep, || hearing::sleeps(|| self.halt()));
        #[cfg(feature = "counts")]
        crate::late::halted(self.timer(), sleep);
        #[cfg(not(feature = "counts"))]
        sleep();
    }

    fn is_wanted(&self) -> bool {
        guests().any(|seen| seen.kvm.preempted.load(Relaxed) != 0 && !seen.asleep.load(Relaxed))
    }

    /// At least about what it takes to end a sleep, and at most as long as KVM would by its defaults; but no more than
    /// the least if the CPU has to work for it.
    fn watches(&self) -> (u64, u64) {
        if boot().cpus == 1 {
            return (0, 0);
        }
        let least = boot().tsc_hz / 1_000_000 * 12;
        let (_, idle) = waits::name();
        (least, if idle { 16 * least } else { least })
    }

    fn moment(&self) -> u64 {
        boot().tsc_hz / 50_000
    }
}

fn without_work(wait: impl FnOnce()) {
    rest::without_need(&own().asleep, wait);
}
