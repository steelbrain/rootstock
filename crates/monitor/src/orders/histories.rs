//! What the vCPUs do: histories that were wrong once, or would be if one step of the code were left out, and random
//! ones. [`orders`](super) says how to run them for longer.
//!
//! **A fault that no history had found**, but a reader or somebody's luck, gets a line at [`random_of_shapes`]: all that has to come together for
//! it. And there has to be a history that has it all, or a shape there that often does.
use core::cell::Cell;
use core::ops::Range;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::string::String;
use std::time::{Duration, Instant};
use std::vec::Vec;

use super::guest::{
    All, Do, EVENTS, Event, HELPS, History, KERNEL_FRAME, KERNEL_TABLE, KERNEL_UNITS, Went, run,
};
use super::tlb::{
    Drop, KERNEL, KERNEL_ROOT, OFF, PAGE, PAGES, PART, PARTS, Program, ROW, block, page,
    page_of_row, table, unused,
};
use super::turns::{Choice, EVERYBODY_WAITS, Ran, every};
use Do::{
    Await, Back, Bl, Branch, Call, Code, Dsb, KernelBl, KernelRet, Loop, Met, Ret, Run, Sleep,
    Split, Start, Stops, Tell, Tlbi, Unkept, Write,
};

const GLOBAL: bool = true;

/// First tables of programs, tables of the last level, and frames of code.
const fn root(n: u64) -> u64 {
    0x100_0000 + n * PAGE
}
const fn last(n: u64) -> u64 {
    0x200_0000 + n * PAGE
}
const fn frame(n: u64) -> u64 {
    0x300_0000 + n * PAGE
}

/// What a [`block`] leads to.
const LARGE: u64 = 0x800_0000;

/// The entry that leads to a table of the last level, or none.
const fn to(part: Option<u64>) -> u64 {
    match part {
        Some(n) => table(last(n)),
        None => 0,
    }
}

/// Programs, each with the numbers of its tables of the last level. Those have pages from a frame of their own on.
fn tables(programs: &[&[Option<u64>]], global: bool) -> BTreeMap<u64, u64> {
    let mut words = BTreeMap::new();
    for (program, parts) in (0..).zip(programs) {
        for (at, &part) in (0..).zip(*parts) {
            words.insert(root(program) + at * 8, to(part));
            for (part, n) in part
                .into_iter()
                .flat_map(|part| (0..PAGES).map(move |n| (part, n)))
            {
                words.insert(last(part) + n * 8, page(frame(part * PAGES + n), global));
            }
        }
    }
    words
}

std::thread_local! {
    /// In how many orders the history at work has had each [`Event`].
    static HAD: Cell<[u32; EVENTS]> = const { Cell::new([0; EVENTS]) };
}

/// Runs a history in this order, or says what is wrong.
fn went(history: &History, choice: Choice, all_are_few: bool) -> Result<Ran, String> {
    match catch_unwind(AssertUnwindSafe(|| run(history, choice, all_are_few))) {
        Ok(Went { ran, events }) => {
            HAD.set(core::array::from_fn(|at| {
                HAD.get()[at] + (events >> at & 1)
            }));
            Ok(ran)
        }
        Err(panic) => Err(match panic.downcast::<String>() {
            Ok(text) => *text,
            Err(panic) => panic.downcast_ref::<&str>().map_or("?", |text| text).into(),
        }),
    }
}

/// What a history is to have in one of its orders at least. One that never has it holds nothing, whatever its name says.
fn needs(history: &History) -> impl Iterator<Item = Event> {
    let any = |of: &dyn Fn(&Do) -> bool| history.cpus.iter().flat_map(|cpu| &cpu.1).any(of);
    let is_told = |does: &Do| match does {
        // Of a line that is as it was nothing goes.
        Tlbi(Drop::Line(frame), _) => any(&|does| matches!(does, Code(its) if its == frame)),
        Tlbi(_, All::Cpus) => true,
        _ => false,
    };
    // Its `dsb` has others to wait for.
    let waits = history.cpus.iter().any(|(_, list)| {
        let mut behind = list.iter().skip_while(|does| !is_told(does));
        behind.any(|does| matches!(does, Dsb))
    });
    let changes = any(&|does| matches!(does, Write(..) | Code(_) | Tlbi(_, All::Cpus)));
    let regions = any(&|does| matches!(does, Do::Region(_) | Do::Wide(_)));
    let others = history.cpus.len() > 1;
    let helps = regions && history.cpus.iter().any(|cpu| cpu.0 == HELPS);
    let needs = [
        (Event::Other, true),
        (Event::Waits, waits && others),
        (Event::Overtaken, changes && others),
        (Event::InRegion, regions),
        (Event::Stopped, any(&|does| matches!(does, Stops)) && others),
        (Event::Met, any(&|does| matches!(does, Met))),
        (
            Event::Refused,
            helps && any(&|does| matches!(does, Code(_))),
        ),
    ];
    needs
        .into_iter()
        .filter_map(|(event, is_so)| is_so.then_some(event))
}

/// How many random orders each history gets, unless `ORDERS` in the environment says another number, as a landing does for a change that touches
/// none of `order-tests.paths`. The fault that needed most so far was found from all of 60 beginnings within 2,000, from 53 within 1,000, and
/// from 19 within 200.
fn orders() -> u64 {
    number("ORDERS").unwrap_or(3000)
}

/// Each event that it [needs] has to come several times: with an average of one or two in all [`orders`], other random numbers would
/// have none. So where one is seldom it gets more orders until it has, and only one that never comes, or next to never, uses them up.
#[track_caller]
fn assert_had(history: &History, lacks: &[Event]) {
    const LEAST: u32 = 5;
    const MORE: u64 = 497_000;
    let needs: Vec<_> = needs(history)
        .filter(|event| !lacks.contains(event))
        .collect();
    let mut more = 0;
    while let Some(event) = needs
        .iter()
        .find(|&&event| HAD.get()[event as usize] < LEAST)
    {
        let count = HAD.get()[*event as usize];
        assert!(
            more < MORE,
            "{event:?} in only {count} of {} orders of {history:#x?}",
            orders() + more
        );
        try_orders(history, orders() + more, 100);
        more += 100;
    }
}

fn seed(number: u64) -> Choice {
    Choice::Seed {
        state: (number + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15),
        one_in: [2, 5, 20, 60, 20, 60, 200, 200][number as usize % 8],
        naps: [0, 0, 0, 0, 50, 20, 10, 40][number as usize % 8],
    }
}

/// Some order in which it goes wrong, by a number of [`seed`].
fn search(history: &History, mut orders: Range<u64>) -> Option<(u64, String)> {
    orders.find_map(|number| Some((number, went(history, seed(number), false).err()?)))
}

/// The history without the steps that the fault does not need, as far as that is found in some seconds. One where everybody
/// waits since a step is gone has another fault: so where they do, no step goes that others [wait for](Do::Await).
fn shrink(mut history: History, mut fault: (u64, String)) -> String {
    let waits = |why: &str| why.contains(EVERYBODY_WAITS);
    let first = waits(&fault.1);
    let end = Instant::now() + Duration::from_secs(5);
    let mut again = true;
    while core::mem::take(&mut again) {
        for cpu in 0..history.cpus.len() {
            let mut at = 0;
            while at < history.cpus[cpu].1.len() && Instant::now() < end {
                if first && matches!(history.cpus[cpu].1[at], Tell | Start) {
                    at += 1;
                    continue;
                }
                let mut smaller = history.clone();
                smaller.cpus[cpu].1.remove(at);
                let still = search(&smaller, 0..100);
                if let Some(still) = still.filter(|still| waits(&still.1) == first) {
                    (history, fault, again) = (smaller, still, true);
                } else {
                    at += 1;
                }
            }
        }
    }
    std::format!("order {}: {}\n{history:#x?}", fault.0, fault.1)
}

/// What the environment has for a name.
fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// The code in a frame was written by the kernel, or by a program.
fn recall(random: &mut Random, frame: u64) -> Drop {
    let of = if random.one_in(2) {
        Drop::Line
    } else {
        Drop::Code
    };
    of(frame)
}

/// The history; where code is written, the same with each `ic ivau` as EL0's; and where a vCPU goes to other programs, the same with units
/// that do that by themselves.
fn both_ways(history: &History) -> impl Iterator<Item = History> {
    let mut by_lines = history.clone();
    let mut any = false;
    for does in by_lines.cpus.iter_mut().flat_map(|cpu| &mut cpu.1) {
        if let Tlbi(drop, _) = does
            && let Drop::Code(frame) = *drop
            && frame != KERNEL_FRAME
        {
            (*drop, any) = (Drop::Line(frame), true);
        }
    }
    let mut by_units = history.clone();
    let mut goes = false;
    for does in by_units.cpus.iter_mut().flat_map(|cpu| &mut cpu.1) {
        if let Do::Program(to) = *does
            && to != OFF
        {
            (*does, goes) = (Do::Switch(to), true);
        }
    }
    let others = [(any, by_lines), (goes, by_units)];
    let others = others
        .into_iter()
        .filter_map(|(any, one)| any.then_some(one));
    [history.clone()].into_iter().chain(others)
}

std::thread_local! {
    /// Which part of a test this thread runs, of how many, and how many histories the test has come to.
    static SHARE: Cell<(u32, u32, u32)> = const { Cell::new((0, 1, 0)) };
}

/// Tests whose histories take minutes together, as several: each part has some of the histories. One of a minute on a machine of its own ran into its
/// limit of ten on a full one, and nothing that runs the tests on several machines is quicker than its longest.
macro_rules! in_parts {
    ($test:ident of $of:literal: $($name:ident $part:literal)*) => {$(
        #[test]
        fn $name() {
            SHARE.set(($part - 1, $of, 0));
            $test();
            let (.., come) = SHARE.replace((0, 1, 0));
            assert!(come >= $of, "{come} histories for {} parts", $of);
        }
    )*};
}

/// Whether the history that a test comes to now is for the part that runs. By the sum of its number's digits, as every second or third one
/// would be the same case of a loop each time.
fn is_for_this_part() -> bool {
    let (part, of, number) = SHARE.get();
    SHARE.set((part, of, number + 1));
    let digits =
        core::iter::successors(Some(number), |&rest| (rest > 0).then_some(rest / of.max(2)));
    of == 1 || digits.map(|rest| rest % of).sum::<u32>() % of == part
}

/// All orders with one switch or none, with [one page as many](super::turns::few) and without, and random ones: some thousands, or for as
/// many seconds as the environment says.
#[track_caller]
fn hold(history: &History) {
    hold_without(&[], history);
}

/// The same for a history that has none of these [events](needs) in any order, or [too seldom](assert_had) to count on it.
#[track_caller]
fn hold_without(lacks: &[Event], history: &History) {
    if !is_for_this_part() {
        return;
    }
    for history in both_ways(history) {
        hold_this(lacks, &history);
    }
}

#[track_caller]
fn hold_this(lacks: &[Event], history: &History) {
    HAD.take();
    // Where nobody asks what is few, both ways are the same.
    let few_asked = Cell::new(true);
    for all_are_few in [false, true].into_iter().filter(|_| few_asked.get()) {
        few_asked.set(false);
        let orders = every(1, |picks| {
            let ran = went(history, Choice::Given(picks.clone()), all_are_few);
            let ran = ran.unwrap_or_else(|why| {
                panic!("{why}\n{picks:?}, all few: {all_are_few}, of {history:#x?}")
            });
            few_asked.set(few_asked.get() || ran.few_asked);
            ran
        });
        assert!(orders > 10, "{orders} orders");
    }
    try_some(history);
    assert_had(history, lacks);
}

/// The same with branches that may have guesses, if it has any branch.
fn branching(history: &History) -> Option<History> {
    let mut history = history.clone();
    let mut has_any = false;
    for step in history.cpus.iter_mut().flat_map(|cpu| &mut cpu.1) {
        if let Run(to) = *step {
            (*step, has_any) = (Branch(to), true);
        }
    }
    has_any.then_some(history)
}

/// Some thousand random orders, and more while there is time: also alone, for what takes so many steps that one switch at each is too much. The
/// environment says which, so that each run tries others.
#[track_caller]
fn hold_some(history: &History) {
    hold_some_without(&[], history);
}

#[track_caller]
fn hold_some_without(lacks: &[Event], history: &History) {
    if !is_for_this_part() {
        return;
    }
    for history in both_ways(history) {
        HAD.take();
        try_some(&history);
        assert_had(&history, lacks);
    }
}

fn try_some(history: &History) {
    try_these(history);
    if let Some(history) = branching(history) {
        try_these(&history);
    }
}

fn try_these(history: &History) {
    let end = Instant::now() + Duration::from_secs(number("ORDERS_SECONDS").unwrap_or(0));
    let mut first = 0;
    while first < orders() || Instant::now() < end {
        try_orders(history, first, 100);
        first += 100;
    }
}

/// So many random orders, from the one with this number on.
fn try_orders(history: &History, first: u64, count: u64) {
    let from = number("ORDERS_FIRST").unwrap_or(0) << 32;
    let first = from + first;
    if let Some(fault) = search(history, first..first + count) {
        let (order, first) = (fault.0 - from, from >> 32);
        let smaller = shrink(history.clone(), fault);
        panic!("ORDERS_FIRST={first} goes wrong at its order {order}, and in short:\n{smaller}");
    }
}

/// Every order in which the vCPUs take turns as `order` says, from [`Start`] on: one after the other for so many steps, of
/// `(each, most)` every `each` up to `most`, with 0 as far as it gets, and the last ones too. For what takes several stops at the right
/// places. What [`Start`] tells is what the others have to wait for.
///
/// Each goes on to [`FURTHER`] times as many as `most`, unless it has come to its end by then, or waits.
#[track_caller]
fn hold_stops(history: &History, order: &[(usize, usize, usize)], last: &[usize]) {
    // Each way by itself, as one with three stops takes minutes.
    for history in both_ways(history).filter(|_| is_for_this_part()) {
        HAD.take();
        hold_stops_of_this(&history, order, last);
    }
}

/// `most` was enough when the history was written. Steps come with the code, and a place that takes two stops moved behind that without a word: the
/// history of 29 December no longer found its fault. 66 plans ended before their vCPUs did by then. All histories with this took 414 s in place of
/// 383, as a plan stops where there is nothing more.
const FURTHER: usize = 4;

#[track_caller]
fn hold_stops_of_this(history: &History, order: &[(usize, usize, usize)], last: &[usize]) {
    // It is this one's turn then, and at the end of its step the first one's.
    let starts = |(_, list): &(Program, Vec<Do>)| list.iter().any(|does| matches!(does, Start));
    let starts = history.cpus.iter().position(starts);
    let starts = starts.expect("one of them starts");
    let starts = (starts != order[0].0).then_some((starts, 1));
    let shortest = |&(_, each, _): &(usize, usize, usize)| if each == 0 { usize::MAX } else { 1 };
    let mut lengths: Vec<_> = order.iter().map(shortest).collect();
    // Whether more steps made another order, since those before in the list began anew.
    let mut cut = vec![false; order.len()];
    loop {
        let stops = order.iter().zip(&lengths).map(|(of, &steps)| (of.0, steps));
        let last = last.iter().map(|&cpu| (cpu, usize::MAX));
        let plan: VecDeque<_> = starts.into_iter().chain(stops).chain(last).collect();
        for all_are_few in [false, true] {
            match went(history, Choice::Plan(plan.clone()), all_are_few) {
                // Both ways are the same.
                Ok(ran) => {
                    let its = ran.cut.iter().skip(starts.iter().count());
                    cut.iter_mut().zip(its).for_each(|(cut, its)| *cut |= its);
                    if !ran.few_asked {
                        break;
                    }
                }
                Err(why) => panic!("{why}\n{plan:?}, all few: {all_are_few}, of {history:#x?}"),
            }
        }
        let more = (0..order.len()).find(|&at| {
            let (_, each, most) = order[at];
            let cut = core::mem::take(&mut cut[at]) && each != 0;
            if cut && lengths[at] + each <= most * FURTHER {
                lengths[at] += each;
                return true;
            }
            lengths[at] = if each == 0 { usize::MAX } else { 1 };
            false
        });
        if more.is_none() {
            let mut meets = needs(history)
                .filter(|event| matches!(event, Event::Waits | Event::Overtaken))
                .peekable();
            assert!(
                meets.peek().is_none() || meets.any(|event| HAD.get()[event as usize] != 0),
                "nobody meets anybody in these orders"
            );
            return;
        }
    }
}

const A: Program = (1, root(0));
const B: Program = (2, root(1));
const C: Program = (3, root(2));

const EVERYWHERE: All = All::Cpus;
/// `TLBI VAAE1IS` and its kin.
fn all_at(va: u64, all: All) -> Do {
    let drop = Drop::Page {
        va,
        asid: None,
        last: false,
    };
    Tlbi(drop, all)
}

/// The page at an address, for an ASID or all.
const fn page_of(va: u64, asid: Option<u16>, last: bool) -> Drop {
    Drop::Page { va, asid, last }
}

