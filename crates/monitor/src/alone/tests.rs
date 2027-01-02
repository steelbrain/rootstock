//! vCPUs that try such pairs, give up behind the first try, or only store, in every order of their steps that has a few switches, and in random
//! ones. Time goes on with each step.
use core::cell::Cell;
use std::boxed::Box;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::vec::Vec;

use super::{AHEAD, Alone, FIRM, MOST, PRICE, SeqCst, Time, WHOLE};
use crate::orders::turns::{Choice, Ran, every, run, step, wait};

const CPUS: usize = 3;
/// So many steps are 100 us: about as many as a try takes with nobody else on the CPU, so that it is often cut off.
const UNIT: u64 = 40;

#[derive(Clone, Copy, Debug)]
enum Do {
    /// Pairs until one is done.
    Pair,
    /// One pair, and it never tries again.
    GiveUp,
    /// A store in ARM code, behind some other instructions.
    Store,
    /// It waits for a device for twice as long as anybody is kept out at first, and nobody waits for it. Then it stores in ARM code.
    Device,
    /// It is in ARM code all the time until all pairs are done, and whenever it is to come out it hears of that late: after 8 times as long as anybody waits
    /// at first.
    Late,
}
use Do::{Device, GiveUp, Late, Pair, Store};

/// A fault that the histories have to find.
#[derive(Clone, Copy, PartialEq)]
enum Plant {
    None,
    /// Whoever goes in looks whether it is kept out, and says only then that it is inside.
    LooksFirst,
    /// Nobody waits for the others to come out.
    WaitsForNobody,
    /// Whoever could not wait until they were out goes on as if they were.
    WaitsInVain,
    /// The others may end it also while it stores.
    NotFirm,
    /// Whoever comes back from a device goes in as if it had been there all the time.
    ComesBack,
    /// Each try waits for as long as the first one.
    NeverLonger,
}

struct World {
    alone: Alone,
    now: Cell<u64>,
    is_inside: [Cell<bool>; CPUS],
    stores: Cell<u64>,
    /// What `stores` was when all others were out for this one, and its own since.
    were: [Cell<u64>; CPUS],
    /// So many pairs are still to be done, and so often a late one has come out meanwhile.
    pairs: Cell<usize>,
    came_out: Cell<u32>,
    /// Once in so many steps the host has put whoever keeps the others out off its CPU.
    puts_off: u64,
    plant: Plant,
}

impl World {
    fn time(&self) -> Time {
        Time {
            now: self.now.get(),
            unit: UNIT,
        }
    }

    fn step(&self) {
        self.now.set(self.now.get() + 1);
        step();
    }

    fn waits_for(&self, cpu: usize) -> Option<u32> {
        let is_put_off = |_| self.now.get().is_multiple_of(self.puts_off);
        self.alone.waits_for(cpu, self.time(), is_put_off)
    }

    /// One that waits.
    fn wait(&self) {
        self.now.set(self.now.get() + 1);
        wait();
    }

    fn go_in(&self, cpu: usize) {
        if self.plant == Plant::LooksFirst {
            while self.waits_for(cpu).is_some() {
                self.wait();
            }
            self.step();
            self.is_inside[cpu].set(true);
            return;
        }
        self.is_inside[cpu].set(true);
        while self.alone.is_anothers(cpu) {
            self.is_inside[cpu].set(false);
            while self.waits_for(cpu).is_some() {
                self.wait();
            }
            self.step();
            self.is_inside[cpu].set(true);
        }
    }

    /// Whether they are, while it is time for that.
    fn are_out(&self, cpu: usize, goes_on: &dyn Fn() -> bool) -> bool {
        let others = || (0..CPUS).filter(|&other| other != cpu);
        for other in others().filter(|_| self.plant != Plant::WaitsForNobody) {
            self.step();
            while self.is_inside[other].get() {
                if !goes_on() {
                    return self.plant == Plant::WaitsInVain;
                }
                // Longer than a step.
                self.now.set(self.now.get() + UNIT / 8);
                self.wait();
            }
        }
        true
    }

