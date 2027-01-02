//! For how long a vCPU heard nothing: no interrupt of a device, of its timer or of another vCPU came through to it. While one is deaf
//! macOS may stand as a whole, as it holds a lock or gets the screen's interrupts. A user saw freezes of seconds that no log
//! told of, so this is in every build and says so in the log.
//!
//! Two things tell. What may take long is [timed](during): an access that the VMM answers, the translation file, and work that a vCPU does
//! while it has no other. And each interrupt of the [timer](timer) says how late it came: that has whatever nobody thought of, such as a page of
//! ours or of the guest's that the host had to fetch from a disk, but only while the vCPU waits for its timer.
//!
//! A vCPU without work that sleeps on past its timer [says](Rest) by itself what woke it at last, as an interrupt was lost there. Of one that
//! another vCPU failed to call nobody knows here: that is the ARM system's affair.
//!
//! All of these leave the virtual machine or are far longer than the two looks at the clock.
use core::fmt::{Display, Formatter};
use core::mem::replace;
use core::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64,
    Ordering::{Relaxed, Release},
};

use crate::percpu::me;
use crate::{apic, log, own, patience, start, x86};

/// What a vCPU was in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum What {
    /// The VMM answers an access to a device.
    Device,
    /// It asks for something of the translation file.
    File,
    /// Work that can wait.
    Spare,
    /// It has given its CPU up for a moment, for another vCPU that it waits for.
    Nap,
    /// It sleeps for want of work, and its timer was to wake it.
    Asleep,
    /// Anything else: its timer came late.
    Else,
}

const ALL: [What; 6] = [
    What::Device,
    What::File,
    What::Spare,
    What::Nap,
    What::Asleep,
    What::Else,
];

impl Display for What {
    fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
        to.write_str(match self {
            What::Device => "at a device",
            What::File => "for the translation file",
            What::Spare => "in spare work",
            What::Nap => "in a nap for another",
            What::Asleep => "in its sleep",
            What::Else => "in something else",
        })
    }
}

/// So many milliseconds are long: a frame of the screen is late by then.
const LONG: u64 = 20;
/// Those of so many are told as they come, the first [`TOLD`].
const TELL: u64 = 50;
const TOLD: u32 = 50;
/// A vCPU without work that comes to look so many milliseconds behind its timer has slept through it.
const RESTED: u64 = 50;

/// What a vCPU went without in a stretch.
#[derive(Clone, Copy)]
struct Without {
    /// For how many ns the host had no CPU for it.
    stolen: u64,
    /// How often its thread left the CPU.
    left: u32,
}

impl Without {
    /// So far, ever.
    fn now() -> Without {
        Without {
            stolen: patience::stolen(),
            left: patience::left(),
        }
    }

    fn since(self, from: Without) -> Without {
        Without {
            stolen: self.stolen - from.stolen,
            left: self.left.wrapping_sub(from.left),
        }
    }
}

impl Display for Without {
    fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
        let ms = self.stolen / 1_000_000;
        write!(
            to,
            "the host had no CPU for it for {ms} ms, and its thread left the CPU {} times",
            self.left
        )
    }
}

/// One of a vCPU's own.
struct Stored {
    stolen: AtomicU64,
    left: AtomicU32,
}

impl Stored {
    const fn new() -> Stored {
        Stored {
            stolen: AtomicU64::new(0),
            left: AtomicU32::new(0),
        }
    }

    fn load(&self) -> Without {
        Without {
            stolen: self.stolen.load(Relaxed),
            left: self.left.load(Relaxed),
        }
    }

    fn store(&self, its: Without) {
        self.stolen.store(its.stolen, Relaxed);
        self.left.store(its.left, Relaxed);
    }
}

struct Sum {
    /// How many were long, and how long together.
    long: AtomicU64,
    all: AtomicU64,
}

static SUMS: [Sum; ALL.len()] = [const {
    Sum {
        long: AtomicU64::new(0),
        all: AtomicU64::new(0),
    }
}; ALL.len()];
static LINES: AtomicU32 = AtomicU32::new(0);
static BEGAN: AtomicU64 = AtomicU64::new(0);