#[test]
fn a_page_that_is_taken_away_is_left() {
    for (global, all) in [
        (false, EVERYWHERE),
        (GLOBAL, EVERYWHERE),
        (GLOBAL, All::Here),
    ] {
        hold(&History {
            words: tables(&[&[Some(0)]], global),
            cpus: vec![
                (A, vec![Run(0), Run(PAGE), Loop(PAGE)]),
                (
                    A,
                    vec![
                        Run(PAGE),
                        Write(last(0) + 8, page(frame(9), global)),
                        Dsb,
                        all_at(PAGE, all),
                        Dsb,
                        Run(PAGE),
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// Nobody waits for a vCPU that looks where a page is. That is nowhere any more, but the vCPU has asked for it before. The table that it has
/// just come to is given up meanwhile, by a `TLBI` for an address of it that never had code, so there is nothing to tell of that. Then its
/// memory is another table, which has the page at the same place, and that is not for this program.
#[test]
fn who_looks_while_a_table_becomes_another_ones_looks_again() {
    let goes = [
        Run(0),
        Start,
        Write(last(0), 0),
        Dsb,
        Tlbi(page_of(0, Some(1), true), EVERYWHERE),
        Dsb,
        // The other one begins to look within these.
        Dsb,
        Dsb,
        Dsb,
        Dsb,
    ];
    let becomes = [
        Write(root(0), to(Some(2))),
        Dsb,
        Tlbi(page_of(3 * PAGE, Some(1), false), EVERYWHERE),
        Dsb,
        Write(last(0), page(frame(0), false)),
        Dsb,
    ];
    let history = History {
        words: tables(&[&[Some(0)]], false)
            .into_iter()
            .chain([(last(2), page(frame(8), false))])
            .collect(),
        cpus: vec![
            (A, [&goes[..], &becomes].concat()),
            (A, [&[Await(1)][..], &[Run(0); 4]].concat()),
        ],
        units: 32,
    };
    hold(&history);
    // The second one has asked for the page after some 80 steps, and 25 more are left until it looks. The first one has taken it away after 140,
    // and then is among its waits for 380.
    hold_stops(
        &history,
        &[(1, 10, 111), (0, 150, 451), (1, 1, 60)],
        &[0, 1],
    );
}

/// A vCPU has lost its mark, and finds that its table says of all pages what it said before. While it looks, one of them changes, and
/// what tells of that takes no mark from it, as it has none.
#[test]
fn who_finds_its_table_as_it_was_hears_of_a_change_meanwhile() {
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    let many = |count| Drop::Pages {
        va: 0,
        count,
        asid: Some(1),
    };
    let runs = [Run(0), Run(PAGE)];
    // The second time it looks at each page, and knows what the table says from then on.
    let begins = [&runs[..], &[Tell, Await(2)], &runs, &[Tell, Await(4)]].concat();
    let all = [Tlbi(Drop::All, EVERYWHERE), Dsb];
    for global in [false, GLOBAL] {
        // Of a whole table, all vCPUs may have again what it says as before.
        let ranges = [PAGES, PART / PAGE].map(many);
        for drop in [Drop::Asid(1), Drop::All, its].into_iter().chain(ranges) {
            if global && matches!(drop, Drop::Asid(_)) {
                continue;
            }
            let changes = [
                Start,
                Write(last(0), page(frame(9), global)),
                Dsb,
                Tlbi(drop, EVERYWHERE),
                Dsb,
            ];
            let history = History {
                words: tables(&[&[Some(0)], &[None], &[None]], global),
                cpus: vec![
                    (A, [&begins[..], &runs, &[Dsb], &runs].concat()),
                    (
                        C,
                        [&[Await(1)], &all[..], &[Tell, Await(3)], &all, &changes].concat(),
                    ),
                ],
                units: 32,
            };
            hold(&history);
            hold_stops(&history, &[(0, 1, 120)], &[1, 0]);
        }
    }
}

/// Each unit's branch has gone to the other one before, and has a guess.
#[test]
fn a_guess_leads_to_no_page_that_was_taken_away() {
    let there = [Branch(PAGE), Branch(0)];
    for (global, drop) in [
        (false, all_at(PAGE, EVERYWHERE)),
        (GLOBAL, all_at(PAGE, EVERYWHERE)),
        (false, all_at(PAGE, All::Here)),
        // The branch's own page.
        (false, all_at(0, EVERYWHERE)),
        (GLOBAL, Tlbi(Drop::All, EVERYWHERE)),
    ] {
        let change = [
            Write(last(0) + 8, page(frame(9), global)),
            Dsb,
            drop,
            all_at(PAGE, EVERYWHERE),
            Dsb,
        ];
        let runs = [there; 2].concat();
        hold(&History {
            words: tables(&[&[Some(0)]], global),
            cpus: vec![
                (A, [&runs[..], &there, &[Loop(0)]].concat()),
                (A, [&runs[..], &change, &runs].concat()),
            ],
            units: 32,
        });
    }
}

/// A page with a branch that has guesses falls asleep, and wakes for another program: at the same address, where that has other pages
/// beside it, or at another one, where that has the same pages as far from each other. There it goes to the address that was guessed before
/// as well.
#[test]
fn a_branch_with_guesses_is_right_for_the_next_program() {
    let went = [Branch(0), Branch(PAGE), Branch(0), Branch(PAGE), Branch(0)];
    let same = {
        let mut words = tables(&[&[Some(0)], &[Some(1)]], false);
        words.insert(last(1), page(frame(0), false));
        (words, went.to_vec())
    };
    let moved = {
        let mut words = tables(&[&[Some(0)], &[Some(1), Some(2)]], false);
        words.insert(last(2), page(frame(0), false));
        words.insert(last(2) + 8, page(frame(1), false));
        let to = [0, PAGE, 0].map(|at| Branch(PART + at));
        (words, [&to[..], &[Branch(PAGE)], &to].concat())
    };
    let ics = [0, 1].map(|n| Tlbi(Drop::Code(frame(n)), EVERYWHERE));
    let ends = [Write(root(0), 0), Dsb, Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    for (words, its) in [same, moved] {
        for (sleeps, last) in [
            (&[ics[0], Dsb][..], Branch(PAGE)),
            (&ics, Branch(PAGE)),
            (&ends, Tell),
        ] {
            // A program that ends does nothing meanwhile.
            let lacks = if matches!(last, Tell) {
                &[Event::Overtaken][..]
            } else {
                &[]
            };
            hold_without(
                lacks,
                &History {
                    words: words.clone(),
                    cpus: vec![
                        (A, [&went[..], &[Tell, last]].concat()),
                        (B, [&[Await(1)], sleeps, &[Dsb], &its].concat()),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// A vCPU stands behind the comparison of a guess, and another one has its unit go: the code is another, or others need the room. Then what
/// comes next has the memory: the same page again, with guesses of its own, or gates.
#[test]
fn who_is_in_a_guess_whose_unit_goes_is_let_out() {
    let goes = [Branch(0), Branch(PAGE)].repeat(3);
    let again = [
        Branch(0),
        Branch(2 * PAGE),
        Branch(0),
        Branch(PART),
        Branch(0),
    ];
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let changes = [&[Code(frame(0)), Dsb, ic][..], &again, &[Dsb], &again].concat();
    let needs = (0..12).map(|n| Branch(PART + n * 4)).collect();
    // Only the first one has other code there than before. Both are in code nearly all the time, so few orders have a change that comes
    // while one of them looks for it.
    let same = &[Event::Other][..];
    for (its, units, lacks) in [
        (changes, 32, &[Event::Overtaken][..]),
        (needs, 6, same),
        (again.repeat(3), 4, same),
    ] {
        hold_without(
            lacks,
            &History {
                words: tables(&[&[Some(0), Some(1)]], false),
                cpus: vec![
                    (A, [&goes[..], &[Tell], &goes].concat()),
                    (A, [&[Await(1)], &its[..]].concat()),
                ],
                units,
            },
        );
    }
}

/// Two vCPUs take the same branch at once, so one may be where the other writes a guess.
#[test]
fn a_guess_is_written_before_anybody_is_led_there() {
    let goes = |to: [u64; 2]| to.map(|to| [Branch(to), Branch(0)]).concat().repeat(2);
    // Nothing changes.
    hold_without(
        &[Event::Other],
        &History {
            words: tables(&[&[Some(0), Some(1)]], false),
            cpus: vec![(A, goes([PAGE, PART])), (A, goes([PART, 2 * PAGE]))],
            units: 32,
        },
    );
}

/// The kernel writes an entry, and before its `TLBI` a program finds the new page: it comes to the run that has the old one still. A vCPU
/// that knows that run by its table looks at what is new there. That says nothing of the old page, and once the `TLBI` is done the
/// table is no word for a run that has it.
#[test]
fn who_knows_a_run_by_its_table_does_not_find_two_pages_by_one_entry() {
    let its = page_of(0, Some(1), true);
    let many = Drop::Pages {
        va: 0,
        count: PAGES,
        asid: Some(1),
    };
    let runs = [Run(0), Run(PAGE)];
    for drop in [its, many] {
        // Two programs with one table.
        let mut words = tables(&[&[Some(0)], &[None], &[None]], GLOBAL);
        words.insert(root(2), to(Some(0)));
        let knows = [&runs[..], &[Tell, Await(2)], &runs, &[Tell, Await(6)]];
        let looks = [Run(PAGE), Tell, Await(8), Run(PAGE), Run(0)];
        // At a word that nobody has gone to, so it walks, with the run's mark.
        let finds = [Await(3), Run(PAGE), Tell, Await(5), Run(8), Tell];
        hold(&History {
            words,
            cpus: vec![
                (A, [&knows.concat()[..], &looks].concat()),
                (C, finds.to_vec()),
                (
                    B,
                    vec![
                        Await(1),
                        Tlbi(Drop::All, EVERYWHERE),
                        Dsb,
                        Tell,
                        Await(4),
                        Write(last(0), page(frame(9), GLOBAL)),
                        Dsb,
                        Tell,
                        Await(7),
                        Tlbi(drop, EVERYWHERE),
                        Dsb,
                        Tell,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// No `dsb` waits for a vCPU that is out of translated code: on its way to a unit that it has found, asleep, or at EL1
/// for something else that the monitor does. From there it goes back to EL0 by itself.
#[test]
fn who_was_out_while_a_dsb_passed_goes_into_nothing_that_went() {
    for (drop, out) in [
        (all_at(PAGE, EVERYWHERE), Dsb),
        (all_at(PAGE, EVERYWHERE), Sleep(1)),
        (all_at(PAGE, All::Here), Dsb),
        // The kernel's code goes as well, in which it is asleep.
        (Tlbi(Drop::All, EVERYWHERE), Sleep(1)),
    ] {
        hold(&History {
            words: tables(&[&[Some(0)]], GLOBAL),
            cpus: vec![
                (A, vec![Run(0), Run(PAGE), out, Run(PAGE), Run(0)]),
                (
                    A,
                    vec![
                        Run(PAGE),
                        Write(last(0) + 8, page(frame(9), GLOBAL)),
                        Dsb,
                        drop,
                        Dsb,
                        Tell,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// A vCPU stays in one unit and goes on in it after each interrupt. The first change has it interrupted, and the second
/// one's `dsb` may pass before it is back in.
#[test]
fn who_is_out_of_a_loop_while_a_dsb_passes_does_not_go_on_in_it() {
    let change = |va: u64, to: u64| {
        let entry = Write(last(0) + va / PAGE * 8, page(frame(to), GLOBAL));
        [entry, Dsb, all_at(va, EVERYWHERE), Dsb]
    };
    hold(&History {
        words: tables(&[&[Some(0)]], GLOBAL),
        cpus: vec![
            (A, vec![Run(0), Loop(0)]),
            (A, [change(PAGE, 9), change(0, 8)].concat()),
        ],
        units: 32,
    });
}

/// Nobody else has had the program, so a `TLBI` for one vCPU will do.
#[test]
fn a_page_that_was_another_before_a_vcpu_first_came_is_looked_at() {
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(0)], &[None]], GLOBAL),
        cpus: vec![
            (C, vec![Await(1), Do::Program(A), Run(0)]),
            (
                A,
                vec![
                    Run(0),
                    Write(last(0), page(frame(9), GLOBAL)),
                    Dsb,
                    all_at(0, All::Here),
                    Dsb,
                    Tell,
                ],
            ),
        ],
        units: 32,
    });
}

/// A `TLBI` for an address drops what is global there for every ASID, also if it names another one. So do those for the
/// last level alone. The other program has a page of its own there, and neither shares any.
#[test]
fn a_global_page_goes_with_a_tlbi_that_names_another_asid() {
    for (asid, last_level) in [(2, false), (3, true)] {
        for all in [EVERYWHERE, All::Here] {
            let drop = Drop::Page {
                va: 0,
                asid: Some(asid),
                last: last_level,
            };
            let change = [
                Write(last(0), page(frame(9), GLOBAL)),
                Dsb,
                Tlbi(drop, all),
                Dsb,
            ];
            let other = if all == EVERYWHERE {
                vec![Run(0), Loop(0)]
            } else {
                vec![Run(0), Run(PAGE)]
            };
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL),
                cpus: vec![
                    (A, [&[Run(0)][..], &change, &[Run(0)]].concat()),
                    (B, vec![Run(0), Run(PAGE)]),
                    (A, other),
                ],
                units: 32,
            });
        }
    }
}

/// The kernel changes the entry that leads to a table, and its `TLBI` names one page behind it. The others may go on with
/// what they have of the rest, and a vCPU that comes to the program later is given that as well: [`tlb`](super::tlb).
#[test]
fn a_page_behind_a_table_that_went_goes_on_until_a_tlbi_for_it() {
    for (global, all) in [
        (false, EVERYWHERE),
        (false, All::Here),
        (GLOBAL, EVERYWHERE),
        (GLOBAL, All::Here),
    ] {
        for (part, asid) in [(None, 3), (Some(1), 2)] {
            let program = (asid, root(1));
            let mut words = tables(&[&[Some(0)], &[Some(0), Some(2)]], global);
            words.extend([(last(1), page(frame(9), global))]);
            // It may go on with what it has, so in some of these nothing else is ever run there.
            hold_some_without(
                &[Event::Other],
                &History {
                    words,
                    cpus: vec![
                        (
                            program,
                            vec![
                                Write(root(1) + 8, to(part)),
                                Dsb,
                                all_at(PART + 3 * PAGE, all),
                                Dsb,
                                Do::Program(B),
                                Run(PART),
                                Run(PART + PAGE),
                                all_at(PART, all),
                                Dsb,
                                Tell,
                                Run(PART),
                            ],
                        ),
                        (
                            A,
                            vec![Do::Program(B), Run(PART), Run(PART + PAGE), Loop(PART)],
                        ),
                        (A, vec![Await(1), Do::Program(B), Run(PART)]),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// The same with one page of a program, or of a table that two programs share, where the vCPU that comes has not run yet.
/// One comes between the change and the `TLBI`, which takes its mark, and one behind that, which may be for the vCPU alone that has
/// changed it.
#[test]
fn a_page_goes_on_for_who_comes_until_a_tlbi_for_it() {
    for global in [false, GLOBAL] {
        for drop in [
            all_at(0, EVERYWHERE),
            all_at(0, All::Here),
            Tlbi(Drop::All, All::Here),
            Tlbi(Drop::Asid(1), All::Here),
        ] {
            // What is global stays then.
            if global && matches!(drop, Tlbi(Drop::Asid(_), _)) {
                continue;
            }
            let next = if global { B } else { A };
            let comes = [Do::Program(next), Run(0)];
            // Whenever, or in time to have the page as the `TLBI` comes.
            for in_time in [false, true] {
                let waits = if in_time { &[Await(2)][..] } else { &[] };
                let tells = if in_time {
                    &[Tell, Run(0), Run(0)][..]
                } else {
                    &[]
                };
                let behind = if in_time { 3 } else { 2 };
                let lacks = if in_time { &[][..] } else { &[Event::Waits] };
                hold_without(
                    lacks,
                    &History {
                        words: tables(&[&[Some(0)], &[Some(0)], &[None]], global),
                        cpus: vec![
                            (
                                A,
                                [
                                    &[Run(0), Write(last(0), page(frame(9), global)), Dsb, Tell],
                                    waits,
                                    &[drop, Dsb, Tell],
                                ]
                                .concat(),
                            ),
                            (C, [&[Await(1)], &comes[..], tells].concat()),
                            (C, [&[Await(behind)], &comes[..]].concat()),
                        ],
                        units: 32,
                    },
                );
            }
        }
    }
}

/// A vCPU has run a program that has ended, with a `TLBI` for all. The next one with its ASID and its first table has only
/// run on another vCPU, whose own `TLBI`, of any kind, is for a page that has changed. Then it comes here.
#[test]
fn who_knew_an_older_program_finds_the_next_one_as_its_only_vcpu_has_left_it() {
    let runs = [Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        for drop in [
            all_at(0, All::Here),
            Tlbi(Drop::All, All::Here),
            Tlbi(Drop::Asid(1), All::Here),
        ] {
            // What is global stays then.
            if global && matches!(drop, Tlbi(Drop::Asid(_), _)) {
                continue;
            }
            let first = [Await(1), Write(root(0), to(Some(1))), Dsb];
            let begins = [Tlbi(Drop::All, EVERYWHERE), Dsb, Do::Program(A)];
            let change = [Write(last(1), page(frame(9), global)), Dsb];
            let goes = [Do::Program(C), Tell, Await(2), Do::Program(A)];
            // It comes behind the `TLBI`, or before that and stays.
            for (drops, stays) in [
                ([drop, Dsb, Tell], &runs[..]),
                ([Tell, drop, Dsb], &[Loop(0)]),
            ] {
                hold_some(&History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[None]], global),
                    cpus: vec![
                        (C, [&first[..], &begins, &runs, &change, &drops].concat()),
                        (A, [&runs[..], &goes, stays].concat()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// How a kernel can take two pages away that are all that is behind a table, and that: first the pages, or all by the
/// entry that leads there.
fn taken(part: u64, asid: u16, all: All) -> Vec<Vec<Do>> {
    let one = |va, last| {
        let asid = Some(asid);
        [Dsb, Tlbi(Drop::Page { va, asid, last }, all), Dsb]
    };
    let entry = |n: u64| Write(last(part) + n * 8, 0);
    let table = Write(root(0), 0);
    let whole = |drop| vec![table, Dsb, Tlbi(drop, all), Dsb];
    let mut ways = vec![whole(Drop::All), whole(Drop::Asid(asid))];
    let pages = [one(0, true), one(PAGE, true)].concat();
    let by_pages = [one(0, false), one(PAGE, false)].concat();
    ways.push([&[entry(0), entry(1)], &pages[..], &[table], &one(0, false)].concat());
    ways.push([&[table][..], &by_pages].concat());
    ways
}

/// Only one vCPU has ever had the program, so its own `TLBI`s will do. Then the program moves.
#[test]
fn a_program_that_moves_is_found_as_its_only_vcpu_has_left_it() {
    for (global, way) in [false, GLOBAL]
        .map(|global| (0..4).map(move |way| (global, way)))
        .into_iter()
        .flatten()
    {
        // A `TLBI` for an ASID leaves what is global.
        if global && way == 1 {
            continue;
        }
        let change = &taken(0, 1, All::Here)[way];
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        words.extend((0..PAGES).map(|n| (last(2) + n * 8, page(frame(9 + n), global))));
        let runs = [Run(0), Run(PAGE)];
        let moves = |by: &[Do]| {
            [
                by,
                &[Do::Program(A)],
                &runs,
                &[Do::Program(C), Do::Program(A)],
                &runs,
            ]
            .concat()
        };
        let next = [Write(root(0), to(Some(2))), Dsb, Tell, Do::Program(C)];
        hold_some(&History {
            words,
            cpus: vec![
                (C, moves(&[Await(1)])),
                (
                    A,
                    [&runs[..], change, &next, &[Await(2)], &moves(&[])].concat(),
                ),
                (
                    B,
                    [&runs[..], &runs, &[Await(1), Tell, Do::Program(A)], &runs].concat(),
                ),
            ],
            units: 32,
        });
    }
}

/// The kernel changes an entry while nobody runs the program, with no `TLBI` or one for another page, and has each vCPU
/// drop all it has before that runs it again, as at the end of a generation of ASIDs. The ASID may be another program's
/// by then.
#[test]
fn nobody_has_what_each_vcpu_has_dropped_for_itself() {
    let own = [Tlbi(Drop::All, All::Here), Dsb, Tell];
    let runs = [Run(0), Run(PAGE)];
    let entry = [
        vec![Write(root(0), to(Some(2))), Dsb],
        vec![
            Write(root(0), to(Some(2))),
            Dsb,
            all_at(3 * PAGE, EVERYWHERE),
            Dsb,
        ],
        vec![Write(root(0), 0), Dsb, all_at(3 * PAGE, All::Here), Dsb],
        vec![Write(last(0), page(frame(9), GLOBAL)), Dsb],
    ];
    for global in [false, GLOBAL] {
        for change in &entry {
            for next in [A, (1, root(1)), (4, root(0))] {
                let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
                words.extend((0..PAGES).map(|n| (last(2) + n * 8, page(frame(9 + n), global))));
                let its = |told| {
                    let goes = [Do::Program(C), Tell, Await(3)];
                    let comes = [Await(told), Do::Program(next)];
                    [&runs[..], &goes, &own, &comes, &runs].concat()
                };
                let changes = [&[Await(2)][..], change, &[Tell], &own];
                // One waits until all have dropped it, and one comes when it has itself.
                // In some nothing else is there in the end, or the `TLBI` for all is for a page that nobody runs.
                hold_some_without(
                    &[Event::Other, Event::Waits],
                    &History {
                        words,
                        cpus: vec![
                            (A, its(6)),
                            (A, its(4)),
                            (
                                C,
                                [&changes.concat()[..], &[Await(6), Do::Program(next)], &runs]
                                    .concat(),
                            ),
                        ],
                        units: 32,
                    },
                );
            }
        }
    }
}

/// The pages go first, each with a `TLBI` for the last level, then the entry that leads to the table with one, and then
/// the table is another program's at another address.
#[test]
fn the_memory_of_a_table_that_was_taken_apart_is_another_programs() {
    for global in [false, GLOBAL] {
        let runs = [Run(0), Run(PAGE)];
        let there = [Run(PART), Run(PART + PAGE)];
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[Some(0)]], global);
        words.insert(root(2), 0);
        let change = &taken(0, 1, EVERYWHERE)[2];
        let again = [
            Write(last(0), page(frame(9), global)),
            Write(last(0) + 8, page(frame(10), global)),
            Dsb,
            Write(root(1) + 8, to(Some(0))),
            Dsb,
            Tell,
        ];
        hold_some(&History {
            words,
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &runs,
                        &[Do::Program(B)],
                        &there,
                        &[Do::Program(A)],
                        &runs,
                    ]
                    .concat(),
                ),
                (B, [&[Run(0)], &change[..], &again, &there].concat()),
                (
                    C,
                    [
                        &[Await(1), Do::Program(A)],
                        &runs[..],
                        &[Do::Program(B)],
                        &there,
                    ]
                    .concat(),
                ),
            ],
            units: 32,
        });
    }
}

/// All programs with the table lose it, all its pages have a `TLBI`, for all vCPUs or on one after the other, and then it
/// has other pages, without a further `TLBI`, and is back. Meanwhile a vCPU has it with one more program, which loses it
/// as well.
#[test]
fn a_table_that_all_have_dropped_is_filled_and_linked_again() {
    let runs = [Run(0), Run(PAGE)];
    let refill = [
        Write(last(0), page(frame(9), GLOBAL)),
        Write(last(0) + 8, page(frame(10), GLOBAL)),
        Dsb,
    ];
    let own = [Tlbi(Drop::All, All::Here), Dsb, Tell];
    for by_all in [true, false] {
        for once_more in [false, true] {
            let mut words = tables(&[&[Some(0)], &[Some(0)], &[Some(0)]], GLOBAL);
            if !once_more {
                words.insert(root(2), 0);
            }
            let whole = |entry| {
                if by_all {
                    vec![Write(entry, 0), Dsb, Tlbi(Drop::All, EVERYWHERE), Dsb]
                } else {
                    vec![Write(entry, 0), Dsb]
                }
            };
            let last_one = [&whole(root(2))[..], &own].concat();
            let changes = [
                &runs[..],
                &whole(root(0)),
                &whole(root(1)),
                &[Tell, Await(2)],
                &last_one,
                &[Await(4)],
                &refill,
                &[
                    Write(root(0), to(Some(0))),
                    Write(root(1), to(Some(0))),
                    Dsb,
                    Tell,
                ],
                &runs,
            ];
            let its = |own_program| {
                let comes = [Await(5), Do::Program(own_program)];
                [
                    &runs[..],
                    &[Await(1)],
                    &[Do::Program(C)],
                    &runs,
                    &[Tell, Await(3)],
                    &own,
                    &comes,
                    &runs,
                ]
                .concat()
            };
            hold_some(&History {
                words,
                cpus: vec![(A, changes.concat()), (B, its(A))],
                units: 32,
            });
        }
    }
}

/// A program ends, and its ASID and the memory of its first table are a new one's, on a vCPU that never had that ASID and
/// so does no `TLBI`. There was one for all when the old one ended, for its ASID or for its pages. The one for the ASID
/// comes once more when the new one may be there, as macOS gives the table back before that.
#[test]
fn a_new_program_with_the_asid_and_the_first_table_of_an_old_one_finds_its_own_pages() {
    let runs = [Run(0), Run(PAGE)];
    for (global, way) in [
        (false, 1),
        (false, 2),
        (false, 3),
        (GLOBAL, 0),
        (GLOBAL, 2),
        (GLOBAL, 3),
    ] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        words.extend((0..PAGES).map(|n| (last(2) + n * 8, page(frame(9 + n), global))));
        let ends = &taken(0, 1, EVERYWHERE)[way];
        let once_more = Tlbi(Drop::Asid(1), EVERYWHERE);
        let begins = [Write(root(0), to(Some(2))), Dsb, Tell, once_more, Dsb];
        hold_some(&History {
            words,
            cpus: vec![
                (
                    A,
                    [&runs[..], &[Tell, Do::Program(C)], ends, &begins].concat(),
                ),
                (B, [&runs[..], &[Await(2), Do::Program(A)], &runs].concat()),
                (
                    A,
                    [
                        &runs[..],
                        &[Await(1), Do::Program(B)],
                        &runs,
                        &[Await(2), Do::Program(A)],
                        &runs,
                    ]
                    .concat(),
                ),
            ],
            units: 32,
        });
    }
}

/// Two programs with one ASID, and a vCPU that goes from one to the other drops what it has of the ASID.
#[test]
fn programs_with_one_asid_take_turns() {
    const OTHER: Program = (1, root(1));
    let runs = [Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        let whole = if global { Drop::All } else { Drop::Asid(1) };
        let goes = |to| [&[Tlbi(whole, All::Here), Dsb, Do::Program(to)], &runs[..]].concat();
        let change = [
            Write(last(0), page(frame(9), global)),
            Dsb,
            all_at(0, EVERYWHERE),
            Dsb,
        ];
        hold_some(&History {
            words: tables(&[&[Some(0)], &[Some(1)]], global),
            cpus: vec![
                (
                    A,
                    [&runs[..], &goes(OTHER), &goes(A), &goes(OTHER)].concat(),
                ),
                (
                    OTHER,
                    [&runs[..], &goes(A), &change, &runs, &goes(OTHER)].concat(),
                ),
            ],
            units: 32,
        });
    }
}

/// The same with both programs on a vCPU each all the time, which swap them and say so to themselves alone: before the switch, behind it, or
/// on the way through tables without a page. A third vCPU makes gates shut meanwhile and asks at them, in either program or in one of its
/// own with the same frames.
fn programs_with_one_asid_swap_their_vcpus_while_a_third_asks_at_shut_gates() {
    const OTHER: Program = (1, root(1));
    const NONE: Program = (0, root(2));
    // Two pages of other code in each, and one that both have.
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None], &[Some(0)]], false);
    words.insert(last(1) + 2 * 8, page(frame(2), false));
    let runs = [Run(0), Run(PAGE), Run(2 * PAGE)];
    let own = [Tlbi(Drop::Asid(1), All::Here), Dsb];
    let ways: [fn(Program) -> [Do; 4]; 3] = [
        |to| [Tlbi(Drop::Asid(1), All::Here), Dsb, Do::Program(to), Dsb],
        |to| [Do::Program(to), Tlbi(Drop::Asid(1), All::Here), Dsb, Dsb],
        |to| {
            let own = Tlbi(Drop::Asid(1), All::Here);
            [Do::Program(NONE), own, Dsb, Do::Program(to)]
        },
    ];
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let code = [Code(frame(0)), Dsb, ic, Dsb];
    let change = |to| {
        [
            Write(last(0) + 2 * 8, page(frame(to), false)),
            Dsb,
            all_at(2 * PAGE, EVERYWHERE),
            Dsb,
        ]
    };
    for way in ways {
        let goes = |to| [&way(to)[..], &runs].concat();
        for (its, third) in [
            (A, [&runs[..], &own, &runs, &own, &runs].concat()),
            (OTHER, [&runs[..], &goes(A), &goes(OTHER)].concat()),
            ((4, root(3)), [&runs[..], &change(9), &runs].concat()),
            (A, [&runs[..], &code, &runs, &own, &runs].concat()),
        ] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&runs[..], &goes(OTHER), &goes(A)].concat()),
                    (OTHER, [&runs[..], &goes(A), &goes(OTHER)].concat()),
                    (its, third),
                ],
                units: 48,
            });
        }
    }
}

in_parts! { programs_with_one_asid_swap_their_vcpus_while_a_third_asks_at_shut_gates of 3:
    programs_with_one_asid_swap_their_vcpus_while_a_third_asks_at_shut_gates_1_of_3 1
    programs_with_one_asid_swap_their_vcpus_while_a_third_asks_at_shut_gates_2_of_3 2
    programs_with_one_asid_swap_their_vcpus_while_a_third_asks_at_shut_gates_3_of_3 3
}

/// One of them ends, and the next gets its ASID and the frame of its first table at once, while the other is still running. The pages of the
/// old one go with a `TLBI` for their addresses and the tables with none, and only then comes the one for the ASID. The other changes a page of
/// its own meanwhile, with a `TLBI` that names the ASID of both.
fn a_program_ends_and_another_begins_under_an_asid_that_a_third_goes_on_with() {
    const OTHER: Program = (1, root(1));
    let goes = |to| {
        [
            Do::Program((0, root(4))),
            Tlbi(Drop::Asid(1), All::Here),
            Dsb,
            Do::Program(to),
        ]
    };
    let runs = [Run(0), Run(PAGE)];
    let its = Drop::Pages {
        va: 0,
        count: 2,
        asid: Some(1),
    };
    let ends = [
        Await(1),
        Write(last(0), 0),
        Write(last(0) + 8, 0),
        Dsb,
        Tlbi(its, EVERYWHERE),
        Dsb,
        Write(root(0), 0),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Dsb,
    ];
    let change = [
        Write(last(1) + 8, page(frame(9), false)),
        Dsb,
        Tlbi(
            Drop::Page {
                va: PAGE,
                asid: Some(1),
                last: true,
            },
            EVERYWHERE,
        ),
        Dsb,
    ];
    let entry = |at, n| Write(at, page(frame(n), false));
    // The next one's table of the last level is the old one's as well, or another.
    let same = [
        entry(last(0), 8),
        entry(last(0) + 8, 10),
        Write(root(0), table(last(0))),
        Dsb,
    ];
    let new = [Write(root(0), table(last(3))), Dsb];
    for begins in [&same[..], &new] {
        // Whoever was the last to run it is in the other one, in none, or still in its tables.
        for leaves in [&goes(OTHER)[..], &[Do::Program((0, root(4)))], &[]] {
            // It comes back as the next one, or has it from the vCPU that began it.
            for back in [&goes(A)[..], &goes(OTHER)] {
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[None], &[Some(3)]], false),
                    cpus: vec![
                        (
                            A,
                            [&runs[..], leaves, &[Tell, Await(2)], back, &runs].concat(),
                        ),
                        (OTHER, [&runs[..], &change, &runs, &runs].concat()),
                        (C, [&ends[..], begins, &[Tell], &goes(A), &runs].concat()),
                    ],
                    units: 48,
                });
            }
        }
    }
}

in_parts! { a_program_ends_and_another_begins_under_an_asid_that_a_third_goes_on_with of 2:
    a_program_ends_and_another_begins_under_an_asid_that_a_third_goes_on_with_1_of_2 1
    a_program_ends_and_another_begins_under_an_asid_that_a_third_goes_on_with_2_of_2 2
}

/// A vCPU goes elsewhere and comes back with no `TLBI`, as the program was the last with this ASID there. Others ran another one under the
/// ASID meanwhile. What they changed in either and named is not to be found any more, and the rest of the program is as it was.
fn who_comes_back_to_an_asid_hears_of_what_was_named_for_any_program_under_it() {
    const OTHER: Program = (1, root(1));
    let runs = [Run(0), Run(PAGE)];
    let named = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    let write = |of, n| Write(last(of), page(frame(n), false));
    for change in [write(0, 9), write(1, 9)] {
        for drop in [named, Drop::Asid(1)] {
            let changes = [change, Dsb, Tlbi(drop, EVERYWHERE), Dsb];
            for elsewhere in [C, (0, root(2))] {
                for at_once in [false, true] {
                    let waits = if at_once {
                        &[Tell][..]
                    } else {
                        &[Tell, Await(2)]
                    };
                    let away = [&[Do::Program(elsewhere)], waits, &[Do::Program(A)]].concat();
                    hold(&History {
                        words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
                        cpus: vec![
                            (A, [&runs[..], &away, &runs].concat()),
                            (
                                OTHER,
                                [&runs[..], &[Await(1)], &changes, &[Tell], &runs].concat(),
                            ),
                            (A, [runs, runs].concat()),
                        ],
                        units: 48,
                    });
                }
            }
        }
    }
}

in_parts! { who_comes_back_to_an_asid_hears_of_what_was_named_for_any_program_under_it of 2:
    who_comes_back_to_an_asid_hears_of_what_was_named_for_any_program_under_it_1_of_2 1
    who_comes_back_to_an_asid_hears_of_what_was_named_for_any_program_under_it_2_of_2 2
}

/// Small pages become a block, and a block small pages. In between there is nothing, and each small page has its `TLBI`,
/// or the block one for one of its addresses.
#[test]
fn pages_that_are_joined_or_split_are_found_as_they_are_now() {
    for global in [false, GLOBAL] {
        for (joins, all) in [
            (true, EVERYWHERE),
            (true, All::Here),
            (false, EVERYWHERE),
            (false, All::Here),
        ] {
            let (small, large) = (to(Some(0)), block(LARGE, global));
            let (old, new) = if joins {
                (small, large)
            } else {
                (large, small)
            };
            let one = |va| {
                let asid = Some(1);
                Tlbi(
                    Drop::Page {
                        va,
                        asid,
                        last: false,
                    },
                    all,
                )
            };
            let drops = if joins {
                vec![one(0), one(PAGE)]
            } else {
                vec![one(2 * PAGE)]
            };
            let change = [
                &[Write(root(0), 0), Dsb][..],
                &drops,
                &[Dsb, Write(root(0), new), Dsb],
            ]
            .concat();
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
            words.insert(root(0), old);
            let runs = [Run(0), Run(PAGE)];
            let beside = if all == EVERYWHERE {
                [
                    &runs[..],
                    &runs,
                    &runs,
                    &[Do::Program(C), Do::Program(A)],
                    &runs,
                ]
                .concat()
            } else {
                [&[Await(1), Do::Program(A)], &runs[..]].concat()
            };
            hold_some(&History {
                words,
                cpus: vec![
                    (A, [&runs[..], &change, &[Tell], &runs].concat()),
                    (if all == EVERYWHERE { A } else { C }, beside),
                    (C, [&[Await(1), Do::Program(A)], &runs[..]].concat()),
                ],
                units: 32,
            });
        }
    }
}

#[test]
fn a_table_that_is_used_again_while_no_vcpu_has_it_is_looked_at() {
    // No program that leads to the table is on a vCPU at the TLBI. Then its memory is another table, and it is back, in
    // a program that the vCPU knows. The other vCPU has no code that a `dsb` would wait for.
    hold_without(
        &[Event::Waits],
        &History {
            words: tables(&[&[Some(0)], &[Some(0)], &[None]], GLOBAL),
            cpus: vec![
                (
                    A,
                    vec![
                        Run(0),
                        Do::Program(C),
                        Write(root(0), 0),
                        Write(root(1), 0),
                        Dsb,
                        all_at(0, EVERYWHERE),
                        Dsb,
                        Write(last(0), page(frame(9), GLOBAL)),
                        Write(root(0), to(Some(0))),
                        Dsb,
                        Do::Program(A),
                        Run(0),
                    ],
                ),
                (C, vec![]),
            ],
            units: 32,
        },
    );
}

#[test]
fn a_tlbi_for_all_waits_for_code_that_another_vcpus_own_tlbi_dropped() {
    hold(&History {
        words: tables(&[&[Some(0)]], GLOBAL),
        cpus: vec![
            (A, vec![Run(0), Loop(0)]),
            (
                A,
                vec![
                    Run(0),
                    Write(last(0), page(frame(9), GLOBAL)),
                    Dsb,
                    all_at(0, All::Here),
                    Dsb,
                    Run(PAGE),
                    all_at(0, EVERYWHERE),
                    Dsb,
                ],
            ),
        ],
        units: 32,
    });
}

#[test]
fn a_program_that_ends_leaves_its_tables_to_the_others_and_they_still_hear_of_a_change() {
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(0)], &[None]], GLOBAL),
        cpus: vec![
            (A, vec![Run(0), Run(PAGE), Loop(0)]),
            (
                B,
                vec![
                    Run(0),
                    Write(root(1), 0),
                    Dsb,
                    all_at(0, EVERYWHERE),
                    Dsb,
                    Do::Program(A),
                    Run(PAGE),
                    Write(last(0), page(frame(9), GLOBAL)),
                    Dsb,
                    all_at(0, EVERYWHERE),
                    Dsb,
                    Run(0),
                ],
            ),
        ],
        units: 32,
    });
}

/// The code of the table that the program had stays, for the other vCPU.
#[test]
fn who_gives_its_program_another_table_runs_no_more_of_the_last_one() {
    for all in [All::Here, EVERYWHERE] {
        let other = [Write(root(0) + 8, to(Some(2))), Dsb, all_at(PART, all), Dsb];
        let then = [Run(PART), Run(0), Run(PART)];
        hold(&History {
            words: tables(&[&[Some(0), Some(1)], &[Some(0), Some(1)]], GLOBAL)
                .into_iter()
                .chain([(last(2), page(frame(9), GLOBAL))])
                .collect(),
            cpus: vec![
                (A, [&[Run(0), Run(PART)], &other[..], &then].concat()),
                (B, vec![Run(PART), Loop(PART)]),
            ],
            units: 32,
        });
    }
}

/// Two programs share both tables, and the first vCPU to come has its own as they were.
#[test]
fn who_is_given_another_table_by_another_vcpu_runs_no_more_of_the_last_one() {
    for drop in [all_at(PART, EVERYWHERE), Tlbi(Drop::All, EVERYWHERE)] {
        let other = [Write(root(0) + 8, to(Some(2))), Dsb, drop, Dsb];
        hold(&History {
            words: tables(&[&[Some(0), Some(1)], &[Some(0), Some(1)]], GLOBAL)
                .into_iter()
                .chain([(last(2), page(frame(9), GLOBAL))])
                .collect(),
            cpus: vec![
                (
                    B,
                    [&[Run(PART), Await(1)][..], &other, &[Run(PART), Run(0)]].concat(),
                ),
                (A, vec![Run(0), Run(PART), Tell, Run(PART), Loop(PART)]),
            ],
            units: 32,
        });
    }
}

/// A vCPU does a `TLBI` for itself alone, of an ASID or of all, behind a change of another one's that nobody else is
/// told of. It sees the change from then on, also in a program that it does not run just then. The others may go on with
/// what they have, or be about to find it, by a walk from before the change.
#[test]
fn who_drops_all_of_its_own_sees_every_change_from_before() {
    let change = Write(last(0) + 8, page(frame(9), false));
    for drop in [Drop::Asid(1), Drop::All] {
        for run in [Run, Call] {
            for there in [A, C] {
                let sees = [run(0), run(PAGE), run(0)];
                let own = [
                    Do::Program(there),
                    Await(1),
                    Tlbi(drop, All::Here),
                    Dsb,
                    Do::Program(A),
                ];
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], false),
                    cpus: vec![
                        (A, [&sees[..], &own, &sees].concat()),
                        (C, vec![change, Dsb, Tell]),
                        (A, vec![Run(PAGE), Run(0), Run(PAGE)]),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// Another vCPU has walked before the change, and makes the unit and a link to it once this one has looked.
#[test]
fn what_is_found_by_an_old_walk_comes_too_late_for_who_has_looked() {
    let own = [Write(last(0) + 8, page(frame(9), false)), Dsb];
    let runs = [Run(0), Run(PAGE), Run(0)];
    for drop in [Drop::Asid(1), Drop::All] {
        let drops = [Tlbi(drop, All::Here), Dsb, Run(0), Tell, Await(4)];
        let history = History {
            words: tables(&[&[Some(0)]], false),
            cpus: vec![
                (
                    A,
                    [&[Run(0), Tell, Await(2)], &own[..], &drops, &runs].concat(),
                ),
                (
                    A,
                    [&[Run(0), Await(1), Start], &runs[1..], &runs, &[Tell]].concat(),
                ),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(&history, &[(1, 1, 120)], &[0, 1, 0]);
    }
}

/// The same of a page that programs have in common, by an entry of its table and by another table.
#[test]
fn who_drops_all_of_its_own_sees_every_change_of_what_programs_share() {
    let page = Write(last(1), page(frame(9), GLOBAL));
    let table = Write(root(0) + 8, to(Some(2)));
    for (change, there) in [(page, A), (page, B), (table, A), (table, B)] {
        let sees = [Run(0), Run(PART), Run(0)];
        let own = [
            Do::Program(there),
            Await(1),
            Tlbi(Drop::All, All::Here),
            Dsb,
            Do::Program(A),
        ];
        hold(&History {
            words: tables(&[&[Some(0), Some(1)], &[Some(0), Some(1)], &[None]], GLOBAL)
                .into_iter()
                .chain([(last(2), self::page(frame(8), GLOBAL))])
                .collect(),
            cpus: vec![
                (A, [&sees[..], &own, &sees].concat()),
                (C, vec![change, Dsb, Tell]),
                (B, vec![Run(PART), Run(0), Run(PART)]),
            ],
            units: 32,
        });
    }
}

/// A vCPU that knows what a table said doesn't read it again while nobody has written there. Somebody does so before the look that notes
/// what stands for the page, in the middle of it, or behind it.
#[test]
fn a_table_that_is_written_while_a_vcpu_looks_is_read_again() {
    let sees = [Run(0), Run(PAGE), Run(0)];
    let looks = [&[Tlbi(Drop::All, All::Here), Dsb][..], &sees].concat();
    let writes = [Write(last(0) + 8, page(frame(9), GLOBAL)), Dsb, Tell];
    hold(&History {
        words: tables(&[&[Some(0)]], GLOBAL),
        cpus: vec![
            (A, [&sees[..], &looks, &looks, &[Await(1)], &looks].concat()),
            (A, writes.to_vec()),
        ],
        units: 32,
    });
    // Two look, each by what the other has noted.
    let both = [&sees[..], &looks, &[Await(1)], &looks].concat();
    hold(&History {
        words: tables(&[&[Some(0)]], GLOBAL),
        cpus: vec![(A, both.clone()), (A, both), (A, writes.to_vec())],
        units: 32,
    });
}

#[test]
fn another_table_is_seen_by_who_runs_the_program_and_by_who_comes_back_to_it() {
    let other = Write(root(0) + 8, to(Some(2)));
    let words = tables(&[&[Some(0), Some(1)], &[Some(0), Some(2)], &[None]], GLOBAL);
    let comes_back = [Do::Program(C), Do::Program(A)];
    // What is global stays with the vCPU at a `TLBI` for an ASID, so nobody waits for it.
    for (drop, lacks) in [(Drop::Asid(1), &[Event::Waits][..]), (Drop::All, &[])] {
        for between in [&[][..], &comes_back] {
            let runs = [Run(0), Run(PART), Run(0), Run(PART)];
            hold_without(
                lacks,
                &History {
                    words: words.clone(),
                    cpus: vec![
                        (A, [&runs[..2], between, &runs, between, &runs].concat()),
                        (B, vec![Run(PART), other, Dsb, Tlbi(drop, EVERYWHERE), Dsb]),
                    ],
                    units: 32,
                },
            );
        }
    }
}

in_parts! { two_drops_of_one_asid_at_once_leave_nothing_of_it of 3:
    two_drops_of_one_asid_at_once_leave_nothing_of_it_1_of_3 1
    two_drops_of_one_asid_at_once_leave_nothing_of_it_2_of_3 2
    two_drops_of_one_asid_at_once_leave_nothing_of_it_3_of_3 3
}

/// One drop begins, the program goes on, the other drop begins, the first ends, and its vCPU goes to another program.
fn two_drops_of_one_asid_at_once_leave_nothing_of_it() {
    let drop = Tlbi(Drop::Asid(1), EVERYWHERE);
    let runs = [Run(0), Run(PAGE)];
    let history = History {
        words: tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], false),
        cpus: vec![
            (
                C,
                [&[Run(0), Await(2), Start, drop, Do::Program(B)], &runs[..]].concat(),
            ),
            (C, vec![Run(0), Tell, Await(3), Run(0), drop, Run(0)]),
            (
                A,
                [&runs[..], &[Tell, Await(3)], &runs, &runs, &runs].concat(),
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(0, 1, 40), (2, 3, 60), (1, 3, 40)], &[0, 2, 1]);
}

/// The jump reads the flag, then the table's entry, and then it is there: whoever takes the flag back between any two of
/// these waits for it.
#[test]
fn a_jump_past_the_flag_of_a_part_that_goes_is_waited_for() {
    for drop in [Drop::Asid(1), Drop::All] {
        let history = History {
            words: tables(&[&[Some(0), Some(1)], &[Some(0), Some(1)]], GLOBAL)
                .into_iter()
                .chain([(last(2), page(frame(8), GLOBAL))])
                .collect(),
            cpus: vec![
                (
                    A,
                    vec![
                        Run(0),
                        Run(PART),
                        Tell,
                        Await(2),
                        Start,
                        Run(0),
                        Run(PART),
                        Run(0),
                    ],
                ),
                (
                    B,
                    vec![
                        Await(1),
                        Tell,
                        Await(3),
                        Write(root(0) + 8, to(Some(2))),
                        Dsb,
                        Tlbi(drop, EVERYWHERE),
                        Dsb,
                        Write(last(1), page(frame(9), GLOBAL)),
                        Dsb,
                        all_at(PART, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(&history, &[(0, 1, 120)], &[1, 0]);
    }
}

/// The program's own code jumps to the region's by a register, so the program's table has that as well. It goes from
/// there with the unit, though the part stays the region's and its gate would let everybody in.
#[test]
fn a_regions_unit_that_goes_leaves_the_tables_of_the_programs() {
    const OWN: u64 = 3 * PAGE;
    let back_and_forth = [Run(OWN), Run(PART), Run(OWN), Run(PART)];
    let history = History {
        words: tables(&[&[Some(0), Some(1)], &[Some(2), Some(1)]], GLOBAL)
            .into_iter()
            .chain([0, 2].map(|part| (last(part) + 3 * 8, page(frame(16 + part), !GLOBAL))))
            .collect(),
        cpus: vec![
            (
                A,
                [
                    &back_and_forth[..],
                    &[Tell, Await(2), Start],
                    &back_and_forth,
                    &back_and_forth,
                ]
                .concat(),
            ),
            (
                B,
                [
                    &back_and_forth[..],
                    &[
                        Tell,
                        Await(3),
                        Write(last(1), page(frame(9), GLOBAL)),
                        Dsb,
                        all_at(PART, EVERYWHERE),
                        Dsb,
                    ],
                    &back_and_forth,
                ]
                .concat(),
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(0, 1, 120)], &[1, 0]);
}

#[test]
fn code_that_is_written_twice_is_dropped_twice() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(0)]], false),
        cpus: vec![
            (A, vec![Run(0), Code(frame(0)), Dsb, ic, Dsb]),
            (
                B,
                vec![Run(0), ic, Dsb, Code(frame(0)), Dsb, ic, Dsb, Run(0)],
            ),
            (A, vec![Run(0), Run(0), Run(0)]),
        ],
        units: 32,
    });
}

/// All programs have one lookup table, and who comes back to one is not to find there what went meanwhile: a page that
/// programs share, in both levels.
#[test]
fn a_program_that_comes_back_finds_nothing_that_went_meanwhile() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let changes = [
        [
            Write(last(0), page(frame(9), GLOBAL)),
            Dsb,
            all_at(0, EVERYWHERE),
            Dsb,
        ],
        [Code(frame(0)), Dsb, ic, Dsb],
    ];
    for (at, change) in [(Run as fn(u64) -> Do, changes[0]), (Call, changes[1])]
        .into_iter()
        .chain([(Run as fn(u64) -> Do, changes[1]), (Call, changes[0])])
    {
        let runs = [at(0), at(PAGE)];
        let goes = [Do::Program(B), at(PART), at(0), Tell, Await(2)];
        let comes = [Do::Program(A), at(0), at(PAGE)];
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(0), Some(1)], &[None]], GLOBAL),
            cpus: vec![
                (A, [&runs[..], &goes, &comes, &goes[..2], &comes].concat()),
                (C, [&[Await(1)][..], &change, &[Tell]].concat()),
                (B, vec![Run(PART), Run(0), Run(PART), Run(0)]),
            ],
            units: 32,
        });
    }
}

/// Two drops of a frame at once, and a vCPU that has read its old code between the writes.
#[test]
fn a_drop_that_ends_late_takes_back_nothing_that_a_later_one_said() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let history = History {
        words: tables(&[&[Some(0)], &[Some(0)]], false),
        cpus: vec![
            (A, vec![Await(2), Start, ic, Dsb]),
            (
                A,
                vec![Run(0), Tell, Await(3), Run(0), Run(0), Await(4), Run(0)],
            ),
            (
                B,
                vec![Run(0), Tell, Await(3), Code(frame(0)), Dsb, ic, Dsb, Tell],
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(0, 1, 40), (1, 1, 80)], &[2, 0, 1]);
}

/// Two drops of a frame at once, and a vCPU that has a page of it woken when both are past that page. The next drop is
/// not to take it for asleep.
#[test]
fn a_drop_says_nothing_of_a_page_that_was_woken_behind_it() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let change = [Code(frame(0)), Dsb, ic, Dsb, Run(0)];
    let history = History {
        words: tables(&[&[Some(0)], &[Some(0)], &[None]], false),
        cpus: vec![
            (C, vec![Await(2), Start, ic, Tell, Dsb]),
            (
                A,
                [&[Run(0), Tell, Await(3), Run(0), Await(5)], &change[..]].concat(),
            ),
            (B, vec![Run(0), Tell, Await(3), ic, Tell, Dsb]),
        ],
        units: 32,
    };
    hold(&history);
    let order = [(0, 1, 40), (2, 1, 40)];
    hold_stops(&history, &order, &[1, 2, 0, 1]);
}

/// Three programs with the same two frames of code, each at addresses of its own.
fn frames_in_common() -> BTreeMap<u64, u64> {
    let mut words = tables(&[&[Some(0)], &[None, Some(1)], &[None, Some(2)]], false);
    words.extend([
        (last(1), page(frame(0), false)),
        (last(1) + 8, page(frame(1), false)),
        (last(2), page(frame(1), false)),
        (last(2) + 8, page(frame(0), false)),
    ]);
    words
}

/// Two programs want the code of one that ends, at the same moment. One gets each page.
#[test]
fn the_code_of_a_program_that_ends_goes_to_one_of_the_next() {
    let its = [Run(0), Run(PAGE), Run(0)];
    let runs = [Run(PART), Run(PART + PAGE), Run(PART), Run(PART + PAGE)];
    let ends = [Write(root(0), 0), Dsb, Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    // They begin when it has ended, or run beside it.
    for (told, last) in [(1, Tell), (0, Run(0))] {
        let waits = [Await(told)];
        // The vCPU that ends it is the only one that has run it.
        hold_without(
            &[Event::Waits],
            &History {
                words: frames_in_common(),
                cpus: vec![
                    (A, [&its[..], &ends, &[last]].concat()),
                    (B, [&waits, &runs[..]].concat()),
                    (C, [&waits, &runs[..]].concat()),
                ],
                units: 32,
            },
        );
    }
}

/// The `TLBI` changes nothing, so the program wants its code back that another may have by now.
#[test]
fn who_comes_back_for_code_finds_all_of_it_or_none() {
    let again = |va: u64, asid| {
        let drop = Tlbi(Drop::Asid(asid), EVERYWHERE);
        [Run(va), Run(va + PAGE), Run(va), drop, Dsb]
    };
    // The frames stay the same.
    hold_without(
        &[Event::Other],
        &History {
            words: frames_in_common(),
            cpus: vec![
                (A, [again(0, 1), again(0, 1), again(0, 1)].concat()),
                (B, [again(PART, 2), again(PART, 2), again(PART, 2)].concat()),
            ],
            units: 32,
        },
    );
}

/// It has another address then, and other neighbours.
#[test]
fn code_goes_to_no_other_program_before_the_last_vcpu_has_left_it() {
    let runs = [Run(PART), Run(PART + PAGE), Run(PART), Run(PART + PAGE)];
    for drop in [Drop::Asid(1), Drop::All] {
        hold(&History {
            words: frames_in_common(),
            cpus: vec![
                (A, vec![Run(0), Run(PAGE), Run(0), Loop(0)]),
                (C, [&[Tlbi(drop, EVERYWHERE)], &runs[..], &[Dsb]].concat()),
                (B, runs.to_vec()),
            ],
            units: 32,
        });
    }
}

/// A program begins again and again, at another address each time, beside one that never leaves its code by itself. It gets the code it had
/// before in most orders. Not in all: a vCPU that has no CPU is waited for by nobody.
#[test]
fn a_program_that_begins_again_gets_its_code_beside_one_that_computes() {
    let mut words = tables(&[&[Some(0)], &[Some(1), Some(2)]], false);
    let places: Vec<_> = (0..PARTS)
        .flat_map(|part| (0..PAGES).map(move |n| (part, n)))
        .collect();
    for &(part, n) in &places {
        words.insert(last(1 + part) + n * 8, page(frame(9), false));
    }
    let begins = places.iter().flat_map(|&(part, n)| {
        let drop = Tlbi(Drop::Asid(B.0), EVERYWHERE);
        [Run(part * PART + n * PAGE), drop, Dsb]
    });
    let history = History {
        words,
        cpus: vec![
            (A, vec![Run(0), Tell, Loop(0)]),
            (B, [Await(1)].into_iter().chain(begins).collect()),
        ],
        units: 32,
    };
    HAD.take();
    try_orders(&history, 0, orders());
    let moved = HAD.get()[Event::Moved as usize];
    assert!(
        u64::from(moved) > orders() / 2,
        "{moved} of {} orders",
        orders()
    );
}

#[test]
fn code_that_changed_while_it_was_asleep_is_not_run_by_the_next_program() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let drop = Tlbi(Drop::Asid(1), EVERYWHERE);
    let runs = [Run(PART), Run(PART + PAGE), Run(PART), Run(PART + PAGE)];
    hold(&History {
        words: frames_in_common(),
        cpus: vec![
            (
                A,
                vec![
                    Run(0),
                    Run(PAGE),
                    drop,
                    Dsb,
                    Tell,
                    Code(frame(0)),
                    Dsb,
                    ic,
                    Dsb,
                ],
            ),
            (B, [&[Await(1)], &runs[..], &runs].concat()),
        ],
        units: 32,
    });
}

/// Two programs have the same page, and different ones behind it. The page goes on to what the first has there, until all of its
/// frame is cut off: with an `ic` though nothing has changed, or as nobody has it when it comes to another address. Then it
/// wakes for the second.
#[test]
fn a_page_that_woke_for_another_program_goes_on_to_the_next_one_of_that() {
    let runs = [Run(0), Run(PAGE), Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)]], global);
        words.insert(last(1), page(frame(0), global));
        words.insert(last(1) + 16, page(frame(0), global));
        let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
        let drop = Tlbi(Drop::All, EVERYWHERE);
        for (cut, next) in [(ic, vec![]), (drop, vec![Run(2 * PAGE)])] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (
                        A,
                        [&runs[..], &[Tell, Run(3 * PAGE), Loop(3 * PAGE)]].concat(),
                    ),
                    (B, [&[Await(1), cut, Dsb], &next[..], &runs].concat()),
                ],
                units: 32,
            });
        }
    }
}

/// The same page, and the first program is in it when the second one comes, which finds something else behind it: so it goes on
/// alone, or an `ic` has cut it off. Who is still in it goes on to its own next one.
#[test]
fn who_is_in_a_page_that_wakes_for_another_program_does_not_go_on_as_that_does() {
    let runs = [Run(0), Run(PAGE), Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)]], global);
        words.insert(last(1), page(frame(0), global));
        let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
        for changes in [vec![], vec![Await(1), ic, Dsb]] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&runs[..], &[Tell], &runs].concat()),
                    (B, [&[Await(1)], &runs[..], &runs].concat()),
                    (B, changes),
                ],
                units: 32,
            });
        }
    }
}

