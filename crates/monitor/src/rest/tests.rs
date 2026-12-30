//! Up to three vCPUs that tell each other of work, set their timers, wait and nap, in every order of their steps that
//! has a few switches, and in random ones. Each step moves the clock on. While all wait, it goes to the next time at
//! which one of them does not.
//!
//! A vCPU may be late by what others do between two steps of its own, but never because nobody will tell it: one that
//! halts, or runs ARM code, with something to do and no interrupt on its way fails the test.
//!
//! What it can't show is what is behind [`Cpu`]: that an interrupt between `sti` and the CPU's wait ends that wait, for
//! one. The self-test `watches` is for that.
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::boxed::Box;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::thread_local;
use std::vec::Vec;

use el1::psci::{Power, Switch};
use gic::{Frame, Gic, Kicks, REDISTRIBUTOR_SIZE};

use super::{Cpu, Word, call, deadline_by, nap, next, rest, without_need};
use crate::kicks::Kick;
use crate::orders::turns::{Choice, Ran, every, run, step, wait};

const LOOK: u32 = 1;
const TIMER: u32 = 2;
/// The VMM has moved lines: vCPU 0 gets that for all.
const LINES: u32 = 4;
/// In steps of the clock.
const LEAST: u64 = 30;
const MOST: u64 = 240;
const MOMENT: u64 = 60;
const PIECE: u64 = 7;
/// A time by which any history is over but for what was forgotten.
const FAR: u64 = 1 << 40;

#[derive(Clone, Copy, Debug)]
enum Do {
    /// Gives each of these vCPUs, a bit each, something to do, and tells them.
    Tell(u64),
    /// Sets the ARM timer to so long from now.
    Timer(u64),
    /// Switches it off.
    Off,
    /// Waits for something to do, which it does.
    Rest,
    /// Runs ARM code for so many steps, or until it has something to do.
    Run(u64),
    /// Leaves the CPU to others, as in a wait for a lock.
    Nap,
    /// Has so many pieces of what can wait.
    Spare(u64),
    /// Tells this vCPU to look, for nothing.
    Call(usize),
    /// Gives a lock on to this vCPU, and kicks it.
    Give(usize),
    /// Waits for a lock until it is given on to this vCPU, as a kernel does. Each wait for the kick watches for so long at least.
    Await(u64),
    /// The same for a lock that nobody gives on, so the wait ends by itself so long from now, the second number.
    Vain(u64, u64),
    /// Switches this vCPU on, which is off or about to be.
    On(usize),
    /// Is off until it is switched on.
    Sleep,
    /// As the VMM: raises an interrupt, which is for the vCPU with its number, modulo two.
    Raise(u32),
    /// Waits for an interrupt, and takes it.
    Take,
}
use Do::{Await, Call, Give, Nap, Off, Rest, Run, Spare, Tell, Timer};
use Do::{On, Raise, Sleep, Take, Vain};

thread_local! {
    /// How often a vCPU has watched its word.
    static WATCHED: Cell<u64> = const { Cell::new(0) };
    /// How often a vCPU was told of its timer before that was to come.
    static EARLY: Cell<u64> = const { Cell::new(0) };
}

/// What others see of a vCPU.
struct Seen {
    word: Word,
    kick: Kick,
    power: Power,
    /// The interrupts on their way to it.
    asked: AtomicU32,
    /// When its CPU's timer is set to come, or 0.
    alarm: AtomicU64,
    /// How many things others gave it to do, and up to which of them they have told it.
    given: AtomicU64,
    told: AtomicU64,
    /// Until when it waits if no interrupt comes, or 0 if it doesn't wait.
    waits: AtomicU64,
    /// It needs no CPU.
    asleep: AtomicBool,
    /// Its list is.
    done: AtomicBool,
}

struct All<'a> {
    clock: AtomicU64,
    seen: Vec<Seen>,
    /// The interrupt controller, and its lines as the VMM leaves them.
    gic: &'a Gic<'a>,
    level: AtomicU64,
    raised: AtomicU64,
    /// Whether vCPUs seem to need the CPUs of others, at one in so many looks.
    crowded: u64,
}

