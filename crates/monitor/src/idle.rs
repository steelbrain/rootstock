//! Work that can wait, done by a vCPU while the ARM system has it asleep.
//!
//! It has a [stack](Stack) of its own, and asks by [`breathe`] whether an interrupt has come. If so, the vCPU goes back to its own
//! stack and looks what that was, and whichever vCPU is without work next goes on with the work where it was. One does it at a
//! time. So whoever calls a vCPU that works waits for the time between two breaths, and not for a CPU to wake up.
use core::arch::naked_asm;
use core::cell::{Cell, UnsafeCell};
use core::sync::atomic::{
    AtomicBool, AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};

use runtime::{Hints, Host, Peek, Reach, Translate, Undone};
use state::{Cpu, Vcpu};
use unit::{Ctx, Unit};

use crate::counts::{self, What};
#[cfg(feature = "selftest")]
use crate::selftest::beside;
use crate::{noted, patience, percpu, x86};

/// Without self-tests there is none of their work.
#[cfg(not(feature = "selftest"))]
mod beside {
    pub(super) fn has_work() -> bool {
        false
    }

    pub(super) fn work() {}
}

/// A page's units are made anew on it, and the translator asks for most of that.
const WORDS: usize = 32768;
/// What [`switch`] leaves on a stack: six registers, and where it goes on.
const LEFT: usize = 7;

#[repr(C, align(16))]
struct Stack([u64; WORDS]);

struct Idle {
    stack: UnsafeCell<Stack>,
    /// Where the stack ends of the work while no vCPU does it, and of the vCPU that does; 0 before the first time.
    work: Cell<u64>,
    vcpu: Cell<u64>,
    /// Some vCPU does it.
    taken: AtomicBool,
}
// SAFETY: whoever has set `taken` has the rest to itself until it clears it.
unsafe impl Sync for Idle {}
static IDLE: Idle = Idle {
    stack: UnsafeCell::new(Stack([0; WORDS])),
    work: Cell::new(0),
    vcpu: Cell::new(0),
    taken: AtomicBool::new(false),
};

/// How many vCPUs [make a unit](Hurried) now.
static HURRIED: AtomicU32 = AtomicU32::new(0);

/// A translator that a vCPU waits for: the work rests meanwhile, as both want the memory and the cache that the CPUs share.
pub(crate) struct Hurried<'a, T>(pub(crate) &'a mut T);

impl<T: Translate> Translate for Hurried<'_, T> {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        HURRIED.fetch_add(1, Relaxed);
        let made = self.0.translate(words, entry, ctx, hints, peek, out);
        HURRIED.fetch_sub(1, Relaxed);
        made
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.0.goes_on(word, ctx)
    }

    fn learns(&self, word: u32) -> bool {
        self.0.learns(word)
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.0.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.0.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.0.reach(vcpu, word)
    }
}

/// Crashes if a step of the work takes more than ten seconds, and says which: it would wait for something that never comes.
/// Those look that would do the work, so it takes a second vCPU.
#[cfg(feature = "checks")]
mod watch {
    use core::panic::Location;
    use core::sync::atomic::{
        AtomicPtr, AtomicU32, AtomicU64,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    };

    use crate::{log, patience, percpu, start, x86};

    /// In seconds. KVM tells that a vCPU had no CPU only once it has one again, and never that the host had it wait for something else. So on a
    /// full host a step may seem to take as long as the host lets a thread stand.
    const MOST: u64 = 10;

    /// How many steps have begun, where the last one did, and which vCPU is at it.
    static STEPS: AtomicU64 = AtomicU64::new(0);
    static AT: AtomicPtr<Location<'static>> = AtomicPtr::new(core::ptr::null_mut());
    static WORKER: AtomicU32 = AtomicU32::new(0);
    /// When the last look was, at which step, how long that one has been seen by then, and what its vCPU had been without a CPU before.
    static LAST: AtomicU64 = AtomicU64::new(0);
    static SEEN: AtomicU64 = AtomicU64::new(0);
    static LENGTH: AtomicU64 = AtomicU64::new(0);
    static STOLEN: AtomicU64 = AtomicU64::new(0);

    /// A step begins, or goes on.
    #[track_caller]
    pub(super) fn step() {
        AT.store(core::ptr::from_ref(Location::caller()).cast_mut(), Relaxed);
        goes_on();
    }

    pub(super) fn goes_on() {
        WORKER.store(percpu::me().number, Relaxed);
        STEPS.fetch_add(1, Release);
    }