/// The caller's code is another when the function returns, or its page is, or its program ended: by another vCPU, or by
/// its own system call.
#[test]
fn a_return_goes_to_no_code_that_was_dropped_since_the_call() {
    let changes = [
        [
            Code(frame(0)),
            Dsb,
            Tlbi(Drop::Code(frame(0)), EVERYWHERE),
            Dsb,
        ],
        [
            Write(last(0), page(frame(9), GLOBAL)),
            Dsb,
            all_at(0, EVERYWHERE),
            Dsb,
        ],
    ];
    // Others then get the memory of what was dropped.
    let others = [Run(PART), Run(PART + PAGE), Run(2 * PAGE), Run(3 * PAGE)];
    for change in changes {
        let own = [&[Run(0), Bl(PAGE)], &change[..], &others, &[Ret(0)]].concat();
        let its = [&[Await(1)], &change[..], &others].concat();
        let waits = vec![Run(0), Bl(PAGE), Tell, Run(PAGE), Loop(PAGE), Ret(0)];
        // The same if the way to EL1 at the change does not keep the stack's place, and the one before had the call on it:
        // the drop is over before the ERET, and so is what the vCPU knew of the stack.
        let begins = [Run(0), Bl(PAGE), Tell, Run(PAGE), Ret(0), Unkept];
        let older = [&begins, &change[..], &[Run(PAGE)], &others, &[Ret(0)]].concat();
        let runs = vec![Run(0), Run(PAGE)];
        for (first, second) in [(waits, its), (own, runs.clone()), (older, runs)] {
            for units in [4, 32] {
                hold(&History {
                    words: tables(&[&[Some(0), Some(1)]], GLOBAL),
                    cpus: vec![(A, first.clone()), (A, second.clone())],
                    units,
                });
            }
        }
    }
}

/// A page whose units lead straight to each other, and a change that others tell of while a vCPU goes along there.
#[test]
fn who_goes_along_inside_a_page_leaves_it_at_a_tlbi() {
    let along = [0, 4, 8, 12, 16, 20].map(Run);
    for (global, drop) in [
        (false, all_at(0, EVERYWHERE)),
        (GLOBAL, all_at(0, EVERYWHERE)),
        (false, Tlbi(Drop::Asid(1), EVERYWHERE)),
    ] {
        let change = [Write(last(0), page(frame(9), global)), Dsb, drop, Dsb];
        hold_some(&History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], global),
            cpus: vec![
                (A, [&along[..], &[Tell], &along, &along, &along].concat()),
                (C, [&[Await(1)], &change[..]].concat()),
                (A, [&along[..], &along].concat()),
            ],
            units: 48,
        });
    }
}

/// The caller's program changes its address space, and another one takes over its units, at another address.
#[test]
fn a_return_goes_to_no_code_that_another_program_took_over() {
    let drop = [Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    let runs = [Run(PART), Run(PART + PAGE), Run(PART), Run(PART + PAGE)];
    // The caller drops it for itself, and has the return address on its stack still.
    let own = [
        Tlbi(Drop::Asid(1), All::Here),
        Tell,
        Run(PAGE),
        Ret(0),
        Dsb,
        Ret(0),
    ];
    // The frames stay the same.
    hold_some_without(
        &[Event::Other],
        &History {
            words: frames_in_common(),
            cpus: vec![
                (A, [&[Run(0), Bl(PAGE)], &own[..]].concat()),
                (B, [&[Await(1)], &runs[..], &drop, &runs].concat()),
            ],
            units: 32,
        },
    );
    // The frames stay the same.
    hold_without(
        &[Event::Other],
        &History {
            words: frames_in_common(),
            cpus: vec![
                (
                    A,
                    vec![Run(0), Bl(PAGE), Tell, Run(PAGE), Loop(PAGE), Ret(0)],
                ),
                (B, [&[Await(1)], &drop[..], &runs, &runs].concat()),
            ],
            units: 32,
        },
    );
}

/// Two programs have the same page at the same address, and other pages beside it. Then those of each change.
#[test]
fn programs_with_one_page_in_common_go_on_to_their_own_next_ones() {
    let runs = [Run(0), Run(PAGE), Run(2 * PAGE), Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        words.insert(last(1), page(frame(0), global));
        words.insert(last(1) + 16, page(frame(2), global));
        let asid = |asid| if global { None } else { Some(asid) };
        let change = |table, to, its| {
            let drop = Drop::Page {
                va: PAGE,
                asid: asid(its),
                last: true,
            };
            let entry = page(frame(to), global);
            let write = Write(last(table) + 8, entry);
            [write, Dsb, Tlbi(drop, EVERYWHERE), Dsb]
        };
        hold_some(&History {
            words,
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Do::Program(B)],
                        &runs,
                        &[Do::Program(A)],
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    B,
                    [
                        &runs[..],
                        &[Do::Program(A)],
                        &runs,
                        &[Do::Program(B)],
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    C,
                    [&[Run(0)][..], &change(0, 9, 1), &change(1, 10, 2)].concat(),
                ),
            ],
            units: 48,
        });
    }
}

/// A vCPU goes through so many programs that nothing is kept for the first, while others tell of a change of that.
#[test]
fn who_comes_back_after_other_programs_has_missed_no_change() {
    const D: Program = (4, root(3));
    let runs = [Run(0), Run(PAGE), Run(0)];
    let change = [Write(last(0), page(frame(13), false)), Dsb];
    for drop in [
        all_at(0, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Tlbi(Drop::All, EVERYWHERE),
    ] {
        let goes = [B, C, D, A].map(|to| [&[Do::Program(to)], &runs[..]].concat());
        hold_some(&History {
            words: tables(&[&[Some(0)], &[Some(1)], &[Some(2)], &[Some(3)]], false),
            cpus: vec![
                (A, [&runs[..], &goes.concat(), &goes.concat()].concat()),
                (C, [&[Run(0)][..], &change, &[drop, Dsb]].concat()),
            ],
            units: 32,
        });
    }
}

/// An ASID becomes the next program's on one vCPU. The others come from the old one, by way of a third, and one page of
/// the two may be the same.
#[test]
fn an_asid_that_is_given_again_is_the_next_programs_on_every_vcpu() {
    const NEXT: Program = (1, root(1));
    let runs = [Run(0), Run(PAGE), Run(0)];
    let comes = [
        &runs[..],
        &[Do::Program(C), Tell, Await(3), Do::Program(NEXT)],
        &runs,
    ]
    .concat();
    let gives = [Await(2), Tlbi(Drop::Asid(1), EVERYWHERE), Dsb, Tell];
    for first in [0, PAGES] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
        words.insert(last(1), page(frame(first), false));
        // The ASID is given while the others wait.
        hold_some_without(
            &[Event::Overtaken],
            &History {
                words,
                cpus: vec![
                    (A, comes.clone()),
                    (B, [&gives[..], &[Do::Program(NEXT)], &runs, &runs].concat()),
                    (A, comes.clone()),
                ],
                units: 32,
            },
        );
    }
}

/// Code changes while vCPUs translate it for the first time.
#[test]
fn a_page_that_changes_as_it_is_translated_is_translated_again() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let change = [Code(frame(0)), Dsb, ic, Dsb];
    hold_some(&History {
        words: tables(&[&[Some(0)], &[Some(0)], &[None]], false),
        cpus: vec![
            (A, vec![Run(0), Run(0), Run(0)]),
            (B, vec![Run(0), Run(4), Run(0)]),
            (C, [change, change].concat()),
        ],
        units: 32,
    });
}

/// A program writes to code that others run, and says so by the line: its page stays awake, and those who are in it go on. From the
/// `dsb` behind that on nobody runs what was there before, the one that wrote included, and until then all may.
#[test]
fn code_that_a_program_writes_is_run_by_nobody_from_the_dsb_on() {
    let line = |n| Tlbi(Drop::Line(frame(n)), EVERYWHERE);
    let write = |n| [Code(frame(n)), Dsb, line(n), Dsb];
    let runs = [Run(0), Run(PAGE), Run(0), Run(4), Run(0)];
    for global in [false, GLOBAL] {
        // The third has the first one's page at another address.
        let words = tables(&[&[Some(0)], &[Some(0)], &[None, Some(0)]], global);
        for next in [
            [&write(0)[..], &[Run(0)], &write(0), &[Run(0)]].concat(),
            // An `isb` in between does nothing, and neither does another vCPU's `dsb`.
            [&[Code(frame(0)), Dsb, line(0), Run(0), Dsb], &runs[..]].concat(),
        ] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&[Run(0), Tell], &next[..]].concat()),
                    (A, [&runs[..], &[Loop(0)]].concat()),
                    (C, vec![Run(PART), Await(1), Dsb, Run(PART), Dsb, Run(PART)]),
                ],
                units: 32,
            });
        }
    }
}

/// Two name the same line. The second `dsb` is not through before all are out of what the first one's took out.
#[test]
fn a_line_that_two_name_is_left_by_all_at_both_dsbs() {
    let line = Tlbi(Drop::Line(frame(0)), EVERYWHERE);
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(0)]], false),
        cpus: vec![
            (A, vec![Run(0), Code(frame(0)), Dsb, Tell, line, Dsb]),
            (B, vec![Run(0), Await(1), line, Dsb, Run(0)]),
            (A, vec![Run(0), Run(0), Loop(0)]),
        ],
        units: 32,
    });
}

/// Code is written again before the `dsb` that the first `ic ivau` waits for, and others have made units of what was there in between.
#[test]
fn a_line_that_is_named_twice_is_compared_with_what_was_written_last() {
    let line = Tlbi(Drop::Line(frame(0)), EVERYWHERE);
    let write = Code(frame(0));
    for between in [vec![], vec![Run(PAGE)], vec![Do::Program(B)]] {
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(0)]], false),
            cpus: vec![
                (
                    A,
                    [
                        &[Run(0), write, line, write],
                        &between[..],
                        &[Dsb, line, Dsb, Run(0)],
                    ]
                    .concat(),
                ),
                (A, vec![Run(0), Run(0), Run(0), Run(0)]),
                (B, vec![Run(0), Run(PAGE), Run(0), Run(0)]),
            ],
            units: 32,
        });
    }
}

/// Lines of more pages than a vCPU notes, in one go, and it changes programs before the `dsb`.
#[test]
fn many_lines_that_are_named_before_one_dsb_are_all_gone_through() {
    let frames = [0, 1, 2, 3, PAGES];
    let writes = frames.map(|n| Code(frame(n)));
    let lines = frames.map(|n| Tlbi(Drop::Line(frame(n)), EVERYWHERE));
    let all = [0, PAGE, 2 * PAGE, 3 * PAGE, PART].map(Run);
    let words = tables(&[&[Some(0), Some(1)], &[Some(0), Some(1)]], GLOBAL);
    for goes in [&[][..], &[Do::Program(B)], &[Run(0), Do::Program(C)]] {
        hold_some(&History {
            words: words.clone(),
            cpus: vec![
                (
                    A,
                    [&all[..], &writes, &[Dsb], &lines, goes, &[Dsb, Tell]].concat(),
                ),
                (A, [&all[..], &all].concat()),
                (B, [&all[..], &[Await(1)], &all].concat()),
            ],
            units: 64,
        });
    }
}

/// The kernel has named the page, so it is asleep. Before anybody compares it, or while somebody does with a copy from before, a program
/// writes to a line of it.
#[test]
fn a_line_of_a_page_that_sleeps_counts_for_who_wakes_it() {
    let write = Code(frame(0));
    let [page, line] = [Drop::Code, Drop::Line].map(|of| Tlbi(of(frame(0)), EVERYWHERE));
    for (first, then) in [(page, line), (line, page), (line, line)] {
        for own in [vec![], vec![write, Dsb]] {
            hold_this(
                &[],
                &History {
                    words: tables(&[&[Some(0)], &[Some(0)]], false),
                    cpus: vec![
                        (
                            A,
                            [
                                &[Run(0), Tell],
                                &own[..],
                                &[first, Dsb, write, Dsb, then, Dsb, Run(0)],
                            ]
                            .concat(),
                        ),
                        (A, vec![Run(0), Await(1), Run(0), Run(0), Run(0)]),
                        (B, vec![Run(0), Await(1), Run(0), Run(0)]),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// The caller's page is another one, and only this vCPU does a `TLBI`, for itself: nobody tells it to let go of anything.
#[test]
fn a_return_goes_to_no_code_that_its_vcpu_dropped_for_itself() {
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    for drop in [Drop::Asid(1), Drop::All, its] {
        hold_some(&History {
            words: tables(&[&[Some(0)], &[None]], false),
            cpus: vec![(
                A,
                vec![
                    Run(0),
                    Bl(PAGE),
                    Write(last(0), page(frame(9), false)),
                    Dsb,
                    Tlbi(drop, All::Here),
                    Dsb,
                    Ret(0),
                    Run(0),
                ],
            )],
            units: 32,
        });
    }
}

in_parts! { who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came of 4:
    who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came_1_of_4 1
    who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came_2_of_4 2
    who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came_3_of_4 3
    who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came_4_of_4 4
}

/// Whoever takes a mark stands still before it says when that was. Until then the vCPU may go on without the mark, calls and returns
/// included. A third vCPU's drop makes it empty its return stack meanwhile, and then it calls again, or not. Once the first goes on, that is
/// to count for nothing: it waits for the vCPU, whose stack leads into what it took.
fn who_lost_a_mark_is_waited_for_though_it_was_quiet_before_the_moment_came() {
    use Do::Start;
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    let calls = [Run(0), Bl(PAGE)];
    for drop in [its, Drop::Asid(1), Drop::All] {
        for again in [&[][..], &[Run(PAGE)], &calls] {
            let returns = [Ret(0), Run(0), Run(PAGE)];
            let history = History {
                words: tables(&[&[Some(0)], &[None], &[None]], false),
                cpus: vec![
                    (
                        A,
                        [&calls[..], &[Tell, Await(3), Dsb], again, &returns].concat(),
                    ),
                    (
                        C,
                        vec![
                            Await(1),
                            Write(last(0), page(frame(9), false)),
                            Dsb,
                            Tell,
                            Start,
                            Tlbi(drop, EVERYWHERE),
                            Dsb,
                        ],
                    ),
                    // Of code that nobody has: there is a moment for it all the same.
                    (
                        B,
                        vec![Await(2), Tlbi(Drop::Code(frame(20)), EVERYWHERE), Dsb, Tell],
                    ),
                ],
                units: 32,
            };
            hold(&history);
            hold_stops(
                &history,
                &[(1, 1, 60), (2, 200, 201), (0, 3, 60)],
                &[1, 0, 2],
            );
        }
    }
}

/// The last page of a run falls asleep, which is written with a moment before anybody has lost the mark. A vCPU that has it is quiet since and
/// goes on, so the run's number may be given again as soon as the mark is gone. The next run with it has another program's page, at an address
/// where this vCPU has one of its own.
#[test]
fn who_was_quiet_before_a_number_lost_its_marks_has_no_mark_of_the_next_run() {
    use Do::Start;
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    for next in [&[Run(0)][..], &[]] {
        let history = History {
            words: tables(&[&[Some(0), Some(1)], &[None], &[None, Some(2)]], false),
            cpus: vec![
                (
                    A,
                    [
                        &[Run(0), Tell, Await(2), Dsb, Dsb, Await(3)][..],
                        next,
                        &[Run(PART), Run(PART + PAGE), Run(0)],
                    ]
                    .concat(),
                ),
                (
                    C,
                    vec![
                        Await(1),
                        Code(frame(0)),
                        Dsb,
                        Tell,
                        Start,
                        ic,
                        Dsb,
                        Run(PART),
                        Run(PART + PAGE),
                        Tell,
                    ],
                ),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(&history, &[(1, 1, 100), (0, 1, 60)], &[1, 0]);
    }
}

/// It goes to another program and back, and EL0 runs nothing in between. Whoever drops the caller's page meanwhile waits
/// for nobody.
#[test]
fn a_return_after_two_switches_goes_to_no_code_that_was_dropped_in_between() {
    for drop in [
        all_at(0, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Tlbi(Drop::All, EVERYWHERE),
    ] {
        let there = [Do::Program(B), Tell, Await(2), Do::Program(A)];
        let change = [Write(last(0), page(frame(9), false)), Dsb, drop, Dsb];
        for its in [
            &there[..],
            &[Tell, Do::Program(B), Do::Program(A), Await(2)],
        ] {
            // The change comes while it waits there or here, and on no way.
            hold_without(
                &[Event::Overtaken],
                &History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
                    cpus: vec![
                        (A, [&[Run(0), Bl(PAGE)], its, &[Ret(0), Run(PAGE)]].concat()),
                        (C, [&[Await(1)], &change[..], &[Tell]].concat()),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// A page becomes global after there is code of it, with a `TLBI` or without. After that one for another ASID is for it.
#[test]
fn a_page_that_becomes_global_goes_with_a_tlbi_that_names_another_asid() {
    let runs = [Run(0), Run(PAGE)];
    let becomes = Write(last(0), page(frame(0), GLOBAL));
    let other = Drop::Page {
        va: 0,
        asid: Some(2),
        last: true,
    };
    let goes = [
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        Tlbi(other, EVERYWHERE),
        Dsb,
    ];
    for tells in [&[all_at(0, EVERYWHERE), Dsb][..], &[]] {
        for table in [0, 1] {
            // The other program has the same table, or not.
            hold_some(&History {
                words: tables(&[&[Some(0)], &[Some(table)], &[None]], false),
                cpus: vec![
                    (
                        A,
                        [&runs[..], &[Await(1)], &runs, &[Tell], &runs, &runs].concat(),
                    ),
                    (
                        A,
                        [&runs[..], &[becomes, Dsb], tells, &[Tell, Await(2)], &goes].concat(),
                    ),
                    (
                        B,
                        [&runs[..], &[Await(1)], &runs, &[Do::Program(A)], &runs].concat(),
                    ),
                ],
                units: 32,
            });
        }
    }
}

/// One of two pages becomes global, and then a `TLBI` for both names another ASID: it is for the global one.
#[test]
fn a_tlbi_for_some_pages_of_another_asid_is_for_the_global_one_among_them() {
    let runs = [Run(0), Run(PAGE)];
    let becomes = [
        Write(last(0) + 8, page(frame(1), GLOBAL)),
        Dsb,
        all_at(PAGE, EVERYWHERE),
        Dsb,
    ];
    let both = Drop::Pages {
        va: 0,
        count: 2,
        asid: Some(2),
    };
    let goes = [
        Write(last(0) + 8, page(frame(9), GLOBAL)),
        Dsb,
        Tlbi(both, EVERYWHERE),
        Dsb,
    ];
    // Each change comes while it waits.
    hold_without(
        &[Event::Overtaken],
        &History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Tell, Await(2)],
                        &runs,
                        &[Tell, Await(4)],
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    C,
                    [&[Await(1)], &becomes[..], &[Tell, Await(3)], &goes, &[Tell]].concat(),
                ),
            ],
            units: 32,
        },
    );
}

/// The same where programs share the page once it is global, and what the first program had of it by itself is still there.
/// The vCPU that found that goes to another program, and has dropped it for itself before.
#[test]
fn a_page_that_programs_share_from_now_on_is_nobodys_own_any_more() {
    let runs = [Run(0), Run(PAGE)];
    let other = Drop::Page {
        va: 0,
        asid: Some(2),
        last: true,
    };
    let becomes = [
        Write(last(0), page(frame(0), GLOBAL)),
        Write(last(0) + 8, page(frame(1), GLOBAL)),
        Dsb,
    ];
    let forgets = [Tlbi(Drop::Asid(1), All::Here), Dsb, Do::Program(C), Tell];
    let goes = [
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        Tlbi(other, EVERYWHERE),
        Dsb,
        Tell,
    ];
    let comes = [
        &[Await(1), Do::Program(A)],
        &runs[..],
        &[Tell, Await(3)],
        &runs,
    ]
    .concat();
    for tells in [&[][..], &[Tlbi(Drop::Asid(1), All::Here), Dsb]] {
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(0)], &[None]], false),
            cpus: vec![
                (
                    A,
                    [&runs[..], &becomes, tells, &forgets, &[Await(2)], &goes].concat(),
                ),
                (C, comes.clone()),
                (B, runs.to_vec()),
            ],
            units: 32,
        });
    }
}

/// EL1 is at an address that is also its frame's, as a kernel is when it turns the MMU off or on. What it finds with the MMU
/// off says nothing of what the tables lead to, and the other way round.
#[test]
fn who_turns_the_mmu_off_and_on_goes_by_the_tables_again() {
    // The first pages lead to frames with their own addresses, for one program and not for the other.
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.extend([0, PAGE].map(|at| (last(0) + at / PAGE * 8, page(at, false))));
    let there = [Call(0), Call(PAGE), Call(0)];
    let off = [&[Do::Program(OFF)], &there[..]].concat();
    let on = |to| [&[Do::Program(to)], &there[..]].concat();
    for drop in [
        all_at(0, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Tlbi(Drop::All, EVERYWHERE),
    ] {
        let change = [Write(last(0), page(frame(9), false)), Dsb, drop, Dsb];
        hold_some(&History {
            words: words.clone(),
            cpus: vec![
                (
                    A,
                    [
                        &there[..],
                        &off,
                        &[Tell, Await(2)],
                        &on(A),
                        &off,
                        &on(B),
                        &off,
                        &on(A),
                    ]
                    .concat(),
                ),
                (C, [&[Await(1)], &change[..], &[Tell]].concat()),
                (A, [&there[..], &off, &on(A)].concat()),
            ],
            units: 32,
        });
    }
}

/// No jump of a unit leads there from the first page, and it has a place of its own in a lookup table.
const FAR: u64 = 2 * PAGE + 8;

/// Two programs of one vCPU jump by register to the same addresses. What the last of them left in the vCPU's table is there
/// for the next, which has another page there, none, or the same one.
#[test]
fn an_entry_that_another_program_made_leads_only_who_has_found_the_page() {
    let jumps = [Run(0), Run(FAR), Run(0), Run(FAR)];
    let other = page(frame(2), false);
    for its in [page(frame(6), false), 0, other] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
        words.insert(last(1) + 2 * 8, its);
        let turns = |first, second| {
            let turn = |to| [&[Do::Program(to)][..], &jumps].concat();
            [&jumps[..], &turn(second), &turn(first), &turn(second)].concat()
        };
        hold_some(&History {
            words,
            cpus: vec![(A, turns(A, B)), (B, turns(B, A))],
            units: 32,
        });
    }
}

/// The two have one page in common, and it goes on for one of them.
#[test]
fn an_entry_for_two_programs_is_shut_for_the_one_whose_page_changed() {
    let runs = [Run(0), Run(FAR), Run(0)];
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(last(1), page(frame(0), false));
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    for drop in [Drop::Asid(1), its] {
        let change = [
            Write(last(0), page(frame(9), false)),
            Dsb,
            Tlbi(drop, EVERYWHERE),
            Dsb,
        ];
        let turn = |to| [&[Do::Program(to)][..], &runs].concat();
        // Told of it while it is in the other program, or whenever.
        for waits in [&[Tell, Await(2)][..], &[Tell]] {
            // The change may come while the vCPU stands still in the other program, whose mark stays.
            hold_some_without(
                &[Event::Overtaken, Event::Waits],
                &History {
                    words: words.clone(),
                    cpus: vec![
                        (
                            A,
                            [&runs[..], &turn(B), waits, &runs, &turn(A), &turn(B)].concat(),
                        ),
                        (C, [&[Await(1)], &change[..], &[Tell]].concat()),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// Two vCPUs drop all that a third has, or its page, each going through the vCPUs by itself. The one whose `dsb` ends first may find
/// that the other has just taken from the third what it was to take, and has to wait for that one to let go of it as well.
#[test]
fn a_tlbi_waits_for_who_is_made_to_leave_by_another_one_at_the_same_time() {
    // Behind its `dsb` it comes here by itself, by the mark, and goes along inside the page.
    let along = [Run(0), Run(4), Run(8), Run(12)];
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    for drop in [Drop::All, Drop::Asid(1), its] {
        let change = [
            Await(2),
            Write(last(0), page(frame(9), false)),
            Dsb,
            Start,
            Tlbi(drop, EVERYWHERE),
            Dsb,
        ];
        let history = History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
            cpus: vec![
                (A, vec![Run(0), Tell, Await(3), Tlbi(drop, EVERYWHERE)]),
                (
                    A,
                    [&along[..], &[Tell, Await(3), Dsb], &along, &along].concat(),
                ),
                (C, change.to_vec()),
            ],
            units: 32,
        };
        hold(&history);
        // It is in the page as it loses the mark, and one of the two stands still where it has just taken that.
        hold_stops(&history, &[(1, 9, 240), (2, 1, 240)], &[0, 1, 2]);
    }
}

/// A vCPU is still in a page that it may not come to any more, as another one's `TLBI` by ASID has said, whose `dsb` is yet to
/// come. The next one is for the page's address, and its `dsb` waits for that vCPU as well. In between, the page may leave
/// those beside it, as another program has it with others.
#[test]
fn a_tlbi_for_an_address_waits_for_who_was_made_to_leave_by_one_for_the_asid() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(last(1), page(frame(0), false));
    let runs = [Run(0), Run(PAGE)];
    let drops = [Await(1), Tlbi(Drop::Asid(1), EVERYWHERE)];
    for between in [&[Tell][..], &[Run(0), Tell]] {
        hold(&History {
            words: words.clone(),
            cpus: vec![
                (A, [&runs[..], &[Tell, Run(PAGE)]].concat()),
                (B, [&drops[..], between].concat()),
                (
                    C,
                    vec![
                        Await(2),
                        Write(last(0) + 8, page(frame(9), false)),
                        Dsb,
                        all_at(PAGE, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// Two vCPUs have a `TLBI` for the same page, each in a way of its own: by its address, with many others as when a program ends, by the
/// ASID or of all. The first takes the marks, and its `dsb` is late. The second finds no mark, and its `dsb` waits all the same, both for who
/// is still in the page and for who went on along the run. In between, the page falls asleep, another page comes to the run, or the
/// vCPU was in another program.
#[test]
fn each_dsb_waits_for_who_is_in_a_page_by_a_mark_that_an_earlier_tlbi_took() {
    let runs = [Run(0), Run(PAGE)];
    let write = [Write(last(0) + 8, page(frame(9), false)), Dsb];
    let page_of = |count| Drop::Pages {
        va: PAGE,
        count,
        asid: Some(1),
    };
    let ways = [page_of(1), page_of(3), Drop::Asid(1), Drop::All];
    let pairs = ways.iter().flat_map(|one| ways.map(|other| (*one, other)));
    for (first, second) in pairs {
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
            cpus: vec![
                (A, [&runs[..], &[Tell], &runs, &runs].concat()),
                (B, vec![Await(1), Tlbi(first, EVERYWHERE), Tell]),
                (
                    C,
                    [&[Await(2)], &write[..], &[Tlbi(second, EVERYWHERE), Dsb]].concat(),
                ),
            ],
            units: 32,
        });
    }
    // Between the two, for the two ways that go through the vCPUs and not the runs.
    let ic = [Tlbi(Drop::Code(frame(1)), EVERYWHERE)];
    let comes = [Run(2 * PAGE)];
    for between in [&ic[..], &comes, &[Tlbi(page_of(1), EVERYWHERE), Run(0)]] {
        for (first, second) in [(ways[0], ways[2]), (ways[2], ways[1]), (ways[2], ways[2])] {
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
                cpus: vec![
                    (A, [&runs[..], &[Tell], &runs, &runs].concat()),
                    (
                        A,
                        [
                            &[Await(1), Tlbi(first, EVERYWHERE)],
                            between,
                            &[Do::Program(B), Tell],
                        ]
                        .concat(),
                    ),
                    (
                        C,
                        [&[Await(2)], &write[..], &[Tlbi(second, EVERYWHERE), Dsb]].concat(),
                    ),
                ],
                units: 32,
            });
        }
    }
}

/// A vCPU is in a page as a program, goes to another one and back, and the `TLBI`s come in any of the three: what counts for a `dsb` is
/// whether it is in the page now, and not which program it was in as its mark went.
#[test]
fn a_dsb_waits_for_who_came_back_to_its_program_since_the_tlbi() {
    let runs = [Run(0), Run(PAGE)];
    let write = [Write(last(0) + 8, page(frame(9), false)), Dsb];
    let many = Drop::Pages {
        va: PAGE,
        count: 3,
        asid: Some(1),
    };
    for (first, second) in [(many, Drop::Asid(1)), (Drop::Asid(1), many)] {
        for there in [&[][..], &runs] {
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[Tell, Do::Program(B)],
                            there,
                            &[Do::Program(A)],
                            &runs,
                            &runs,
                        ]
                        .concat(),
                    ),
                    (B, vec![Await(1), Tlbi(first, EVERYWHERE), Tell]),
                    (
                        C,
                        [&[Await(1)], &write[..], &[Tlbi(second, EVERYWHERE), Dsb]].concat(),
                    ),
                ],
                units: 32,
            });
        }
    }
}

/// A vCPU leaves a page and comes back to it while a `TLBI` takes its mark. If it still got in, the `dsb` waits for it: when it lost
/// the mark is noted once the mark is gone, or it would have been out since.
#[test]
fn a_dsb_waits_for_who_came_back_as_its_mark_went() {
    let its = page_of(PAGE, Some(1), true);
    let many = Drop::Pages {
        va: PAGE,
        count: 3,
        asid: Some(1),
    };
    for drop in [its, many, Drop::Asid(1)] {
        let history = History {
            words: tables(&[&[Some(0)], &[None], &[None]], false),
            cpus: vec![
                (A, vec![Run(PAGE), Tell, Sleep(2), Run(PAGE), Run(PAGE)]),
                (
                    C,
                    vec![
                        Await(1),
                        Write(last(0) + 8, page(frame(9), false)),
                        Dsb,
                        Start,
                        Tlbi(drop, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        };
        hold_stops(&history, &[(1, 1, 100), (0, 1, 60)], &[1, 0]);
    }
}

/// The same, and in between another program comes to the page: with each some that come, a run leaves out who has forgotten it, and one
/// who is still there is not to be forgotten with that.
#[test]
fn who_was_made_to_leave_is_waited_for_whoever_comes_in_between() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], false);
    for table in [1, 2] {
        words.insert(last(table), page(frame(0), false));
        words.insert(last(table) + 8, page(frame(1), false));
    }
    let its = Drop::Page {
        va: PAGE,
        asid: Some(1),
        last: true,
    };
    let runs = [Run(0), Run(PAGE)];
    let comes = [
        Do::Program(B),
        Tell,
        Await(2),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Run(0),
        Tell,
    ];
    hold(&History {
        words,
        cpus: vec![
            (A, [&[Await(1)], &runs[..], &[Tell, Run(PAGE)]].concat()),
            (C, [&runs[..], &comes].concat()),
            (
                C,
                vec![
                    Await(3),
                    Write(last(0) + 8, page(frame(9), false)),
                    Dsb,
                    Tlbi(its, EVERYWHERE),
                    Dsb,
                ],
            ),
        ],
        units: 32,
    });
}

/// A vCPU does a `TLBI` for a range, for itself alone, as a kernel does between programs with other libraries at the same addresses. At the
/// next page that it comes to it gets all it had there back that its tables still lead to, and goes on there by links. Meanwhile
/// something else comes to one of those pages, or it goes, and another vCPU says so in any way.
fn what_a_vcpu_dropped_for_itself_comes_back_only_where_it_still_is() {
    let range = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let own = [Tlbi(range, All::Here), Dsb];
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let its_page = |asid| Drop::Page {
        va: PART + PAGE,
        asid,
        last: true,
    };
    let write = |entry| Write(last(1) + 8, entry);
    // It has all pages as they were, and links them again once the others may not go there any more.
    const SAME: Program = (4, root(3));
    for global in [false, GLOBAL] {
        let mut words = tables(
            &[
                &[Some(0), Some(1)],
                &[Some(2), Some(3)],
                &[None],
                &[Some(4), Some(5)],
            ],
            global,
        );
        for n in 0..PAGES {
            words.insert(last(4) + n * 8, page(frame(n), global));
            words.insert(last(5) + n * 8, page(frame(PAGES + n), global));
        }
        let asid = if global { None } else { Some(1) };
        let its = Drop::Pages {
            va: PART,
            count: 3,
            asid,
        };
        let other = page(frame(9), global);
        for (first, drop) in [
            (write(other), its_page(asid)),
            (write(other), its),
            (write(other), Drop::All),
            (write(0), its_page(asid)),
            (Code(frame(5)), Drop::Code(frame(5))),
        ] {
            let change = [Await(1), first, Dsb, Tlbi(drop, EVERYWHERE), Dsb];
            let there = [Do::Program(B)].iter().chain(&own).chain(&runs);
            let there: Vec<Do> = there.copied().chain([Do::Program(A)]).collect();
            // Elsewhere and back, it has to look for each page anew, and does not only ask at the gate where it stands. No other program
            // has a page of code there then, so that the `TLBI` is for few, and nobody else finds the page gone from its run.
            let away = [Do::Program(C), Do::Program(A)];
            for (between, behind) in [(&[][..], &[][..]), (&there, &[]), (&[], &away)] {
                let mut cpus = vec![
                    (
                        A,
                        [&runs[..], &[Tell], between, &own, behind, &runs, &runs].concat(),
                    ),
                    (SAME, [&change[..], &runs, &runs].concat()),
                ];
                if behind.is_empty() {
                    cpus.push((A, runs.to_vec()));
                }
                // One that only goes has no other in its place.
                let goes = matches!(first, Write(_, 0));
                let lacks = if goes { &[Event::Other][..] } else { &[] };
                hold_without(
                    lacks,
                    &History {
                        words: words.clone(),
                        cpus,
                        units: 48,
                    },
                );
            }
        }
    }
}

in_parts! { what_a_vcpu_dropped_for_itself_comes_back_only_where_it_still_is of 3:
    what_a_vcpu_dropped_for_itself_comes_back_only_where_it_still_is_1_of_3 1
    what_a_vcpu_dropped_for_itself_comes_back_only_where_it_still_is_2_of_3 2
    what_a_vcpu_dropped_for_itself_comes_back_only_where_it_still_is_3_of_3 3
}

/// The same, and by the next page that it comes to the vCPU is another program, which has the same frames there or not. What it finds
/// then is no word for the first one, whose `TLBI` by ASID it was not to hear of.
#[test]
fn what_a_vcpu_dropped_for_itself_does_not_come_back_by_another_programs_walk() {
    let own = [
        Tlbi(
            Drop::Pages {
                va: 0,
                count: PART / PAGE + PAGES,
                asid: None,
            },
            All::Here,
        ),
        Dsb,
    ];
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let change = [
        Await(1),
        Write(last(1) + 8, page(frame(9), false)),
        Dsb,
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Dsb,
        Tell,
    ];
    let mut words = tables(&[&[Some(0), Some(1)], &[Some(2), Some(3)], &[None]], false);
    for n in 0..PAGES {
        words.insert(last(3) + n * 8, page(frame(PAGES + n), false));
    }
    for waits in [&[Tell, Await(2)][..], &[Tell]] {
        for back in [&[Run(0)][..], &runs] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &own,
                            &[Do::Program(B)],
                            waits,
                            back,
                            &[Do::Program(A)],
                            &runs,
                        ]
                        .concat(),
                    ),
                    (C, change.to_vec()),
                    (A, runs.to_vec()),
                ],
                units: 48,
            });
        }
    }
}

/// Some of the pages that come back are found by other mappings than before: by a global one, by a block, or for one ASID alone. The `TLBI`
/// that names another address of the block, or another ASID, is for them still, or no longer.
#[test]
fn what_comes_back_by_another_mapping_goes_with_the_tlbis_for_that() {
    let range = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let own = [Tlbi(range, All::Here), Dsb];
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let large = |n| block(LARGE + n * PART, false);
    let its = |at, asid| Drop::Page {
        va: at,
        asid,
        last: true,
    };
    let page_of = |global| Write(last(1) + 8, page(frame(5), global));
    // Page by page the block's first ones are what it leads to.
    let mut pages = tables(&[&[Some(0), Some(1)], &[None], &[None]], false);
    for n in 0..PAGES {
        pages.insert(last(1) + n * 8, page(LARGE + n * PAGE, false));
    }
    let by_pages = |global| tables(&[&[Some(0), Some(1)], &[None], &[None]], global);
    for (words, first, then, drop) in [
        (
            by_pages(false),
            page_of(GLOBAL),
            Write(last(1) + 8, page(frame(9), GLOBAL)),
            its(PART + PAGE, Some(7)),
        ),
        (
            by_pages(GLOBAL),
            page_of(false),
            Write(last(1) + 8, page(frame(9), false)),
            its(PART + PAGE, Some(1)),
        ),
        (
            pages,
            Write(root(0) + 8, large(0)),
            Write(root(0) + 8, large(1)),
            its(PART + 3 * PAGE, None),
        ),
    ] {
        hold(&History {
            words,
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Tell, Await(2)],
                        &own,
                        &runs,
                        &[Tell],
                        &runs,
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    C,
                    vec![
                        Await(1),
                        first,
                        Dsb,
                        Tell,
                        Await(3),
                        then,
                        Dsb,
                        Tlbi(drop, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 48,
        });
    }
}

/// One of the pages is no longer global when they come back. The next program has a page of its own there, and the others are its as well.
#[test]
fn what_comes_back_for_one_program_alone_is_not_the_next_ones() {
    let range = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let mut words = tables(&[&[Some(0), Some(1)], &[Some(0), Some(3)], &[None]], GLOBAL);
    for n in 0..PAGES {
        words.insert(last(3) + n * 8, page(frame(PAGES + n), GLOBAL));
    }
    words.insert(last(3) + 8, page(frame(9), false));
    let change = [
        Await(1),
        Write(last(1) + 8, page(frame(PAGES + 1), false)),
        Dsb,
        Tell,
    ];
    let own = [Tell, Await(2), Tlbi(range, All::Here), Dsb];
    // The change comes while it waits.
    hold_without(
        &[Event::Overtaken],
        &History {
            words,
            cpus: vec![
                (
                    A,
                    [&runs[..], &own, &runs, &runs, &[Do::Program(B)], &runs].concat(),
                ),
                (C, change.to_vec()),
            ],
            units: 48,
        },
    );
}

/// Another program goes on from a page that both have to one of its own, and links the two, just as the first gets the page back that it had
/// dropped for itself. It has another one behind it, and nobody does a `TLBI` for that.
#[test]
fn what_another_program_puts_beside_a_page_does_not_come_back_with_it() {
    let range = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let own = [Tlbi(range, All::Here), Dsb];
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let mut words = tables(&[&[Some(0), Some(1)], &[Some(0), Some(3)]], GLOBAL);
    words.insert(last(3), page(frame(PAGES), GLOBAL));
    for first in [&[Tell][..], &[Tell, Await(2)]] {
        for comes in [&[Await(1)][..], &[Await(1), Run(PART), Tell]] {
            // Whoever waits for a second word gets it.
            if first.len() == 2 && comes.len() == 1 {
                continue;
            }
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&runs[..2], first, &own, &runs, &runs].concat()),
                    (B, [comes, &runs[1..], &runs[1..]].concat()),
                ],
                units: 48,
            });
        }
    }
}