struct Vcpu<'a> {
    all: &'a All<'a>,
    number: usize,
    /// It is to look at the interrupt controller.
    pending: Cell<bool>,
    /// It watches for longer than its last waits make likely.
    is_long: Cell<bool>,
    /// When its wait is to end by itself, or 0.
    limit: Cell<u64>,
    /// How often it has watched since its last look though it was to have looked again.
    past: Cell<u64>,
    timer: Cell<u64>,
    taken: Cell<(u64, u64)>,
    marks: Cell<u32>,
    noted: Cell<bool>,
    looks: Cell<u64>,
    /// It is about to go on soon, and to look then.
    naps: Cell<bool>,
    /// The pieces of what can wait that are left, and up to which thing it had been told when it began the last one.
    spare: Cell<u64>,
    heard: Cell<u64>,
    /// How many of the things it was given it has done.
    did: Cell<u64>,
    /// When ARM's timer is to come, or 0; whether it has; and from when on units put it off, as in `system`.
    arm: Cell<u64>,
    came: Cell<bool>,
    from: Cell<u64>,
}

impl Vcpu<'_> {
    fn own(&self) -> &Seen {
        &self.all.seen[self.number]
    }

    /// Takes the interrupts that are there. Whether there were any.
    fn takes(&self) -> bool {
        self.now();
        let asked = self.own().asked.swap(0, SeqCst);
        for bit in [LOOK, TIMER, LINES] {
            if asked & bit != 0 {
                let (all, timer) = self.taken.get();
                self.taken.set((all + 1, timer + u64::from(bit == TIMER)));
                self.marks.set(self.marks.get() | bit);
                self.noted.set(true);
                if bit == TIMER {
                    self.timer.set(0);
                }
            }
        }
        asked != 0
    }

    /// It halts or runs ARM code, and no interrupt is on its way.
    fn may_go_on(&self, what: &str) {
        let (own, now) = (self.own(), self.all.clock.load(SeqCst));
        assert!(
            own.told.load(SeqCst) <= self.did.get(),
            "vCPU {} {what} with something to do",
            self.number
        );
        let arm = self.arm.get();
        assert!(
            arm == 0 || now < arm,
            "vCPU {} {what} at {now}, and its timer was to come at {arm}",
            self.number
        );
    }

    /// Lets others run until `end`, an interrupt, or what `on` sees.
    fn waits(&self, end: u64, on: impl Fn() -> bool) {
        let own = self.own();
        while !self.takes() && self.all.clock.load(SeqCst) < end && on() {
            let alarm = own.alarm.load(SeqCst);
            own.waits
                .store(if alarm == 0 { end } else { end.min(alarm) }, SeqCst);
            // The clock goes on by itself once all wait.
            let mut others = self.all.seen.iter().filter(|seen| !seen.done.load(SeqCst));
            let next = others.try_fold(FAR, |next, seen| {
                match (seen.waits.load(SeqCst), seen.asked.load(SeqCst)) {
                    (0, _) | (_, 1..) => None,
                    (at, 0) => Some(next.min(at)),
                }
            });
            match next {
                Some(next) if next > self.all.clock.load(SeqCst) => {
                    assert!(next < FAR, "all halt for ever");
                    self.all.clock.store(next, SeqCst);
                }
                _ => wait(),
            }
        }
        own.waits.store(0, SeqCst);
    }

    /// As `System::attend`.
    fn attend(&self) -> bool {
        let marks = self.marks.replace(0);
        if marks & TIMER != 0 {
            self.update();
            if self.arm.get() != 0 {
                EARLY.set(EARLY.get() + 1);
            }
            self.arms();
        }
        if marks & LINES != 0 {
            step();
            let (level, raised) = (&self.all.level, &self.all.raised);
            self.kicks(self.all.gic.move_lines(0, level, raised));
        }
        if marks & LOOK != 0 {
            self.pending.set(true);
        }
        marks & LOOK != 0
    }

    /// As `System::kick`.
    fn kicks(&self, kicks: Kicks) {
        for cpu in kicks.cpus() {
            if cpu == self.number {
                self.pending.set(true);
            } else {
                self.calls(cpu);
            }
        }
    }

    fn update(&self) {
        if self.arm.get() != 0 && self.now() >= self.arm.get() {
            self.arm.set(0);
            self.came.set(true);
        }
    }

    fn arms(&self) {
        if self.arm.get() != 0 {
            deadline_by(self, self.arm.get());
        }
        self.tell_units();
    }

    fn tell_units(&self) {
        let set = self.timer.get();
        self.from.set(if set == 0 { FAR } else { set });
    }

    /// Does what there is to do, if the vCPU was told to `look` for it. Whether there was any.
    fn found(&self, look: bool) -> bool {
        self.update();
        let did = self.did.get();
        if look {
            step();
            self.did.set(self.own().given.load(SeqCst));
        }
        self.came.replace(false) || self.did.get() != did
    }

    /// Does a piece of what can wait, if there is any.
    fn spares(&self) -> bool {
        let Some(left) = self.spare.get().checked_sub(1) else {
            // To see that there is none may take a wait for a lock.
            self.naps();
            return false;
        };
        // Whoever told it before it began has an interrupt on its way, which waits for this piece and no other.
        self.now();
        let told = self.own().told.load(SeqCst);
        assert!(self.heard.replace(told) <= self.did.get(), "a second piece");
        if self.own().asked.load(SeqCst) == 0 {
            self.may_go_on("does what can wait");
        }
        self.spare.set(left);
        for at in 1..PIECE {
            self.now();
            // For a lock.
            if at == PIECE / 2 && left % 2 == 0 {
                self.naps();
            }
        }
        self.takes();
        true
    }

    fn naps(&self) {
        let was = self.own().asleep.load(SeqCst);
        self.naps.set(true);
        nap(self);
        self.naps.set(false);
        let is = self.own().asleep.load(SeqCst);
        assert_eq!(is, was, "vCPU {} is another behind a nap", self.number);
    }

    fn calls(&self, whom: usize) {
        let words = self.all.seen.iter().map(|seen| &seen.word);
        if call(1 << whom, words) != 0 {
            step();
            self.all.seen[whom].asked.fetch_or(LOOK, SeqCst);
        }
    }

    fn does(&self, what: Do) {
        match what {
            Tell(whom) => {
                let these = (0..).zip(&self.all.seen);
                let whom = whom & !(1 << self.number);
                let these = these.filter(|(n, _)| whom >> n & 1 != 0);
                let given = these.map(|(n, seen)| {
                    step();
                    (n, seen, seen.given.fetch_add(1, SeqCst) + 1)
                });
                let given: Vec<_> = given.collect();
                let rest = call(whom, self.all.seen.iter().map(|seen| &seen.word));
                step();
                for (n, seen, given) in given {
                    if rest >> n & 1 != 0 {
                        seen.asked.fetch_or(LOOK, SeqCst);
                    }
                    seen.told.fetch_max(given, SeqCst);
                }
            }
            Timer(after) => {
                self.arm.set(self.now() + after);
                if self.arm.get() < self.from.get() {
                    self.arms();
                }
            }
            Off => {
                self.arm.set(0);
                self.arms();
            }
            Rest => {
                let look = || {
                    let look = self.attend();
                    // A vCPU has interrupts off here, but nothing goes by that.
                    self.takes();
                    if self.found(look) {
                        self.takes();
                        Ok(())
                    } else {
                        self.takes();
                        Err(self.arm.get())
                    }
                };
                rest(self, (&self.own().word, 0), look, || {
                    let mut worked = false;
                    without_need(&self.own().asleep, || worked = self.spares());
                    worked
                });
                self.tell_units();
                assert!(
                    !self.noted.get() || self.marks.get() != 0,
                    "vCPU {} is to attend to nothing",
                    self.number
                );
            }
            Run(steps) => {
                for _ in 0..steps {
                    if self.takes() || self.noted.get() {
                        self.noted.set(false);
                        let look = self.attend();
                        if self.found(look) {
                            break;
                        }
                    } else {
                        self.may_go_on("runs");
                    }
                }
            }
            Call(whom) => self.calls(whom),
            Give(whom) => {
                let seen = &self.all.seen[whom];
                step();
                let given = seen.given.fetch_add(1, SeqCst) + 1;
                if seen.kick.kick(0) {
                    self.calls(whom);
                }
                step();
                seen.told.fetch_max(given, SeqCst);
            }
            On(whom) => {
                let power = &self.all.seen[whom].power;
                while power.get() != Switch::Off {
                    wait();
                }
                step();
                power.set(Switch::Ordered {
                    entry: 4,
                    context: 0,
                });
                self.calls(whom);
            }
            Sleep => {
                let power = &self.own().power;
                step();
                power.set_off();
                let look = || {
                    self.attend();
                    self.update();
                    step();
                    power.orders().ok_or(self.arm.get())
                };
                rest(self, (&self.own().word, 0), look, || false);
            }
            Raise(n) => {
                step();
                if self.all.raised.fetch_or(1 << n, SeqCst) == 0 {
                    step();
                    self.all.seen[0].asked.fetch_or(LINES, SeqCst);
                }
            }
            Take => {
                let gic = self.all.gic;
                let look = || {
                    self.attend();
                    self.update();
                    step();
                    // As `el1::wakes`.
                    if self.pending.replace(false) && gic.signal(self.number).is_some() {
                        self.pending.set(true);
                        return Ok(());
                    }
                    Err(self.arm.get())
                };
                rest(self, (&self.own().word, 0), look, || false);
                step();
                let id = gic.acknowledge(self.number, 1);
                assert_eq!(id % 2, self.number as u64, "interrupt {id}");
                // The next one is not to wait for this one's end.
                self.pending.set(gic.signal(self.number).is_some());
                step();
                self.kicks(gic.end(self.number, 1, id));
            }
            Await(least) => loop {
                step();
                let given = self.own().given.load(SeqCst);
                if given > self.did.get() {
                    // One at a time, or the next wait would be over before it began.
                    self.did.set(self.did.get() + 1);
                    break;
                }
                let kick = &self.own().kick;
                if kick.begins() {
                    let look = || {
                        self.past.set(0);
                        self.attend();
                        self.update();
                        if kick.is_there() {
                            Ok(())
                        } else {
                            Err(self.arm.get())
                        }
                    };
                    self.is_long.set(least != 0);
                    rest(self, (&self.own().word, least), look, || false);
                    self.is_long.set(false);
                }
                kick.ends();
            },
            Vain(least, after) => {
                let kick = &self.own().kick;
                assert!(kick.begins(), "nobody kicks it");
                let limit = self.now() + after;
                self.limit.set(limit);
                let look = || {
                    self.past.set(0);
                    self.attend();
                    self.update();
                    let arm = self.arm.get();
                    if self.now() >= limit {
                        Ok(())
                    } else {
                        Err(if arm == 0 { limit } else { arm.min(limit) })
                    }
                };
                self.is_long.set(least != 0);
                rest(self, (&self.own().word, least), look, || false);
                self.is_long.set(false);
                self.limit.set(0);
                self.tell_units();
                assert_eq!(kick.ends(), None);
            }
            Spare(pieces) => self.spare.set(pieces),
            Nap => self.naps(),
        }
    }
}