/// One that a vCPU was in.
struct Stretch {
    /// How many cycles it took, and when it was over.
    took: AtomicU64,
    until: AtomicU64,
    without: Stored,
    /// Of an access to a device, the ARM-physical address; or 0.
    at: AtomicU64,
}

/// One vCPU's, which it alone writes.
struct Own {
    /// The longest of each kind.
    most: [Stretch; ALL.len()],
    /// The address of the device that it is at.
    at: AtomicU64,
    /// What it is in, and 1; or 0.
    doing: AtomicU8,
    /// The same of what [has no length of its own](within).
    within: AtomicU8,
    /// Since when its timer is to come.
    set: AtomicU64,
    /// What it had gone without, ever, when its timer came last.
    without: Stored,
    /// What a handler of an interrupt has found and can't say, as the log may be held by whom it interrupted.
    unsaid: AtomicBool,
    late: AtomicU64,
    late_in: AtomicU8,
    taken: Stored,
    /// For how long it has been halted for want of work, ever.
    slept: AtomicU64,
}

static OWN: [Own; abi::MAX_CPUS as usize] = [const {
    Own {
        most: [const {
            Stretch {
                took: AtomicU64::new(0),
                until: AtomicU64::new(0),
                without: Stored::new(),
                at: AtomicU64::new(0),
            }
        }; ALL.len()],
        at: AtomicU64::new(0),
        doing: AtomicU8::new(0),
        within: AtomicU8::new(0),
        set: AtomicU64::new(0),
        without: Stored::new(),
        unsaid: AtomicBool::new(false),
        late: AtomicU64::new(0),
        late_in: AtomicU8::new(0),
        taken: Stored::new(),
        slept: AtomicU64::new(0),
    }
}; abi::MAX_CPUS as usize];

fn own() -> &'static Own {
    &OWN[me().number as usize]
}

/// The machine starts now.
pub(crate) fn begin() {
    BEGAN.store(x86::rdtsc(), Relaxed);
}

/// How many milliseconds ago that was.
pub(crate) fn since_start() -> u64 {
    after_start(x86::rdtsc())
}

/// How many milliseconds after that the time-stamp counter had this value.
pub(crate) fn after_start(at: u64) -> u64 {
    milliseconds(at.saturating_sub(BEGAN.load(Relaxed)))
}

/// For how many cycles a vCPU has been halted for want of work, ever, but for the sleep that it is in.
pub(crate) fn slept(cpu: usize) -> u64 {
    OWN[cpu].slept.load(Relaxed)
}

/// So many cycles of the time-stamp counter.
pub(crate) fn milliseconds(cycles: u64) -> u64 {
    cycles / (start::boot().tsc_hz / 1000).max(1)
}

/// Does `run`, an access that the VMM answers for the device at an ARM-physical address.
pub(crate) fn at_device<T>(at: u64, run: impl FnOnce() -> T) -> T {
    own().at.store(at, Relaxed);
    during(What::Device, run)
}

/// Does `run`, in which this vCPU may hear nothing. One in another counts as that.
pub(crate) fn during<T>(what: What, run: impl FnOnce() -> T) -> T {
    let own = own();
    let outer = own.doing.load(Relaxed);
    if outer != 0 {
        return run();
    }
    own.doing.store(what as u8 + 1, Relaxed);
    let (from, before) = (x86::rdtsc(), Without::now());
    let done = run();
    let took = x86::rdtsc() - from;
    own.doing.store(0, Relaxed);
    let without = Without::now().since(before);
    if note(what, took, without) {
        tell(what, took, without);
    }
    done
}

/// Does `run`, which may take as long as it likes, as it lets interrupts in. One that comes late there is told as `what`: for all of these the vCPU
/// [is asleep](patience::is_asleep) to others, and in the log a wait for another vCPU was no other than a sleep for want of work.
pub(crate) fn within<T>(what: What, run: impl FnOnce() -> T) -> T {
    let within = &own().within;
    let outer = within.load(Relaxed);
    within.store(what as u8 + 1, Relaxed);
    let done = run();
    within.store(outer, Relaxed);
    done
}

/// Whether this vCPU is in work that nobody waits for.
#[cfg(feature = "counts")]
pub(crate) fn is_spare() -> bool {
    let (own, spare) = (own(), What::Spare as u8 + 1);
    own.doing.load(Relaxed) == spare || own.within.load(Relaxed) == spare
}