/// The same for a page that is global, where both name an ASID that nobody runs.
#[test]
fn a_tlbi_for_a_global_page_waits_for_who_was_made_to_leave_by_the_one_before() {
    let its = Drop::Page {
        va: PAGE,
        asid: Some(4),
        last: true,
    };
    let drop = Tlbi(its, EVERYWHERE);
    let write = Write(last(0) + 8, page(frame(9), GLOBAL));
    for between in [&[Tell][..], &[Run(0), Tell]] {
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL),
            cpus: vec![
                (A, vec![Run(0), Run(PAGE), Tell, Run(PAGE)]),
                (B, [&[Await(1), write, Dsb, drop], between].concat()),
                (C, vec![Await(2), drop, Dsb]),
            ],
            units: 32,
        });
    }
}

/// A page that has become global leaves the run of its program, as another program has the page beside it with something else in
/// its place. Then a `TLBI` names another ASID: it is for that page still.
#[test]
fn a_global_page_that_leaves_the_others_goes_with_a_tlbi_that_names_another_asid() {
    let runs = [Run(0), Run(PAGE)];
    let its = |asid| Drop::Page {
        va: PAGE,
        asid,
        last: true,
    };
    let change = |to, asid| {
        let write = Write(last(0) + 8, page(frame(to), GLOBAL));
        [write, Dsb, Tlbi(its(asid), EVERYWHERE), Dsb, Tell]
    };
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(last(1), page(frame(0), false));
    hold(&History {
        words,
        cpus: vec![
            (
                A,
                [
                    &runs[..],
                    &[Tell, Await(2)],
                    &runs,
                    &[Tell, Await(5)],
                    &runs,
                ]
                .concat(),
            ),
            (B, [&[Await(3)], &runs[..], &[Tell], &runs].concat()),
            (
                C,
                [
                    &[Await(1)],
                    &change(1, None)[..],
                    &[Await(4)],
                    &change(9, Some(4)),
                ]
                .concat(),
            ),
        ],
        units: 32,
    });
}

/// What is global is every program's, as long as the TLB has it. A `TLBI` for its address takes it out whatever ASID that names, and
/// then only who finds it by its own tables has it again: not a program that has something else there, though its CPU has been in
/// the page as another program. The entry is what it was.
#[test]
fn what_was_global_is_no_longer_another_programs_once_a_tlbi_has_named_it() {
    for is_last in [true, false] {
        for asid in [None, Some(1), Some(4)] {
            let drop = Tlbi(
                Drop::Page {
                    va: 0,
                    asid,
                    last: is_last,
                },
                EVERYWHERE,
            );
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
            words.insert(last(0), page(frame(0), GLOBAL));
            let comes = [Run(0), Do::Program(B), Run(PAGE), Tell, Await(2)];
            // The `TLBI` comes while it waits.
            hold_without(
                &[Event::Overtaken],
                &History {
                    words,
                    cpus: vec![
                        (A, [&comes[..], &[Run(0), Run(PAGE), Run(0)]].concat()),
                        (C, vec![Await(1), drop, Dsb, Tell]),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// Two programs share a table of global pages, and one of them gets another in its place while it runs. The other keeps what it has,
/// and the first is dropped as a whole as well, or the other one is taken from the table too.
#[test]
fn who_loses_a_shared_table_finds_nothing_of_it_whatever_is_dropped_next() {
    let its = |asid| Drop::Page {
        va: 0,
        asid: Some(asid),
        last: false,
    };
    let runs = [Run(0), Run(PAGE)];
    let loses = |program: Program| {
        let write = Write(program.1, table(last(1)));
        [write, Dsb, Tlbi(its(program.0), EVERYWHERE), Dsb]
    };
    let whole = [Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    let ways = [&[][..], &whole, &loses(B)];
    for (next, global) in ways.iter().flat_map(|next| [(next, GLOBAL), (next, false)]) {
        let words = tables(&[&[Some(0)], &[Some(0)], &[Some(1)]], global);
        for there in [&[][..], &[Do::Program(B), Run(0), Do::Program(A)]] {
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&runs[..], there, &[Tell, Await(2)], &runs].concat()),
                    (B, [&runs[..], &[Await(2)], &runs].concat()),
                    (C, [&[Await(1)], &loses(A)[..], *next, &[Tell]].concat()),
                ],
                units: 32,
            });
        }
    }
}

/// Two programs share a table of global pages, and one gets another in its place. The `TLBI` for that names an address where nobody
/// has run anything, and later one for the last level alone names the page: its entry in the shared table is what it was.
#[test]
fn who_has_another_table_finds_the_old_pages_until_each_was_named() {
    let named = |va, asid, last| Tlbi(Drop::Page { va, asid, last }, EVERYWHERE);
    let write = Write(root(0), table(last(1)));
    let runs = [Run(0), Run(PAGE)];
    // Or it names the ASID.
    let whole = Tlbi(Drop::Asid(1), EVERYWHERE);
    let ways = [None, Some(1), Some(2)];
    let ways = ways.map(|asid| [(asid, named(3 * PAGE, Some(1), false)), (asid, whole)]);
    for (asid, drop) in ways.into_iter().flatten() {
        for back in [&[][..], &[Do::Program(C), Run(0), Do::Program(A)]] {
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(0)], &[Some(1)]], GLOBAL),
                cpus: vec![
                    (A, [&runs[..], &[Tell, Await(2)], back, &runs].concat()),
                    (B, [&runs[..], &[Await(2)], &runs].concat()),
                    (
                        C,
                        vec![
                            Await(1),
                            write,
                            Dsb,
                            drop,
                            Dsb,
                            named(0, asid, true),
                            Dsb,
                            Tell,
                        ],
                    ),
                ],
                units: 32,
            });
        }
    }
}

/// The same where all code of the table's addresses goes in between, and another program on the same vCPU brings it again.
#[test]
fn who_has_another_table_finds_nothing_that_comes_there_later() {
    let its = Drop::Page {
        va: PART + 3 * PAGE,
        asid: Some(1),
        last: false,
    };
    let runs = [Run(PART), Run(PART + PAGE)];
    let needs = (0..12).map(|n| Run(n * 4));
    let mut words = tables(&[&[None, Some(1)], &[None, Some(1)], &[Some(0)]], GLOBAL);
    words.insert(root(2) + 8, 0);
    // The other table has no pages, and it comes while nobody else runs.
    hold_without(
        &[Event::Other, Event::Waits],
        &History {
            words,
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Tell, Await(3), Do::Program(B)],
                        &runs,
                        &[Do::Program(A), Run(PART)],
                    ]
                    .concat(),
                ),
                (
                    C,
                    [Await(1)].into_iter().chain(needs).chain([Tell]).collect(),
                ),
                (
                    C,
                    vec![
                        Await(2),
                        Write(root(0) + 8, table(last(2))),
                        Dsb,
                        Tlbi(its, EVERYWHERE),
                        Dsb,
                        Tell,
                    ],
                ),
            ],
            units: 8,
        },
    );
}