    /// Whether its store was done.
    fn pair(&self, cpu: usize) -> bool {
        self.go_in(cpu);
        // The two loads.
        self.step();
        self.step();
        self.is_inside[cpu].set(false);
        if self.alone.is_kept(cpu) {
            if self.plant == Plant::NotFirm {
                self.alone.whose.fetch_and(!FIRM, SeqCst);
            }
            self.step();
            assert_eq!(
                self.stores.get(),
                self.were[cpu].get(),
                "vCPU {cpu} stores behind another one"
            );
            self.stores.set(self.stores.get() + 1);
            self.alone.done();
            return true;
        }
        let all_out = |goes_on: &dyn Fn() -> bool| {
            let are_out = self.are_out(cpu, goes_on);
            if are_out {
                self.were[cpu].set(self.stores.get());
            }
            are_out
        };
        self.alone
            .keep_others_out(cpu, || self.time(), || 0, all_out);
        if self.plant == Plant::NeverLonger {
            self.alone.longer.store(0, SeqCst);
        }
        false
    }

    fn does(&self, cpu: usize, what: Do) {
        match what {
            Pair => {
                while !self.pair(cpu) {
                    // The others have its CPU for a while, or it would only owe more.
                    self.wait();
                }
                self.pairs.set(self.pairs.get() - 1);
            }
            Late => {
                while self.pairs.get() != 0 {
                    self.go_in(cpu);
                    let mut since = None;
                    while since.is_none_or(|since| self.now.get() - since < 4 * WHOLE * UNIT) {
                        self.now.set(self.now.get() + UNIT / 8);
                        self.wait();
                        if since.is_none() && self.alone.is_anothers(cpu) {
                            since = Some(self.now.get());
                        }
                        if self.pairs.get() == 0 {
                            break;
                        }
                    }
                    self.is_inside[cpu].set(false);
                    self.came_out.set(self.came_out.get() + 1);
                    assert!(self.came_out.get() < 100, "no pair gets done");
                }
            }
            GiveUp => drop(self.pair(cpu)),
            Store | Device => {
                if matches!(what, Device) {
                    (0..2 * WHOLE * UNIT).for_each(|_| self.step());
                }
                if matches!(what, Device) && self.plant == Plant::ComesBack {
                    self.is_inside[cpu].set(true);
                } else {
                    self.go_in(cpu);
                }
                // For longer than anybody waits for it.
                (0..8).for_each(|_| self.step());
                self.stores.set(self.stores.get() + 1);
                // Its own are no matter to its next pair.
                self.were[cpu].set(self.were[cpu].get() + 1);
                self.is_inside[cpu].set(false);
            }
        }
    }
}

fn went(does: [&[Do]; CPUS], plant: Plant, choice: Choice) -> Ran {
    let world = World {
        alone: Alone::new(),
        now: Cell::new(1000),
        is_inside: Default::default(),
        stores: Cell::new(0),
        were: Default::default(),
        pairs: Cell::new(
            (does
                .iter()
                .copied()
                .flatten()
                .filter(|what| matches!(what, Pair)))
            .count(),
        ),
        came_out: Cell::new(0),
        // A try that waits for a late one takes longer than the others.
        puts_off: if does
            .iter()
            .copied()
            .flatten()
            .any(|what| matches!(what, Late))
        {
            1009
        } else {
            11
        },
        plant,
    };
    let tasks = (0..).zip(does).map(|(cpu, list)| {
        let world = &world;
        let task = move || list.iter().for_each(|&what| world.does(cpu, what));
        Box::new(task) as Box<dyn FnOnce() + '_>
    });
    let ran = run(choice, false, tasks.collect());
    let least = does.iter().copied().flatten();
    let least = least.filter(|what| !matches!(what, GiveUp | Late)).count();
    assert!(
        world.stores.get() >= least as u64,
        "each is done in the end"
    );
    ran
}

const HISTORIES: [[&[Do]; CPUS]; 5] = [
    [&[Pair, Pair, Pair], &[Device, Store], &[Device]],
    [&[Pair, Pair], &[Store, Store, Store], &[Store, Store]],
    [&[Pair, Pair], &[Pair, Store], &[Pair]],
    [&[GiveUp, Store, Pair], &[Store, Store], &[Pair, Store]],
    [&[GiveUp], &[GiveUp, Pair], &[Store, GiveUp, GiveUp, Store]],
];