impl Cpu for Vcpu<'_> {
    const LOOK: u32 = LOOK;

    fn now(&self) -> u64 {
        step();
        let now = self.all.clock.fetch_add(1, SeqCst) + 1;
        let own = self.own();
        if (1..=now).contains(&own.alarm.load(SeqCst)) {
            own.alarm.store(0, SeqCst);
            own.asked.fetch_or(TIMER, SeqCst);
        }
        now
    }
    fn timer(&self) -> u64 {
        self.timer.get()
    }
    fn set_timer(&self, at: u64) {
        // What was set may come right before.
        self.now();
        self.timer.set(at);
        self.own().alarm.store(at, SeqCst);
    }
    fn taken(&self) -> (u64, u64) {
        self.taken.get()
    }
    fn marks(&self) -> u32 {
        self.marks.get()
    }
    fn set_marks(&self, marks: u32) {
        self.marks.set(marks);
    }
    fn note(&self) {
        self.noted.set(true);
    }
    fn take_noted(&self) -> bool {
        self.noted.replace(false)
    }
    fn wait(&self, word: &AtomicU32, value: u32, end: u64) {
        let arm = self.arm.get();
        assert!(
            arm == 0 || !self.is_long.get() || end <= arm,
            "vCPU {} watches until {end}, and its timer is to come at {arm}",
            self.number
        );
        assert!(
            self.all.crowded != 1,
            "vCPU {} watches though others want its CPU",
            self.number
        );
        WATCHED.set(WATCHED.get() + 1);
        let due = [arm, self.limit.get()];
        let due = due.into_iter().filter(|&at| at != 0).min().unwrap_or(FAR);
        if self.is_long.get() && self.all.clock.load(SeqCst) >= due {
            // Once, if others went on since it looked at the clock.
            self.past.set(self.past.get() + 1);
            assert!(
                self.past.get() < 2,
                "vCPU {} watches on, and was to look again at {due}",
                self.number
            );
        }
        let waits = || self.waits(end, || word.load(SeqCst) == value);
        without_need(&self.own().asleep, waits);
    }
    fn halt(&self) {
        let halts = || {
            if !self.naps.get() {
                self.may_go_on("halts");
                assert_eq!(self.spare.get(), 0, "vCPU {} leaves work", self.number);
                let (own, limit) = (self.own(), self.limit.get());
                let is_set = (1..=limit).contains(&own.alarm.load(SeqCst));
                assert!(
                    limit == 0 || is_set || own.asked.load(SeqCst) & TIMER != 0,
                    "vCPU {} halts for longer than until {limit}",
                    self.number
                );
            }
            true
        };
        without_need(&self.own().asleep, || self.waits(FAR, halts));
    }
    fn is_wanted(&self) -> bool {
        self.looks.set(self.looks.get() + 1);
        self.all.crowded != 0 && self.looks.get().is_multiple_of(self.all.crowded)
    }
    fn watches(&self) -> (u64, u64) {
        (LEAST, MOST)
    }
    fn moment(&self) -> u64 {
        MOMENT
    }
}