/// Nobody has a table of global pages any more, and it is written anew for the next program, at the same addresses. No `TLBI` says so of
/// what is in it, as nothing leads there meanwhile. One of its pages is what it was.
#[test]
fn a_shared_table_that_nobody_had_meanwhile_is_a_new_one() {
    let named = |va, asid| {
        let last = false;
        Tlbi(Drop::Page { va, asid, last }, EVERYWHERE)
    };
    let runs = [Run(0), Run(PAGE)];
    for asid in [None, Some(1)] {
        hold(&History {
            words: tables(&[&[Some(0)], &[None], &[Some(1)]], GLOBAL),
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Tell, Await(2), Do::Program(B), Run(PAGE)],
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    C,
                    vec![
                        Await(1),
                        Write(root(0), 0),
                        Dsb,
                        named(0, asid),
                        named(PAGE, asid),
                        Dsb,
                        Write(last(0), page(frame(9), GLOBAL)),
                        Dsb,
                        Write(root(1), table(last(0))),
                        Dsb,
                        Tell,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// Nobody has a page any more, as the tables that lead there may have changed, and its entry has not. The first who comes again walks by
/// it as it changes, before anybody knows by which entry he came.
#[test]
fn who_comes_first_again_to_a_page_hears_of_a_change_of_its_entry() {
    let its = |is_last| Drop::Page {
        va: 0,
        asid: None,
        last: is_last,
    };
    for global in [false, GLOBAL] {
        hold(&History {
            words: tables(&[&[Some(0)], &[None], &[None]], global),
            cpus: vec![
                (A, vec![Run(0), Tell, Await(2), Tell, Run(0), Run(0)]),
                (
                    C,
                    vec![
                        Await(1),
                        Tlbi(its(false), EVERYWHERE),
                        Dsb,
                        Tell,
                        Await(3),
                        Write(last(0), page(frame(9), global)),
                        Dsb,
                        Tlbi(its(true), EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// Two programs have a page by tables of their own, and the second looks for it for the first time as its entry changes. What is known of
/// the page is the other entry, which is what it was.
#[test]
fn who_comes_by_another_entry_hears_of_a_change_of_that() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(last(1), page(frame(0), false));
    for asid in [None, Some(2)] {
        let its = Drop::Page {
            va: 0,
            asid,
            last: true,
        };
        hold(&History {
            words: words.clone(),
            cpus: vec![
                (A, vec![Run(0), Run(0), Tell]),
                (B, vec![Await(1), Tell, Run(0), Run(0)]),
                (
                    C,
                    vec![
                        Await(2),
                        Write(last(1), page(frame(9), false)),
                        Dsb,
                        Tlbi(its, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// A program gets another table in the place of one while it runs. The `TLBI` for that names an address where nobody has run anything,
/// and the next one, for the last level alone, the page: its entry in the old table is what it was, but that is no longer the program's.
#[test]
fn an_entry_that_nothing_leads_to_any_more_says_nothing_of_a_page() {
    let runs = [Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let named = |va, last| Tlbi(Drop::Page { va, asid, last }, EVERYWHERE);
            let pages = Drop::Pages {
                va: 0,
                count: 2,
                asid,
            };
            for drop in [named(0, true), Tlbi(pages, EVERYWHERE)] {
                let changes = [
                    Await(1),
                    Write(root(0), table(last(1))),
                    Dsb,
                    named(3 * PAGE, false),
                    Dsb,
                ];
                hold(&History {
                    words: tables(&[&[Some(0)], &[None], &[Some(1)]], global),
                    cpus: vec![
                        (A, [&runs[..], &[Tell, Await(2)], &runs].concat()),
                        (A, [&runs[..], &runs].concat()),
                        (C, [&changes[..], &[drop, Dsb, Tell]].concat()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// A `TLBI` finds that an entry says what it said, and only then that changes. Who had other tables all the while can't have read it in
/// between, so the page is another one as he comes back, though no `TLBI` was after the change. He has run something there, or nothing,
/// or the tables of nobody are in the place of his own, as the kernel has it while a program is at EL1.
fn an_entry_that_changes_while_a_vcpu_has_other_tables_is_read_again() {
    let runs = [Run(0), Run(PAGE)];
    let away = [(A, &runs[..]), (A, &[]), (C, &[]), ((B.0, C.1), &[])];
    for (to, there) in away {
        for (asid, last) in [
            (None, true),
            (None, false),
            (Some(1), true),
            (Some(2), true),
        ] {
            let named = Drop::Page {
                va: PAGE,
                asid,
                last,
            };
            for (at, entry) in [
                (self::last(1) + 8, page(frame(10), GLOBAL)),
                (root(1), table(self::last(2))),
            ] {
                // Where a table leads is still known behind a `TLBI` for the last level alone, or for another program.
                if at == root(1) && last {
                    continue;
                }
                let change = [Await(1), Tlbi(named, EVERYWHERE), Dsb, Write(at, entry)];
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[None], &[Some(2)]], GLOBAL),
                    cpus: vec![
                        (
                            B,
                            [
                                &runs[..],
                                &[Do::Program(to)],
                                there,
                                &[Tell, Await(2), Do::Program(B)],
                                &runs,
                            ]
                            .concat(),
                        ),
                        (C, [&change[..], &[Dsb, Tell]].concat()),
                        (B, runs.to_vec()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

in_parts! { an_entry_that_changes_while_a_vcpu_has_other_tables_is_read_again of 2:
    an_entry_that_changes_while_a_vcpu_has_other_tables_is_read_again_1_of_2 1
    an_entry_that_changes_while_a_vcpu_has_other_tables_is_read_again_2_of_2 2
}

/// The same for a table that the vCPU knows by one program, while it is in another that gets the table only then.
#[test]
fn an_entry_that_changes_before_a_program_gets_its_table_is_read_again() {
    let runs = [Run(0), Run(PAGE)];
    for last in [true, false] {
        for there in [&[][..], &[Run(PART)]] {
            let named = Drop::Page {
                va: PAGE,
                asid: None,
                last,
            };
            let change = [
                Await(1),
                Tlbi(named, EVERYWHERE),
                Dsb,
                Write(self::last(0) + 8, page(frame(10), GLOBAL)),
                Write(root(1), table(self::last(0))),
                Dsb,
                Tell,
            ];
            hold(&History {
                words: tables(&[&[Some(0)], &[None, Some(1)], &[None]], GLOBAL),
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[Do::Program(B)],
                            there,
                            &[Tell, Await(2)],
                            &runs,
                            &[Do::Program(A)],
                            &runs,
                        ]
                        .concat(),
                    ),
                    (C, change.to_vec()),
                ],
                units: 32,
            });
        }
    }
}

/// One vCPU writes the tables and another does the `TLBI`, for itself alone or for all: the entry changes before that, during it or behind
/// it. In the last case the old page may go on until the next `TLBI`, and no longer: whether a table is as it was at the last one is for
/// whoever wrote it to say, and not for who does the `TLBI`.
#[test]
fn a_tlbi_is_for_what_another_vcpu_wrote_since_the_last_one() {
    let runs = [Run(0), Run(PAGE)];
    let its = Drop::Page {
        va: PAGE,
        asid: Some(1),
        last: true,
    };
    for global in [false, GLOBAL] {
        for all in [All::Here, EVERYWHERE] {
            for drop in [Drop::All, Drop::Asid(1), its] {
                // What names an ASID alone is for nothing global.
                if global && matches!(drop, Drop::Asid(_)) {
                    continue;
                }
                let tlbi = [Tlbi(drop, all), Dsb];
                let writes = [
                    Await(1),
                    Write(last(0) + 8, page(frame(9), global)),
                    Dsb,
                    Tell,
                ];
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(0)], &[None]], global),
                    cpus: vec![
                        (
                            A,
                            [
                                &runs[..],
                                &[Tell],
                                &tlbi,
                                &runs,
                                &[Await(2)],
                                &tlbi,
                                &[Tell],
                                &runs,
                            ]
                            .concat(),
                        ),
                        (C, writes.to_vec()),
                        (A, [&runs[..], &[Await(3)], &runs].concat()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// The kernel clears a page's access flag to hear of the next access to it, and sets it again with no `TLBI`. In between nobody gets
/// to the page's code by a link, a lookup, a shut gate or the return stack, though the entry leads to the same frame as before.
#[test]
fn a_page_whose_access_flag_is_clear_is_run_by_nobody() {
    let runs = [Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let named = Drop::Page {
                va: PAGE,
                asid,
                last: true,
            };
            let entry = page(frame(1), global);
            let change = [
                Await(2),
                Write(last(0) + 8, unused(entry)),
                Dsb,
                Tlbi(named, EVERYWHERE),
                Dsb,
                Tell,
                Write(last(0) + 8, entry),
                Dsb,
                Tell,
            ];
            // It is the same page as before.
            hold_without(
                &[Event::Other],
                &History {
                    words: tables(&[&[Some(0)], &[Some(0)], &[None]], global),
                    cpus: vec![
                        (
                            A,
                            [
                                &runs[..],
                                &[Bl(PAGE), Tell, Await(3)],
                                &runs,
                                &[Ret(PAGE), Await(4)],
                                &runs,
                            ]
                            .concat(),
                        ),
                        (A, [&runs[..], &[Tell], &runs, &runs].concat()),
                        (C, change.to_vec()),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// A `TLBI` for many addresses goes through the runs while others have the cache's lock. Meanwhile somebody finds that one page of a run
/// is another one now, so that the old one gets a run of its own, whose mark all have who had the first one's. They lose it too.
#[test]
fn a_page_that_gets_a_run_of_its_own_during_a_tlbi_for_many_addresses_goes_as_well() {
    let runs = [Run(0), Run(PAGE)];
    for asid in [None, Some(1), Some(3)] {
        for (entry, comes) in [(page(frame(9), GLOBAL), PAGE), (0, 0)] {
            let named = Drop::Pages {
                va: 0,
                count: 2,
                asid,
            };
            let change = [
                Await(1),
                Write(last(0) + 8, entry),
                Dsb,
                Tlbi(named, EVERYWHERE),
                Dsb,
                Tell,
            ];
            let then = if comes == 0 { Run(0) } else { Run(PAGE) };
            // Where the entry goes, nothing else comes there.
            hold_without(
                &[Event::Other],
                &History {
                    words: tables(&[&[Some(0)], &[Some(0)], &[None]], GLOBAL),
                    cpus: vec![
                        (A, [&runs[..], &[Tell, Await(2), Run(0), then]].concat()),
                        (C, change.to_vec()),
                        (B, vec![Await(1), Run(0), then]),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// The same for one page that a `TLBI` names: it goes to a run of its own between the look for its run and the taking of that one's marks.
#[test]
fn a_page_that_gets_a_run_of_its_own_during_a_tlbi_for_it_goes_as_well() {
    for asid in [None, Some(1), Some(3)] {
        for is_last in [true, false] {
            let named = Drop::Page {
                va: PAGE,
                asid,
                last: is_last,
            };
            let change = [
                Await(1),
                Write(last(0) + 8, 0),
                Dsb,
                Tlbi(named, EVERYWHERE),
                Dsb,
                Write(last(0) + 8, page(frame(9), GLOBAL)),
                Dsb,
                Tell,
            ];
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(0)], &[None]], GLOBAL),
                cpus: vec![
                    (
                        A,
                        vec![Run(0), Run(PAGE), Tell, Await(2), Run(PAGE), Run(0)],
                    ),
                    (C, change.to_vec()),
                    (B, vec![Await(1), Run(0), Await(2), Run(PAGE)]),
                ],
                units: 32,
            });
        }
    }
}

/// The same while somebody finds one of the pages for an ASID alone. So it sleeps, and comes to another run. Whoever is in it since
/// before that is waited for.
#[test]
fn who_is_in_a_page_that_sleeps_during_a_tlbi_for_many_addresses_is_waited_for() {
    for asid in [None, Some(1), Some(3)] {
        for beside in [&[][..], &[Run(0)]] {
            let named = Drop::Pages {
                va: PAGE,
                count: 2,
                asid,
            };
            let change = [
                Await(2),
                Write(last(0) + 8, page(frame(9), GLOBAL)),
                Dsb,
                Tlbi(named, EVERYWHERE),
                Dsb,
            ];
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
            words.insert(last(1) + 8, page(frame(1), false));
            hold(&History {
                words,
                cpus: vec![
                    (A, [beside, &[Run(PAGE), Tell, Loop(PAGE)]].concat()),
                    (C, change.to_vec()),
                    (B, vec![Run(2 * PAGE), Tell, Run(PAGE)]),
                ],
                units: 32,
            });
        }
    }
}

/// EL1's pages are one run for half of all addresses. A `TLBI` for a few of them that are in another table than the first ones takes its mark
/// as well, by each of the ways: for few pages, for many, and of one vCPU for itself.
#[test]
fn code_of_el1_goes_with_a_tlbi_for_the_table_of_any_of_its_pages() {
    let calls = [Call(0), Call(PART), Call(PART + PAGE), Call(0)];
    for global in [false, GLOBAL] {
        for (asid, all) in [
            (None, EVERYWHERE),
            (Some(1), EVERYWHERE),
            (None, All::Here),
            (Some(1), All::Here),
        ] {
            for count in [1, 2, PAGES] {
                let named = Drop::Pages {
                    va: PART,
                    count,
                    asid,
                };
                let change = [
                    Write(last(1), page(frame(9), global)),
                    Dsb,
                    Tlbi(named, all),
                    Dsb,
                ];
                let words = tables(&[&[Some(0), Some(1)], &[None], &[None]], global);
                let cpus = if all == All::Here {
                    vec![
                        (A, [&calls[..], &change, &calls].concat()),
                        (A, calls.to_vec()),
                    ]
                } else {
                    let goes = [&calls[..], &[Tell, Await(2)], &calls].concat();
                    let change = [&[Await(1)][..], &change, &[Tell]].concat();
                    vec![(A, goes), (C, change)]
                };
                // The other vCPU's change comes while this one waits.
                hold_without(
                    &[Event::Overtaken],
                    &History {
                        words,
                        cpus,
                        units: 32,
                    },
                );
            }
        }
    }
}

/// As a kernel gives up code that it needed at its start: first all entries go, and one `TLBI` for them comes behind. Whoever looks at the
/// run meanwhile, or behind it, has the others all the same, and those that are gone fall asleep. One comes back as it was and wakes. Then
/// the same goes once more, and it comes back as another page.
#[test]
fn pages_of_el1_whose_entries_are_gone_before_the_tlbi_for_them_are_left() {
    let calls = [Call(0), Call(PART), Call(PART + PAGE), Call(0)];
    let again = [Call(0), Call(PART), Call(0)];
    for global in [false, GLOBAL] {
        for count in [2, PAGES] {
            let named = Drop::Pages {
                va: PART,
                count,
                asid: None,
            };
            let goes = |to: u64| {
                let gone = (0..count).map(|n| Write(last(1) + n * 8, 0));
                let behind = [
                    Dsb,
                    Tlbi(named, EVERYWHERE),
                    Dsb,
                    Write(last(1), page(frame(to), global)),
                    Dsb,
                    Tell,
                ];
                gone.chain(behind).collect::<Vec<_>>()
            };
            let changes = [&[Await(1)][..], &goes(PAGES), &[Await(3)], &goes(9)].concat();
            let runs = [
                &calls[..],
                &[Tell, Await(2)],
                &again,
                &[Tell, Await(4)],
                &again,
            ]
            .concat();
            hold_without(
                &[Event::Overtaken],
                &History {
                    words: tables(&[&[Some(0), Some(1)], &[None], &[None]], global),
                    cpus: vec![(A, runs), (C, changes), (A, vec![Call(0); 4])],
                    units: 32,
                },
            );
        }
    }
}

/// EL1 comes to code of the low half by a gate that is shut for it alone: another vCPU has made that code. Another program has another
/// page there.
#[test]
fn el1_that_came_by_a_shut_gate_finds_the_next_programs_code() {
    let calls = [Call(0), Call(PAGE)];
    for global in [false, GLOBAL] {
        for first in [&[][..], &[Run(0)]] {
            let goes = [
                &[Await(1)][..],
                first,
                &calls,
                &[Do::Program(B)],
                &calls,
                &[Do::Program(A)],
                &calls,
            ];
            hold(&History {
                words: tables(&[&[Some(0)], &[Some(1)], &[None]], global),
                cpus: vec![
                    (A, [&calls[..], &[Tell], &calls].concat()),
                    (A, goes.concat()),
                ],
                units: 32,
            });
        }
    }
}

/// A gate is shut for a vCPU that has walked, and as it does so the page goes: its code changes, another page comes to the address, or
/// it sleeps and wakes in the run of another program. The entry that leads to the gate is the same all along, or that of the new unit.
#[test]
fn who_is_let_in_at_a_shut_gate_is_in_no_page_that_went_meanwhile() {
    let runs = [Run(0), Run(PAGE)];
    for global in [false, GLOBAL] {
        let at = page(frame(9), global);
        for change in [
            &[
                Code(frame(1)),
                Dsb,
                Tlbi(Drop::Code(frame(1)), EVERYWHERE),
                Dsb,
            ][..],
            &[Write(last(0) + 8, at), Dsb, all_at(PAGE, EVERYWHERE), Dsb],
            &[
                Tlbi(Drop::Asid(1), EVERYWHERE),
                Dsb,
                Do::Program(B),
                Run(PAGE),
            ],
        ] {
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
            words.insert(last(1) + 8, page(frame(1), !global));
            let again = [Tell, Await(2)];
            // Without a change of memory, both programs have the same page there. And a `TLBI` for an ASID takes nothing from pages that are
            // global, so its `dsb` waits for nobody.
            let is_same = matches!(change[0], Tlbi(..));
            let lacks = match (is_same, global) {
                (true, GLOBAL) => &[Event::Other, Event::Waits][..],
                (true, _) => &[Event::Other],
                _ => &[],
            };
            hold_without(
                lacks,
                &History {
                    words,
                    cpus: vec![
                        (A, [&runs[..], &again, &runs].concat()),
                        (A, [&[Await(1)][..], &runs, &runs].concat()),
                        (
                            A,
                            [&runs[..], &[Await(1)], change, &[Tell, Run(PAGE)]].concat(),
                        ),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// Two `TLBI`s for that at once, of two vCPUs, and the program is still in the page.
#[test]
fn the_second_that_takes_a_shared_table_away_waits_as_well() {
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: false,
    };
    let drop = Tlbi(its, EVERYWHERE);
    let write = Write(root(0), table(last(1)));
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(0)], &[Some(1)]], GLOBAL),
        cpus: vec![
            (A, vec![Run(0), Run(PAGE), Tell, Run(0), Run(PAGE)]),
            (B, vec![Await(1), write, Dsb, drop, Tell, Run(0), Dsb]),
            (C, vec![Await(2), drop, Dsb]),
        ],
        units: 32,
    });
}

/// Two programs have a global page by tables of their own. The entry of one of them changes, that by which the page was found first or
/// the other.
#[test]
fn a_page_with_two_entries_goes_with_a_change_of_either() {
    let runs = [Run(0), Run(PAGE), Run(0)];
    for of in [0, 1] {
        for asid in [None, Some(1), Some(2)] {
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
            words.insert(last(1), page(frame(0), GLOBAL));
            words.insert(last(1) + 8, page(frame(1), GLOBAL));
            let drop = Drop::Page {
                va: 0,
                asid,
                last: true,
            };
            let change = [
                Write(last(of), page(frame(9), GLOBAL)),
                Dsb,
                Tlbi(drop, EVERYWHERE),
                Dsb,
            ];
            hold(&History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[Do::Program(B)],
                            &runs,
                            &[Do::Program(A)],
                            &runs,
                        ]
                        .concat(),
                    ),
                    (B, [&runs[..], &runs, &runs].concat()),
                    (C, change.to_vec()),
                ],
                units: 32,
            });
        }
    }
}

/// Nobody has run anything at these addresses, and the first who does so comes as the entry changes and its `TLBI` finds no code
/// there. The vCPU that says so has the kernel's code for it already, so it waits for no lock that the other one has.
#[test]
fn a_tlbi_that_finds_no_code_is_heard_by_who_brings_the_first() {
    let change = |to, drop| {
        let entry = Write(last(1), page(frame(to), false));
        [entry, Dsb, drop, Dsb]
    };
    let its = Drop::Page {
        va: PART,
        asid: Some(1),
        last: true,
    };
    for drop in [
        all_at(PART, EVERYWHERE),
        Tlbi(its, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Tlbi(Drop::All, EVERYWHERE),
    ] {
        for before in [&[][..], &[Run(0)]] {
            let goes = [Run(PART), Run(PART), Run(PART + PAGE)];
            hold(&History {
                words: tables(&[&[Some(0), Some(1)], &[None], &[None]], false),
                cpus: vec![
                    (A, [before, &[Await(1), Tell], &goes].concat()),
                    (
                        C,
                        [
                            // It goes to EL0 and back, to come to the same instructions again.
                            &change(8, drop)[..],
                            &[Run(0), Tell, Await(2)],
                            &change(9, drop),
                        ]
                        .concat(),
                    ),
                ],
                units: 16,
            });
        }
    }
}

/// Nobody has a program's code any more, so it is what sleeps and then goes when another needs room. Its own vCPU looks for it
/// again just then.
#[test]
fn code_that_makes_room_while_somebody_looks_for_it_again_is_found_or_made_anew() {
    let needs = |from: u64| (from..from + 8).map(|n| Run(n * 4));
    for global in [false, GLOBAL] {
        for drop in [Drop::All, Drop::Asid(1)] {
            let drops = [Await(1), Tlbi(drop, EVERYWHERE), Dsb];
            let goes = [Run(0), Run(PAGE), Tell, Await(2), Tell, Run(PAGE), Run(0)];
            // The code goes while its vCPU waits. If it is global it has lost nothing by the `TLBI` for an ASID.
            let lacks = [Event::Overtaken, Event::Waits];
            let is_kept = global && matches!(drop, Drop::Asid(_));
            hold_without(
                &lacks[..if is_kept { 2 } else { 1 }],
                &History {
                    words: tables(&[&[Some(0)], &[Some(1)], &[None]], global),
                    cpus: vec![
                        (A, goes.to_vec()),
                        (
                            B,
                            drops
                                .into_iter()
                                .chain(needs(0))
                                .chain([Tell, Await(3)])
                                .chain(needs(8))
                                .collect(),
                        ),
                    ],
                    units: 12,
                },
            );
        }
    }
}

/// There is no room for the next code, so the oldest goes, with a vCPU still in it. While the one that needs the room waits for
/// that vCPU, so does a `TLBI` for the address, though there is no code left.
#[test]
fn a_tlbi_waits_for_who_is_still_in_code_that_made_room() {
    // Of another program's ASID, and the code of the other page that it names stays.
    let both = Drop::Pages {
        va: 0,
        count: PART / PAGE + 1,
        asid: Some(4),
    };
    for (global, drop) in [
        (false, all_at(PART, EVERYWHERE)),
        (GLOBAL, Tlbi(both, EVERYWHERE)),
    ] {
        let mut words = tables(&[&[None, Some(1)], &[Some(0)], &[None]], false);
        words.insert(last(1), page(frame(PAGES), global));
        let needs = (0..16).map(|n| Run(n * 4));
        let write = Write(last(1), page(frame(9), global));
        hold(&History {
            words,
            cpus: vec![
                (A, vec![Run(PART), Tell, Run(PART), Run(PART)]),
                (B, [Await(1)].into_iter().chain(needs).collect()),
                (C, vec![Await(1), write, Dsb, drop, Dsb]),
            ],
            units: 8,
        });
    }

    // The same while the page is on its way out: the `TLBI` waits for no lock, as its vCPU has the kernel's code for it.
    let needs = |n: Range<u64>| n.map(|n| Run(n * 4));
    let change = |to| {
        let entry = Write(last(1), page(frame(to), false));
        [entry, Dsb, all_at(PART, EVERYWHERE), Dsb]
    };
    let there = [Run(PART), Tell, Await(3), Start, Run(PART), Run(PART)];
    let history = History {
        words: tables(&[&[None, Some(1)], &[Some(0)], &[None]], false),
        cpus: vec![
            (A, [&[Await(1)], &there[..]].concat()),
            (
                B,
                [Await(2)]
                    .into_iter()
                    .chain(needs(0..6))
                    .chain([Tell, Await(4)])
                    .chain(needs(6..12))
                    .collect(),
            ),
            (
                C,
                [&change(4)[..], &[Run(0), Tell, Await(4)], &change(9)].concat(),
            ),
        ],
        units: 8,
    };
    hold_stops(&history, &[(0, 1, 12), (1, 1, 200)], &[2, 0, 1]);
}

/// A page's code changes, and what was made of it goes, as the next one looks for it. A vCPU is still in there, whom a `TLBI`
/// for the page waits for, though nothing is left at that address.
#[test]
fn a_tlbi_waits_for_who_is_still_in_code_that_is_gone() {
    let changes = [
        Await(1),
        Code(frame(4)),
        Dsb,
        Tlbi(Drop::Code(frame(4)), EVERYWHERE),
    ];
    for (program, finds) in [(A, &[Run(PART), Tell][..]), (B, &[Run(0), Tell])] {
        let mut words = tables(&[&[Some(0), Some(1)], &[Some(2), None], &[None]], false);
        words.insert(last(2), page(frame(4), false));
        hold(&History {
            words,
            cpus: vec![
                (A, vec![Run(PART), Tell, Run(PART), Run(PART)]),
                (program, [&changes[..], finds].concat()),
                (
                    C,
                    vec![
                        Await(2),
                        Write(last(1), page(frame(9), false)),
                        Dsb,
                        all_at(PART, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        });
    }
}

/// A vCPU has lost a page by one `TLBI`, and is on its way to find it again, with the page beside it, as the entry changes and
/// the next `TLBI` comes. What it has walked to by then doesn't count.
#[test]
fn what_is_dropped_again_while_somebody_looks_at_it_is_looked_at_again() {
    for drop in [
        all_at(0, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Tlbi(Drop::All, EVERYWHERE),
    ] {
        for goes in [[Run(PAGE), Run(0)], [Run(0), Run(PAGE)]] {
            hold(&History {
                words: tables(&[&[Some(0)], &[None], &[None]], false),
                cpus: vec![
                    (
                        A,
                        [&[Run(0), Run(PAGE), Tell, Await(2), Tell], &goes[..]].concat(),
                    ),
                    (
                        C,
                        vec![
                            Await(1),
                            all_at(0, EVERYWHERE),
                            Dsb,
                            Tell,
                            Await(3),
                            Write(last(0), page(frame(9), false)),
                            Dsb,
                            drop,
                            Dsb,
                        ],
                    ),
                ],
                units: 32,
            });
        }
    }
}

/// The same with many pages at once: all have others now, and the `TLBI` is for the first ones of them, for all, or for more
/// than there are.
#[test]
fn many_pages_that_are_dropped_while_somebody_looks_at_them_are_looked_at_again() {
    let four = |from: u64| (0..PAGES).map(move |n| Run((from + n) % PAGES * PAGE));
    for (changed, count) in [
        (1, 1),
        (2, 2),
        (3, 3),
        (PAGES, PAGES),
        (PAGES, PART / PAGE + 1),
    ] {
        for asid in [Some(1), None] {
            for from in [0, PAGES - 1] {
                let drop = Drop::Pages { va: 0, count, asid };
                let writes =
                    (0..changed).map(|n| Write(last(0) + n * 8, page(frame(8 + n), false)));
                let goes = four(0).chain([Tell, Await(2), Tell]).chain(four(from));
                let first = [Await(1), Tlbi(drop, EVERYWHERE), Dsb, Tell, Await(3)];
                let next = [Dsb, Tlbi(drop, EVERYWHERE), Dsb];
                hold_some(&History {
                    words: tables(&[&[Some(0)], &[None], &[None]], false),
                    cpus: vec![
                        (A, goes.chain(four(0)).collect()),
                        (C, first.into_iter().chain(writes).chain(next).collect()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// A vCPU is about to have two pages again, by one walk. Another program has the first page beside another second one, so that
/// one comes to be by itself just then, and its `TLBI` is only for who has it so.
#[test]
fn a_page_that_leaves_the_others_while_somebody_looks_at_it_is_looked_at_again() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(last(1), page(frame(0), false));
    let change = [
        Await(2),
        Write(last(0) + 8, page(frame(9), false)),
        Dsb,
        all_at(PAGE, EVERYWHERE),
        Dsb,
    ];
    let drops = [Tlbi(Drop::All, EVERYWHERE), Dsb, Tell];
    for goes in [[Run(PAGE), Run(0)], [Run(0), Run(PAGE)]] {
        hold(&History {
            words: words.clone(),
            cpus: vec![
                (A, [&[Run(0), Run(PAGE)], &drops[..], &goes].concat()),
                (B, vec![Await(1), Run(0), Tell]),
                (C, change.to_vec()),
            ],
            units: 32,
        });
    }
}

/// Two programs have the same two pages. A `TLBI` for the first page is for one of them, and the next for the other, which
/// comes back by the second page and goes on to the first.
#[test]
fn a_tlbi_for_one_program_and_then_for_the_other_is_heard_by_both() {
    let runs = [Run(0), Run(PAGE)];
    let back = [Run(PAGE), Run(0)];
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    for n in 0..2 {
        words.insert(last(1) + n * 8, page(frame(n), false));
    }
    let its = |asid| Drop::Page {
        va: 0,
        asid: Some(asid),
        last: true,
    };
    for (waits, told) in [(2, &[Tell][..]), (1, &[])] {
        hold(&History {
            words: words.clone(),
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Do::Program(B)],
                        &runs,
                        &[Tell, Await(waits), Do::Program(A)],
                        &back,
                        &[Do::Program(B)],
                        &back,
                    ]
                    .concat(),
                ),
                (
                    C,
                    [
                        &[
                            Await(1),
                            Tlbi(its(2), EVERYWHERE),
                            Write(last(0), page(frame(9), false)),
                            Dsb,
                            Tlbi(its(1), EVERYWHERE),
                            Dsb,
                        ],
                        told,
                    ]
                    .concat(),
                ),
            ],
            units: 32,
        });
    }
}

/// A frame that programs have at many addresses, and one of another's between them. Whoever comes to it at an address that is
/// new takes over what was made for another that nobody has any more. The first program has it at both its parts.
fn at_many_addresses(global: bool, beside: bool) -> BTreeMap<u64, u64> {
    let mut words = tables(
        &[
            &[Some(0), Some(1)],
            &[Some(2), Some(1)],
            &[Some(0), Some(2)],
        ],
        false,
    );
    for (table, frames, global) in [
        (0, [0, 0, 5, 0], global),
        (1, [0, 6, 0, 0], beside),
        (2, [6, 0, 0, 0], false),
    ] {
        for (n, its) in (0..).zip(frames) {
            words.insert(last(table) + n * 8, page(frame(its), global));
        }
    }
    words
}

/// The addresses of a frame come and go, each with a `TLBI`, for one of them or for all. Another vCPU has a page in between
/// that goes on to one of those that nobody has just then, and comes back to it, or is about to find it.
#[test]
fn code_that_nobody_has_goes_to_the_next_address_of_its_frame() {
    const NEXT: u64 = 2 * PAGE;
    // Between the two parts there is a gate, and between the two pages none.
    let around = [Run(PAGE), Run(PAGE + PART), Run(PAGE), Run(0), Run(PART)];
    let comes = [Run(3 * PAGE), Run(PART + NEXT), Run(PART + 3 * PAGE)];
    for (global, beside) in [(false, false), (GLOBAL, false), (GLOBAL, GLOBAL)] {
        let words = at_many_addresses(global, beside);
        for drop in [all_at(PART, EVERYWHERE), Tlbi(Drop::All, EVERYWHERE)] {
            let change = [Await(1), drop, Dsb];
            hold_some(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&around[..], &[Tell], &around, &around].concat()),
                    (B, [&change[..], &comes, &around].concat()),
                    (C, [&comes[..], &change, &[Run(NEXT)], &around].concat()),
                ],
                units: 32,
            });
        }
    }
}

/// Two vCPUs come to one frame at once, each at an address that is new, and a third has just lost the one that was there.
#[test]
fn two_that_come_to_a_frame_at_new_addresses_take_nothing_from_each_other() {
    for global in [false, GLOBAL] {
        let words = at_many_addresses(global, global);
        for (first, next) in [(0, 3 * PAGE), (PART, 3 * PAGE), (PART, PART + 2 * PAGE)] {
            let one = [Run(next), Run(next + 4), Run(next)];
            let other = [Run(PAGE), Run(PAGE + 4), Run(PAGE)];
            // No code changes, and they come behind the `dsb`.
            hold_without(
                &[Event::Other, Event::Waits],
                &History {
                    words: words.clone(),
                    cpus: vec![
                        (A, [&[Await(1)], &one[..]].concat()),
                        (B, [&[Await(1)], &other[..]].concat()),
                        (
                            A,
                            vec![Run(first), all_at(first, EVERYWHERE), Dsb, Tell, Run(first)],
                        ),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// Some have a page by an entry of its own, and others the same one by a [`block`]. The `TLBI` for the block names another page
/// of it: who had it by that finds what is there now, and the others may keep it. Any of them is the first to come, and with
/// or without the page beside it.
fn a_page_that_some_have_by_a_block_goes_with_a_tlbi_for_another_page_of_it() {
    let runs = [Run(0), Run(PAGE), Run(FAR), Run(0)];
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        for n in 0..PAGES {
            words.insert(last(0) + n * 8, page(LARGE + n * PAGE, global));
        }
        words.insert(root(1), block(LARGE, global));
        let drops = [Some(2), None].map(|asid| Drop::Page {
            va: 3 * PAGE,
            asid,
            last: false,
        });
        for (drop, all) in [
            (drops[0], EVERYWHERE),
            (drops[1], EVERYWHERE),
            (Drop::Asid(2), EVERYWHERE),
            (drops[0], All::Here),
        ] {
            let change = [
                Write(root(1), 0),
                Dsb,
                Tlbi(drop, all),
                Dsb,
                Write(root(1), to(Some(1))),
                Dsb,
            ];
            let turn = |to| [&[Do::Program(to)][..], &runs].concat();
            // Who has it by its own entry comes first, last, or whenever; and who changes it has had it by either.
            for (first, second) in [
                (&[Tell][..], &[Await(1)][..]),
                (&[Await(1)], &[Tell]),
                (&[], &[]),
            ] {
                let by_page = [&runs[..], first, &runs, &turn(B), &turn(A)].concat();
                let by_block = [&runs[..], second, &change, &runs, &turn(A), &turn(B)].concat();
                let beside = [&turn(A)[..], &turn(B), &turn(A), &turn(B)].concat();
                // What is global stays where the `TLBI` is for an ASID, and then nobody has anything else there.
                hold_some_without(
                    &[Event::Other],
                    &History {
                        words: words.clone(),
                        cpus: vec![(A, by_page), (B, by_block), (C, beside)],
                        units: 48,
                    },
                );
            }
        }
    }
}

in_parts! { a_page_that_some_have_by_a_block_goes_with_a_tlbi_for_another_page_of_it of 2:
    a_page_that_some_have_by_a_block_goes_with_a_tlbi_for_another_page_of_it_1_of_2 1
    a_page_that_some_have_by_a_block_goes_with_a_tlbi_for_another_page_of_it_2_of_2 2
}

/// Some have the pages by a [`block`], and then by a table that says the same. A `TLBI` that comes later names addresses without code
/// alone, as data beside code, and goes by who may still have the block.
#[test]
fn a_tlbi_for_data_counts_for_code_beside_it_for_as_long_as_somebody_has_the_block() {
    let runs = [Run(0), Run(PAGE), Run(0)];
    let at = |n: u64, asid| {
        let drop = Drop::Page {
            va: n * PAGE,
            asid: Some(asid),
            last: false,
        };
        [Dsb, Tlbi(drop, EVERYWHERE), Dsb]
    };
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None, Some(2)]], global);
        for n in 0..PAGES {
            words.insert(last(0) + n * 8, page(LARGE + n * PAGE, global));
        }
        words.insert(root(0), block(LARGE, global));
        // The same again, for other pages, or the same block back in its place.
        for (next, lacks) in [
            (to(Some(1)), &[][..]),
            (block(LARGE, global), &[Event::Other]),
        ] {
            for named in [0, 3] {
                let change = [
                    &[Write(root(0), to(Some(0)))][..],
                    &at(named, 1),
                    &at(3, 1),
                    &[Write(root(0), 0)],
                    &at(3, 1),
                    &[Write(root(0), next)],
                    &at(3, 1),
                    &[Write(root(0), 0)],
                    &at(3, 1),
                ]
                .concat();
                let goes = [
                    &runs[..],
                    &runs,
                    &[Do::Program(C)],
                    &[Do::Program(A)],
                    &runs,
                ];
                hold_some_without(
                    lacks,
                    &History {
                        words: words.clone(),
                        cpus: vec![(A, goes.concat()), (C, change), (A, runs.to_vec())],
                        units: 48,
                    },
                );
            }
        }
    }
}

/// Who does a `TLBI` keeps its marks if its tables still lead there. They may do so by a larger mapping than before, which others had long
/// before it: then it is as one that has found the pages by that.
#[test]
fn who_keeps_its_marks_by_a_larger_mapping_goes_with_a_tlbi_for_any_page_of_it() {
    let drop = |va, asid| {
        let asid = Some(asid);
        [
            Dsb,
            Tlbi(
                Drop::Page {
                    va,
                    asid,
                    last: false,
                },
                EVERYWHERE,
            ),
            Dsb,
        ]
    };
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None, Some(2)]], global);
        for n in 0..PAGES {
            words.insert(last(0) + n * 8, page(LARGE + n * PAGE, global));
        }
        words.insert(root(1), block(LARGE, global));
        for larger in [block(LARGE, global), block(LARGE, false)] {
            let keeps = [
                &[Run(0), Await(1), Run(0), Write(root(0), larger)][..],
                &drop(0, 1),
                &[Run(0), Tell, Run(0), Run(0), Await(3), Run(0)],
            ];
            let changes = [
                // It has the block first, and the pages alone then.
                &[Run(0), Write(root(1), to(Some(0))), Dsb][..],
                &[Tlbi(Drop::All, All::Here), Dsb, Run(0), Tell, Await(2)],
                // By these all know that nobody has it.
                &drop(PART + 3 * PAGE, 3),
                &drop(PART + 3 * PAGE, 3),
                &[Write(root(0), 0)],
                &drop(3 * PAGE, 1),
                &[Write(root(0), to(Some(1))), Dsb, Tell],
            ];
            hold(&History {
                words: words.clone(),
                cpus: vec![(A, keeps.concat()), (B, changes.concat())],
                units: 48,
            });
        }
    }
}

/// A vCPU has two pages by a [`block`], and another program has the second one alone, so that they come to be of two runs. Then the code of
/// one goes. The vCPU still goes by the block, as a later `TLBI` for data in that has to know.
#[test]
fn a_page_that_left_the_run_that_was_found_by_a_block_is_still_found_by_it() {
    let at = |va, asid| {
        let drop = Drop::Page {
            va,
            asid: Some(asid),
            last: false,
        };
        [Dsb, Tlbi(drop, EVERYWHERE), Dsb]
    };
    for goes in [0, 1] {
        for global in [false, GLOBAL] {
            let mut words = tables(&[&[Some(0)], &[Some(1)], &[None, Some(2)]], global);
            words.insert(last(1) + 8, page(LARGE + PAGE, global));
            words.insert(root(0), block(LARGE, global));
            let ic = Tlbi(Drop::Code(LARGE + goes * PAGE), EVERYWHERE);
            let stays = (1 - goes) * PAGE;
            let elsewhere = at(PART + 3 * PAGE, 3);
            let runs = [Run(0), Run(PAGE), Run(0)];
            // Not in between, as it would walk again then.
            let has = [&runs[..], &[Tell, Await(2), Run(stays)]];
            let changes = [
                // By a page, and its first one is another.
                &[Await(1), Run(PAGE)][..],
                &[Code(LARGE + goes * PAGE), Dsb, ic, Dsb],
                &elsewhere,
                &elsewhere,
                &[Write(root(0), 0)],
                &at(3 * PAGE, 1),
                &[Write(root(0), to(Some(0))), Dsb, Tell],
            ];
            hold(&History {
                words,
                cpus: vec![(A, has.concat()), (B, changes.concat())],
                units: 48,
            });
        }
    }
}

/// The first vCPU is on the way to its pages by a [`block`] that nobody else has any more, though others had it long before. Another one's
/// `TLBI`s for data come in between: one says nothing of the block, and one is for it. Later ones have to know that somebody has it now.
#[test]
fn a_tlbi_for_data_knows_of_who_is_just_finding_the_block_beside_it() {
    let at = |va, asid| {
        let drop = Drop::Page {
            va,
            asid: Some(asid),
            last: false,
        };
        [Dsb, Tlbi(drop, EVERYWHERE), Dsb]
    };
    let elsewhere = at(PART + 3 * PAGE, 3);
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None, Some(2)]], global);
        for n in 0..PAGES {
            words.insert(last(0) + n * 8, page(LARGE + n * PAGE, global));
        }
        for program in [0, 1] {
            words.insert(root(program), block(LARGE, global));
        }
        let before = [
            &[Run(0), Write(root(1), to(Some(0))), Dsb][..],
            &[Tlbi(Drop::All, All::Here), Dsb, Run(0)],
            &elsewhere,
            &elsewhere,
            &[Tell],
        ]
        .concat();
        let gone = [
            &[Write(root(0), 0)][..],
            &at(3 * PAGE, 1),
            &[Write(root(0), to(Some(1))), Dsb, Tell],
        ]
        .concat();
        for (finds, changes) in [
            (
                [Await(1), Run(0), Run(0), Await(2), Run(0)],
                [&before[..], &gone].concat(),
            ),
            (
                [Await(1), Run(0), Tell, Await(3), Run(0)],
                [&before[..], &elsewhere, &[Await(2)], &elsewhere, &gone].concat(),
            ),
        ] {
            hold(&History {
                words: words.clone(),
                cpus: vec![(A, finds.to_vec()), (B, changes)],
                units: 48,
            });
        }
        // It has had the block itself, and as it finds it again, the other one is about to note that it has none.
        let begin = [
            Run(0),
            Tlbi(Drop::All, All::Here),
            Dsb,
            Do::Program(A),
            Tell,
        ];
        let finds = [Await(2), Run(0), Tell, Await(4), Run(0)];
        let changes = [
            &[Await(1)][..],
            &elsewhere,
            &[Tell],
            &elsewhere,
            &[Await(3)],
            &elsewhere,
            &gone,
        ];
        hold(&History {
            words,
            cpus: vec![(B, [begin, finds].concat()), (C, changes.concat())],
            units: 48,
        });
    }
}

/// One vCPU takes what a program has found, and has not waited yet for who is in it. The `dsb` of another one's `TLBI`, for data beside
/// it by the same [`block`], waits too.
#[test]
fn a_tlbi_for_data_waits_for_who_is_still_in_code_that_it_found_by_a_block() {
    let at = |va, asid| {
        let drop = Drop::Page {
            va,
            asid: Some(asid),
            last: false,
        };
        [Dsb, Tlbi(drop, EVERYWHERE), Dsb]
    };
    let elsewhere = at(PART + 3 * PAGE, 3);
    let mut words = tables(&[&[Some(0)], &[None], &[None, Some(2)]], false);
    words.insert(root(0), block(LARGE, false));
    for drop in [Drop::Asid(1), Drop::All] {
        let takes = vec![
            Await(1),
            Write(root(0), 0),
            Dsb,
            Tlbi(drop, EVERYWHERE),
            Tell,
        ];
        let others = [&[Await(2)][..], &elsewhere, &elsewhere, &at(3 * PAGE, 1)];
        // The page goes, and no other comes.
        hold_without(
            &[Event::Other],
            &History {
                words: words.clone(),
                cpus: vec![
                    (A, vec![Run(0), Tell, Run(0), Run(0), Loop(0)]),
                    (B, takes),
                    (C, others.concat()),
                ],
                units: 32,
            },
        );
    }
}

/// Pages in a row are found by one mapping for all, and who gives its marks back comes in again as its table says what it said. That
/// is no walk, so nobody notes then that a `TLBI` for another page of the row is for these too: the walk before has to have done it.
/// The first who finds the pages has them one by one.
#[test]
fn who_comes_back_to_pages_in_a_row_hears_of_a_tlbi_for_another_one_of_them() {
    let range = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let own = [Tlbi(range, All::Here), Dsb];
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let mut words = tables(&[&[Some(0), Some(1)], &[Some(2), Some(3)], &[None]], false);
    for n in 0..PAGES {
        words.insert(last(1) + n * 8, page_of_row(LARGE + n * PAGE, false));
        words.insert(last(3) + n * 8, page(LARGE + n * PAGE, false));
        words.insert(last(4) + n * 8, page(frame(20 + n), false));
    }
    let drops = [(Some(1), false), (None, false), (Some(1), true)];
    for (asid, waits) in drops {
        let change = [
            // Before the vCPU is there again, or behind it.
            Await(if waits { 3 } else { 2 }),
            Write(root(0) + 8, 0),
            Dsb,
            Tlbi(page_of(PART + 3 * PAGE, asid, false), EVERYWHERE),
            Dsb,
            Write(root(0) + 8, to(Some(4))),
            Dsb,
        ];
        let its = [&[Await(1)], &runs[..], &[Tell], &own, &runs, &[Tell], &runs];
        hold(&History {
            words: words.clone(),
            cpus: vec![
                (B, [&runs[..], &[Tell], &runs].concat()),
                (A, [&its.concat()[..], &runs].concat()),
                (C, change.to_vec()),
            ],
            units: 48,
        });
    }
}

/// A vCPU finds code by the first larger mapping in a part, just as that changes. The `TLBI` names another page of it, where no code is, so
/// that whoever does it may think that there is nobody to wait for. Or the vCPU is there already.
#[test]
fn a_tlbi_for_a_page_without_code_is_for_the_code_that_the_same_mapping_has() {
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[None], &[None]], global);
        for n in 0..PAGES {
            words.insert(last(1) + n * 8, page_of_row(LARGE + n * PAGE, global));
            words.insert(last(2) + n * 8, page_of_row(LARGE + ROW + n * PAGE, global));
        }
        for (before, after) in [
            (to(Some(1)), to(Some(2))),
            (block(LARGE, global), block(LARGE + PART, global)),
        ] {
            words.insert(root(0) + 8, before);
            for asid in [None, Some(1)] {
                let change = [
                    Write(root(0) + 8, 0),
                    Dsb,
                    Tlbi(page_of(PART + 3 * PAGE, asid, false), EVERYWHERE),
                    Dsb,
                    Write(root(0) + 8, after),
                    Dsb,
                ];
                let runs = [Run(PART), Run(PART)];
                let history = History {
                    words: words.clone(),
                    cpus: vec![
                        (A, [&[Run(0), Await(1), Start][..], &runs, &runs].concat()),
                        (C, [&[Tell, Await(2)][..], &change].concat()),
                    ],
                    units: 32,
                };
                hold(&history);
                hold_stops(&history, &[(0, 1, 200)], &[1, 0]);
            }
        }
    }
}

/// Two vCPUs find a page by the first larger mapping in a part, for two programs. For one of them it changes, and the `TLBI`, which names a
/// page without code, saw nobody's note of such a mapping. If the other program's vCPU notes it next, that is no word for the first
/// one, which has walked before the change: it must not take that for a note from before its walk.
#[test]
fn who_finds_the_first_larger_mapping_walks_again_whoever_notes_it() {
    let mut words = tables(&[&[None], &[Some(2), Some(3)], &[None]], true);
    for n in 0..PAGES {
        words.insert(last(1) + n * 8, page_of_row(LARGE + n * PAGE, true));
        words.insert(last(3) + n * 8, page(LARGE + n * PAGE, true));
        words.insert(last(4) + n * 8, page_of_row(LARGE + ROW + n * PAGE, true));
    }
    for (before, after) in [
        (to(Some(1)), to(Some(4))),
        (block(LARGE, true), block(LARGE + PART, true)),
    ] {
        words.extend([(root(0) + 8, before), (root(2) + 8, before)]);
        let change = [
            Await(1),
            Write(root(0) + 8, 0),
            Dsb,
            Tlbi(page_of(PART + 3 * PAGE, Some(1), false), EVERYWHERE),
            Dsb,
            Write(root(0) + 8, after),
            Dsb,
        ];
        // The code is there already, found page by page.
        let there = [Run(PART), Run(PART + PAGE), Do::Program(A)];
        let begins = [Tlbi(Drop::All, All::Here), Dsb, Start];
        let runs = [Run(PART), Run(PART)];
        let history = History {
            words: words.clone(),
            cpus: vec![
                (B, [&there[..], &begins, &runs].concat()),
                (C, vec![Await(1), Run(PART)]),
                (C, change.to_vec()),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(&history, &[(0, 1, 150)], &[2, 1, 0]);
    }
}

/// The code of a page changes, so it is no longer among those that a `TLBI` looks for. A vCPU may still be in it, whom the
/// `TLBI` for another page of its block waits for.
#[test]
fn a_tlbi_waits_for_who_is_still_in_a_page_of_the_block_whose_code_changed() {
    let mut words = tables(&[&[None], &[Some(1)], &[None]], false);
    words.insert(root(0), block(LARGE, false));
    let its = Drop::Page {
        va: 3 * PAGE,
        asid: Some(1),
        last: true,
    };
    // Nothing comes in its place.
    hold_without(
        &[Event::Other],
        &History {
            words,
            cpus: vec![
                (A, vec![Run(0), Tell, Run(0), Run(0)]),
                (C, vec![Await(1), Tlbi(Drop::Code(LARGE), EVERYWHERE), Tell]),
                (
                    C,
                    vec![
                        Await(1),
                        Write(root(0), 0),
                        Dsb,
                        Await(2),
                        Tlbi(its, EVERYWHERE),
                        Dsb,
                    ],
                ),
            ],
            units: 32,
        },
    );
}

/// What the three programs have in one part: the first two pages are the same ones, and the third is each one's own or, as
/// long as the first program's is global, whatever a vCPU has found.
fn mostly_global(first: bool, last_one: bool) -> BTreeMap<u64, u64> {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], GLOBAL);
    for program in 1..3 {
        for n in 0..2 {
            words.insert(last(program) + n * 8, page(frame(n), GLOBAL));
        }
    }
    words.insert(last(0) + 2 * 8, page(frame(2), first));
    words.insert(last(1) + 2 * 8, page(frame(6), false));
    // The same page as the first one's.
    words.insert(last(2) + 2 * 8, page(frame(2), last_one));
    words
}

/// Code that is global until one page beside it is not: a vCPU has found that page for one ASID, by the entry that all had
/// it by, or by its own, and goes to a program that has another one there.
#[test]
fn a_page_of_one_asid_beside_global_ones_stays_with_its_program() {
    let runs = [Run(0), Run(PAGE), Run(FAR), Run(0)];
    let turn = |to| [&[Do::Program(to)][..], &runs].concat();
    let drops = [
        Tlbi(Drop::All, EVERYWHERE),
        all_at(FAR, EVERYWHERE),
        Tlbi(Drop::Asid(1), EVERYWHERE),
    ];
    for (first, last_one) in [(GLOBAL, false), (false, GLOBAL), (false, false)] {
        let words = mostly_global(first, last_one);
        // Its entry stays, or says something else of whom it is for.
        hold_some(&History {
            words: words.clone(),
            cpus: vec![
                (A, [&runs[..], &turn(B), &turn(A), &turn(B)].concat()),
                (C, [&runs[..], &turn(B), &turn(C), &turn(B)].concat()),
                (B, [&runs[..], &turn(C), &turn(B), &turn(A)].concat()),
            ],
            units: 48,
        });
        for drop in drops {
            let becomes = Write(last(0) + 2 * 8, page(frame(2), !first));
            hold_some(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&runs[..], &turn(A), &turn(B), &turn(A)].concat()),
                    (
                        A,
                        [&runs[..], &[becomes, Dsb, drop, Dsb], &turn(B)].concat(),
                    ),
                    (B, [&runs[..], &turn(A), &turn(B)].concat()),
                ],
                units: 48,
            });
        }
    }
}

/// A global page changes, and so does the one beside it that is one ASID's. Each `TLBI` that is for one of them has it
/// found again by whoever has it, in whichever program it is, and there are those for one vCPU alone.
fn a_global_page_goes_in_every_program_with_each_tlbi_that_is_for_it() {
    let runs = [Run(0), Run(PAGE), Run(FAR), Run(0)];
    let turn = |to| [&[Do::Program(to)][..], &runs].concat();
    let its = |va, asid| Drop::Page {
        va,
        asid,
        last: true,
    };
    let global = Write(last(0), page(frame(9), GLOBAL));
    let own = Write(last(0) + 2 * 8, page(frame(9), false));
    for all in [EVERYWHERE, All::Here] {
        for (change, drop) in [
            (global, Drop::All),
            (global, its(0, None)),
            (global, its(0, Some(1))),
            (global, its(0, Some(2))),
            (global, its(0, Some(9))),
            (own, Drop::All),
            (own, Drop::Asid(1)),
            (own, its(FAR, Some(1))),
            // Not for them: they may go on.
            (global, Drop::Asid(1)),
            (own, its(FAR, Some(2))),
        ] {
            let changes = [change, Dsb, Tlbi(drop, all), Dsb];
            for mut words in [mostly_global(false, false), mostly_global(GLOBAL, false)] {
                // One entry for the first page is enough: all have the first program's table for it.
                words.insert(root(2), to(Some(0)));
                hold_some(&History {
                    words: words.clone(),
                    cpus: vec![
                        (
                            A,
                            [&runs[..], &turn(B), &changes, &runs, &turn(A), &turn(C)].concat(),
                        ),
                        (A, [&runs[..], &turn(C), &turn(B), &turn(A)].concat()),
                        (C, [&runs[..], &turn(A), &runs].concat()),
                    ],
                    units: 48,
                });
            }
        }
    }
}

in_parts! { a_global_page_goes_in_every_program_with_each_tlbi_that_is_for_it of 2:
    a_global_page_goes_in_every_program_with_each_tlbi_that_is_for_it_1_of_2 1
    a_global_page_goes_in_every_program_with_each_tlbi_that_is_for_it_2_of_2 2
}

/// A vCPU has walked its tables, and then the page that it found goes from them and from its run. It gets the mark of the run, which
/// is for the pages that are left there. Before it looks whether its own is one of them, another program's vCPU has that page still, and
/// brings it back to the run.
#[test]
fn a_page_that_comes_back_to_its_run_is_not_for_who_got_the_mark_before() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
    words.extend((0..2).map(|n| (last(1) + n * 8, page(frame(n), GLOBAL))));
    let runs = [Run(0), Run(PAGE)];
    let change = [
        Start,
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        all_at(0, EVERYWHERE),
        Dsb,
    ];
    let others = [&[Await(1)], &runs[..]].concat();
    let history = History {
        words,
        cpus: vec![
            (A, [&runs[..], &change, &runs].concat()),
            (B, others.clone()),
            (A, others),
        ],
        units: 32,
    };
    hold_stops(&history, &[(2, 1, 150), (0, 0, 0), (2, 1, 200)], &[1, 2, 0]);
    hold_some(&history);
}

/// A `TLBI` has seen which run a page is in, and doesn't have that run's lock yet. Before it does, a vCPU that finds another page there
/// has this one leave, and a program that has it still brings it back. So the run is the same, with the same pages, and says nothing of
/// that. Who was in the page all the time lost its mark as the page came back, and is waited for all the same.
#[test]
fn a_tlbi_waits_for_who_is_in_a_page_that_left_its_run_and_came_back_before_it_looked() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
    words.extend((0..3).map(|n| (last(1) + n * 8, page(frame(n), GLOBAL))));
    // One that was named sleeps when it leaves a run, and goes to the run of whoever finds it next.
    let runs = [Run(PAGE), Run(2 * PAGE), Run(0)];
    let named = [all_at(0, EVERYWHERE), Dsb, Start];
    let change = [
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        all_at(0, EVERYWHERE),
        Dsb,
    ];
    let history = History {
        words,
        cpus: vec![
            (A, [&runs[..], &named, &change].concat()),
            (A, [&[Await(1)], &runs[..], &[Run(4), Run(8)]].concat()),
            (A, vec![Await(1), Run(PAGE)]),
            (B, vec![Await(1), Run(0)]),
        ],
        units: 32,
    };
    let order = [(1, 6, 300), (0, 1, 70), (2, 0, 0), (3, 0, 0)];
    hold_stops(&history, &order, &[0, 1]);
    hold_some(&history);
}

/// Pages leave a run together, as another program has others there. The first of them has its new run already, and whoever had the old
/// one's mark has both. Now the second one follows, and for a moment it is of both runs. A `TLBI` for it that finds it in the old one then
/// has to look for it again, or the vCPU would keep the new one's mark.
#[test]
fn a_tlbi_finds_a_page_that_is_on_its_way_to_the_run_of_another() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
    words.extend((2..4).map(|n| (last(1) + n * 8, page(frame(n), GLOBAL))));
    let runs = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    // The last of those that leave goes first, so this is the second.
    let change = [
        Await(1),
        Start,
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        all_at(0, EVERYWHERE),
        Dsb,
        Tell,
    ];
    let history = History {
        words,
        cpus: vec![
            (A, [&runs[..], &[Tell, Sleep(3)], &runs].concat()),
            (C, change.to_vec()),
            (B, vec![Await(2), Run(2 * PAGE)]),
        ],
        units: 32,
    };
    hold_stops(&history, &[(1, 3, 70), (2, 1, 300), (1, 0, 0)], &[2, 1, 0]);
    hold_some(&history);
}

/// The kernel took all entries of a table away, and they come back one by one. A vCPU has found one of the pages, which has a run of its
/// own by now, and brings the next one there. Meanwhile one of the two becomes another page. If that is the first one, the `TLBI`
/// takes the mark that the vCPU was about to have for both. If it is the next one, the vCPU walks to it only once the `TLBI` can't miss
/// it: whether it finds the page in the old run or in the new one depends on who has the cache's lock first.
#[test]
fn who_brings_a_page_to_its_run_misses_no_tlbi_for_either() {
    let at = |n: u64| last(0) + n * 8;
    let words = tables(&[&[Some(0)], &[None], &[None]], GLOBAL);
    let all = Drop::Pages {
        va: 0,
        count: PAGES,
        asid: None,
    };
    let runs = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    for n in [1, 2] {
        let changes = [
            &[Await(1)][..],
            &[0, 1, 2, 3].map(|n| Write(at(n), 0)),
            &[Dsb, Tlbi(all, EVERYWHERE), Dsb],
            &[Write(at(2), page(frame(2), GLOBAL)), Dsb, Tell, Await(3)],
            &[Write(at(1), page(frame(1), GLOBAL)), Dsb, Start],
            &[Write(at(n), page(frame(9), GLOBAL)), Dsb],
            &[all_at(n * PAGE, EVERYWHERE), Dsb, Tell],
        ];
        let first = [&runs[..], &[Tell, Sleep(2), Run(2 * PAGE), Tell]].concat();
        let then = [Await(4), Run(PAGE), Sleep(5), Run(2 * PAGE), Run(PAGE)];
        let history = History {
            words: words.clone(),
            cpus: vec![(A, [&first[..], &then].concat()), (C, changes.concat())],
            units: 32,
        };
        hold_stops(&history, &[(1, 5, 120), (0, 1, 150), (1, 0, 0)], &[0, 1, 0]);
        hold_some(&history);
    }
}

/// The same for a page that sleeps, and comes to the run of who finds it: it walks there with the cache's lock, as the `TLBI` finds the page
/// in no run until then.
#[test]
fn who_wakes_a_page_misses_no_tlbi_for_it() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
    words.extend((1..3).map(|n| (last(1) + n * 8, page(frame(n), GLOBAL))));
    let first = [
        Run(0),
        Run(PAGE),
        Run(2 * PAGE),
        all_at(0, EVERYWHERE),
        Dsb,
        Tell,
    ];
    let change = [
        Await(2),
        Start,
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        all_at(0, EVERYWHERE),
        Dsb,
        Tell,
    ];
    let history = History {
        words,
        cpus: vec![
            (
                A,
                [&first[..], &[Await(3), Run(0), Sleep(4), Run(0)]].concat(),
            ),
            (C, change.to_vec()),
            // It has another page there, so that one leaves the run, and as it was named it sleeps.
            (B, vec![Await(1), Run(PAGE), Tell]),
        ],
        units: 32,
    };
    hold_stops(&history, &[(0, 1, 300)], &[1, 0, 1, 0]);
    hold_some(&history);
}

/// The order in which CI met that first: ORDERS_FIRST=280, 2227.
#[test]
fn a_page_that_came_back_to_its_run_in_one_random_order_is_not_found_by_its_mark() {
    let runs = [0, PAGE, FAR, 0].map(Branch);
    let turn = |to| [&[Do::Switch(to)][..], &runs].concat();
    let change = [
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        Tlbi(page_of(0, None, true), EVERYWHERE),
        Dsb,
    ];
    let mut words = mostly_global(GLOBAL, false);
    words.insert(root(2), to(Some(0)));
    let history = History {
        words,
        cpus: vec![
            (
                A,
                [&runs[..], &turn(B), &change, &runs, &turn(A), &turn(C)].concat(),
            ),
            (A, [&runs[..], &turn(C), &turn(B), &turn(A)].concat()),
            (C, [&runs[..], &turn(A), &runs].concat()),
        ],
        units: 48,
    };
    let number = (280 << 32) + 2227;
    assert_eq!(search(&history, number..number + 1), None);
}

/// EL0 and EL1 run code at one address, of one program after the other.
#[test]
fn an_entry_of_one_level_is_not_the_other_levels() {
    let both = [Run(0), Call(0), Run(FAR), Call(FAR), Run(0)];
    for global in [false, GLOBAL] {
        let words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        let turn = |to| [&[Do::Program(to)][..], &both].concat();
        let change = [
            Write(last(0), page(frame(9), global)),
            Dsb,
            all_at(0, EVERYWHERE),
            Dsb,
        ];
        // A page that is global in one program's tables is all programs' in a TLB.
        let to = if global { C } else { B };
        hold_some(&History {
            words,
            cpus: vec![
                (A, [&both[..], &turn(to), &turn(A), &turn(to)].concat()),
                (C, change.to_vec()),
            ],
            units: 32,
        });
    }
}

/// Has the next way to EL0 go by the host, which may go on in the middle of a unit: by itself EL1 finds no unit there in the table, and
/// has one made that starts there.
const AWAY: Do = Tlbi(
    Drop::Page {
        va: PART + 5 * PAGE,
        asid: None,
        last: false,
    },
    All::Here,
);

/// An interrupt stopped the vCPU in the middle of a unit, where it has come back to before. Meanwhile the code is another, or the
/// page is, or the whole part, and others have the memory of what was dropped, or the same unit made again.
fn who_comes_back_to_the_middle_of_a_unit_finds_no_code_that_went() {
    let changes = [
        [
            Code(frame(0)),
            Dsb,
            Tlbi(Drop::Code(frame(0)), EVERYWHERE),
            Dsb,
        ],
        [
            Write(last(0), page(frame(9), GLOBAL)),
            Dsb,
            all_at(0, EVERYWHERE),
            Dsb,
        ],
        [
            Write(root(0), to(Some(1))),
            Dsb,
            Tlbi(Drop::Asid(1), EVERYWHERE),
            Dsb,
        ],
    ];
    let others = [Run(PART), Run(PART + PAGE), Run(2 * PAGE), Run(3 * PAGE)];
    for change in changes {
        // What is global stays with a vCPU at a `TLBI` for an ASID, so nobody waits for it.
        let is_kept = matches!(change[2], Tlbi(Drop::Asid(_), _));
        let lacks = if is_kept { &[Event::Waits][..] } else { &[] };
        let own = [
            &[Run(0), AWAY, Back(0), AWAY, Back(0)],
            &change[..],
            &others,
            &[AWAY, Back(0)],
        ]
        .concat();
        let made = [
            &[Run(0), AWAY, Back(0)],
            &change[..],
            &[Run(0), AWAY, Back(0)],
        ]
        .concat();
        let its = [&[Await(1)], &change[..], &[Run(0)], &others].concat();
        let waits = vec![
            Run(0),
            AWAY,
            Back(0),
            Tell,
            AWAY,
            Back(0),
            Loop(0),
            AWAY,
            Back(0),
        ];
        let goes = vec![
            Run(0),
            AWAY,
            Back(0),
            Tell,
            AWAY,
            Back(0),
            AWAY,
            Back(0),
            AWAY,
            Back(0),
        ];
        let runs = vec![Run(0), AWAY, Back(0), Run(PAGE)];
        for (first, second) in [
            (waits, its.clone()),
            (goes, its),
            (own, runs.clone()),
            (made, runs),
        ] {
            for units in [4, 32] {
                hold_without(
                    lacks,
                    &History {
                        words: tables(&[&[Some(0), Some(1)]], GLOBAL),
                        cpus: vec![(A, first.clone()), (A, second.clone())],
                        units,
                    },
                );
            }
        }
    }
}

in_parts! { who_comes_back_to_the_middle_of_a_unit_finds_no_code_that_went of 2:
    who_comes_back_to_the_middle_of_a_unit_finds_no_code_that_went_1_of_2 1
    who_comes_back_to_the_middle_of_a_unit_finds_no_code_that_went_2_of_2 2
}

/// An interrupt stopped a vCPU in the middle of a unit. The page stays, but the unit goes, and one of another word that lies in front of it.
/// The next unit for the word gets its slot, but another place, and where the first was there is one of the next two words then: whoever goes by
/// the slot alone comes back to that.
#[test]
fn who_comes_back_to_the_middle_of_a_unit_finds_no_other_with_its_slot() {
    // One keeps the page.
    let [stays, front, third, fourth] = [4, 8, 12, 16].map(|word| word * 4);
    // The first way back after units went is the runtime's, which looks for the word anew, and so is one after a `TLBI`.
    let comes = [
        &[Await(1), Run(0), AWAY, Tell, Sleep(3)][..],
        &[Run(stays), Tell, Back(0)],
    ]
    .concat();
    let changes = vec![
        Run(stays),
        Run(front),
        Tell,
        Await(2),
        Run(front),
        Met,
        Run(0),
        Met,
        Dsb,
        Dsb,
        Run(0),
        Run(third),
        Run(fourth),
        Tell,
    ];
    for units in [8, 32] {
        // Nothing is changed that a program could tell.
        hold_without(
            &[Event::Other, Event::Waits],
            &History {
                words: tables(&[&[Some(0), Some(1)]], GLOBAL),
                cpus: vec![(A, comes.clone()), (A, changes.clone())],
                units,
            },
        );
    }
}

/// The kernel puts another page in its place, and tells this vCPU alone of all addresses around it. The way back to the middle of a
/// unit then goes by what the tables say, though the vCPU gets other runs back at once that it lost the same way.
#[test]
fn who_comes_back_to_the_middle_of_a_unit_that_it_dropped_for_itself_walks_again() {
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let drop = Drop::Pages {
                va: 0,
                count: PAGES,
                asid,
            };
            let goes = [
                Run(0),
                AWAY,
                Back(0),
                Run(PAGE),
                AWAY,
                Back(PAGE),
                AWAY,
                Back(0),
                AWAY,
                Back(0),
            ];
            let change = [Write(last(0), page(frame(9), global)), Dsb];
            let tlbi = [Tlbi(drop, All::Here), Dsb];
            for again in [
                &[AWAY, Back(0), AWAY, Back(PAGE), AWAY, Back(0)][..],
                &[AWAY, Back(PAGE), AWAY, Back(0)],
            ] {
                let first = [&goes[..], &tlbi, again, &change, &tlbi, again, again].concat();
                hold(&History {
                    words: tables(&[&[Some(0)]], global),
                    cpus: vec![(A, first), (A, goes.to_vec())],
                    units: 32,
                });
            }
        }
    }
}

/// A vCPU drops for itself what it has found, and before it gets that back the last page of the run goes, as its code is written:
/// by the vCPU itself, or by another. So there is no such run any more, and the next one has its number. The vCPU has found that one
/// by its own walks alone, and a TLBI for one page of it takes the mark from this vCPU too.
#[test]
fn who_gets_back_what_it_dropped_gets_no_run_that_is_gone() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let written = [Code(frame(0)), Dsb, ic, Dsb];
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let drop = Drop::Pages {
                va: 0,
                count: PAGES,
                asid,
            };
            let one = Drop::Page {
                va: 0,
                asid,
                last: true,
            };
            let tlbi = [Tlbi(drop, All::Here), Dsb];
            // From the second time on it knows what the table says.
            let first = [&[Run(0), Back(0)][..], &tlbi, &[Run(0), Back(0)]].concat();
            let then = [
                Run(0),
                Back(0),
                Write(last(0), page(frame(9), global)),
                Dsb,
                Tlbi(one, EVERYWHERE),
                Dsb,
                Back(0),
                Back(0),
            ];
            let words = tables(&[&[Some(0)]], global);
            let itself = [&first[..], &tlbi, &written, &then].concat();
            hold(&History {
                words: words.clone(),
                cpus: vec![(A, itself), (A, vec![Run(0), Back(0)])],
                units: 32,
            });
            let others = History {
                words,
                cpus: vec![
                    (A, [&first[..], &[Tell, Start], &tlbi, &then].concat()),
                    (A, [&[Await(1)], &written[..], &[Run(0)]].concat()),
                ],
                units: 32,
            };
            hold(&others);
            hold_stops(&others, &[(0, 1, 150)], &[1, 0]);
        }
    }
}

/// A vCPU knows a run by its table, and is at another program while a `TLBI` takes its mark, and then the run's only page goes. It finds the same words when it is back, but
/// the run's number is for the next one by now, and that one's `TLBI`s would not know of a mark that this vCPU took for the old one.
#[test]
fn who_comes_back_to_a_program_gets_no_run_that_went_meanwhile() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    for asid in [None, Some(1)] {
        let drop = Drop::Pages {
            va: 0,
            count: PAGES,
            asid,
        };
        let one = Drop::Page {
            va: 0,
            asid,
            last: true,
        };
        let tlbi = [Tlbi(drop, All::Here), Dsb];
        let knows = [Run(0), Back(0)];
        let there = [
            &[Run(PART)][..],
            &knows,
            &tlbi,
            &knows,
            // Its space is another only once it runs something there.
            &[Do::Program(C), Run(PART), Tell, Await(2), Do::Program(A)],
            // The other one has made this page. It is new to this vCPU, which looks for all others then as well.
            &[
                Run(PART + PAGE),
                Tell,
                Await(4),
                Run(0),
                Tell,
                Await(6),
                Run(0),
            ],
        ];
        let changes = [
            &[Await(1), Tlbi(drop, EVERYWHERE), Dsb, Run(PART + PAGE)][..],
            &[Code(frame(0)), Dsb, ic, Dsb, Tell],
            &[Await(3), Run(0), Tell, Await(5)],
            &[Write(last(0), page(frame(9), false)), Dsb],
            &[Tlbi(one, EVERYWHERE), Dsb, Tell],
        ];
        hold(&History {
            words: tables(&[&[Some(0), Some(1)], &[], &[None, Some(2)]], false),
            cpus: vec![(A, there.concat()), (A, changes.concat())],
            units: 32,
        });
    }
}

/// A vCPU knows a run by its table, and is at another program while the run goes. The number is for a run by then that programs have in
/// common, at other addresses, and the vCPU's tables lead to its pages as well. If it took a mark for what it had in its own program, no
/// `TLBI` for what is common would find that.
#[test]
fn who_comes_back_to_a_program_does_not_have_a_common_run_as_its_own() {
    let mut words = tables(&[&[Some(0), Some(1)], &[], &[Some(2)]], false);
    for n in 0..PAGES {
        words.insert(last(1) + n * 8, page(frame(PAGES + n), GLOBAL));
    }
    let range = |va, asid| {
        let count = PAGES;
        Drop::Pages { va, count, asid }
    };
    let knows = [Run(0), Back(0)];
    let there = [
        &knows[..],
        &[Tlbi(range(0, None), All::Here), Dsb],
        &knows,
        &[Do::Program(C), Run(0), Tell, Await(2), Do::Program(A)],
        // The other one has made this page.
        &[Run(PAGE), Tell, Await(4), Run(PART)],
    ];
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let changes = [
        &[Await(1), Tlbi(range(0, None), EVERYWHERE), Dsb][..],
        &[Code(frame(0)), Dsb, ic, Dsb],
        &[Run(PART), Run(PAGE), Tell, Await(3)],
        &[Write(last(1), page(frame(9), GLOBAL)), Dsb],
        &[Tlbi(range(PART, Some(3)), EVERYWHERE), Dsb, Tell],
    ];
    hold(&History {
        words,
        cpus: vec![(A, there.concat()), (A, changes.concat())],
        units: 32,
    });
}

/// Another vCPU brings a page to a run that this one knows by its table. From its next look on it knows that page's entry too, and
/// so finds that it is another one when it has dropped them all for itself.
#[test]
fn who_knows_a_run_by_its_table_knows_a_page_that_came_later() {
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let drop = Drop::Pages {
                va: 0,
                count: PAGES,
                asid,
            };
            let tlbi = [Tlbi(drop, All::Here), Dsb];
            let runs = [Run(0), Run(PAGE), Back(PAGE), Back(0)];
            let change = [Write(last(0) + 8, page(frame(9), global)), Dsb];
            let parts = [
                &[Run(0)][..],
                &tlbi,
                &[Run(0), Tell, Await(2)],
                &runs,
                &change,
                &tlbi,
                &[Back(0), Back(PAGE)],
                &runs,
            ];
            hold(&History {
                words: tables(&[&[Some(0)]], global),
                cpus: vec![(A, parts.concat()), (A, vec![Await(1), Run(PAGE), Tell])],
                units: 32,
            });
        }
    }
}

/// A vCPU looks for a run that it dropped for itself, and that is gone since. Meanwhile another one finds a page beside others than
/// this vCPU has there, so that some get a run of their own, and that has the free number: this vCPU has it from then on.
#[test]
fn who_finds_a_run_gone_keeps_the_next_one_of_its_number() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let drop = Drop::Pages {
        va: 0,
        count: PART / PAGE + PAGES,
        asid: None,
    };
    let tlbi = [Tlbi(drop, All::Here), Dsb];
    let runs = [Run(PART), Run(PART + PAGE)];
    let mut words = tables(&[&[Some(0), Some(1)], &[None], &[Some(2), Some(3)]], GLOBAL);
    words.insert(last(3), page(frame(PAGES), GLOBAL));
    let parts = [
        &[Await(1), Run(0)][..],
        &runs,
        &tlbi,
        &[Run(0)],
        &runs,
        &[Start],
        &tlbi,
        &[Code(frame(0)), Dsb, ic, Dsb],
        &runs,
        &[Write(last(1) + 8, page(frame(9), GLOBAL)), Dsb],
        &[all_at(PART + PAGE, EVERYWHERE), Dsb],
        &runs,
    ];
    let history = History {
        words,
        cpus: vec![
            (A, parts.concat()),
            // The first unit makes that free which waits for all to be quiet, and is of a run that is there.
            (C, [&[Run(0), Tell, Await(2), Run(4)][..], &runs].concat()),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(0, 1, 500)], &[1, 0]);
}

/// Two programs have other code at one address, and a vCPU remembers one place for both. Or the second is the first with other
/// tables, and has its number.
#[test]
fn who_comes_back_to_the_middle_of_a_unit_finds_its_own_programs_code() {
    const AGAIN: Program = (1, root(1));
    for (global, other) in [(false, B), (GLOBAL, B), (false, AGAIN)] {
        let there = [
            Do::Program(other),
            AWAY,
            Back(0),
            Run(0),
            AWAY,
            Back(0),
            Do::Program(A),
        ];
        let first = [
            &[Run(0), AWAY, Back(0)],
            &there[..],
            &[AWAY, Back(0), AWAY, Back(0)],
        ]
        .concat();
        let drops = [Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
        let runs = [AWAY, Back(0), Run(0), AWAY, Back(0)];
        let mut words = tables(&[&[Some(0)], &[Some(1)]], global);
        if global {
            // Both have the one page.
            words.insert(root(1), to(Some(0)));
        }
        // Where both programs have the one page there is no other, and a `TLBI` for an ASID takes it from nobody.
        hold_without(
            if global {
                &[Event::Other, Event::Waits]
            } else {
                &[]
            },
            &History {
                words,
                cpus: vec![(A, first), (other, [&runs, &drops[..], &runs].concat())],
                units: 32,
            },
        );
    }
}

#[test]
fn el1_goes_on_with_its_own_programs_code() {
    hold(&History {
        words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
        cpus: vec![
            (
                A,
                vec![Call(0), Do::Program(B), Call(0), Do::Program(A), Call(0)],
            ),
            (C, vec![Tlbi(Drop::All, EVERYWHERE), Dsb]),
        ],
        units: 32,
    });
}

/// A page of the kernel's that each ASID has for itself. Its entry changes while one ASID has been there, and the next one
/// finds what it says now, with no `TLBI`. The first may go on with the old one until there is one.
#[test]
fn el1_finds_a_page_of_one_asid_again_under_the_next() {
    const AT: u64 = KERNEL + PAGE;
    let calls = [Call(AT), Call(AT + 4), Call(AT)];
    let to = |n, global| Write(KERNEL_TABLE + 8, page(frame(n), global));
    let turn = |to| [&[Do::Program(to)][..], &calls].concat();
    let goes = [turn(B), turn(A), turn(B)].concat();
    let all = [all_at(AT, EVERYWHERE), Dsb];
    let its = [Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    let its_page = Drop::Page {
        va: AT,
        asid: Some(1),
        last: true,
    };
    let its_page = [Tlbi(its_page, EVERYWHERE), Dsb];
    for (before, drops) in [
        (false, &[][..]),
        (GLOBAL, &all),
        (false, &all),
        (false, &its),
        (false, &its_page),
    ] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
        words.insert(KERNEL_TABLE + 8, page(frame(8), before));
        let changes = [&calls[..], &[to(9, false), Dsb], drops, &calls, &goes].concat();
        hold_some(&History {
            words: words.clone(),
            cpus: vec![(A, changes.clone())],
            units: 32,
        });
        // Another vCPU has been in the page first, or is there meanwhile.
        for waits in [&[Await(1)][..], &[]] {
            hold_some(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [waits, &changes].concat()),
                    (A, [&calls[..], &[Tell], &goes].concat()),
                    (B, [&calls[..], &turn(A), &turn(B)].concat()),
                ],
                units: 48,
            });
        }
    }
}

/// The kernel's page is dropped, and once more while EL1 finds code in it for the first drop. Then EL1 runs a program's.
#[test]
fn el1_finds_its_own_programs_code_though_the_kernels_was_dropped() {
    let ic = Tlbi(Drop::Code(KERNEL_FRAME), EVERYWHERE);
    let history = History {
        words: tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], false),
        cpus: vec![
            (C, vec![Run(0), Tell, Await(2), Do::Program(B), Call(0)]),
            // EL1 has code of the last program in its table then, and this vCPU needs none of the kernel's page.
            (C, vec![Run(0), Call(0), Await(1), Start, ic, Dsb, ic, Dsb]),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(1, 40, 121), (0, 1, 150)], &[1, 0]);
}

/// The vCPU of a `TLBI` may go on in what is named, as its own tables still lead there. The next change is told by another one's, which may come in
/// the middle of the first.
#[test]
fn who_keeps_a_page_that_its_own_tlbi_names_hears_of_the_next_change() {
    for global in [false, GLOBAL] {
        for last_level in [false, true] {
            let same = Tlbi(page_of(0, None, last_level), EVERYWHERE);
            let change = [Write(last(0), page(frame(9), global)), Dsb];
            for next in [B, A] {
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(0)]], global),
                    cpus: vec![
                        (A, vec![Run(0), same, Dsb, Run(0), Run(PAGE), Run(0)]),
                        (
                            next,
                            [
                                &[Run(0)][..],
                                &change,
                                &[all_at(0, EVERYWHERE), Dsb, Run(0)],
                            ]
                            .concat(),
                        ),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// The kernel changes a program's page with other tables loaded, of another ASID or of the same one, which have the page as it was.
#[test]
fn a_tlbi_with_other_tables_loaded_says_nothing_of_the_programs_pages() {
    for global in [false, GLOBAL] {
        for other in [B, (1, root(1))] {
            for asid in [None, Some(1)] {
                let mut words = tables(&[&[Some(0)], &[Some(1)]], global);
                words.insert(last(1), page(frame(0), global));
                let change = [
                    Do::Program(other),
                    Write(last(0), page(frame(9), global)),
                    Dsb,
                    Tlbi(page_of(0, asid, true), EVERYWHERE),
                    Dsb,
                    Do::Program(A),
                ];
                hold(&History {
                    words,
                    cpus: vec![
                        (A, [&[Run(0), Run(PAGE)][..], &change, &[Run(0)]].concat()),
                        (other, vec![Run(0), Run(PAGE), Run(0)]),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// The page's own entry says the same as before, but the table that it is in is no longer the program's. Before that somebody
/// has asked by the old one.
#[test]
fn a_tlbi_for_a_page_whose_table_is_another_now_is_looked_at_from_the_first_table_on() {
    for global in [false, GLOBAL] {
        for asid in [None, Some(1)] {
            let named = Tlbi(page_of(0, asid, false), EVERYWHERE);
            let runs = [Run(0), Run(PAGE)];
            let change = [
                named,
                Dsb,
                Write(root(0), 0),
                Dsb,
                named,
                Dsb,
                Write(root(0), to(Some(1))),
                Dsb,
            ];
            let at_once = [named, Dsb, Write(root(0), to(Some(1))), Dsb, named, Dsb];
            for change in [&change[..], &at_once] {
                hold(&History {
                    words: tables(&[&[Some(0)], &[Some(1)]], global),
                    cpus: vec![
                        (A, [&runs[..], change, &[Run(0)]].concat()),
                        (A, runs.to_vec()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// The page leads to the same frame as before, but as a global one, or by a block: the vCPU of the `TLBI` for that goes on. The next `TLBI`
/// names another ASID, or another page of the block.
#[test]
fn a_page_that_stays_but_is_global_or_of_a_block_now_goes_with_what_names_it_so() {
    let last_one = |entry| [Write(last(0), entry), Dsb, all_at(0, EVERYWHERE), Dsb];
    let global = [
        last_one(page(frame(0), GLOBAL)),
        [
            Write(last(0), page(frame(9), GLOBAL)),
            Dsb,
            Tlbi(page_of(0, Some(3), true), EVERYWHERE),
            Dsb,
        ],
    ];
    let whole = |entry, va| {
        [
            Write(root(0), entry),
            Dsb,
            Tlbi(page_of(va, Some(1), false), EVERYWHERE),
            Dsb,
        ]
    };
    let larger = [whole(block(LARGE, false), 0), whole(to(Some(1)), 3 * PAGE)];
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    hold(&History {
        words: words.clone(),
        cpus: vec![
            (
                A,
                [&[Run(0)][..], &global[0], &[Run(0)], &global[1], &[Run(0)]].concat(),
            ),
            (A, vec![Run(0), Run(PAGE), Run(0)]),
        ],
        units: 32,
    });
    words.extend((0..PAGES).map(|n| (last(0) + n * 8, page(LARGE + n * PAGE, false))));
    hold(&History {
        words,
        cpus: vec![
            (
                A,
                [&[Run(0)][..], &larger[0], &[Run(0)], &larger[1], &[Run(0)]].concat(),
            ),
            (A, vec![Run(0), Run(PAGE), Run(0)]),
        ],
        units: 32,
    });
}

/// Two programs have a page each by a table of its own. The one whose entry has changed runs on another vCPU than the `TLBI`, whose own tables lead
/// there as before. That one goes on, and the other is waited for.
#[test]
fn a_tlbi_whose_vcpu_goes_on_takes_the_page_from_the_others_and_waits_for_them() {
    for global in [false, GLOBAL] {
        for asid in [None, Some(2)] {
            for stays in [&[Loop(0)][..], &[Run(0), Run(PAGE), Run(0)]] {
                let mut words = tables(&[&[Some(0)], &[Some(1)]], global);
                words.insert(last(1), page(frame(0), global));
                hold(&History {
                    words,
                    cpus: vec![
                        (
                            A,
                            vec![
                                Run(0),
                                Write(last(1), page(frame(9), global)),
                                Dsb,
                                Tlbi(page_of(0, asid, true), EVERYWHERE),
                                Dsb,
                                Run(0),
                            ],
                        ),
                        (B, [&[Run(0)][..], stays].concat()),
                    ],
                    units: 32,
                });
            }
        }
    }
}

/// Of several pages that a `TLBI` names, one has changed, whichever it is.
#[test]
fn a_tlbi_for_some_pages_is_for_each_of_them_also_where_its_vcpu_looks() {
    for global in [false, GLOBAL] {
        for changed in [0, 1, 2] {
            let runs = [Run(0), Run(PAGE), Run(2 * PAGE)];
            let named = Drop::Pages {
                va: 0,
                count: 3,
                asid: Some(1),
            };
            let change = [
                Write(last(0) + changed * 8, page(frame(9), global)),
                Dsb,
                Tlbi(named, EVERYWHERE),
                Dsb,
            ];
            hold(&History {
                words: tables(&[&[Some(0)]], global),
                cpus: vec![
                    (A, [&runs[..], &change, &runs].concat()),
                    (A, runs.to_vec()),
                ],
                units: 32,
            });
        }
    }
}

/// xorshift64.
struct Random(u64);

impl Random {
    fn new(number: u64) -> Random {
        let mut random = Random((number + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        random.below(1);
        random
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// Of so many tables of the last level the first are for pages that are global, as is a [`block`] in such a history.
const TABLES: u64 = 3;
const PROGRAMS: [Program; 4] = [(1, root(0)), (2, root(1)), (1, root(2)), (3, root(1))];

/// A vCPU goes to one of these, by a unit or by the monitor.
fn goes_to<const N: usize>(random: &mut Random, programs: [Program; N]) -> Do {
    let to = programs[random.below(N as u64) as usize];
    if random.one_in(2) {
        Do::Switch(to)
    } else {
        Do::Program(to)
    }
}

/// A change of a table or of code, or a `TLBI`, on a vCPU with this program. `global`: the first tables' pages are.
fn kernel_step(random: &mut Random, global: bool, list: &mut Vec<Do>) {
    let all = if random.one_in(3) {
        All::Here
    } else {
        All::Cpus
    };
    let va = random.below(PARTS) * PART + random.below(PAGES) * PAGE;
    let asid = 1 + random.below(3) as u16;
    match random.below(10) {
        0..4 => {
            let n = random.below(TABLES);
            let at = random.below(PAGES);
            // The same page as in a block, now and then.
            let its = match random.below(8) {
                n @ 0..6 => frame(n),
                _ => LARGE + at * PAGE,
            };
            // One page of a table that is global may be a program's own.
            let its = page(its, global && n < 2 && !random.one_in(6));
            let entry = if random.one_in(5) { 0 } else { its };
            list.push(Write(last(n) + at * 8, entry));
        }
        4..7 => {
            let part = (!random.one_in(4)).then(|| random.below(TABLES));
            let entry = if random.one_in(4) {
                block(LARGE, global)
            } else {
                to(part)
            };
            list.push(Write(
                root(random.below(3)) + random.below(PARTS) * 8,
                entry,
            ));
        }
        7 => {
            let frame = frame(random.below(6));
            list.extend([Code(frame), Dsb, Tlbi(recall(random, frame), All::Cpus)]);
        }
        _ => {}
    }
    let drop = match random.below(8) {
        0 => Drop::All,
        1 | 2 => Drop::Asid(asid),
        6 | 7 => Drop::Pages {
            va,
            count: [2, 3, 4, PART / PAGE + 2][random.below(4) as usize],
            asid: random.one_in(2).then_some(asid),
        },
        n => Drop::Page {
            va,
            asid: (n == 3).then_some(asid),
            last: random.one_in(3),
        },
    };
    if !random.one_in(6) {
        list.push(Dsb);
    }
    if !random.one_in(6) {
        list.push(Tlbi(drop, all));
    }
    if !random.one_in(6) {
        list.push(Dsb);
    }
}

fn random(number: u64) -> History {
    let random = &mut Random::new(number);
    let mut words = tables(
        &[&[Some(0), Some(1)], &[Some(0), Some(2)], &[Some(1), None]],
        true,
    );
    for n in 0..PAGES {
        words.insert(last(2) + n * 8, page(frame(2 * PAGES + n), false));
    }
    // Or no program shares code with another, and they have the same frames in other places.
    let global = random.one_in(2);
    if !global {
        for n in 0..TABLES * PAGES {
            let its = page(frame(random.below(6)), false);
            words.insert(last(n / PAGES) + n % PAGES * 8, its);
        }
    }
    let cpus = 2 + random.below(2);
    let list = |random: &mut Random| {
        let mut list = Vec::new();
        for _ in 0..3 + random.below(6) {
            let va = random.below(PARTS) * PART + random.below(2) * PAGE;
            match random.below(21) {
                0..5 => list.push(Run(va)),
                5 => {
                    let by = [PAGE, PART][random.below(2) as usize];
                    list.extend([Run(va), Run(va + by)]);
                }
                6 => list.push(Loop(va)),
                7 => list.push(Call(va)),
                8 => list.extend([Run(va), Bl(va ^ PAGE)]),
                9 => list.push(Ret(va)),
                10 | 11 => list.push(goes_to(random, PROGRAMS)),
                // It only has the cache believe so.
                12 => list.push(Sleep(0)),
                13 => list.push(Back(va)),
                14 | 15 => list.extend([Run(va), Back(va)]),
                16 => list.push(Stops),
                17 => list.extend([Call(va), KernelBl(va ^ PAGE)]),
                18 => list.push(KernelRet(va)),
                _ => kernel_step(random, global, &mut list),
            }
        }
        list
    };
    let cpus = (0..cpus)
        .map(|_| (PROGRAMS[random.below(4) as usize], list(random)))
        .collect();
    let units = UNITS + random.below(24) as usize;
    History { words, cpus, units }
}

/// Room for so many units at least. With half of that, three vCPUs that all go along some pages took each other's room 64 times in a row,
/// and one gave up, as it does where there is none.
const UNITS: usize = 16;

/// Tables of the last level by which some lead to pages that others have as well: one of whose pages some are a program's own, one for a
/// large piece of memory page by page, one with all of that [in a row](page_of_row), and one with the next in its place.
const OWN: u64 = 1;
const BY_PAGE: u64 = 3;
const IN_A_ROW: u64 = 4;
const NEXT_ROW: u64 = 5;

/// Who has run at the page where they meet, as something changes there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    /// Some, as it comes.
    Any,
    /// One, and the others come for the first time then.
    Late,
    /// The one that changes it, by entries of its own. The two others are one program, and come for the first time.
    TwoLate,
    /// All, by one table of the last level, and that is what changes.
    ByOneTable,
    /// One, by pages, which has a larger mapping of the same in their place then. That changes at once, as another one comes for the first
    /// time. All are one program.
    Larger,
    /// Two, by one table, and one of them stays in the code. The other one's `TLBI` for a range has no `dsb` yet as the third changes one of
    /// the pages, and by then nobody has the mark.
    Lost,
}

/// What macOS does, more often than it comes about by chance: two programs have the same pages, by the same entry or by another kind, for all ASIDs or
/// each for its own. All have run there before, or some come late. One vCPU changes what one of them has, by the rules, and names an address of
/// it, which may be another than any that was run, while the others go on, change programs, and drop what they have found for themselves.
///
/// **A fault that was found by reading, or by luck, gets a line here: all that must come together for it.** The chances of these multiply, so
/// four things of which each is there one time in ten take 10,000 histories. The rarest is made frequent, and then the fault is put in
/// again to see how many histories it takes.
///
/// - *Two pages by one entry* (a run took the new page while it had the old one, and a vCPU that knew the run by its table got both again): an
///   entry of the last table changes with no break; another vCPU finds the new page between that write and the `TLBI`; the one that has
///   the old page knows the run by its table, so it had dropped its pages for itself and come back; and the `TLBI` is for a range.
/// - *A larger mapping noted by another* (a walk from before the `TLBI` gave a mark): the run is known by pages; two vCPUs come for the
///   first time by one larger mapping, both between their walk and the run's lock; a third changes that mapping, and names an address of it that
///   nobody ran, or another ASID; and one of the two has noted the mapping before the other goes on.
/// - *The same for who does the `TLBI`*: it has the mark, and its own table has the larger mapping since; it has looked, and another vCPU's
///   `TLBI` for the mapping by an address without code comes between that and the lock, as does the note of a third, who had walked before.
/// - *Who lost the mark is not waited for*: a vCPU is in the code; a `TLBI` for a range takes its mark, and has no `dsb` yet; nobody has the
///   mark by then, who sent that neither, as another loss is waited for by all; and a second `TLBI`, for one of the pages, has its `dsb`
///   while the first vCPU is still there.
/// - *A mark for a run that is gone*: a vCPU knows the run by its table, and has another program's space as a `TLBI` for a range takes the mark;
///   the run's last page goes then; the vCPU comes back and finds the same words; the next run gets the number, and the vCPU goes by its gate
///   without a walk; and a `TLBI` for a page alone asks who has walked. `who_comes_back_to_a_program_gets_no_run_that_went_meanwhile`.
fn random_of_shapes(number: u64) -> History {
    let random = &mut Random::new(number);
    let global = random.one_in(2);
    let mut words = tables(&[], global);
    for n in 0..PAGES {
        // One of a program's pages is its own, beside those that are global.
        words.insert(last(0) + n * 8, page(frame(n), global));
        let (own, its) = if n < 2 {
            (frame(n), global)
        } else {
            (frame(4 + n), false)
        };
        words.insert(last(OWN) + n * 8, page(own, its));
        words.insert(last(2) + n * 8, page(frame(8 + n), global));
        words.insert(
            last(BY_PAGE) + n * 8,
            page(LARGE + n * PAGE, global && random.one_in(2)),
        );
        words.insert(
            last(IN_A_ROW) + n * 8,
            page_of_row(LARGE + n * PAGE, global),
        );
        words.insert(
            last(NEXT_ROW) + n * 8,
            page_of_row(LARGE + ROW + n * PAGE, global),
        );
    }
    let code = [0, OWN, 2].map(|table| to(Some(table)));
    let large = [
        block(LARGE, global),
        to(Some(IN_A_ROW)),
        to(Some(BY_PAGE)),
        block(LARGE + PART, global),
        to(Some(NEXT_ROW)),
    ];
    // They meet at one page more often than not.
    let (hot, beside) = (random.below(PARTS), random.below(3) * PAGE);
    let before = [
        Before::Late,
        Before::Any,
        Before::TwoLate,
        Before::ByOneTable,
        Before::Larger,
        Before::Lost,
    ][random.below(6) as usize];
    let by_table = matches!(before, Before::ByOneTable | Before::Lost);
    let mut is_large = [random.one_in(2), random.one_in(2)];
    is_large[hot as usize] |= before == Before::TwoLate && !random.one_in(4);
    is_large[hot as usize] &= !by_table;
    is_large[hot as usize] |= before == Before::Larger;
    let entry = |random: &mut Random, part: usize| {
        if is_large[part] {
            large[random.below(5).min(random.below(5)) as usize]
        } else {
            code[random.below(3) as usize]
        }
    };
    // Two have the same there, and the third the same pages by another entry, or others.
    let apart = random.below(3);
    for part in 0..PARTS {
        let most = match before {
            Before::ByOneTable | Before::Lost if part == hot => code[0],
            Before::Larger if part == hot => to(Some(BY_PAGE)),
            // What two find first by a larger mapping, the third had by pages.
            Before::TwoLate if part == hot && is_large[part as usize] => {
                large[random.below(2) as usize]
            }
            _ => entry(random, part as usize),
        };
        for program in 0..3 {
            let is_other = program == apart && !by_table || random.one_in(4);
            let by_page = if before == Before::TwoLate { 4 } else { 2 };
            let its = if is_other && is_large[part as usize] && !random.one_in(by_page) {
                to(Some(BY_PAGE))
            } else if is_other {
                entry(random, part as usize)
            } else {
                most
            };
            words.insert(root(program) + part * 8, its);
        }
    }
    let part = |random: &mut Random| {
        if random.one_in(3) {
            random.below(PARTS)
        } else {
            hot
        }
    };
    let va = |random: &mut Random| {
        let at = if random.one_in(3) {
            random.below(3) * PAGE
        } else {
            beside
        };
        part(random) * PART + at
    };
    // Or along the pages, from one to the next by the jumps between them: only by those does anybody come to a page that no table of the
    // cache leads to any more.
    let go = |random: &mut Random, list: &mut Vec<Do>| {
        if random.one_in(2) {
            list.push(Run(va(random)));
        } else {
            let first = part(random) * PART;
            let pages = 2 + random.below(2);
            list.extend((0..pages).map(|n| Run(first + n * PAGE)));
        }
    };
    let change = |random: &mut Random, list: &mut Vec<Do>, whose: Option<u64>| {
        let part = whose.map_or_else(|| part(random), |_| hot);
        // An entry of the table by which all are there.
        let is_theirs = before == Before::ByOneTable && !random.one_in(4);
        let part = if is_theirs { hot } else { part };
        let at = if random.one_in(if is_theirs { 4 } else { 2 }) {
            random.below(PAGES)
        } else {
            beside / PAGE
        };
        let program = whose.unwrap_or_else(|| random.below(3));
        let (place, to) = if is_theirs || random.one_in(if whose.is_some() { 8 } else { 3 }) {
            let table = if is_theirs { 0 } else { random.below(4) };
            let its = [frame(12 + at), LARGE + at * PAGE, frame(at)];
            let its = its[random.below(if is_theirs { 2 } else { 3 }) as usize];
            let its = page(its, global && !random.one_in(4));
            (last(table) + at * 8, its)
        } else {
            let its = match whose {
                // Something else than they have.
                Some(_) if !random.one_in(4) => [large[3], large[4], 0][random.below(3) as usize],
                _ => entry(random, part as usize),
            };
            (root(program) + part * 8, its)
        };
        // The page itself, one that nobody runs, or any.
        let of = match random.below(if whose.is_some() { 6 } else { 3 }) {
            0 => at,
            1 => random.below(PAGES),
            _ => PAGES - 1,
        };
        let of = part * PART + of * PAGE;
        let asid = (!random.one_in(if is_theirs { 2 } else { 3 })).then_some(1 + program as u16);
        // At once, and by one address, where others are on their way with what they have found.
        let is_quick = whose.is_some() && !random.one_in(4);
        let kind = if is_quick {
            4
        } else {
            random.below(if is_theirs { 5 } else { 8 })
        };
        let drop = match kind {
            0 => Drop::Asid(1 + program as u16),
            1 | 2 => Drop::Pages {
                va: part * PART,
                count: [PAGES, PART / PAGE][random.below(2) as usize],
                asid,
            },
            n => page_of(of, asid, n == 3),
        };
        let all = if random.one_in(8) {
            All::Here
        } else {
            All::Cpus
        };
        if is_theirs || random.one_in(2) {
            list.extend([Write(place, to), Dsb]);
            // Some find the new page before the `TLBI`, where others still have the old one.
            let there = part * PART;
            if is_theirs {
                list.push(Run(there + at * PAGE));
            }
            let runs = if is_quick { 0 } else { random.below(3) };
            list.extend((0..runs).map(|_| Run(there + random.below(3) * PAGE)));
            list.push(Tlbi(drop, all));
            // Or before the `dsb`, while who had the old one may still be in it.
            if !is_quick && random.one_in(3) {
                list.push(Run(va(random)));
            }
            list.push(Dsb);
        } else {
            list.extend([Write(place, 0), Dsb, Tlbi(drop, all)]);
            if !is_quick && random.one_in(3) {
                list.push(Run(va(random)));
            }
            list.push(Dsb);
            list.extend([Write(place, to), Dsb]);
        }
    };
    let programs = [A, B, C, (1, root(1))];
    let count = 2 + usize::from(
        matches!(before, Before::TwoLate | Before::Larger | Before::Lost) || !random.one_in(4),
    );
    let late = (apart + 1 + random.below(2)) % 3;
    let list = |random: &mut Random, cpu: usize| {
        let changes = cpu == 0 || random.one_in(4);
        let was_there = match before {
            Before::Late => cpu == 1,
            Before::TwoLate | Before::Larger => cpu == 0,
            Before::Any => random.one_in(2),
            Before::ByOneTable => true,
            Before::Lost => cpu < 2,
        };
        let next = hot * PART + (beside + PAGE) % (3 * PAGE);
        let mut list = Vec::new();
        if was_there {
            let mut there = Vec::new();
            if !matches!(before, Before::Any | Before::Late | Before::ByOneTable) {
                let at = hot * PART + beside;
                there.push(Run(at));
                if before == Before::Lost {
                    there.extend([next, at, next, at].map(Run));
                }
            }
            (0..=random.below(2)).for_each(|_| go(random, &mut there));
            list.extend(&there);
            // Then it knows what its tables said of them.
            if random.one_in(2) || before == Before::ByOneTable {
                let drop = Drop::Pages {
                    va: hot * PART,
                    count: PAGES,
                    asid: None,
                };
                list.extend([Tlbi(drop, All::Here), Dsb]);
                list.extend(&there);
            }
        }
        list.extend([Tell, Await(count)]);
        // The others are to have looked by then, as they come for the first time, and that takes them some steps.
        if matches!(
            (before, cpu),
            (Before::TwoLate, 0) | (Before::Larger, 0..2) | (Before::Lost, 2)
        ) {
            let away = (1 - hot) * PART;
            list.extend((0..random.below(8)).map(|_| Run(away + random.below(3) * PAGE)));
        }
        match before {
            Before::Late | Before::ByOneTable if cpu == 0 => change(random, &mut list, None),
            Before::TwoLate if cpu == 0 => change(random, &mut list, Some(late)),
            Before::Larger if cpu == 0 => {
                let asid = (!random.one_in(2)).then_some(1 + late as u16);
                let same = large[random.below(2) as usize];
                let tlbi = Tlbi(page_of(hot * PART + beside, asid, false), EVERYWHERE);
                list.extend([Write(root(late) + hot * 8, same), Dsb, tlbi, Dsb]);
            }
            Before::Larger if cpu == 1 => change(random, &mut list, Some(late)),
            Before::Lost => {
                let asid = |random: &mut Random| random.one_in(2).then_some(1 + late as u16);
                let (at, entry) = (hot * PART + beside, last(0) + beside / PAGE * 8);
                let range = Drop::Pages {
                    va: hot * PART,
                    count: PAGES,
                    asid: asid(random),
                };
                let page_of_it = page_of(at, asid(random), random.one_in(2));
                match cpu {
                    // From elsewhere, as it would have the mark again else, and its loss is one that is waited for.
                    0 => {
                        let away = (1 - hot) * PART;
                        list.extend([Run(away), Tlbi(range, EVERYWHERE), Run(away), Dsb]);
                    }
                    // By the jumps between two pages it never comes out.
                    1 => (0..6).for_each(|n| list.push(Run(if n % 2 == 0 { next } else { at }))),
                    _ => {
                        list.extend([Write(entry, page(frame(12), global)), Dsb]);
                        list.extend([Tlbi(page_of_it, EVERYWHERE), Dsb]);
                    }
                }
            }
            Before::TwoLate | Before::Larger => list.push(Run(hot * PART + beside)),
            _ => {}
        }
        // To another program, where it finds the code by other entries.
        if random.one_in(if before == Before::ByOneTable { 8 } else { 2 }) {
            list.push(goes_to(random, [programs[0], programs[1], programs[2]]));
            list.push(Run(va(random)));
        }
        for _ in 0..1 + random.below(4) {
            match random.below(if changes { 14 } else { 9 }) {
                0..4 => go(random, &mut list),
                4 => list.push(goes_to(random, programs)),
                5 => list.push(Dsb),
                6 | 7 => {
                    // As at a change of program: what this vCPU had found there is for nobody.
                    let drop = Drop::Pages {
                        va: random.below(PARTS) * PART,
                        count: [PAGES, PART / PAGE + PAGES][random.below(2) as usize],
                        asid: None,
                    };
                    list.extend([Tlbi(drop, All::Here), Dsb]);
                }
                8 if changes => {
                    let frame = [frame(random.below(4)), LARGE][random.below(2) as usize];
                    list.extend([
                        Code(frame),
                        Dsb,
                        Tlbi(recall(random, frame), All::Cpus),
                        Dsb,
                    ]);
                }
                8 => list.push(Sleep(0)),
                _ => change(random, &mut list, None),
            }
        }
        (0..2).for_each(|_| go(random, &mut list));
        list
    };
    let cpus = (0..count)
        .map(|cpu| {
            let its = match (before, cpu) {
                (Before::Late, 1) | (Before::TwoLate, 0) => apart,
                (Before::TwoLate | Before::Larger | Before::Lost, _) => late,
                _ => random.below(4),
            };
            (programs[its as usize], list(random, cpu))
        })
        .collect();
    let units = UNITS + random.below(24) as usize;
    History { words, cpus, units }
}

/// Such histories, each in some orders: for three seconds, or as many as the environment says.
fn hold_random_ones(random: impl Fn(u64) -> History) {
    let (first, seconds) = (number("ORDERS_FIRST"), number("ORDERS_SECONDS"));
    let begun = Instant::now();
    let end = begun + Duration::from_secs(seconds.unwrap_or(3));
    let mut at = number("ORDERS_AT").unwrap_or(first.unwrap_or(0) << 32);
    let first = at;
    let mut fault = None;
    while fault.is_none() && Instant::now() < end {
        let history = random(at);
        fault = search(&history, 0..8).map(|fault| (at, history, fault));
        at += 1;
    }
    std::println!(
        "{} histories in {} s",
        at - first,
        begun.elapsed().as_secs()
    );
    if let Some((at, history, fault)) = fault {
        panic!("history {at}, {}", shrink(history, fault));
    }
}

#[test]
fn no_vcpu_runs_what_it_may_not_in_random_histories() {
    hold_random_ones(random);
}

#[test]
fn no_vcpu_runs_what_it_may_not_in_random_histories_of_shapes() {
    hold_random_ones(random_of_shapes);
}

/// A program ends, and the kernel names all addresses of a table of the last level at once, or of one and a page more, where all
/// programs have pages in common that have changed. Others run them meanwhile, or are about to for the first time, and a page comes
/// beside them, or gets a run of its own as another program has another one there.
#[test]
fn a_tlbi_for_a_whole_table_is_for_what_programs_have_in_common() {
    let mut words = tables(
        &[
            &[Some(0), Some(1)],
            &[Some(2), Some(1)],
            &[Some(0), Some(1)],
        ],
        GLOBAL,
    );
    words.insert(last(2), page(frame(0), GLOBAL));
    let both = [Run(0), Run(PART)];
    for count in [PART / PAGE, PART / PAGE + 1, 2 * PART / PAGE] {
        let ends = Tlbi(
            Drop::Pages {
                va: 0,
                count,
                asid: Some(3),
            },
            EVERYWHERE,
        );
        let mut change = vec![Await(1), Start, Write(last(0), page(frame(9), GLOBAL))];
        if count > PART / PAGE {
            change.push(Write(last(1), page(frame(10), GLOBAL)));
        }
        change.extend([Dsb, ends, Dsb]);
        let knows = [&both[..], &[Run(PAGE), Tell, Await(2)], &both, &both, &both].concat();
        let is_new = [&[Tell, Await(2)][..], &both, &both, &both].concat();
        let beside = [Await(2), Run(0), Run(PAGE), Run(2 * PAGE), Run(PART)];
        for (first, other) in [(&knows, A), (&knows, B), (&is_new, A), (&is_new, B)] {
            let history = History {
                words: words.clone(),
                cpus: vec![
                    (A, first.clone()),
                    (C, change.clone()),
                    (other, beside.to_vec()),
                ],
                units: 48,
            };
            hold_some(&history);
            hold_stops(&history, &[(0, 7, 90), (1, 3, 90)], &[2, 0, 1]);
            hold_stops(&history, &[(1, 3, 90), (2, 7, 90)], &[1, 0, 2]);
        }
    }
}

/// A `TLBI` for all of a table takes the marks of what programs have in common there without a word in any log. A vCPU that looks at
/// such a page for the first time, as another one has found it, gets no mark by what it saw before. And one that comes back into
/// the code while the `TLBI` goes through the vCPUs is waited for.
#[test]
fn a_tlbi_for_a_whole_table_counts_for_who_is_about_to_go_there() {
    let ends = Drop::Pages {
        va: 0,
        count: PART / PAGE,
        asid: Some(3),
    };
    let change = [
        Await(2),
        Start,
        Write(last(0), page(frame(9), GLOBAL)),
        Dsb,
        Tlbi(ends, EVERYWHERE),
        Dsb,
    ];
    let is_new = vec![Await(1), Tell, Await(3), Run(0), Run(PAGE), Run(0), Run(0)];
    // At its `dsb` it is quiet. Then it comes here by itself, by the mark, and goes along inside the page, for which it takes none.
    let along = [Dsb, Run(0), Run(4), Run(8), Run(12)];
    let knows = [
        &[Await(1)],
        &along[..],
        &along,
        &[Tell, Await(3)],
        &along,
        &along,
    ]
    .concat();
    for (first, stops) in [
        (is_new, &[(0, 1, 120)][..]),
        (knows, &[(1, 1, 400), (0, 3, 240)]),
    ] {
        let history = History {
            words: tables(&[&[Some(0), Some(1)], &[None], &[Some(0), Some(1)]], GLOBAL),
            cpus: vec![
                (A, first),
                (C, change.to_vec()),
                (A, vec![Run(0), Run(PAGE), Tell]),
            ],
            units: 32,
        };
        hold_some(&history);
        hold_stops(&history, stops, &[1, 0, 2]);
    }
}

/// One vCPU's `TLBI` by address has just taken a mark, and who had it is still in that code. Another's for all addresses around finds
/// no mark to take, and its `dsb` waits for that vCPU all the same.
#[test]
fn a_tlbi_for_a_whole_table_waits_for_who_lost_its_mark_to_another() {
    let ends = Drop::Pages {
        va: 0,
        count: PART / PAGE,
        asid: Some(3),
    };
    for beside in [&[][..], &[Run(PART)]] {
        let goes = [&[Run(0), Tell, Await(2)][..], beside, &[Run(0); 4]].concat();
        let history = History {
            words: tables(&[&[Some(0), Some(1)], &[None], &[Some(0), Some(1)]], GLOBAL),
            cpus: vec![
                (A, goes),
                (
                    A,
                    vec![
                        Await(1),
                        Start,
                        Write(last(0), page(frame(9), GLOBAL)),
                        Dsb,
                        all_at(0, EVERYWHERE),
                        Dsb,
                    ],
                ),
                (C, vec![Await(2), Tlbi(ends, EVERYWHERE), Dsb]),
            ],
            units: 32,
        };
        hold_some(&history);
        hold_stops(&history, &[(0, 1, 40), (1, 1, 60)], &[2, 0, 1]);
    }
}

/// The kernel takes all entries of a table away, and they come back one by one, one of them as another page, while two vCPUs run
/// these pages in different orders, and a program that has only one of them in common. So the pages leave the run that they were in, by
/// themselves or together, and are in another one in the end. Then one of them changes once more.
#[test]
fn pages_that_went_together_and_come_back_one_by_one_are_found_as_they_are() {
    let at = |n: u64| last(0) + n * 8;
    let all = Drop::Pages {
        va: 0,
        count: PAGES,
        asid: None,
    };
    let all = [Dsb, Tlbi(all, EVERYWHERE), Dsb];
    let back = |n| [Write(at(n), page(frame(n), GLOBAL)), Dsb];
    let up = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let down = [3, 1, 2, 0].map(|n| Run(n * PAGE));
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
    words.insert(last(1), page(frame(0), GLOBAL));
    for other in [0, 1, 3] {
        let changes = [
            &[Await(2), Start][..],
            &[0, 1, 2, 3].map(|n| Write(at(n), 0)),
            &all,
            &back(2),
            &back(1),
            &[Write(at(3), page(frame(9), GLOBAL)), Dsb],
            &back(0),
            &[Write(at(other), page(frame(10), GLOBAL)), Dsb],
            &[all_at(other * PAGE, EVERYWHERE), Dsb],
        ];
        let history = History {
            words: words.clone(),
            cpus: vec![
                (A, [&up[..], &[Tell, Await(3)], &down, &up].concat()),
                (A, [&down[..], &[Tell, Await(3)], &up, &down].concat()),
                (C, changes.concat()),
                (B, [Await(3), Run(0), Run(PAGE), Run(0)].to_vec()),
            ],
            units: 64,
        };
        hold_some(&history);
        // All are back before anybody asks, and one is another page.
        hold_stops(&history, &[(1, 7, 300)], &[2, 1, 0, 3]);
        hold_stops(&history, &[(0, 7, 300), (2, 7, 300)], &[1, 3, 0, 2]);
        hold_stops(&history, &[(2, 7, 300), (0, 5, 300)], &[2, 1, 0, 3]);
    }
}

/// A program finds a page in a run whose pages are nearly all its own, but for one. While it looks at them, the first of them leaves
/// for a program that has no other. Another vCPU has looked at all of them, and forgets them for itself alone, as the last one is
/// another by then.
#[test]
fn who_finds_the_first_pages_of_a_run_looks_at_all_the_others() {
    const D: Program = (4, root(3));
    let at = |table: u64, n: u64| last(table) + n * 8;
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[Some(2)], &[Some(3)]], GLOBAL);
    words.insert(at(1, 0), page(frame(0), GLOBAL));
    for n in [0, 2, 3] {
        words.insert(at(2, n), page(frame(n), GLOBAL));
    }
    words.extend((0..PAGES).map(|n| (at(3, n), page(frame(n), GLOBAL))));
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let own = Drop::Pages {
        va: 0,
        count: PAGES,
        asid: None,
    };
    let itself = [
        &[Await(2)][..],
        &all,
        &[Write(at(3, 3), page(frame(20), GLOBAL)), Dsb],
        &[Tlbi(own, All::Here), Dsb],
        &all,
    ];
    let history = History {
        words,
        cpus: vec![
            (A, [&all[..], &[Tell, Start], &all].concat()),
            (
                C,
                vec![Await(2), Run(3 * PAGE), Run(PAGE), Run(0), Run(2 * PAGE)],
            ),
            (B, vec![Await(2), Run(0), Run(PAGE)]),
            (D, itself.concat()),
        ],
        units: 64,
    };
    hold_some(&history);
    hold_stops(&history, &[(1, 1, 400)], &[2, 1, 0, 3]);
    hold_stops(&history, &[(3, 7, 400)], &[2, 3, 1, 0]);
}

/// A vCPU is in a page of a run as another program finds that page there beside others than its own. The page or the others get another run
/// then, whichever are fewer. The vCPU is in that one by the mark that it had, and whoever changes the page waits for it.
#[test]
fn who_is_in_a_page_that_moves_to_another_run_is_waited_for() {
    let along = [0, 4, 8, 12].map(Run);
    let runs = [Run(PAGE), Run(2 * PAGE), Run(0)];
    // The other program has the page alone, or it and all but one.
    for same in [&[0][..], &[0, 1, 3]] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], GLOBAL);
        words.extend(
            same.iter()
                .map(|&n| (last(1) + n * 8, page(frame(n), GLOBAL))),
        );
        for at in [0, 2] {
            let goes = along.map(|run| match run {
                Run(to) => Run(at * PAGE + to),
                other => other,
            });
            let change = [
                Await(3),
                Write(last(0) + at * 8, page(frame(9), GLOBAL)),
                Dsb,
                all_at(at * PAGE, EVERYWHERE),
                Dsb,
            ];
            let first = [&runs[..], &[Run(3 * PAGE)], &goes, &[Tell, Start, Dsb]];
            let history = History {
                words: words.clone(),
                cpus: vec![
                    (A, [&first.concat()[..], &goes, &goes].concat()),
                    (B, vec![Await(2), Run(0), Run(PAGE), Tell]),
                    (C, change.to_vec()),
                ],
                units: 64,
            };
            hold_some(&history);
            hold_stops(&history, &[(0, 1, 100)], &[1, 2, 0]);
        }
    }
}

/// A program ends, and the kernel names all addresses of a table at once, so that every vCPU loses the marks of what programs have in
/// common there. Mostly no entry has changed, and what the tables said is known. Now a vCPU is about to get its marks back by that,
/// while another entry comes and the next program ends, the entry comes back as it was, the table above leads elsewhere, or
/// the code goes, so that the next run has the old one's number.
fn what_the_end_of_a_program_took_comes_back_only_where_it_still_is() {
    let ends = Drop::Pages {
        va: 0,
        count: 2 * PART / PAGE,
        asid: Some(3),
    };
    let ends = [Tlbi(ends, EVERYWHERE), Dsb];
    let ic = Tlbi(Drop::Code(frame(PAGES + 1)), EVERYWHERE);
    let one = [Dsb, all_at(PART + PAGE, EVERYWHERE), Dsb];
    let comes = Write(last(1) + 8, page(frame(20), GLOBAL));
    let was = Write(last(1) + 8, page(frame(PAGES + 1), GLOBAL));
    let elsewhere = Write(root(0) + 8, to(Some(3)));
    let there = Write(root(0) + 8, to(Some(1)));
    for change in [
        [&[comes, Dsb], &ends[..]].concat(),
        [&[comes], &one[..]].concat(),
        [&[comes, Dsb], &ends[..], &[was, Dsb], &ends].concat(),
        [&[comes], &one[..], &[was], &one, &ends].concat(),
        [&[elsewhere], &one[..], &ends].concat(),
        [&[elsewhere], &one[..], &ends, &[there], &one, &ends].concat(),
        [
            &[Code(frame(PAGES + 1)), Dsb, ic, Dsb, Tell, comes],
            &one[..],
        ]
        .concat(),
    ] {
        let is_code = matches!(change[0], Code(_));
        // The gate that is shut asks for its own run, and the vCPU has the other one back with it. With this code that one is gone, and
        // the third vCPU makes the next.
        let runs = [Run(0), Run(PART + PAGE), Run(PART)];
        let runs = &runs[..if is_code { 2 } else { 3 }];
        // The second time it looks at pages that others have found, and knows what the table says from then on.
        let mut words = tables(&[&[Some(0), Some(1)], &[Some(2), Some(1)], &[None]], GLOBAL);
        words.extend((0..PAGES).map(|n| (last(3) + n * 8, page(frame(12 + n), GLOBAL))));
        let first = [runs, &[Tell, Await(2)], runs, &[Tell, Await(4)]].concat();
        let begins = [&[Await(1)], &ends[..], &[Tell, Await(3)], &ends, &[Start]].concat();
        for behind in [
            &[][..],
            &[Do::Program(B), Run(0), Run(PART), Do::Program(A)],
        ] {
            let history = History {
                words: words.clone(),
                cpus: vec![
                    (A, [&first[..], behind, runs, &[Dsb], runs].concat()),
                    (C, [&begins[..], &change].concat()),
                    (A, [&[Await(if is_code { 5 } else { 4 })], runs].concat()),
                ],
                units: 48,
            };
            hold_some(&history);
            // The third vCPU looks for these pages behind the one that is to have them again, or before.
            hold_stops(&history, &[(0, 1, 400)], &[1, 0, 2]);
            hold_stops(&history, &[(0, 1, 400)], &[1, 2, 0]);
            hold_stops(&history, &[(0, 5, 150), (1, 5, 200)], &[2, 0, 1]);
        }
    }
}

in_parts! { what_the_end_of_a_program_took_comes_back_only_where_it_still_is of 2:
    what_the_end_of_a_program_took_comes_back_only_where_it_still_is_1_of_2 1
    what_the_end_of_a_program_took_comes_back_only_where_it_still_is_2_of_2 2
}

/// The same where the pages were found by blocks. The addresses that the kernel names are all of one block's and one page's of the
/// next, or not all of either, and the whole of each block is meant.
#[test]
fn what_the_end_of_a_program_took_stays_away_where_a_block_says_something_else() {
    let runs = [Run(0), Run(PART), Run(PART + PAGE)];
    let large = |n| block(LARGE + n * PART, GLOBAL);
    for (va, count) in [(0, PART / PAGE + 1), (PAGE, PART / PAGE)] {
        let ends = Drop::Pages {
            va,
            count,
            asid: Some(3),
        };
        let ends = [Tlbi(ends, EVERYWHERE), Dsb];
        for change in [
            &[Write(root(0) + 8, large(0))][..],
            &[Write(root(0) + 8, to(Some(1)))],
            &[Write(root(0), to(Some(0))), Write(root(0) + 8, 0)],
        ] {
            let mut words = tables(&[&[Some(0), Some(1)], &[None], &[None]], GLOBAL);
            words.insert(root(0), large(0));
            words.insert(root(0) + 8, large(1));
            let first = [&runs[..], &[Tell, Await(2)], &runs, &[Tell, Await(4)]].concat();
            let begins = [&[Await(1)], &ends[..], &[Tell, Await(3)], &ends, &[Start]].concat();
            let history = History {
                words,
                cpus: vec![
                    (A, [&first[..], &runs, &[Dsb], &runs].concat()),
                    (C, [&begins[..], change, &[Dsb], &ends].concat()),
                    (A, [&[Await(4)], &runs[..]].concat()),
                ],
                units: 48,
            };
            hold_some(&history);
            hold_stops(&history, &[(0, 1, 200)], &[1, 2, 0]);
        }
    }
}

/// Two pages of program A, the second one's address and frame, and the entry that leads to it. B has the first one too, and another second one.
fn two_pages(is_far: bool, global: bool) -> (BTreeMap<u64, u64>, u64, u64, u64) {
    let mut words = tables(
        &[
            &[Some(0), Some(1)],
            &[Some(2), Some(3)],
            &[Some(0), Some(1)],
        ],
        global,
    );
    words.insert(last(2), page(frame(0), global));
    if is_far {
        (words, PART, frame(PAGES), last(1))
    } else {
        (words, PAGE, frame(1), last(0) + 8)
    }
}

/// Each history with a region, for a second page in the first one's table and in the next. In some order a vCPU has to be in it.
///
/// No monitor makes regions any more. But not all that falls here has to do with one: the unit
/// that a vCPU had found before its page's mark was found out by a history with a region that had gone by then.
///
/// One of the cache's own tests holds what these can't, as all words of the model's pages change together: that each page has the region on
/// record until all were quiet, also if none of its own units goes (`a_region_goes_alone_as_one_of_its_words_changes`). No test holds that
/// the record says by how large a mapping a page was found: the marks of the page's run have a `TLBI` wait already.
fn hold_regions(
    order: &[(usize, usize, usize)],
    last: &[usize],
    history: impl Fn(bool, bool) -> History,
) {
    hold_regions_without(&[], order, last, history);
}

#[track_caller]
fn hold_regions_without(
    lacks: &[Event],
    order: &[(usize, usize, usize)],
    last: &[usize],
    history: impl Fn(bool, bool) -> History,
) {
    // Not all four, as each takes seconds, and nothing asks for both.
    for (is_far, global) in [(false, false), (true, GLOBAL)] {
        let history = history(is_far, global);
        hold_without(lacks, &history);
        hold_stops(&history, order, last);
    }
}

/// A region has code of a program's two pages, and another program has the first of them with another second one. Its vCPUs come to
/// the region's gate, before and after the two pages are of two runs.
#[test]
fn a_region_is_run_by_nobody_whose_second_page_is_another() {
    for b_was_there in [false, true] {
        hold_regions(&[(0, 3, 60), (1, 6, 90)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let to = |program| [&[Do::Program(program)], &runs[..]].concat();
            let first = if b_was_there { &runs[..] } else { &[] };
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [&runs[..], &[Await(2), Start, region], &runs, &to(B), &to(A)].concat(),
                    ),
                    (B, [first, &[Tell, Await(3)], &runs, &runs, &to(A)].concat()),
                    (
                        A,
                        [&runs[..], &[Tell, Await(3)], &runs, &to(B), &to(C)].concat(),
                    ),
                ],
                units: 64,
            }
        });
    }
}

/// The entry of a region's second page changes, and the `TLBI` is for that page alone, while a vCPU is in its code or at the gate.
#[test]
fn a_tlbi_for_the_second_page_of_a_region_waits_for_who_is_in_it() {
    for asid in [Some(1), None] {
        hold_regions(&[(0, 3, 60), (1, 5, 80)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, entry) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let tlbi = Tlbi(page_of(second, asid, false), EVERYWHERE);
            let change = [Write(entry, page(frame(21), global)), Dsb, tlbi, Dsb];
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[region, Await(2), Start],
                            &runs,
                            &[Loop(second)],
                        ]
                        .concat(),
                    ),
                    (A, [&runs[..], &[Tell, Await(3)], &change, &runs].concat()),
                    (A, [&runs[..], &[Tell, Await(3)], &runs, &runs].concat()),
                ],
                units: 64,
            }
        });
    }
}

/// The code of one of the pages changes while a region of both is placed: before that reads the first page, between the two, or behind.
#[test]
fn a_region_of_words_that_change_meanwhile_is_not_placed() {
    for is_first in [false, true] {
        hold_regions(&[(0, 2, 40), (1, 25, 400)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let changes = if is_first { frame(0) } else { its };
            let ic = Tlbi(Drop::Code(changes), EVERYWHERE);
            let change = [Code(changes), Dsb, ic, Dsb];
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [&runs[..], &[Await(2), Start, region], &runs, &runs].concat(),
                    ),
                    (A, [&runs[..], &[Tell, Await(3)], &change, &runs].concat()),
                    (A, [&runs[..], &[Tell, Await(3)], &runs, &runs].concat()),
                ],
                units: 64,
            }
        });
    }
}

/// A vCPU is in a region as one of its pages falls asleep, by a drop of its code that nobody has waited for yet. Another vCPU finds
/// the page again, or doesn't, and then changes the entry of one of them. That has to wait for the first one.
#[test]
fn a_tlbi_for_a_page_that_left_a_region_waits_for_who_is_still_in_that() {
    for [sleeps, changes, finds] in [
        [true, false, false],
        [true, false, true],
        [false, true, true],
    ] {
        hold_regions(&[(0, 3, 60), (1, 4, 40)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, entry) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let ic = |is_first| {
                Tlbi(
                    Drop::Code(if is_first { frame(0) } else { its }),
                    EVERYWHERE,
                )
            };
            let (at, entry) = if changes {
                (0, last(0))
            } else {
                (second, entry)
            };
            let found = if finds { &runs[..] } else { &[] };
            let tlbi = Tlbi(page_of(at, None, true), EVERYWHERE);
            let change = [Write(entry, page(frame(21), global)), Dsb, tlbi, Dsb];
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[region, Await(2), Start],
                            &runs,
                            &[Loop(second)],
                        ]
                        .concat(),
                    ),
                    (
                        A,
                        [&runs[..], &[Tell, Await(3), ic(sleeps), Tell, Dsb]].concat(),
                    ),
                    (A, [&[Tell, Await(4)], found, &change, &runs].concat()),
                ],
                units: 64,
            }
        });
    }
}

/// The two pages leave each other's run while a vCPU is in a region that asked for the mark of that one alone, and then one of them changes.
#[test]
fn a_region_of_one_run_goes_when_its_pages_come_apart() {
    for is_first in [false, true] {
        hold_regions(&[(1, 5, 80), (0, 4, 60)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, entry) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let (at, entry) = if is_first {
                (0, last(0))
            } else {
                (second, entry)
            };
            let tlbi = Tlbi(page_of(at, None, true), EVERYWHERE);
            let change = [Write(entry, page(frame(21), global)), Dsb, tlbi, Dsb];
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[region, Tell, Await(3)],
                            &runs,
                            &runs,
                            &[Loop(second)],
                        ]
                        .concat(),
                    ),
                    // The first that has one of them and not the other.
                    (B, [&[Await(2), Start][..], &runs, &runs].concat()),
                    (A, [&runs[..], &[Tell, Await(3)], &change, &runs].concat()),
                ],
                units: 64,
            }
        });
    }
}