/// Does `run`, in which the VMM stops the whole machine for as long as it likes: that counts as nothing.
pub(crate) fn stopped(run: impl FnOnce()) {
    let own = own();
    own.doing.store(u8::MAX, Relaxed);
    run();
    own.doing.store(0, Relaxed);
    own.set.store(x86::rdtsc(), Relaxed);
}

/// This vCPU's timer is set now.
pub(crate) fn set() {
    own().set.store(x86::rdtsc(), Relaxed);
}

/// Does `halt`, a sleep for want of work.
pub(crate) fn sleeps(halt: impl FnOnce()) {
    let from = x86::rdtsc();
    halt();
    let slept = &own().slept;
    slept.store(slept.load(Relaxed) + x86::rdtsc() - from, Relaxed);
}

/// What a vCPU without work goes by between two looks for some.
#[derive(Default)]
pub(crate) struct Rest {
    /// When its timer was to have it look again at the latest, or 0.
    due: u64,
    /// When it found nothing, and what it had slept and gone without a CPU by then.
    since: u64,
    slept: u64,
    stolen: u64,
}

impl Rest {
    /// It has found nothing, and goes by its timer, which is to come at `due`, or at no time if that is 0.
    pub(crate) fn begins(&mut self, due: u64) {
        *self = Rest {
            due,
            since: x86::rdtsc(),
            slept: own().slept.load(Relaxed),
            stolen: patience::stolen(),
        };
    }

    /// It is about to look again, whatever has made it do so. Says so if that is far behind its timer, and not for want of a CPU: a full host
    /// does no more than that, and [`timer`] tells of it. `waits`: whether the ARM interrupt controller has something for it.
    pub(crate) fn ends(&mut self, waits: impl FnOnce() -> bool) {
        let due = replace(&mut self.due, 0);
        if due == 0 {
            return;
        }
        let now = x86::rdtsc();
        let late = milliseconds(now.saturating_sub(due.max(self.since)));
        let stolen = (patience::stolen() - self.stolen) / 1_000_000;
        if late < RESTED + stolen {
            return;
        }
        let Some(end) = line() else {
            return;
        };
        // It has said more than its handler could.
        own().unsaid.store(false, Relaxed);
        let (marks, set) = (me().marks.get(), me().timer.get());
        let woke = |vector: u8| marks >> (vector - 0xe0) & 1 != 0;
        let real = apic::set_to();
        log::log!(
            "monitor: vCPU {} rested for {late} ms past its timer, until {} ms after the start: asleep for {} ms since it found nothing {} ms ago; the host had no CPU for it for {stolen} ms; since then came the timer {}, a call {}, a request {}; the timer is set {}, in the CPU {}; an ARM interrupt waits: {}{end}",
            me().number,
            milliseconds(now - BEGAN.load(Relaxed)),
            milliseconds(own().slept.load(Relaxed) - self.slept),
            milliseconds(now - self.since),
            woke(apic::TIMER),
            woke(apic::LOOK),
            woke(apic::REQUEST),
            When(set, due),
            When(real, due),
            waits(),
        );
    }
}

/// What a timer is set to, and what it was to be set to.
struct When(u64, u64);

impl Display for When {
    fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
        match *self {
            When(0, _) => to.write_str("no more"),
            When(at, due) if at == due => to.write_str("to that time still"),
            When(at, due) if at < due => write!(to, "{} ms before that", milliseconds(due - at)),
            When(at, due) => write!(to, "{} ms behind that", milliseconds(at - due)),
        }
    }
}

/// The timer's interrupt has come, which was to come at `at`. For its handler, with interrupts off.
pub(crate) fn timer(at: u64) {
    let own = own();
    let (now, before) = (Without::now(), own.without.load());
    own.without.store(now);
    // What is timed says so itself.
    if at == 0 || own.doing.load(Relaxed) != 0 {
        return;
    }
    // One that is set for a time that is over comes at once.
    let since = at.max(own.set.load(Relaxed));
    let late = x86::rdtsc().saturating_sub(since);
    let within = own.within.load(Relaxed).checked_sub(1);
    let what = match within.and_then(|within| ALL.get(usize::from(within))) {
        Some(&what) => what,
        None if patience::is_asleep(me().number as usize) => What::Asleep,
        None => What::Else,
    };
    let taken = now.since(before);
    if note(what, late, taken) {
        own.late.store(late, Relaxed);
        own.late_in.store(what as u8, Relaxed);
        own.taken.store(taken);
        own.unsaid.store(true, Relaxed);
    }
}