/// Every SPI is on, an edge of group 1, and for the vCPU with its number, modulo two.
fn turn_on(gic: &Gic<'_>, cpus: usize) {
    /// ICC_PMR_EL1 and ICC_IGRPEN1_EL1.
    const MASK: u16 = 3 << 14 | 4 << 7 | 6 << 3;
    const GROUP: u16 = 3 << 14 | 12 << 7 | 12 << 3 | 7;
    let write = |frame, offset, size, value| {
        assert_eq!(gic.write(frame, offset, size, value), Ok(Kicks::NONE));
    };
    // GICD_CTLR, GICD_IGROUPR1, GICD_ISENABLER1, GICD_ICFGR2 and 3, GICD_IROUTER.
    for (offset, value) in [
        (0, 2),
        (0x84, 0xffff_ffff),
        (0x104, 0xffff_ffff),
        (0xc08, 0xaaaa_aaaa),
        (0xc0c, 0xaaaa_aaaa),
    ] {
        write(Frame::Distributor, offset, 4, value);
    }
    for id in 32..64 {
        write(Frame::Distributor, 0x6000 + 8 * id, 8, u64::from(id % 2));
    }
    for cpu in 0..cpus {
        // GICR_WAKER.
        let own = cpu as u32 * REDISTRIBUTOR_SIZE;
        write(Frame::Redistributors, own + 0x14, 4, 0);
        for (register, value) in [(MASK, 0xff), (GROUP, 1)] {
            assert_eq!(gic.write_register(cpu, register, value), Ok(Kicks::NONE));
        }
    }
}