/// A region led straight to another page, and its memory is another unit's by the time that this page changes.
#[test]
fn the_way_out_of_a_region_goes_with_it() {
    for units in [12, 64] {
        hold_regions(&[(1, 5, 150)], &[0, 1], |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second), Run(second + PAGE)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let changes = |frame| [Code(frame), Dsb, Tlbi(Drop::Code(frame), EVERYWHERE), Dsb];
            let others = [Run(2 * PAGE), Run(3 * PAGE), Run(PART + 2 * PAGE)];
            let parts = [
                &runs[..],
                &[Await(1), Start, region],
                &runs,
                &changes(frame(0)),
                &runs,
                &others,
                &changes(its + PAGE),
                &runs,
                &others,
            ];
            History {
                words,
                cpus: vec![
                    (A, parts.concat()),
                    (A, [&[Tell, Await(2)][..], &runs, &others, &runs].concat()),
                ],
                units,
            }
        });
    }
}

/// A vCPU is at a stop, and before it is let on somebody puts all of them back, and has new ones. Or its unit goes meanwhile: another
/// program takes the page over, its code is another now, or others need the memory.
#[test]
fn who_is_at_a_stop_goes_on_whatever_has_become_of_it() {
    let goes = [Run(0), Run(PAGE)];
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let again = [&[ic][..], &goes, &[Stops, Dsb], &goes, &[Stops]].concat();
    let needs = [0, 1, 2].map(|of| [0, 1, 2, 3].map(|n| Run(PART + (of * 4 + n) * 4)));
    let needs = needs.map(|its| [&its[..], &[Stops]].concat()).concat();
    // Of those the unit is mostly gone by the next stops. With some after each, somebody is at one that goes.
    let often = (0..12).flat_map(|n| [Run(PART + n * 4), Stops]).collect();
    let same = &[Event::Other][..];
    for (program, its, units, lacks) in [
        (A, vec![Stops, Stops], 32, same),
        // With the same tables.
        ((B.0, A.1), again.clone(), 32, same),
        (
            A,
            [&[Code(frame(0)), Dsb], &again[..]].concat(),
            32,
            &[][..],
        ),
        (A, needs.repeat(2), 6, &[Event::Other, Event::Stopped]),
        (A, often, 6, same),
    ] {
        let first = [&goes[..], &[Tell, Await(2), Tell]].concat();
        let history = History {
            words: tables(&[&[Some(0), Some(1)]], false),
            cpus: vec![
                (A, [first, goes.repeat(3)].concat()),
                (
                    program,
                    [&[Await(1), Stops, Tell, Await(3)], &its[..]].concat(),
                ),
            ],
            units,
        };
        hold_without(lacks, &history);
    }
}