/// Says what its timer's handler has found. For a vCPU without work.
pub(crate) fn say() {
    let own = own();
    if own.unsaid.load(Relaxed) {
        own.unsaid.store(false, Relaxed);
        let what = ALL[usize::from(own.late_in.load(Relaxed))];
        tell(what, own.late.load(Relaxed), own.taken.load());
    }
}

/// Counts one that is over just now. Whether it is worth a line. Nothing of the ARM system runs on the monitor's own vCPU, so nobody
/// misses what that one lets wait.
fn note(what: What, took: u64, without: Without) -> bool {
    if own::is_it() {
        return false;
    }
    let (sum, own) = (&SUMS[what as usize], own());
    let most = &own.most[what as usize];
    if took > most.took.load(Relaxed) {
        most.took.store(took, Relaxed);
        most.until.store(x86::rdtsc(), Relaxed);
        most.without.store(without);
        most.at.store(own.at.load(Relaxed), Relaxed);
    }
    let took = milliseconds(took);
    if took < LONG {
        return false;
    }
    sum.long.fetch_add(1, Relaxed);
    sum.all.fetch_add(took, Relaxed);
    took >= TELL
}

/// Whether there may be one more line, and what stands at its end.
fn line() -> Option<&'static str> {
    match LINES.fetch_add(1, Release) + 1 {
        TOLD => Some("; no more of these are told"),
        line if line < TOLD => Some(""),
        _ => None,
    }
}

/// Has as many lines be told as at first. The self-test's other vCPUs may have said them all in their sleep, on a host that is late, before it
/// comes to those that it is about.
#[cfg(all(target_os = "none", feature = "selftest"))]
pub(crate) fn tells_again() {
    LINES.store(0, Release);
}

fn tell(what: What, took: u64, without: Without) {
    let Some(end) = line() else {
        return;
    };
    log::log!(
        "monitor: vCPU {} heard nothing for {} ms {what}{}, until {} ms after the start; {without}{end}",
        me().number,
        milliseconds(took),
        Address(what, own().at.load(Relaxed)),
        since_start(),
    );
}

/// Where the device is, if it was one.
struct Address(What, u64);

impl Display for Address {
    fn fmt(&self, to: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            Address(What::Device, at) => write!(to, " ({at:#x})"),
            _ => Ok(()),
        }
    }
}

/// The machine's end: the longest of each kind in microseconds, how many were long, and of the longest one of those which vCPU it was and
/// when, for whoever has a record of the host's beside it.
pub(crate) fn tell_all() {
    let longest = |what: What| {
        let all = OWN.iter().map(|own| &own.most[what as usize]).enumerate();
        all.max_by_key(|(_, most)| most.took.load(Relaxed))
    };
    let most = |what: What| {
        let took = longest(what).map_or(0, |(_, most)| most.took.load(Relaxed));
        took / (start::boot().tsc_hz / 1_000_000).max(1)
    };
    let long = |what: What| {
        let sum = &SUMS[what as usize];
        (sum.long.load(Relaxed), sum.all.load(Relaxed))
    };
    let [device, file, spare, nap, asleep, other] = ALL.map(most);
    log::log!(
        "monitor: the longest that a vCPU heard nothing: {device} us at a device, {file} for the translation file, {spare} in spare work, {nap} in a nap for another, {asleep} in its sleep, {other} in something else"
    );
    for (what, (times, all)) in ALL.map(|what| (what, long(what))) {
        if times != 0
            && let Some((cpu, most)) = longest(what)
        {
            log::log!(
                "monitor: {times} times over {LONG} ms {what}, {all} ms in all; the longest {} ms on vCPU {cpu}{}, until {} ms after the start; {}",
                milliseconds(most.took.load(Relaxed)),
                Address(what, most.at.load(Relaxed)),
                milliseconds(most.until.load(Relaxed) - BEGAN.load(Relaxed)),
                most.without.load(),
            );
        }
    }
}