/// What [`All::crowded`] is, in turn.
const CROWDED: [u64; 4] = [0, 1, 2, 9];

/// Runs what each vCPU does.
fn went(does: &[&[Do]], crowded: u64, choice: Choice) -> Ran {
    let seen = |_| Seen {
        word: Word::new(),
        kick: Kick::new(),
        power: Power::new(true),
        asked: AtomicU32::new(0),
        alarm: AtomicU64::new(0),
        given: AtomicU64::new(0),
        told: AtomicU64::new(0),
        waits: AtomicU64::new(0),
        asleep: AtomicBool::new(false),
        done: AtomicBool::new(false),
    };
    let cpus: Vec<_> = does.iter().map(|_| gic::Cpu::new()).collect();
    let spis: Vec<_> = (0..32).map(|_| gic::Spi::new()).collect();
    let Ok(gic) = Gic::new(&cpus, &spis) else {
        unreachable!("fewer than a machine may have");
    };
    if does
        .iter()
        .any(|does| does.iter().any(|what| matches!(what, Take)))
    {
        turn_on(&gic, does.len());
    }
    let all = &All {
        clock: AtomicU64::new(0),
        seen: does.iter().map(seen).collect(),
        gic: &gic,
        level: AtomicU64::new(0),
        raised: AtomicU64::new(0),
        crowded,
    };
    let tasks = does.iter().enumerate().map(|(number, &does)| {
        Box::new(move || {
            let vcpu = Vcpu {
                all,
                number,
                pending: Cell::new(false),
                is_long: Cell::new(false),
                limit: Cell::new(0),
                past: Cell::new(0),
                timer: Cell::new(0),
                taken: Cell::new((0, 0)),
                marks: Cell::new(0),
                noted: Cell::new(false),
                looks: Cell::new(0),
                naps: Cell::new(false),
                spare: Cell::new(0),
                heard: Cell::new(0),
                did: Cell::new(0),
                arm: Cell::new(0),
                came: Cell::new(false),
                from: Cell::new(FAR),
            };
            for &what in does {
                vcpu.does(what);
            }
            vcpu.own().done.store(true, SeqCst);
        }) as Box<dyn FnOnce() + '_>
    });
    run(choice, false, tasks.collect())
}