fn seeds(n: u64) -> impl Iterator<Item = Choice> {
    (0..n).map(|n| Choice::Seed {
        state: (n + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
        one_in: [2, 5, 20][n as usize % 3],
        naps: [0, 50][n as usize / 3 % 2],
    })
}

#[test]
fn whoever_is_alone_has_seen_all_stores_and_all_get_done() {
    for does in HISTORIES {
        let orders = every(2, |picks| went(does, Plant::None, Choice::Given(picks)));
        std::println!("{orders} orders");
        seeds(3000).for_each(|choice| drop(went(does, Plant::None, choice)));
    }
}

/// The tries of a pair would fail for good if none waited for longer than the first one.
#[test]
fn pairs_get_done_though_others_come_out_late() {
    const LATE: [[&[Do]; CPUS]; 2] = [
        [&[Pair, Pair, Pair], &[Late], &[]],
        [&[Pair, Store, Pair], &[Late], &[Pair, GiveUp, Late]],
    ];
    for does in LATE {
        seeds(200).for_each(|choice| drop(went(does, Plant::None, choice)));
        let stands = |choice| {
            catch_unwind(AssertUnwindSafe(|| went(does, Plant::NeverLonger, choice))).is_err()
        };
        // Some get done by luck: the others come out for one try and are not back in at the next.
        let many = seeds(12).map(stands).filter(|stands| *stands).count();
        std::println!("{many} of 12 stand");
        assert!(many > 0, "the first wait is long enough here");
    }
}

#[test]
fn each_fault_in_keeping_others_out_is_seen() {
    let is_seen = |does, plant| {
        let goes_wrong =
            |choice| catch_unwind(AssertUnwindSafe(|| went(does, plant, choice))).is_err();
        seeds(3000).any(goes_wrong)
    };
    for plant in [
        Plant::LooksFirst,
        Plant::WaitsForNobody,
        Plant::WaitsInVain,
        Plant::NotFirm,
        Plant::ComesBack,
    ] {
        let seen: Vec<_> = HISTORIES.map(|does| is_seen(does, plant)).into();
        std::println!("{}: {seen:?}", plant as usize);
        assert!(seen.contains(&true), "{}", plant as usize);
    }
}

/// So many cycles in 100 us, as at 3 GHz.
const CYCLES: u64 = 300_000;
const US: u64 = CYCLES / 100;

/// Somebody tries each microsecond while nobody comes out in time: when the others were kept out, in microseconds, and the longest of the last tries.
fn kept_out_in_vain(for_us: u64) -> (Vec<(u64, u64)>, u64) {
    let alone = Alone::new();
    let (now, mut all) = (Cell::new(1), Vec::new());
    while now.get() < for_us {
        let clock = || Time {
            now: CYCLES + now.get() * US,
            unit: CYCLES,
        };
        let began = now.get();
        let never = |goes_on: &dyn Fn() -> bool| {
            while goes_on() {
                now.set(now.get() + 1);
            }
            false
        };
        if alone.keep_others_out(0, clock, || 0, never).is_some() {
            all.push((began, now.get()));
        }
        now.set(now.get() + 1);
    }
    let longest = all.iter().map(|(began, end)| end - began).max();
    (all, longest.unwrap_or(0))
}

#[test]
fn whoever_never_comes_out_is_waited_for_a_small_part_of_the_time() {
    let (all, longest) = kept_out_in_vain(20_000_000);
    assert_eq!(longest, (100 << MOST) / 2);
    // Each time twice as long, and then as long as the longest.
    let lengths = all.iter().map(|(began, end)| end - began);
    assert!(
        lengths
            .clone()
            .take(9)
            .eq([50, 100, 200, 400, 800, 1600, 3200, 6400, 6400]),
        "{all:?}"
    );
    let sum: u64 = lengths.sum();
    assert!(
        (20_000_000 / 100..=20_000_000 / 70).contains(&sum),
        "{sum} us in 20 s"
    );
    // The first second has all the shorter ones.
    let first: u64 = (all.iter().filter(|(began, _)| *began < 1_000_000))
        .map(|(began, end)| end - began)
        .sum();
    assert!(first <= 25_000, "{first} us in the first second");
}

#[test]
fn the_time_that_was_enough_is_kept_and_sinks_where_less_would_do() {
    let alone = Alone::new();
    let (now, own, lost) = (Cell::new(0), Cell::new(0), Cell::new(0));
    // Tries once all is paid for, with others that come out after so many us.
    let try_with = |late: u64| {
        now.set(now.get() + 1_000_000);
        let clock = || Time {
            now: CYCLES + now.get() * US,
            unit: CYCLES,
        };
        let come_out = |goes_on: &dyn Fn() -> bool| {
            let end = now.get() + late;
            while now.get() < end && goes_on() {
                now.set(now.get() + 1);
            }
            lost.set(lost.get() + own.get() * US);
            now.get() == end
        };
        let (_, are_out) = alone
            .keep_others_out(0, clock, || lost.get(), come_out)
            .expect("nothing is owed");
        if are_out {
            // Others may end it 100 us later, as they may at first.
            let at = |us| Time {
                now: CYCLES + (now.get() + us) * US,
                unit: CYCLES,
            };
            assert!(alone.waits_for(1, at(49), |_| false).is_some() && alone.is_anothers(1));
            assert!(alone.is_kept(0));
            alone.done();
        }
        (are_out, alone.longer.load(SeqCst))
    };
    // On a sound host nothing changes.
    assert_eq!([3, 40, 12, 49].map(&try_with), [(true, 0); 4]);
    assert_eq!([180; 3].map(&try_with), [(false, 1), (false, 2), (true, 2)]);
    assert_eq!([180; 3].map(&try_with), [(true, 2); 3]);
    // This vCPU had no CPU itself for most of it, which says nothing of the others.
    own.set(350);
    assert_eq!(try_with(400), (false, 2));
    own.set(0);
    // Where 50 of its 200 us are enough it is halved.
    assert_eq!(
        [49, 24, 3].map(&try_with),
        [(true, 1), (true, 0), (true, 0)]
    );
}

/// Somebody asks each microsecond and never gets anything done, and another one goes in as soon as it may. When it was kept out, in microseconds.
fn kept_out(for_us: u64, from: u64) -> Vec<(u64, u64)> {
    let alone = Alone::new();
    let (mut since, mut all) = (None, Vec::new());
    for us in 0..for_us {
        let time = Time {
            now: from + us * US,
            unit: CYCLES,
        };
        let is_out = alone.waits_for(1, time, |_| false).is_some() && alone.is_anothers(1);
        match since {
            None if is_out => since = Some(us),
            Some(began) if !is_out => {
                all.push((began, us));
                since = None;
            }
            _ => {}
        }
        // Which begins behind this look, so the next one is the first that finds it.
        alone.begin(0, time, 0);
    }
    all
}

#[test]
fn whoever_gets_nothing_done_keeps_the_others_out_for_a_twentieth_of_any_10_ms_at_most() {
    const LOOKED_AT: u64 = 10_000;
    // From a counter whose highest bits change meanwhile, too.
    for from in [CYCLES, (1 << 56) - 20 * LOOKED_AT * US] {
        let all = kept_out(10 * LOOKED_AT, from);
        assert!(all.iter().all(|(began, end)| end - began <= 100), "{all:?}");
        for &(first, _) in &all {
            let within = all
                .iter()
                .filter(|(began, _)| (first..first + LOOKED_AT).contains(began));
            let sum: u64 = within.map(|(began, end)| end - began).sum();
            assert!(sum <= LOOKED_AT / 20, "{sum} us from {first} on");
        }
        let sum: u64 = all.iter().map(|(began, end)| end - began).sum();
        let whole = 10 * LOOKED_AT;
        assert!((whole / 50..=whole / 35).contains(&sum), "{sum} us in all");
    }
}

/// On a busy host most tries end as the vCPU has no CPU any more. They cost by the time that they took, so a program gets through soon, and the others
/// have what they lose bounded as before, with the way out and back for each.
#[test]
fn whoever_has_no_cpu_any_more_pays_for_the_time_that_it_took() {
    const LOOKED_AT: u64 = 10_000;
    for (cut_off, late) in [
        (2, false),
        (20, false),
        (90, false),
        (20, true),
        (120, true),
    ] {
        let alone = Alone::new();
        let now = Cell::new(0);
        let clock = || Time {
            now: CYCLES + now.get() * US,
            unit: CYCLES,
        };
        let mut all = Vec::new();
        while now.get() < 20 * LOOKED_AT {
            let began = now.get();
            let come_out = |_: &dyn Fn() -> bool| {
                now.set(now.get() + if late { 45 } else { 0 });
                true
            };
            if alone.keep_others_out(0, clock, || 0, come_out).is_some() {
                now.set(began + cut_off.max(now.get() - began));
                assert!(alone.waits_for(1, clock(), |_| true).is_some());
                assert!(!alone.is_anothers(1), "it has no CPU");
                all.push((began, now.get()));
            }
            now.set(now.get() + 1);
        }
        for &(first, _) in &all {
            let within = all
                .iter()
                .filter(|(began, _)| (first..first + LOOKED_AT).contains(began));
            let lost: u64 = within.map(|(began, end)| end - began + 10).sum();
            // Where the others need nearly all of the time to come out, each try has more behind it.
            let most = LOOKED_AT / if late { 14 } else { 20 } + 10;
            assert!(
                lost <= most,
                "{lost} us from {first} on, cut off after {cut_off}"
            );
        }
        let tries = all.len() as u64;
        let least = 20 * LOOKED_AT / (40 * (cut_off.max(45 * u64::from(late)) + 10));
        assert!(
            tries >= least,
            "{tries} of {least}, cut off after {cut_off}"
        );
    }
}

#[test]
fn whoever_gets_something_done_may_go_on() {
    let alone = Alone::new();
    for n in 0..1000 {
        let time = Time {
            now: CYCLES + n,
            unit: CYCLES,
        };
        assert!(alone.begin(0, time, 0).is_some());
        assert!(alone.is_kept(0));
        alone.done();
    }
}

/// A machine that goes on elsewhere may find a counter that is far behind.
#[test]
fn a_counter_that_was_set_back_keeps_nobody_out() {
    let alone = Alone::new();
    let at = |now| Time { now, unit: CYCLES };
    let late = 1 << 50;
    for _ in 0..=AHEAD / PRICE {
        let word = alone.begin(0, at(late), 0).expect("nothing is owed");
        assert!(alone.end(word));
    }
    assert_eq!(alone.begin(0, at(late), 0), None, "too much is owed");
    assert!(alone.begin(0, at(CYCLES), 0).is_some());
    // The next one was in the middle of it.
    let alone = Alone::new();
    assert!(alone.begin(0, at(late), 0).is_some());
    assert_eq!(alone.waits_for(1, at(CYCLES), |_| false), Some(0));
    assert_eq!(alone.waits_for(1, at(CYCLES), |_| false), None);
}

#[test]
fn nobody_waits_for_one_that_has_no_cpu_but_for_a_store_that_has_begun() {
    let alone = Alone::new();
    let at = |now| Time { now, unit: CYCLES };
    assert!(alone.begin(0, at(CYCLES), MOST).is_some());
    assert_eq!(alone.waits_for(1, at(CYCLES), |_| false), Some(0));
    assert!(alone.is_anothers(1), "it has a CPU");
    assert_eq!(alone.waits_for(1, at(CYCLES), |other| other == 0), Some(0));
    assert!(!alone.is_anothers(1), "it has none");
    let word = alone.begin(0, at(CYCLES + 1), 0);
    assert!(alone.end(word.expect("which was no fault of its own")));
    let late = CYCLES * 10_000;
    assert!(alone.begin(0, at(late), 0).is_some());
    assert!(alone.is_kept(0));
    assert_eq!(alone.waits_for(1, at(late), |_| true), Some(0));
    assert!(alone.is_anothers(1), "it stores");
}