/// A page's only unit goes for another one to be made. Meanwhile a program comes to the page in front of it, which that has as well, with
/// another one behind. The first page is all that its run has left then, but links from there have led straight to the unit.
#[test]
fn who_comes_as_a_page_is_cut_finds_no_way_to_it() {
    let mut words = tables(&[&[Some(0)], &[Some(1)]], false);
    words.insert(last(1), page(frame(0), false));
    let runs = [Run(0), Run(PAGE)];
    let history = History {
        words,
        cpus: vec![
            (A, [&runs[..], &[Tell], &runs].concat()),
            (A, vec![Await(1), Start, Run(PAGE), Met, Run(0), Run(PAGE)]),
            (B, [&[Await(2)], &runs[..], &runs].concat()),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(&history, &[(1, 1, 120)], &[2, 1, 0]);
}

/// The last of a region's three pages goes, while one vCPU is in its code and another at its gate, or on the way there. Then others need the
/// memory.
#[test]
fn a_region_goes_with_its_third_page_as_well() {
    let third = 2 * PAGE;
    for changes in [false, true] {
        hold_regions(&[(0, 3, 60), (1, 4, 60)], &[2, 0, 1], |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Wide([(frame(0), 0), (its, second), (frame(2), third)]);
            let drop = if changes {
                Drop::Code(frame(2))
            } else {
                page_of(third, Some(1), true)
            };
            let what = if changes {
                Code(frame(2))
            } else {
                Write(last(0) + 2 * 8, page(frame(21), global))
            };
            let change = [what, Dsb, Tlbi(drop, EVERYWHERE), Dsb];
            let others = [3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
            let begins = [&runs[..], &[Run(third)]].concat();
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [&begins[..], &[region, Await(2), Start], &begins, &begins].concat(),
                    ),
                    (A, [&begins[..], &[Tell, Await(3)], &begins, &runs].concat()),
                    (
                        A,
                        [&begins[..], &[Tell, Await(3)], &change, &others, &begins].concat(),
                    ),
                ],
                units: 12,
            }
        });
    }
}

/// The unit that a region stands in front of goes alone, while a vCPU that the region's gate is shut for is on the way from the one to the
/// other. Then others need the memory. The other program was at the first page before, or the region would go as it comes there.
#[test]
fn the_unit_behind_the_gate_of_a_region_goes_alone() {
    hold_regions(&[(1, 1, 60), (2, 4, 80)], &[0, 1, 2], |is_far, global| {
        let (words, second, its, _) = two_pages(is_far, global);
        let runs = [Run(0), Run(second)];
        let region = Do::Region([(frame(0), 0), (its, second)]);
        let others = [2 * PAGE, 3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
        History {
            words,
            cpus: vec![
                (
                    A,
                    [
                        &runs[..],
                        &[Tell, Await(3)],
                        // The page that both have gets a run of its own by that.
                        &runs,
                        &[region, Start],
                        &runs,
                        &others,
                        &runs,
                    ]
                    .concat(),
                ),
                (
                    B,
                    [&[Await(1)], &runs[..], &[Tell, Await(4)], &runs, &runs].concat(),
                ),
                (
                    B,
                    [
                        &[Await(1)],
                        &runs[..],
                        &[Tell, Await(4), Run(0), Met],
                        &others,
                        &runs,
                    ]
                    .concat(),
                ),
            ],
            units: 12,
        }
    });
}

/// Another region takes the place of one, while a vCPU has the way to its gate out of the lookup table, or is in it.
#[test]
fn a_region_takes_the_place_of_another_that_somebody_is_on_the_way_to() {
    // Nothing changes.
    let lacks = &[Event::Other];
    hold_regions_without(
        lacks,
        &[(1, 1, 60), (0, 5, 100)],
        &[2, 1, 0],
        |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let others = [2 * PAGE, 3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &runs[..],
                            &[region, Await(2), Start, region],
                            &runs,
                            &[region],
                            &runs,
                        ]
                        .concat(),
                    ),
                    (A, [&runs[..], &[Tell, Await(3)], &runs, &runs].concat()),
                    (A, [&[Tell, Await(3)][..], &others, &others].concat()),
                ],
                units: 12,
            }
        },
    );
}

/// A vCPU leaves a region by a way that leads nowhere yet, and asks for the page there, as the region goes. Later that page goes too.
#[test]
fn the_way_out_of_a_region_is_asked_for_as_that_goes() {
    for is_first in [false, true] {
        hold_regions(&[(0, 1, 60), (1, 4, 100)], &[0, 2, 1], |is_far, global| {
            let (words, second, its, _) = two_pages(is_far, global);
            let runs = [Run(0), Run(second)];
            let out = [Run(0), Run(second), Run(second + PAGE)];
            let region = Do::Region([(frame(0), 0), (its, second)]);
            let changes = if is_first { frame(0) } else { its };
            let changed = |frame| [Code(frame), Dsb, Tlbi(Drop::Code(frame), EVERYWHERE), Dsb];
            let others = [3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
            History {
                words,
                cpus: vec![
                    (
                        A,
                        [
                            &out[..],
                            &[region, Await(2), Run(0), Start],
                            &runs[1..],
                            &out[2..],
                            &out,
                        ]
                        .concat(),
                    ),
                    (
                        A,
                        [
                            &out[..],
                            &[Tell, Await(3)],
                            &changed(changes),
                            &others,
                            // By now the region's memory is another unit's.
                            &changed(its + PAGE),
                            &others,
                            &out,
                        ]
                        .concat(),
                    ),
                    (A, [&[Tell, Await(3)][..], &others, &out].concat()),
                ],
                units: 12,
            }
        });
    }
}

/// A vCPU has called a function, and goes to sleep in the monitor before that returns. By the time that it wakes, the caller's code has
/// gone and its memory is another unit's: nothing on its return stack leads anywhere.
#[test]
fn who_sleeps_in_the_monitor_returns_by_no_pair_from_before() {
    let words = tables(&[&[Some(0), Some(1)]], false);
    let others = [2 * PAGE, 3 * PAGE, PART, PART + PAGE, PART + 2 * PAGE].map(Run);
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    for change in [&[Code(frame(0)), Dsb, ic, Dsb][..], &[]] {
        let history = History {
            words: words.clone(),
            cpus: vec![
                (
                    A,
                    vec![
                        Run(0),
                        Bl(PAGE),
                        Tell,
                        Sleep(2),
                        Run(PAGE),
                        Ret(0),
                        Bl(PAGE),
                        Sleep(3),
                        Run(PAGE),
                        Ret(0),
                    ],
                ),
                (
                    A,
                    [
                        &[Await(1)],
                        change,
                        &others,
                        &[Tell],
                        change,
                        &others,
                        &[Tell],
                    ]
                    .concat(),
                ),
            ],
            units: 6,
        };
        let lacks = if change.is_empty() {
            &[Event::Other][..]
        } else {
            &[]
        };
        hold_without(lacks, &history);
    }
}

/// Two programs have some of a run's pages, each other ones, and both come to one of them at once: each finds by walks which of the
/// others aren't its own, and has those leave the run, though they may have left it already. Then one of them changes for all.
#[test]
fn two_that_find_other_pages_wrong_in_one_run_split_it_once() {
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[Some(2)]], GLOBAL);
    for n in [0, 2] {
        words.insert(last(1) + n * 8, page(frame(n), GLOBAL));
    }
    words.insert(last(2), page(frame(0), GLOBAL));
    let all = [Run(0), Run(PAGE), Run(2 * PAGE)];
    for at in [0, 2] {
        // The first one's own table and those of the others lead to another frame there.
        let write = |table: u64| Write(last(table) + at * 8, page(frame(9), GLOBAL));
        let change = [write(0), write(1), Dsb, all_at(at * PAGE, EVERYWHERE), Dsb];
        let history = History {
            words: words.clone(),
            cpus: vec![
                (A, [&all[..], &[Tell, Start], &all, &change, &all].concat()),
                (B, [&[Await(2)], &all[..], &all].concat()),
                (C, [&[Await(2)], &all[..], &all].concat()),
            ],
            units: 48,
        };
        hold(&history);
        hold_stops(&history, &[(1, 5, 250), (2, 5, 250)], &[1, 2, 0]);
        hold_stops(&history, &[(1, 5, 250), (0, 5, 250)], &[1, 0, 2]);
    }
}

/// A page sleeps, and two wake it at once: one finds it by a global mapping, and one by a mapping of its ASID alone.
#[test]
fn a_page_that_is_global_for_one_and_an_asids_for_another_wakes_for_both() {
    let mut words = tables(&[&[Some(0)], &[Some(1)]], GLOBAL);
    words.insert(last(1), page(frame(0), false));
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let runs = [Run(0), Run(PAGE), Run(0)];
    let history = History {
        words,
        cpus: vec![
            (
                A,
                [
                    &runs[..],
                    &[Tell, Await(2), Code(frame(0)), Dsb, ic, Dsb, Start],
                    &runs,
                ]
                .concat(),
            ),
            (B, [&runs[..], &[Tell, Await(3)], &runs].concat()),
        ],
        units: 32,
    };
    // The change comes before the plan.
    hold_without(&[Event::Overtaken], &history);
    hold_stops(&history, &[(0, 4, 250), (1, 4, 250)], &[0, 1]);
    hold_stops(&history, &[(1, 4, 250), (0, 4, 250)], &[1, 0]);
}

/// A vCPU looks for a page, beside others that it has or has not, while another one changes that page, its code or one of those beside
/// it, for all.
#[test]
fn a_page_that_is_looked_for_changes_or_one_beside_it_does() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let entry = |n: u64| {
        let write = Write(last(0) + n * 8, page(frame(9), GLOBAL));
        [write, Dsb, all_at(n * PAGE, EVERYWHERE), Dsb]
    };
    let all = [Run(0), Run(PAGE), Run(2 * PAGE)];
    for change in [[Code(frame(0)), Dsb, ic, Dsb], entry(0), entry(1)] {
        for has in [&[][..], &all[1..]] {
            let history = History {
                words: tables(&[&[Some(0)]], GLOBAL),
                cpus: vec![
                    (
                        A,
                        [&all[..], &[Tell, Await(2), Start], &change, &all].concat(),
                    ),
                    (
                        A,
                        [&[Await(1)], has, &[Tell, Await(3)], &all, &all].concat(),
                    ),
                ],
                units: 32,
            };
            hold(&history);
            hold_stops(&history, &[(1, 2, 250), (0, 9, 250)], &[1, 0]);
        }
    }
}

in_parts! { a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it of 4:
    a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it_1_of_4 1
    a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it_2_of_4 2
    a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it_3_of_4 3
    a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it_4_of_4 4
}

