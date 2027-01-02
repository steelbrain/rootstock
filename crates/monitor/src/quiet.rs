//! What stands when no vCPU has had work for seconds: an ARM system that starts and stops there waits for something,
//! and the log is to tell whether that is a device or an interrupt that we have lost. Only with the feature `counts`.
//!
//! Time goes by in windows of half a second. After [`PAUSE`] of them in a row in which all vCPUs together had next to no work, the log
//! gets once: what each vCPU sleeps until and lets in, when it last woke and by what, which interrupts wait or are being handled, and
//! when each device last sent an interrupt and was last accessed. It gets the same when the vCPUs have work again, so the
//! device whose interrupt has just come is the one that they waited for. "Nothing to do at all" does not hold in such a
//! pause: timers go on, and so do programs that wait for nothing that is lost.
//!
//! An ARM system without work is such a pause as well, so no more than one is told in [`REST`]. A program that knows that something
//! stands still gets the same lines at once, and whatever else goes on, by the instruction `hlt #0x7a14`.
//!
//! Accesses that ARM's page tables let through go to the VMM without us, so only those done by hand are here.
use core::mem::replace;
use core::sync::atomic::{
    AtomicU64,
    Ordering::{AcqRel, Relaxed},
};

use el1::Place;
use gic::Gic;
use state::Vcpu;

use crate::lock::Lock;
use crate::percpu::me;
use crate::{log, start, x86};

const CPUS: usize = abi::MAX_CPUS as usize;
/// So many windows are half a second each: two seconds.
const PAUSE: u64 = 4;
/// Of a thousand parts of a window, all vCPUs together have work for fewer in a quiet one. macOS that stood for 6 s had it for 8 to 19.
const WORK: u64 = 30;
/// From one pause that is told to the next, in seconds.
const REST: u64 = 10;
/// Pages of devices with accesses by hand. Later ones are not told.
const PAGES: usize = 32;

/// One vCPU's, which it alone writes.
struct Own {
    /// Cycles that it has slept in all.
    slept: AtomicU64,
    /// When it went to sleep, or 0 if it is awake.
    since: AtomicU64,
    /// As it last found nothing to do: what it sleeps until, its PSTATE, its virtual timer's control and where it is.
    deadline: AtomicU64,
    pstate: AtomicU64,
    timer: AtomicU64,
    pc: AtomicU64,
    /// When it last woke, and by which of [`WAKERS`].
    woke: AtomicU64,
    by: AtomicU64,
}

/// What ends a vCPU's sleep.
pub(crate) const WAKERS: [&str; 5] = [
    "its timer",
    "a device",
    "another vCPU's call",
    "another vCPU's request",
    "nothing that we know",
];

static OWN: [Own; CPUS] = [const {
    Own {
        slept: AtomicU64::new(0),
        since: AtomicU64::new(0),
        deadline: AtomicU64::new(0),
        pstate: AtomicU64::new(0),
        timer: AtomicU64::new(0),
        pc: AtomicU64::new(0),
        woke: AtomicU64::new(0),
        by: AtomicU64::new(0),
    }
}; CPUS];

/// When the window began. Whoever ends it writes it, and then has the rest to himself.
static WINDOW: AtomicU64 = AtomicU64::new(0);

struct Row {
    /// What each vCPU had slept when the window began.
    slept: [u64; CPUS],
    /// The quiet windows without one between that was not, and when the first of them began.
    windows: u64,
    from: u64,
    /// This pause is in the log, and when the last one was.
    is_told: bool,
    told: u64,
}

static ROW: Lock<Row> = Lock::new(Row {
    slept: [0; CPUS],
    windows: 0,
    from: 0,
    is_told: false,
    told: 0,
});

/// Of each SPI, how often its line has gone up, and when last.
static LINES: [(AtomicU64, AtomicU64); 16 * 64] =
    [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 16 * 64];

/// The address, how often it was read and written, when last, and where in the page and what was written last.
static DEVICES: [[AtomicU64; 6]; PAGES] = [const { [const { AtomicU64::new(0) }; 6] }; PAGES];

/// The VMM has raised the lines in the word `at`, a bit each.
pub(crate) fn lines(at: usize, raised: u64) {
    if raised != 0 {
        let now = x86::rdtsc();
        for bit in (0..64).filter(|bit| raised >> bit & 1 != 0) {
            let (times, last) = &LINES[64 * at + bit];
            times.fetch_add(1, Relaxed);
            last.store(now, Relaxed);
        }
    }
}

/// An access to a device by hand, and the value if it is a write.
pub(crate) fn device(pa: u64, written: Option<u64>) {
    let page = pa >> 12 << 12;
    let found = DEVICES.iter().find(|[at, ..]| {
        // Pages never go, so whoever comes second sees who took the place.
        match at.load(Relaxed) {
            0 => match at.compare_exchange(0, page, Relaxed, Relaxed) {
                Ok(_) => true,
                Err(other) => other == page,
            },
            other => other == page,
        }
    });
    let Some([_, reads, writes, last, offset, value]) = found else {
        return;
    };
    last.store(x86::rdtsc(), Relaxed);
    if let Some(written) = written {
        writes.fetch_add(1, Relaxed);
        offset.store(pa & 0xfff, Relaxed);
        value.store(written, Relaxed);
    } else {
        reads.fetch_add(1, Relaxed);
    }
}