/// Every order with up to `most` switches, each where nobody needs the CPUs and where others do.
fn all_orders(most: usize, does: &[&[Do]]) {
    for crowded in CROWDED {
        let orders = every(most, |picks| went(does, crowded, Choice::Given(picks)));
        std::println!("{orders} orders");
    }
}

/// To and fro without a timer, so a call that is lost is lost for good. The first waits are for an interrupt, and the
/// others watch.
#[test]
fn a_call_ends_a_wait_whenever_it_comes() {
    let first = [Tell(2), Rest, Tell(2), Rest, Tell(2), Rest, Run(3)];
    let second = [Rest, Tell(1), Rest, Tell(1), Rest, Tell(1), Run(3)];
    all_orders(2, &[&first, &second]);
    assert!(WATCHED.get() > 0, "no short wait had a vCPU watch");
}

/// A lock goes to and fro between two vCPUs. A kick that is lost is lost for good, whether it comes before the wait, as it begins, while the
/// vCPU watches or as it is about to sleep.
#[test]
fn a_kick_ends_a_wait_whenever_it_comes() {
    for (one, other) in [(0, 0), (0, 500), (500, 0), (500, 500), (9, 9)] {
        let first = [
            Give(1),
            Await(one),
            Give(1),
            Await(one),
            Give(1),
            Await(one),
        ];
        let second = [
            Await(other),
            Give(0),
            Await(other),
            Give(0),
            Await(other),
            Give(0),
        ];
        all_orders(2, &[&first, &second]);
    }
}

/// The waiter's timer comes meanwhile, which is masked, and somebody else calls it.
#[test]
fn a_kick_ends_a_wait_beside_a_timer_and_a_call() {
    for least in [0, 40, 500] {
        for timer in [3, 30, 300] {
            let waits = [Timer(timer), Await(least), Await(least)];
            let gives = [Run(20), Give(0), Run(9), Give(0)];
            all_orders(1, &[&waits, &gives, &[Run(15), Call(0)]]);
        }
    }
}

/// Behind such a wait a vCPU is called like any other, whether it runs or waits again.
#[test]
fn a_call_behind_a_wait_for_a_kick_is_heard() {
    for least in [0, 40, 500] {
        let waits = [Await(least), Give(1), Rest, Run(9)];
        let calls = [Give(0), Await(least), Tell(1)];
        all_orders(2, &[&waits, &calls]);
    }
}

/// The wait ends by itself when it is to, whether the vCPU's timer comes before that, is set for later or not at all.
#[test]
fn a_wait_for_a_kick_that_never_comes_ends_in_time() {
    for least in [0, 40, 500] {
        for limit in [3, 90, 700] {
            for timer in [&[][..], &[Timer(20)], &[Timer(2000)]] {
                let waits = [timer, &[Vain(least, limit), Vain(least, limit), Run(3)]].concat();
                all_orders(1, &[&waits, &[Run(15), Call(0), Run(60), Call(0)]]);
            }
        }
    }
}

/// A vCPU is switched on as it goes off, while it watches or as it is about to sleep.
#[test]
fn a_vcpu_that_is_off_hears_that_it_is_switched_on() {
    let first = [On(1), On(1), Sleep, On(1)];
    let second = [Sleep, Sleep, On(0), Sleep];
    all_orders(2, &[&first, &second]);
}

/// The VMM sends no interrupt for a line while another one's is still to be seen, and one vCPU looks at the lines for all.
#[test]
fn a_devices_interrupt_wakes_whom_it_is_for() {
    let raises = [Raise(0), Raise(1), Raise(3), Raise(2), Raise(5), Raise(4)];
    let takes = [Take, Take, Take];
    all_orders(2, &[&takes, &takes, &raises]);
    // The one that looks for all has nothing else to do, or a timer beside it.
    let last = [Timer(5), Rest, Timer(40), Rest, Take];
    all_orders(
        1,
        &[&last, &takes, &[Raise(1), Raise(3), Raise(5), Raise(2)]],
    );
}