    /// For one that finds another vCPU at the work.
    pub(super) fn look() {
        let (now, second) = (x86::rdtsc(), start::boot().tsc_hz);
        let last = LAST.load(Relaxed);
        // One at a time, and each millisecond is enough.
        if now < last + second / 1000 || LAST.compare_exchange(last, now, AcqRel, Relaxed).is_err()
        {
            return;
        }
        let step = STEPS.load(Acquire);
        let stolen = patience::stolen_from(WORKER.load(Relaxed));
        if SEEN.swap(step, Relaxed) != step {
            LENGTH.store(0, Relaxed);
            STOLEN.store(stolen, Relaxed);
            return;
        }
        // Between two looks the whole machine may have been stopped.
        let length = LENGTH.load(Relaxed) + (now - last).min(second / 10);
        LENGTH.store(length, Relaxed);
        let without = stolen.saturating_sub(STOLEN.load(Relaxed)) / 1000 * (second / 1_000_000);
        if length.saturating_sub(without) > MOST * second {
            // SAFETY: it is null or what `step` has put there, which lives for good.
            let at = unsafe { AT.load(Relaxed).as_ref() };
            log::crash(format_args!(
                "a step of the work that can wait takes {} ms on vCPU {} so far, and it had no CPU for {} ms more, since {at:?}",
                (length - without) / (second / 1000),
                WORKER.load(Relaxed),
                without / (second / 1000)
            ));
        }
    }
}

/// Whether nobody else has a better use for this CPU.
fn is_time() -> bool {
    // The tests wait for this work, on a full host as well.
    let is_test = cfg!(any(feature = "selftest", feature = "checks"));
    HURRIED.load(Relaxed) == 0 && (is_test || !patience::is_crowded())
}

/// The work was left in the middle of something.
static MIDDLE: AtomicBool = AtomicBool::new(false);
pub(crate) fn has_work() -> bool {
    MIDDLE.load(Relaxed) || has_new()
}

/// The same for whoever is through with all that was there.
fn has_new() -> bool {
    noted::is_due() || beside::has_work()
}

/// Does what can wait until an interrupt has come, others need the CPU or nothing is left. Whether the vCPU has something to look at.
/// For one without work, with interrupts off, as they are again behind it.
pub(crate) fn go_on() -> bool {
    if !has_work() || !is_time() {
        return false;
    }
    if IDLE.taken.load(Relaxed) || IDLE.taken.swap(true, Acquire) {
        #[cfg(feature = "checks")]
        watch::look();
        return false;
    }
    #[cfg(feature = "checks")]
    watch::goes_on();
    if IDLE.work.get() == 0 {
        // SAFETY: this vCPU has set `taken`, and nothing has run on the stack yet.
        let words = unsafe { &mut (*IDLE.stack.get()).0 };
        // As `switch` leaves one, to go on with `work`. A word below stays 0, as if somebody had called that: it wants the stack so.
        words[WORDS - 2] = work as *const () as u64;
        IDLE.work.set((&raw const words[WORDS - 1 - LEFT]) as u64);
    }
    // SAFETY: interrupts are off, and this vCPU alone has the stack, which is as `switch` left it or as if.
    let work = || unsafe { switch(IDLE.vcpu.as_ptr(), IDLE.work.get()) };
    counts::part(What::Spare, work);
    IDLE.taken.store(false, Release);
    percpu::me().way.is_noted()
}

/// The work, on its own stack, for good.
extern "C" fn work() -> ! {
    MIDDLE.store(true, Relaxed);
    loop {
        x86::interrupts_on();
        if noted::is_due() {
            noted::go_over();
        }
        beside::work();
        if has_new() {
            breathe();
        } else {
            MIDDLE.store(false, Relaxed);
            leave();
            MIDDLE.store(true, Relaxed);
        }
    }
}

/// For the work: whether something else is to be done first is asked here, so at the head of whatever takes long, and with no lock held.
/// It may be another vCPU that goes on.
#[cfg_attr(feature = "checks", track_caller)]
pub(crate) fn breathe() {
    #[cfg(feature = "checks")]
    watch::step();
    if percpu::me().way.is_noted() || !is_time() {
        leave();
        x86::interrupts_on();
    }
    // One that comes from here on is seen at the next breath.
    counts::listens(What::Spare);
}

fn leave() {
    x86::interrupts_off();
    // SAFETY: this runs on the work's stack, so by a vCPU that has set `taken` and left its own as `switch` does.
    unsafe { switch(IDLE.work.as_ptr(), IDLE.vcpu.get()) };
}

/// Leaves the stack, with what a function keeps for its caller, notes at `from` where it ends, and goes on with the one that ends at `to`.
///
/// # Safety
/// Interrupts are off, `to` was noted by this, or made as if, and nobody else goes on with it.
#[unsafe(naked)]
unsafe extern "C" fn switch(from: *mut u64, to: u64) {
    naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    )
}