/// This vCPU has found nothing to do, and goes by `deadline`.
pub(crate) fn check(vcpu: &Vcpu, deadline: u64) {
    let own = &OWN[me().number as usize];
    let place = |place: Place| vcpu.private.regs[place as usize];
    own.deadline.store(deadline, Relaxed);
    own.pstate.store(place(Place::Pstate), Relaxed);
    own.timer.store(place(Place::CntvCtl), Relaxed);
    own.pc.store(vcpu.cpu.pc, Relaxed);
}

pub(crate) fn halts(at: u64) {
    OWN[me().number as usize].since.store(at, Relaxed);
}

/// This vCPU has slept from `from` to `to`, and one of [`WAKERS`] woke it.
pub(crate) fn halted(from: u64, to: u64, by: usize) {
    let own = &OWN[me().number as usize];
    own.slept.fetch_add(to - from, Relaxed);
    own.since.store(0, Relaxed);
    own.woke.store(to, Relaxed);
    own.by.store(by as u64, Relaxed);
    let began = WINDOW.load(Relaxed);
    let len = to.saturating_sub(began);
    if len < start::boot().tsc_hz / 2
        || WINDOW.compare_exchange(began, to, AcqRel, Relaxed).is_err()
    {
        return;
    }
    let mut row = ROW.lock();
    let cpus = start::boot().cpus as usize;
    let mut awake = 0;
    for (own, slept) in OWN.iter().zip(&mut row.slept).take(cpus) {
        // One that goes to sleep or wakes just now may count wrongly, for this window alone.
        let since = own.since.load(Relaxed);
        let now = own.slept.load(Relaxed)
            + if since == 0 {
                0
            } else {
                to.saturating_sub(since)
            };
        awake += len.saturating_sub(now.saturating_sub(*slept));
        *slept = now;
    }
    let quiet = began != 0 && awake < len / 1000 * WORK * cpus as u64;
    if quiet {
        if row.windows == 0 {
            row.from = began;
        }
        row.windows += 1;
    }
    let lasted = to - row.from;
    let begins = quiet
        && row.windows >= PAUSE
        && !row.is_told
        && (row.told == 0 || to - row.told >= REST * start::boot().tsc_hz);
    if begins {
        (row.is_told, row.told) = (true, to);
    }
    let ends = !quiet && replace(&mut row.is_told, false);
    if !quiet {
        row.windows = 0;
    }
    drop(row);
    if begins {
        tell(
            to,
            format_args!("the vCPUs have had next to no work for {} ms", ms(lasted)),
        );
    } else if ends {
        tell(
            to,
            format_args!("there is work again after {} ms", ms(lasted)),
        );
    }
}

/// A program says that something stands still.
pub(crate) fn asked() {
    tell(x86::rdtsc(), format_args!("a program asks"));
}

fn ms(cycles: u64) -> u64 {
    cycles / (start::boot().tsc_hz / 1000).max(1)
}

fn tell(now: u64, what: core::fmt::Arguments) {
    let gic: &Gic<'_> = crate::system::gic();
    let ago = |at: u64| ms(now.saturating_sub(at));
    let us = (start::boot().tsc_hz / 1_000_000).max(1).cast_signed();
    log::log!("quiet: {what}, at {} ms", ms(now));
    for (number, own) in OWN.iter().enumerate().take(start::boot().cpus as usize) {
        let [deadline, pstate, timer, pc] =
            [&own.deadline, &own.pstate, &own.timer, &own.pc].map(|word| word.load(Relaxed));
        log::log!(
            "quiet: vCPU {number} at {pc:#x}, PSTATE {pstate:#x}, priority mask {:#x}, timer {timer:#x}, an interrupt waits: {}",
            gic.mask(number),
            gic.waits(number)
        );
        if own.since.load(Relaxed) == 0 {
            log::log!("quiet: it is awake");
        }
        let woke = own.woke.load(Relaxed);
        if let Some(by) = WAKERS
            .get(own.by.load(Relaxed) as usize)
            .filter(|_| woke != 0)
        {
            log::log!("quiet: {by} woke it last, {} ms ago", ago(woke));
        }
        if deadline != 0 {
            // One that has passed is negative: nobody has acted on it.
            log::log!(
                "quiet: it sleeps for {} us more",
                deadline.wrapping_sub(now).cast_signed() / us
            );
        }
        for standing in gic.standing(Some(number)) {
            log::log!("quiet: interrupt {standing}");
        }
    }
    for standing in gic.standing(None) {
        log::log!("quiet: interrupt {standing}");
    }
    let shared = log::shared();
    for (at, (level, raised)) in shared.level.iter().zip(&shared.raised).enumerate() {
        let [level, raised] = [level, raised].map(|word| word.load(Relaxed));
        if level | raised != 0 {
            log::log!(
                "quiet: the VMM's lines from {}: high {level:#x}, not taken over {raised:#x}",
                32 + 64 * at
            );
        }
    }
    for (at, (times, last)) in LINES.iter().enumerate() {
        let times = times.load(Relaxed);
        if times != 0 {
            log::log!(
                "quiet: interrupt {} came {times} times, last {} ms ago",
                32 + at,
                ago(last.load(Relaxed))
            );
        }
    }
    for device in &DEVICES {
        let [page, reads, writes, last, offset, value] =
            device.each_ref().map(|word| word.load(Relaxed));
        if page != 0 {
            log::log!(
                "quiet: device {page:#x}: {reads} reads and {writes} writes by hand, last {} ms ago, last written {value:#x} at {offset:#x}",
                ago(last)
            );
        }
    }
}