/// The timer ends the wait, and the call comes before, while or after the vCPU sees that.
#[test]
fn a_call_at_the_end_of_a_wait_is_heard() {
    for before in 10..60 {
        let waits = [Timer(5), Rest, Timer(20), Rest, Run(40)];
        all_orders(1, &[&waits, &[Timer(before), Rest, Tell(1)]]);
    }
}

#[test]
fn a_timer_that_is_put_off_taken_back_or_napped_over_still_comes() {
    let timers = [5, 50, 90, 400];
    for (one, other) in timers
        .iter()
        .flat_map(|one| timers.map(|other| (*one, other)))
    {
        for between in [Run(1), Off, Nap, Run(70), Rest] {
            let does = [
                Timer(one),
                between,
                Timer(other),
                Nap,
                Rest,
                Timer(one),
                Rest,
                Run(9),
            ];
            all_orders(1, &[&does, &[Run(20), Nap]]);
        }
    }
}

/// Another vCPU's interrupt ends the nap when its own is about to come. That one is then told as well, or comes behind the nap, and in both
/// cases before the vCPU's timer is due. It costs a look at the clock, and neither that timer nor the call is lost by it.
#[test]
fn a_call_at_the_end_of_a_nap_takes_no_timer_away() {
    let then: [&[Do]; 2] = [&[Run(500), Run(500)], &[Rest, Timer(5), Rest, Run(9)]];
    for (naps, then) in [&[Nap][..], &[Nap, Nap]]
        .iter()
        .flat_map(|naps| then.map(|then| (naps, then)))
    {
        let before = EARLY.get();
        for timer in [MOMENT + 5, 2 * MOMENT + 5, 400] {
            let does = [&[Timer(timer)], *naps, then].concat();
            for at in MOMENT / 2..MOMENT + 10 {
                all_orders(1, &[&does, &[Run(at), Tell(1)]]);
            }
        }
        assert!(EARLY.get() > before, "never early: {naps:?}, {then:?}");
    }
}

#[test]
fn short_waits_have_a_vcpu_watch_and_one_long_sleep_ends_that() {
    let after = |waits: &[u64]| {
        let next = |length, &waited| next(length, waited, (LEAST, MOST));
        waits.iter().fold(0, next)
    };
    assert_eq!(after(&[MOST - 1]), LEAST);
    assert_eq!(after(&[0; 9]), MOST);
    assert_eq!(after(&[0, 0, 0, 0, MOST]), MOST / 2);
    assert_eq!(after(&[0, 0, 0, 0, 5 * MOST]), 0);
    assert_eq!(after(&[0, MOST]), 0);
}

#[test]
fn what_can_wait_makes_no_vcpu_deaf() {
    for timer in [5, 40, 400] {
        let wait = [Spare(3), Timer(timer), Rest];
        let first = [&wait[..], &wait, &[Run(3)]].concat();
        let second = [Run(9), Tell(1), Run(9), Tell(1), Tell(1)];
        all_orders(2, &[&first, &second]);
    }
}

/// Three vCPUs at random. Each sets its timer before it waits, so that each wait ends.
#[test]
fn random_histories() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % below
    };
    for _ in 0..100_000 {
        let mut does = || {
            let mut does = Vec::new();
            for _ in 0..random(12) + 2 {
                let most = [4, 40, 400][random(3) as usize];
                let after = 1 + random(most);
                match random(8) {
                    0..3 => does.push(Tell(random(8))),
                    3 => does.push(Timer(after)),
                    4 => does.push([Off, Nap, Spare(3)][random(3) as usize]),
                    5 => does.push(Run(after)),
                    _ => does.extend([Timer(after), Rest]),
                }
            }
            does
        };
        let does = [does(), does(), does()];
        let choice = Choice::Seed {
            state: random(u64::MAX) + 1,
            one_in: [2, 5, 20][random(3) as usize],
            naps: [0, 50][random(2) as usize],
        };
        let crowded = CROWDED[random(4) as usize];
        let run = || went(&[&does[0], &does[1], &does[2]], crowded, choice);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(run)) {
            std::println!("{does:?}, crowded {crowded}");
            resume_unwind(panic);
        }
    }
}