/// A vCPU comes to a page that nobody has run yet, beside others that it finds first, so that the page may join them. Meanwhile one
/// of those changes for all, or falls out of their run, and what it had found of them counts no more.
fn a_page_joins_no_run_whose_mark_was_lost_since_the_walk_to_it() {
    let ic = Tlbi(Drop::Code(frame(0)), EVERYWHERE);
    let entry = [
        Write(last(0) + 8, page(frame(9), GLOBAL)),
        Dsb,
        all_at(PAGE, EVERYWHERE),
        Dsb,
    ];
    let both = [Run(0), Run(PAGE)];
    let new = [Run(2 * PAGE), Run(PAGE), Run(0), Run(2 * PAGE)];
    for change in [entry, [Code(frame(0)), Dsb, ic, Dsb]] {
        let history = History {
            words: tables(&[&[Some(0)]], GLOBAL),
            cpus: vec![
                (
                    A,
                    [&both[..], &[Tell, Start], &change, &both, &new].concat(),
                ),
                (A, [&[Await(2)], &new[..], &new].concat()),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(&history, &[(1, 1, 400)], &[0, 1]);
        // The page's own way in has the cache's lock, and who takes the mark has had it by then.
        hold_stops(&history, &[(0, 1, 100), (1, 1, 300)], &[0, 1]);
    }
}

/// The kernel's run has pages in two tables, which a vCPU knows by what both said. One of them changes, or an entry in either, and the
/// `TLBI` names all addresses. Another vCPU had the pages by what the first one found.
#[test]
fn the_kernels_code_changes_in_any_of_its_tables() {
    const TABLE: u64 = KERNEL_ROOT + 8;
    let [first, second] = [KERNEL + PAGE, KERNEL + PART];
    let calls = [Call(first), Call(second), Call(first)];
    let mut words = tables(&[&[None], &[None]], false);
    for (n, global) in [(4, false), (5, false)] {
        words.insert(last(n), page(frame(n * PAGES), global));
    }
    words.insert(TABLE, to(Some(4)));
    words.insert(KERNEL_TABLE + 8, page(frame(1), GLOBAL));
    let mut by_block = words.clone();
    by_block.insert(TABLE, block(LARGE, false));
    for (words, change) in [
        (&words, Write(TABLE, to(Some(5)))),
        (&words, Write(last(4), page(frame(9), false))),
        (&words, Write(KERNEL_TABLE + 8, page(frame(9), GLOBAL))),
        (&words, Write(TABLE, block(LARGE, false))),
        (&by_block, Write(TABLE, block(LARGE + PART, false))),
        (&by_block, Write(TABLE, to(Some(5)))),
        (&by_block, Write(KERNEL_TABLE + 8, page(frame(9), GLOBAL))),
    ] {
        let change = [change, Dsb, Tlbi(Drop::All, EVERYWHERE), Dsb];
        hold_some_without(
            &[Event::Waits],
            &History {
                words: words.clone(),
                cpus: vec![(A, [&calls[..], &change, &calls].concat())],
                units: 32,
            },
        );
        for waits in [&[Await(1)][..], &[]] {
            hold_without(
                &[Event::Overtaken],
                &History {
                    words: words.clone(),
                    cpus: vec![
                        (A, [&calls[..], &[Tell], &change, &calls].concat()),
                        (A, [waits, &calls, &calls].concat()),
                    ],
                    units: 32,
                },
            );
        }
    }
}

/// The kernel has a page for one ASID alone, in a table of its own. A vCPU has it by what another one found, and never looked at it. Its
/// entry leads elsewhere, and under the next ASID the vCPU finds that with no `TLBI`.
#[test]
fn who_has_the_kernels_page_of_one_asid_by_anothers_word_loses_it_with_the_asid() {
    let [first, second] = [KERNEL + PAGE, KERNEL + PART];
    let calls = [Call(first), Call(second), Call(first)];
    let mut words = tables(&[&[None], &[None]], false);
    words.insert(last(4), page(frame(4 * PAGES), false));
    words.insert(KERNEL_ROOT + 8, to(Some(4)));
    words.insert(KERNEL_TABLE + 8, page(frame(1), GLOBAL));
    let change = [Write(last(4), page(frame(9), false)), Dsb];
    let forgets = [Tlbi(Drop::All, All::Here), Dsb];
    // Or the other one has looked at all of them again, as an entry of the first table is another one now.
    let looks = [
        Write(KERNEL_TABLE + 8, page(frame(2), GLOBAL)),
        Dsb,
        Tlbi(Drop::All, EVERYWHERE),
        Dsb,
    ];
    for (looks, forgets) in [
        (&[][..], &forgets[..]),
        (&[], &[]),
        (&looks, &forgets),
        (&looks, &[]),
    ] {
        hold_without(
            &[Event::Overtaken],
            &History {
                words: words.clone(),
                cpus: vec![
                    (A, [&calls[..], looks, &calls, &[Tell]].concat()),
                    (
                        A,
                        [
                            &[Await(1)],
                            forgets,
                            &calls,
                            &change,
                            &[Do::Program(B)],
                            &calls,
                        ]
                        .concat(),
                    ),
                ],
                units: 32,
            },
        );
    }
}

/// What a vCPU does that calls a function at `to` from `from`, and what it does to return there.
fn calls(el1: bool, from: u64, to: u64) -> ([Do; 2], Do) {
    if el1 {
        ([Call(from), KernelBl(to)], KernelRet(from))
    } else {
        ([Run(from), Bl(to)], Ret(from))
    }
}

/// Others need the room that the caller's unit has, while this vCPU is in the function, or sleeps there: at EL1, which keeps
/// where EL0's return stack is. Their page has been there first, or not: a page that comes has others sleep, and what sleeps is not
/// returned to either. After two or three of their units the caller's page alone is gone, whose two units make enough room, and
/// nobody has lost a mark, as the function's is of the same run.
#[test]
fn a_return_goes_to_no_code_that_made_room() {
    let ([from, call], back) = calls(false, 0, PAGE);
    for waits in [Await(3), Sleep(3)] {
        for (first, units) in [Dsb, Run(PART)]
            .into_iter()
            .flat_map(|first| (2..=3).map(move |units| (first, units)))
        {
            let needs = (1..=units).map(|n| Run(PART + n * 4));
            let needs = [first, Tell, Await(2)].into_iter().chain(needs);
            hold_without(
                &[Event::Other],
                &History {
                    words: tables(&[&[Some(0), Some(1)]], false),
                    cpus: vec![
                        (
                            A,
                            vec![
                                Await(1),
                                Run(4),
                                from,
                                call,
                                Dsb,
                                Tell,
                                waits,
                                Run(PAGE),
                                back,
                                Run(PAGE),
                                from,
                            ],
                        ),
                        (A, needs.chain([Tell]).collect()),
                    ],
                    units: 6,
                },
            );
        }
    }
}

/// A `TLBI` or another change is for a page that this vCPU has nothing of, so it keeps its return stacks. The next one is for the
/// caller's page, by its address, its ASID, with many others or by its code, or after the page got a run of its own.
fn a_return_stack_that_is_kept_at_one_change_goes_at_the_next() {
    let at_once = |change: &[Do]| (change.to_vec(), None);
    let write = [Write(last(0), page(frame(10), false)), Dsb];
    let writes = |drop| at_once(&[&write[..], &[Tlbi(drop, EVERYWHERE), Dsb]].concat());
    let many = Drop::Pages {
        va: 0,
        count: PAGES,
        asid: Some(1),
    };
    let its = Drop::Page {
        va: 0,
        asid: Some(1),
        last: true,
    };
    let changes = [
        writes(its),
        writes(Drop::Asid(1)),
        writes(many),
        at_once(&[
            Code(frame(0)),
            Dsb,
            Tlbi(Drop::Code(frame(0)), EVERYWHERE),
            Dsb,
        ]),
        (write.to_vec(), Some([Tlbi(its, EVERYWHERE), Dsb])),
    ];
    let other = [
        Write(last(1), page(frame(9), false)),
        Dsb,
        all_at(PART, EVERYWHERE),
        Dsb,
    ];
    for (el1, (change, then)) in changes
        .iter()
        .flat_map(|change| [(false, change), (true, change)])
    {
        let ([from, call], back) = calls(el1, 0, PAGE);
        let mut changes = [&[Await(2)], &other[..], change, &[Tell]].concat();
        let mut last_one = 3;
        if let Some(then) = then {
            changes.extend([Await(4)].iter().chain(then).chain(&[Tell]));
            last_one = 5;
        }
        let finds = [Run(PART), Tell, Await(3), Run(0), Run(PAGE), Tell];
        // It waits in the function, is asleep, or goes on there.
        let stays = if el1 {
            [Call(PAGE), Call(PAGE + 4), Call(PAGE)]
        } else {
            [Run(PAGE), Run(PAGE + 4), Run(PAGE)]
        };
        for waits in [&[Await(last_one)][..], &[Sleep(last_one)], &stays] {
            hold(&History {
                words: tables(&[&[Some(0), Some(1)], &[None], &[None]], false),
                cpus: vec![
                    (A, [&[from, call, Tell], waits, &[back, from]].concat()),
                    (A, finds.to_vec()),
                    (C, changes.clone()),
                ],
                units: 32,
            });
        }
    }
}

in_parts! { a_return_stack_that_is_kept_at_one_change_goes_at_the_next of 2:
    a_return_stack_that_is_kept_at_one_change_goes_at_the_next_1_of_2 1
    a_return_stack_that_is_kept_at_one_change_goes_at_the_next_2_of_2 2
}

/// EL1 has a function of the low half open as it goes to another program, whose code its caller's page then is. Or it comes back to the
/// first program, where that page has changed meanwhile.
#[test]
fn el1_returns_to_the_code_of_the_program_that_is_there() {
    let ([from, call], back) = calls(true, 0, PAGE);
    let change = [
        Write(last(0), page(frame(9), false)),
        Dsb,
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Dsb,
    ];
    let to = [Do::Program(B)];
    let there = [Do::Program(B), Tell, Await(2), Do::Program(A)];
    let runs = [Do::Program(B), Run(PAGE), Tell, Await(2), Do::Program(A)];
    let calls = [Do::Program(B), Call(PAGE), Tell, Await(2), Do::Program(A)];
    for way in [&to[..], &there, &runs, &calls] {
        let begins = if way.contains(&Tell) { 1 } else { 0 };
        hold_without(
            &[Event::Overtaken],
            &History {
                words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
                cpus: vec![
                    (A, [&[from, call], way, &[back, from]].concat()),
                    (C, [&[Await(begins)], &change[..], &[Tell]].concat()),
                ],
                units: 32,
            },
        );
    }
}

/// The same for a page of the kernel's half that each ASID has for itself. The entry says something else by the time that the next ASID
/// comes, and nobody has to say so to that one.
#[test]
fn el1_returns_to_no_code_of_its_half_that_another_asid_had() {
    const AT: u64 = KERNEL + PAGE;
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(KERNEL_TABLE + 8, page(frame(8), false));
    let to = Write(KERNEL_TABLE + 8, page(frame(9), false));
    for call in [Call(PAGE), KernelBl(PAGE)] {
        for way in [&[Do::Program(B)][..], &[Do::Program(B), Run(PAGE)]] {
            let calls = [Call(AT), KernelBl(AT + 4), call, to, Dsb];
            let mut returns = vec![KernelRet(AT + 4), KernelRet(AT), Call(AT)];
            if call == Call(PAGE) {
                returns.remove(0);
            }
            hold(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [&calls[..], way, &returns].concat()),
                    (A, vec![Call(AT), Call(AT + 4), Do::Program(B), Call(AT)]),
                ],
                units: 32,
            });
        }
    }
}

/// A kernel's units go through other programs' tables on the way from one to the next, and an interrupt or another vCPU's `TLBI` stops them
/// at any of them. EL0 goes on by the short way, where the monitor has the return stack and the lookup table of the program before.
#[test]
fn el0_goes_on_as_the_program_that_a_unit_has_switched_to() {
    use Do::Switch;
    let change = [
        Write(last(0), page(frame(9), false)),
        Dsb,
        Tlbi(Drop::Asid(1), EVERYWHERE),
        Dsb,
    ];
    let begins = [Run(0), Run(PAGE), Run(0), Bl(PAGE)];
    // The same ASID with other tables is another program as well.
    const AGAIN: Program = (1, root(1));
    for (there, back) in [
        (&[Switch(C), Switch(B)][..], &[Switch(C), Switch(A)][..]),
        (&[Switch(C), Tell, Switch(A)], &[]),
        (&[Switch(C), Switch(AGAIN)], &[Switch(A)]),
        (
            &[Switch(C), Await(1), Switch(B)],
            &[Switch(C), Tell, Switch(A)],
        ),
    ] {
        let runs = [Ret(0), Run(0), Run(PAGE)];
        hold(&History {
            words: tables(&[&[Some(0)], &[Some(1)], &[None]], false),
            cpus: vec![
                (A, [&begins[..], there, &runs, back, &runs].concat()),
                (B, [&begins[..], &[Tell], &runs].concat()),
                (C, change.to_vec()),
            ],
            units: 32,
        });
    }
}

/// A page of a program is dropped with the entry it has, while a vCPU that was there runs another program. Then it gets another
/// entry, of which nobody tells: the vCPU can't have walked to the old one again.
#[test]
fn a_page_that_was_dropped_as_it_is_is_looked_up_by_who_comes_back() {
    for global in [false, GLOBAL] {
        let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], global);
        words.insert(last(1), page(frame(0), global));
        let drop = Drop::Page {
            va: PAGE,
            asid: if global { None } else { Some(2) },
            last: true,
        };
        let there = Write(last(1) + 8, page(frame(10), global));
        hold(&History {
            words,
            cpus: vec![
                (
                    B,
                    vec![Run(PAGE), Do::Program(A), Do::Program(B), Run(PAGE)],
                ),
                (C, vec![Tlbi(drop, EVERYWHERE), Dsb, there, Dsb]),
            ],
            units: 32,
        });
    }
}

/// EL1 looks for its own pages. Whoever has found them all passes no gate, and one of them comes, changes or goes meanwhile.
#[test]
fn el1_passes_no_gate_only_to_pages_that_it_has_found() {
    const ONE: u64 = KERNEL + PAGE;
    const TWO: u64 = KERNEL + 2 * PAGE;
    let to = |va: u64, n| Write(KERNEL_TABLE + va % PART / PAGE * 8, page(frame(n), GLOBAL));
    let calls = [Call(ONE), Call(TWO), Call(ONE), Call(TWO)];
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    for (va, n) in [(ONE, 8), (TWO, 9)] {
        words.insert(KERNEL_TABLE + va % PART / PAGE * 8, page(frame(n), GLOBAL));
    }
    let here = Tlbi(Drop::All, All::Here);
    let one = [to(ONE, 10), Dsb, all_at(ONE, EVERYWHERE), Dsb];
    let both = [
        to(TWO, 11),
        Dsb,
        Tlbi(Drop::All, EVERYWHERE),
        Dsb,
        to(ONE, 8),
        Dsb,
        all_at(ONE, EVERYWHERE),
        Dsb,
    ];
    for (changes, others) in [
        (&one[..], &calls[..]),
        (&both, &calls),
        (&one, &[Call(TWO), here, Dsb, Call(TWO), Call(ONE)]),
        (
            &[
                Code(frame(8)),
                Dsb,
                Tlbi(Drop::Code(frame(8)), EVERYWHERE),
                Dsb,
            ],
            &calls,
        ),
    ] {
        for first in [&[Call(TWO)][..], &calls] {
            hold_some(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [others, others].concat()),
                    (B, [first, changes, &calls].concat()),
                ],
                units: 48,
            });
            hold_some(&History {
                words: words.clone(),
                cpus: vec![
                    (A, [others, others].concat()),
                    (B, [first, changes, first].concat()),
                    (A, [&[Call(ONE)], others].concat()),
                ],
                units: 48,
            });
        }
    }
}

/// EL1 is about to find the first page of the kernel's that is one ASID's, and has walked to it by the old entry. A `TLBI` for
/// the ASID comes, which has to be for the kernel's code too from then on.
#[test]
fn the_first_page_that_is_the_kernels_and_one_asids_goes_with_a_tlbi_for_that() {
    const AT: u64 = KERNEL + PAGE;
    let mut words = tables(&[&[Some(0)], &[Some(1)], &[None]], false);
    words.insert(KERNEL_TABLE + 8, page(frame(8), false));
    let history = History {
        words,
        cpus: vec![
            (A, vec![Await(1), Start, Call(AT), Await(3), Call(AT + 4)]),
            (
                C,
                vec![
                    Tell,
                    Await(2),
                    Write(KERNEL_TABLE + 8, page(frame(9), false)),
                    Dsb,
                    Tlbi(Drop::Asid(1), EVERYWHERE),
                    Dsb,
                    Tell,
                ],
            ),
        ],
        units: 16,
    };
    hold(&history);
    // The last of these goes as far as it gets, or stops at once.
    hold_stops(&history, &[(0, 1, 60), (1, 1, 50), (0, 400, 401)], &[1, 0]);
}

/// A vCPU makes room itself, by dropping the page that called the function it is in, and returns there with no way out in between. Nobody
/// else is there, so there is one order for each number of units that it needs: of those that fit, and some more.
#[test]
fn a_return_goes_to_no_code_that_its_vcpu_made_room_out_of() {
    for (el1, fit) in [(false, 6), (true, KERNEL_UNITS as u64)] {
        let ([from, call], back) = calls(el1, 0, PAGE);
        let need = |n| {
            if el1 {
                Call(PART + n * 4)
            } else {
                Run(PART + n * 4)
            }
        };
        for needs in fit / 2..2 * fit {
            let does = [from, call].into_iter().chain((0..needs).map(need));
            let history = History {
                words: tables(&[&[Some(0), Some(1)]], false),
                cpus: vec![(A, does.chain([back, from]).collect())],
                units: 6,
            };
            try_orders(&history, 0, 8);
        }
    }
}

/// The first program has four pages, of which the second one has these at the same addresses, and the third the first two.
fn four_pages(second: &[u64]) -> BTreeMap<u64, u64> {
    let mut words = tables(&[&[Some(0)], &[Some(2)], &[Some(1)]], false);
    for &n in second {
        words.insert(last(2) + n * 8, page(frame(n), false));
    }
    for n in 0..2 {
        words.insert(last(1) + n * 8, page(frame(n), false));
    }
    words
}

/// Two of a run's four pages leave it, one after the other, as a program comes that has other ones there. In between a vCPU comes to the
/// first of them, and has the mark of the run that this is in now, but not that of the one that the second comes from: so it loses the
/// mark while it is in the page. And a `TLBI` for the page that has seen where it is waits for it all the same.
#[test]
fn who_is_in_a_page_that_another_one_follows_is_waited_for() {
    let words = four_pages(&[]);
    let third = 3 * PAGE;
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let forgets = [Tlbi(Drop::Asid(1), EVERYWHERE), Dsb];
    let change = [
        Write(last(0) + 3 * 8, page(frame(9), false)),
        Dsb,
        Tell,
        Await(5),
        Tlbi(page_of(third, Some(1), true), EVERYWHERE),
        Dsb,
        Run(third),
    ];
    let history = History {
        words,
        cpus: vec![
            (C, vec![Await(1), Start, Run(0), Run(PAGE)]),
            (
                A,
                vec![Await(2), Run(third), Tell, Await(4), Tell, Loop(third)],
            ),
            // Of those that wait for nobody but the one in the page, none has a mark of its own left.
            (A, [&all[..], &forgets, &[Tell, Await(3)], &change].concat()),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(
        &history,
        &[
            // Between the two pages, where nobody has the cache's lock.
            (0, 1, 100),
            (1, 0, 0),
            (2, 0, 0),
            (1, 0, 0),
            // It has seen where the page is.
            (2, 2, 16),
            // The mark has been taken.
            (0, 5, 35),
        ],
        &[2, 1],
    );
}

/// Two pages leave a run, one after the other. A vCPU of another program has the first of them, and another page in place of the second.
/// It comes to the first in between, and goes on to its own second one while the run's comes there, or behind that. It may have forgotten
/// what it found meanwhile, and get that back by what its table said.
#[test]
fn who_has_another_page_there_loses_the_run_that_it_comes_to() {
    let (second, third) = (2 * PAGE, 3 * PAGE);
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let goes = [Run(third), Run(second)];
    for forgets in [&[][..], &[Tlbi(Drop::Asid(2), All::Here), Dsb]] {
        let history = History {
            words: four_pages(&[3]),
            cpus: vec![
                (C, vec![Await(1), Start, Run(0), Run(PAGE)]),
                (
                    B,
                    [
                        &[Await(2), Run(third), Tell],
                        forgets,
                        &[Await(4)],
                        &goes,
                        &goes,
                    ]
                    .concat(),
                ),
                (A, [&all[..], &[Tell, Await(3), Tell], &all].concat()),
            ],
            units: 32,
        };
        hold(&history);
        hold_stops(
            &history,
            &[(0, 1, 100), (1, 0, 0), (2, 0, 0), (0, 4, 120)],
            &[1, 2, 0],
        );
    }
}

/// The second of two pages that leave a run is on the way, and is of both runs. Then its entry changes, and a `TLBI` that has seen it in the
/// first one waits for a vCPU that is in the page, and has the marks of both.
#[test]
fn who_is_in_a_page_that_is_of_two_runs_is_waited_for() {
    let second = 2 * PAGE;
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let change = [
        Write(last(0) + 2 * 8, page(frame(9), false)),
        Dsb,
        Tell,
        Await(5),
        Tlbi(page_of(second, Some(1), true), EVERYWHERE),
        Dsb,
        Run(second),
    ];
    let history = History {
        words: four_pages(&[]),
        cpus: vec![
            (C, vec![Await(2), Start, Run(0), Run(PAGE)]),
            (
                A,
                vec![Await(1), Run(second), Tell, Await(4), Tell, Loop(second)],
            ),
            (A, [&all[..], &[Tell, Await(3)], &change].concat()),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(
        &history,
        &[(0, 1, 100), (2, 0, 0), (1, 0, 0), (2, 2, 16), (0, 5, 35)],
        &[2, 1, 0],
    );
}

/// A vCPU has all that is left of a run, but not the page that has left it, as another one goes there too, and is in that. Then somebody who
/// has both links the two: it goes to its own page behind the one that it is in, and not by the link.
#[test]
fn who_is_in_a_page_as_it_leaves_goes_by_no_link_from_there() {
    let (second, third) = (2 * PAGE, 3 * PAGE);
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let history = History {
        words: four_pages(&[0, 1, 2]),
        cpus: vec![
            (C, vec![Await(1), Start, Run(0), Run(PAGE), Tell]),
            (B, vec![Await(2), Run(second), Run(third), Run(second)]),
            (
                A,
                [&all[..], &[Tell, Await(3)], &all[2..], &all[2..]].concat(),
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(
        &history,
        &[(0, 1, 100), (1, 3, 120), (0, 0, 0), (2, 0, 0)],
        &[1],
    );
}

/// Two pages leave a run together, one after the other, and the second one leads straight to a page that stays. Somebody who has found both
/// of them, but has another page in place of that one, gets the mark of the run that they come to while the second is on its way there. When
/// he comes to that, he goes on to his own page: the straight jump is gone before anything says which run the page is of now.
#[test]
fn who_comes_to_a_page_as_it_leaves_goes_by_no_link_to_the_run_that_it_was_of() {
    let all = [3 * PAGE, 2 * PAGE, 0, PAGE].map(Branch);
    for goes in [&all[..3], &all[1..3]] {
        let history = History {
            words: four_pages(&[2, 3]),
            cpus: vec![
                (C, vec![Await(1), Start, Branch(0), Branch(PAGE)]),
                (B, [&[Await(2)], goes].concat()),
                (A, [&all[..], &all, &[Branch(3 * PAGE), Tell]].concat()),
            ],
            units: 32,
        };
        hold(&history);
        let order = [(0, 1, 160), (1, 8, 88), (0, 4, 20)];
        hold_stops(&history, &order, &[1, 0, 2]);
    }
}

/// Two of a run's four pages leave it, and in between a `TLBI` names the first one. So who is in the second has the mark of the old run alone
/// as that follows. Nothing changed for it, and it stays there. A `TLBI` for this page takes the marks of the new run, and waits for it too.
#[test]
fn who_stays_in_a_page_by_the_mark_of_the_run_that_this_left_is_waited_for() {
    let (second, third) = (2 * PAGE, 3 * PAGE);
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let change = [
        Write(last(2) + 2 * 8, page(frame(9), false)),
        Dsb,
        all_at(second, EVERYWHERE),
        Dsb,
    ];
    let names_first = [Tell, Await(3), all_at(third, EVERYWHERE), Dsb, Await(4)];
    let history = History {
        words: four_pages(&[0, 1, 2, 3]),
        cpus: vec![
            (C, vec![Await(2), Start, Run(0), Tell]),
            (B, [&all[..], &[Tell, Loop(second)]].concat()),
            (A, [&all[..], &names_first, &change].concat()),
        ],
        units: 32,
    };
    let order = [(1, 0, 0), (0, 1, 250), (2, 0, 0), (1, 0, 0), (0, 0, 0)];
    hold_stops(&history, &order, &[2, 1]);
    hold_some(&history);
}

/// Two programs have a run's two pages, and each another third one. The first one's comes to the run, at any step of which the second program
/// goes there: it has the mark of the run, and loses that before the page says that it is of this run.
#[test]
fn who_has_the_mark_of_a_run_as_a_page_comes_to_it_goes_to_its_own_page() {
    let both = [Run(0), Run(PAGE), Tell];
    let history = History {
        words: four_pages(&[]),
        cpus: vec![
            (A, [&both[..], &[Await(2), Start, Run(2 * PAGE)]].concat()),
            (C, [&both[..], &[Await(3), Run(2 * PAGE), Run(0)]].concat()),
        ],
        units: 32,
    };
    hold_stops(&history, &[(0, 1, 400), (1, 0, 0)], &[0]);
    hold_some(&history);
}

/// Two of a run's four pages leave it, as a program comes that has other ones there. At any step of that another vCPU comes with this program. It
/// gets the mark of the run as soon as the page isn't one of it any more, and by then nothing that asks for this mark leads there.
#[test]
fn who_gets_the_mark_of_a_run_as_a_page_leaves_it_goes_to_its_own_page() {
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    // It has code of its own before, or it would wait for a lookup table then.
    let mut words = four_pages(&[]);
    words.insert(root(2) + 8, to(Some(3)));
    words.insert(last(3), page(frame(3 * PAGES), false));
    let comes = [0, 2, 3].map(|n| Run(n * PAGE));
    let history = History {
        words,
        cpus: vec![
            (C, vec![Await(2), Start, Run(0), Run(2 * PAGE)]),
            (C, [&[Run(PART), Tell, Await(3)], &comes[..]].concat()),
            (A, [&all[..], &[Tell]].concat()),
        ],
        units: 32,
    };
    hold_stops(&history, &[(0, 1, 250), (1, 0, 0)], &[0, 2]);
    hold_some(&history);
}

/// A `TLBI` that names a page of which one program has a global mapping goes through the runs, as every ASID's counts for that. It has
/// done with the one that the page comes to before that comes there, and gets to the other when the page has left. The one is of a lower
/// number, which a run had that has gone.
#[test]
fn a_page_that_follows_past_a_tlbi_is_found_by_that_all_the_same() {
    let second = 2 * PAGE;
    let mut words = four_pages(&[0, 1, 2, 3]);
    words.insert(root(0) + 8, to(Some(3)));
    words.insert(last(3), page(frame(3 * PAGES), false));
    for n in 2..4 {
        words.insert(last(2) + n * 8, page(frame(n), GLOBAL));
    }
    let ic = [Tlbi(Drop::Code(frame(3 * PAGES)), EVERYWHERE), Dsb];
    let all = [0, 1, 2, 3].map(|n| Run(n * PAGE));
    let change = [
        Write(last(2) + 2 * 8, page(frame(9), GLOBAL)),
        Dsb,
        Tell,
        Await(5),
        // No program has this ASID.
        Tlbi(page_of(second, Some(9), true), EVERYWHERE),
        Dsb,
        Run(second),
    ];
    let history = History {
        words,
        cpus: vec![
            (C, vec![Await(2), Start, Run(0), Run(PAGE)]),
            (
                B,
                [&[Await(1)], &all[..], &[Tell, Await(4), Tell, Loop(second)]].concat(),
            ),
            (
                A,
                [
                    &[Run(PART)],
                    &all[..],
                    &ic,
                    // The unit's memory and then the number are given back as others are placed.
                    &[Run(4), Run(8), Run(12)],
                    &[Tell, Await(3)],
                    &change,
                ]
                .concat(),
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(
        &history,
        &[
            (0, 1, 120),
            (1, 0, 0),
            (2, 0, 0),
            (1, 0, 0),
            (2, 2, 60),
            (0, 0, 0),
        ],
        &[2, 1],
    );
}

/// EL1's run has a page that is found by a block, which counts as a mapping of more than a table here, and leaves it behind another one. A
/// vCPU has found both runs in between, and then loses the old one, and has it again without the page. A `TLBI` that names a part of the
/// block without code counts for it all the same.
#[test]
fn who_has_a_page_by_a_block_is_told_for_as_long_as_that_is_in_any_run() {
    let mut words = tables(&[&[Some(0), Some(1)], &[], &[None, Some(2)]], false);
    words.insert(root(0), block(LARGE, false));
    // The other program has two of these too.
    for n in [0, 2] {
        words.insert(last(2) + n * 8, page(frame(PAGES + n), false));
    }
    let rest = [0, 2].map(|n| Tlbi(page_of(PART + n * PAGE, Some(1), true), EVERYWHERE));
    let history = History {
        words,
        cpus: vec![
            (C, vec![Await(1), Start, Call(PART), Tell]),
            (
                A,
                vec![
                    Await(2),
                    Call(PART + PAGE),
                    Call(0),
                    Await(4),
                    Call(PART),
                    Tell,
                    Await(6),
                    Call(0),
                ],
            ),
            (
                A,
                vec![
                    Call(0),
                    Call(PART),
                    Call(PART + PAGE),
                    Call(PART + 2 * PAGE),
                    // Or it would have found the block as well.
                    Do::Program(B),
                    Tell,
                    Await(3),
                    // For all that the old run has left.
                    rest[0],
                    rest[1],
                    Dsb,
                    Tell,
                    Await(5),
                    // Looks who may still have code by a block, which counts once all were quiet.
                    rest[0],
                    Dsb,
                    Write(root(0), 0),
                    Dsb,
                    Tlbi(page_of(3 * PAGE, Some(1), false), EVERYWHERE),
                    Dsb,
                    Write(root(0), to(Some(0))),
                    Dsb,
                    Tell,
                ],
            ),
        ],
        units: 32,
    };
    hold(&history);
    hold_stops(
        &history,
        &[(0, 1, 120), (1, 0, 0), (0, 0, 0), (2, 0, 0), (1, 0, 0)],
        &[2, 1],
    );
}

/// The addresses of two pages of a program and of a third, which some program has at all of them, with their frames and what changes them all:
/// who does these is every vCPU that there is, and who places regions of them is none.
struct Helped {
    words: BTreeMap<u64, u64>,
    pages: [(u64, u64); 3],
    entry: u64,
}

fn helped(is_far: bool, global: bool) -> Helped {
    let (words, second, its, entry) = two_pages(is_far, global);
    let pages = [(frame(0), 0), (its, second), (frame(2), 2 * PAGE)];
    Helped {
        words,
        pages,
        entry,
    }
}

impl Helped {
    fn runs(&self) -> [Do; 2] {
        [Run(0), Run(self.pages[1].1)]
    }

    fn region(&self) -> Do {
        Do::Region([self.pages[0], self.pages[1]])
    }

    /// The code of one of the pages changes.
    fn code(&self, page: usize) -> [Do; 4] {
        let its = self.pages[page].0;
        [Code(its), Dsb, Tlbi(Drop::Code(its), EVERYWHERE), Dsb]
    }

    /// The second page is another one, by a `TLBI` for it alone, and is there again.
    fn leaves(&self, global: bool) -> [Do; 8] {
        let (its, at) = self.pages[1];
        let tlbi = Tlbi(page_of(at, Some(1), true), EVERYWHERE);
        [
            Write(self.entry, page(frame(21), global)),
            Dsb,
            tlbi,
            Dsb,
            Write(self.entry, page(its, global)),
            Dsb,
            tlbi,
            Dsb,
        ]
    }

    /// Nobody waits for the one that helps: it may stop anywhere, for as long as all others take.
    fn hold(&self, lacks: &[Event], cpus: Vec<(Program, Vec<Do>)>, units: usize) {
        let helper = cpus.len() - 1;
        let history = History {
            words: self.words.clone(),
            cpus,
            units,
        };
        hold_without(lacks, &history);
        hold_stops(&history, &[(helper, 1, 200)], &[0, 1, 2, helper]);
        hold_stops(&history, &[(helper, 1, 200)], &[1, 2, 0, helper]);
        // The second one may need some 200 steps to where its change meets anybody.
        hold_stops(
            &history,
            &[(helper, 3, 120), (0, 7, 260)],
            &[helper, 1, 2, 0],
        );
        hold_stops(
            &history,
            &[(helper, 3, 120), (1, 7, 260)],
            &[helper, 2, 0, 1],
        );
    }
}

/// One that is no vCPU places a region again and again, while every vCPU has one of its pages change: by its code, by its entry, and as
/// others need its memory.
#[test]
fn a_region_is_placed_by_nobodys_leave_as_every_vcpu_drops_its_pages() {
    for (is_far, global) in [(false, false), (true, GLOBAL)] {
        let its = helped(is_far, global);
        let runs = its.runs();
        let does = |changes: &[Do]| [&runs[..], &[Tell, Await(4)], changes, &runs, &runs].concat();
        let others = [3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
        let region = its.region();
        its.hold(
            &[],
            vec![
                (A, does(&its.code(0))),
                (A, does(&its.leaves(global))),
                (A, does(&[&others[..], &its.code(1)].concat())),
                (HELPS, vec![Await(3), Start, region, region, region]),
            ],
            12,
        );
    }
}

/// Between the look at a page's words and the placing its frame is dropped, has other code, and is given to the same address again. So the page
/// is awake as before, with a unit where the region is to be entered.
#[test]
fn a_frame_that_was_given_out_again_since_the_look_is_in_no_region() {
    for (is_far, global) in [(false, false), (true, GLOBAL)] {
        for page in [0, 1] {
            let its = helped(is_far, global);
            let runs = its.runs();
            let is_there = [&runs[..], &[Tell, Await(4)], &runs, &runs].concat();
            its.hold(
                &[],
                vec![
                    (A, is_there.clone()),
                    (
                        A,
                        [&runs[..], &[Tell, Await(4)], &its.code(page), &runs, &runs].concat(),
                    ),
                    (A, is_there),
                    (HELPS, vec![Await(3), Start, its.region()]),
                ],
                48,
            );
        }
    }
}

/// The units that a region is to stand behind are split, stopped and dropped all at once, and vCPUs come back to the middle of them.
#[test]
fn units_are_split_and_stopped_by_nobody_as_every_vcpu_comes_back_to_them() {
    for (is_far, global) in [(false, false), (true, GLOBAL)] {
        let its = helped(is_far, global);
        let runs = its.runs();
        let back = [Run(0), Back(0), Back(its.pages[1].1), Run(0)];
        let does =
            |changes: &[Do]| [&runs[..], &[Tell, Await(4)], &back, changes, &back, &runs].concat();
        let split = its.pages.map(|(frame, at)| Split(frame, at));
        let others = [3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
        its.hold(
            &[],
            vec![
                (A, does(&its.code(0))),
                (A, does(&others)),
                (A, does(&its.leaves(global))),
                (
                    HELPS,
                    vec![
                        Await(3),
                        Start,
                        its.region(),
                        Stops,
                        split[0],
                        its.region(),
                        split[1],
                        Stops,
                    ],
                ),
            ],
            12,
        );
    }
}

/// A region of three pages and one of two take each other's place, while vCPUs are in either, and their memory is needed.
#[test]
fn regions_take_each_others_place_by_nobodys_leave_as_vcpus_are_in_them() {
    for (is_far, global) in [(false, false), (true, GLOBAL)] {
        let its = helped(is_far, global);
        let runs = [&its.runs()[..], &[Run(2 * PAGE)]].concat();
        let does = |changes: &[Do]| [&runs[..], &[Tell, Await(4)], &runs, changes, &runs].concat();
        let others = [3 * PAGE, PART + 2 * PAGE, PART + 3 * PAGE].map(Run);
        let (two, three) = (its.region(), Do::Wide(its.pages));
        its.hold(
            &[],
            vec![
                (A, does(&its.code(2))),
                (A, does(&others)),
                (A, does(&its.leaves(global))),
                (HELPS, vec![Await(3), two, Start, three, two, three]),
            ],
            14,
        );
    }
}

/// A random history, and one beside its vCPUs that places regions of what its tables lead to, splits units and stops them.
fn helped_at_random(number: u64, mut history: History) -> History {
    let random = &mut Random::new(!number >> 1);
    let leads = |va: u64| {
        let mut frames = Vec::new();
        for program in 0..3 {
            let part = history.words.get(&(root(program) + va / PART * 8));
            let table = (0..6).find(|&n| part == Some(&to(Some(n))));
            let entry = table.map(|n| last(n) + va % PART / PAGE * 8);
            let entry = entry.and_then(|at| history.words.get(&at));
            frames.extend(entry.map(|entry| entry & 0xffff_ffff_c000));
        }
        frames
    };
    let place = |random: &mut Random| {
        let va = random.below(PARTS) * PART + random.below(3) * PAGE;
        let frames = leads(va);
        let first = frames.get(random.below(3) as usize).or(frames.first());
        first.map(|&frame| (frame, va))
    };
    let mut list = Vec::new();
    for _ in 0..6 + random.below(10) {
        let (Some(one), Some(two), Some(three)) = (place(random), place(random), place(random))
        else {
            continue;
        };
        list.push(match random.below(8) {
            0..4 => Do::Region([one, two]),
            4 | 5 => Do::Wide([one, two, three]),
            6 => Split(one.0, one.1),
            _ => Stops,
        });
    }
    history.cpus.push((HELPS, list));
    history
}

#[test]
fn no_vcpu_runs_what_it_may_not_in_random_histories_with_help() {
    hold_random_ones(|number| {
        let of = [random, random_of_shapes][number as usize % 2];
        helped_at_random(number, of(number))
    });
}
