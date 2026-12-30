//! Tasks that take turns on one thread: at each step whoever chooses says who goes on. Each has a stack of its own
//! ([`stacks`]), as the code that they run is the monitor's, which knows of no turns.
use core::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::sync::Once;
use std::vec::Vec;

mod stacks;

use stacks::{Paused, Stack};

/// More steps than any history takes, unless everyone waits for each other. The longest known takes 220,000: one looks for free memory in 4,096
/// parts of an area, three times, where the area has a dozen. It is no more than that it takes long, and with 200,000 here it was said to be a
/// stand.
const MOST: usize = 1_000_000;
/// Of so many before that it is told who waited and who went on. If one goes on in most of them, it may be a long way and no stand.
const TOLD: usize = 1000;
/// So many bytes, and so of anything else as many as no history has.
const OF_A_PAGE: usize = super::tlb::PAGE as usize;
pub(crate) const EVERYBODY_WAITS: &str = "everybody waits";

/// Some of the tasks, a bit for each. Every step of every order goes through these, and most stay with the same task.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Tasks(u8);

impl Tasks {
    const NONE: Tasks = Tasks(0);

    fn first(count: usize) -> Tasks {
        assert!(count <= 8, "{count} tasks");
        Tasks(((1_u16 << count) - 1) as u8)
    }

    fn one(task: usize) -> Tasks {
        Tasks(1 << task)
    }

    fn has(self, task: usize) -> bool {
        self.0 >> task & 1 != 0
    }

    fn with(self, others: Tasks) -> Tasks {
        Tasks(self.0 | others.0)
    }

    fn but(self, others: Tasks) -> Tasks {
        Tasks(self.0 & !others.0)
    }

    /// Those behind `me`, round and round, without itself.
    fn behind(self, me: usize) -> impl Iterator<Item = usize> {
        (me + 1..me + 8)
            .map(|n| n % 8)
            .filter(move |&n| self.has(n))
    }
}

/// Who goes on.
pub(crate) enum Choice {
    /// By random numbers: one of `one_in` steps goes to another vCPU, and one of `naps` has a vCPU stop there for as
    /// long as the others get some way. A fault that takes two or three such stops is found by that, and hardly ever by
    /// switches alone.
    Seed { state: u64, one_in: u64, naps: u64 },
    /// By number, where there is a choice; none of those from there on.
    Given(Vec<Pick>),
    /// From where one says [`start`] on: who goes on, and for how many steps, or until it waits for whatever comes. If it [waits
    /// for another one](wait_for), that has one step at a time meanwhile, and this one goes on as soon as it can.
    Plan(VecDeque<(usize, usize)>),
}

/// A choice that was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pick {
    /// The number of the step.
    pub(crate) at: usize,
    /// Who went on instead of who was running.
    pub(crate) to: usize,
}

struct State {
    now: usize,
    ready: Tasks,
    /// They have asked for others to run first: what they wait for is not there. Who is in neither is done.
    waiting: Tasks,
    choice: Choice,
    steps: usize,
    /// For each step at which others were ready, which these were: the choices not taken.
    others: Vec<(usize, u8)>,
    /// The step until which each stands still, unless nobody else can go on.
    naps: Vec<usize>,
    /// The steps of [`Choice::Plan`] count.
    started: bool,
    /// Whom the one that waits now [waits for](wait_for).
    other: Option<usize>,
    /// In a plan: this one goes on behind the next step, as it has waited for who has that.
    waited: Option<usize>,
    /// The one whose turn it is has just looked at something without a lock.
    has_looked: bool,
    few: usize,
    /// Whether that made a difference: some code asked for it.
    few_asked: bool,
    /// How often each has waited and gone on in the [last steps](TOLD).
    told: Vec<[usize; 2]>,
    /// See [`Ran::cut`].
    cut: Vec<bool>,
}

struct Turns {
    state: RefCell<State>,
    /// Where each task goes on, and behind them who has started them all.
    paused: Vec<Paused>,
    /// Why the first one failed. Then the others only end.
    failed: Cell<Option<Panic>>,
    has_failed: Cell<bool>,
}

type Panic = Box<dyn core::any::Any + Send>;

thread_local! {
    static NOW: RefCell<Option<Rc<Turns>>> = const { RefCell::new(None) };
}

/// Gives `act` the tasks that take turns now, if there are any. A task that others go on behind borrows them all the while, as each of
/// them does: only [`run`] takes them away, when all are done.
fn now<T>(act: impl FnOnce(&Turns) -> T) -> Option<T> {
    NOW.with_borrow(|turns| turns.as_deref().map(act))
}

/// The task is about to do what others may see, or to see what they did.
pub(crate) fn step() {
    ask(false);
}

/// It can't go on before another one has done something.
pub(crate) fn wait() {
    ask(true);
}

/// It can't go on before `other` has done something.
pub(crate) fn wait_for(other: usize) {
    now(|turns| turns.state.borrow_mut().other = Some(other));
    ask(true);
}

/// The task has looked at what others may change, and goes by it from here on. By random numbers it often stops right here for long: that
/// finds what it takes for granted.
pub(crate) fn looked() {
    now(|turns| turns.state.borrow_mut().has_looked = true);
}

/// How many are few, for what has another way for many: one, so that no history needs many. But in a third of the orders all are few, as
/// the other way is to be seen as well. In another third the addresses of one page are few and those of more are many, so that one
/// `TLBI` goes this way and the next one that.
pub(crate) fn few() -> usize {
    let few = now(|turns| {
        let state = &mut *turns.state.borrow_mut();
        state.few_asked = true;
        state.few
    });
    few.unwrap_or(1)
}

/// The plan begins.
pub(crate) fn start() {
    now(|turns| turns.state.borrow_mut().started = true);
}

fn ask(waits: bool) {
    // None of its own steps while a history has failed: its locks open as it unwinds.
    if std::thread::panicking() {
        return;
    }
    now(|turns| turns.step(waits));
}

/// Those that panic here do so again where they were started, and it is said there.
fn say_nothing_of_these() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            if NOW.with_borrow(Option::is_none) {
                hook(panic);
            }
        }));
    });
}

/// What [`run`] tells of a history that went through.
pub(crate) struct Ran {
    pub(crate) others: Vec<(usize, u8)>,
    /// Whether it asked for how many are [`few`].
    pub(crate) few_asked: bool,
    /// Of each part of a plan that is over, whether it was so by its number: then more steps are another order.
    pub(crate) cut: Vec<bool>,
}

/// Runs the tasks in the order that `choice` says, or panics as the first one that did. By random numbers all are [`few`] or not,
/// whatever `all_are_few` says.
pub(crate) fn run(choice: Choice, all_are_few: bool, tasks: Vec<Box<dyn FnOnce() + '_>>) -> Ran {
    say_nothing_of_these();
    let count = tasks.len();
    // No low bit, which says something of the other two as well.
    let few = match choice {
        Choice::Seed { state, .. } => [1, OF_A_PAGE, usize::MAX][(state >> 40 & 0xff) as usize % 3],
        Choice::Given(_) | Choice::Plan(_) if all_are_few => usize::MAX,
        Choice::Given(_) | Choice::Plan(_) => 1,
    };
    let turns = Rc::new(Turns {
        state: RefCell::new(State {
            now: 0,
            ready: Tasks::first(count),
            waiting: Tasks::NONE,
            choice,
            steps: 0,
            others: Vec::new(),
            naps: vec![0; count],
            started: false,
            other: None,
            waited: None,
            has_looked: false,
            few,
            few_asked: false,
            told: vec![[0; 2]; count],
            cut: Vec::new(),
        }),
        paused: (0..=count).map(|_| Paused::default()).collect(),
        failed: Cell::new(None),
        has_failed: Cell::new(false),
    });
    let mut bodies: Vec<_> = (0..)
        .zip(tasks)
        .map(|(me, task)| {
            let turns = &turns;
            // Returns who goes on when this one is done.
            move || {
                if !turns.has_failed.get()
                    && let Err(panic) = catch_unwind(AssertUnwindSafe(task))
                    && !turns.has_failed.replace(true)
                {
                    turns.failed.set(Some(panic));
                }
                &turns.paused[turns.done(me)]
            }
        })
        .collect();
    let before = NOW.replace(Some(Rc::clone(&turns)));
    assert!(before.is_none(), "one history at a time");
    let mut stacks: Vec<_> = bodies.iter().map(|_| Stack::take()).collect();
    for ((stack, body), paused) in stacks.iter_mut().zip(bodies.drain(..)).zip(&turns.paused) {
        stack.begin(body, paused);
    }
    // SAFETY: each one's stack stays until `count`, this one here, goes on, which is when all are done.
    unsafe { stacks::switch(&turns.paused[count], &turns.paused[0]) };
    NOW.set(None);
    stacks.into_iter().for_each(Stack::give_back);
    if let Some(why) = turns.failed.take() {
        resume_unwind(why);
    }
    let state = &mut *turns.state.borrow_mut();
    Ran {
        others: core::mem::take(&mut state.others),
        few_asked: state.few_asked,
        cut: core::mem::take(&mut state.cut),
    }
}

/// Another task has failed.
struct Stopped;

impl Turns {
    fn step(&self, waits: bool) {
        let (me, to) = {
            let state = &mut *self.state.borrow_mut();
            let me = state.now;
            state.steps += 1;
            if state.steps + TOLD >= MOST {
                state.told[me][usize::from(!waits)] += 1;
                assert!(
                    state.steps < MOST,
                    "{EVERYBODY_WAITS}, or one goes a long way: in the last {TOLD} steps each has waited and gone on {:?} times",
                    state.told
                );
            }
            let at = state.steps;
            if waits {
                state.ready = state.ready.but(Tasks::one(me));
                state.waiting = state.waiting.with(Tasks::one(me));
            } else {
                state.nobody_waits();
            }
            state.now = state.next(at, me, waits);
            (me, state.now)
        };
        if to != me {
            // SAFETY: `to` is not done, so it has a stack where it waits for its turn, or for its first one.
            unsafe { stacks::switch(&self.paused[me], &self.paused[to]) };
            if self.has_failed.get() {
                resume_unwind(Box::new(Stopped));
            }
        }
    }

    /// Who goes on behind a task that is done, by its place in [`Turns::paused`].
    fn done(&self, me: usize) -> usize {
        let state = &mut *self.state.borrow_mut();
        state.nobody_waits();
        state.ready = state.ready.but(Tasks::one(me));
        state.steps += 1;
        let to = if self.has_failed.get() {
            // The others end one after the other.
            (0..8).find(|&n| state.ready.has(n))
        } else {
            let to = state.next(state.steps, me, true);
            (to != me).then_some(to)
        };
        state.now = to.unwrap_or(me);
        to.unwrap_or(state.naps.len())
    }
}

impl State {
    /// Whatever the others wait for may be there now.
    fn nobody_waits(&mut self) {
        self.ready = self.ready.with(self.waiting);
        self.waiting = Tasks::NONE;
    }

    /// Who goes on at the step `at`, where `me` can or `must` not.
    fn next(&mut self, at: usize, me: usize, must: bool) -> usize {
        let other = self.other.take();
        let has_looked = core::mem::take(&mut self.has_looked);
        let not_done = self.ready.with(self.waiting);
        if self.started
            && let Choice::Plan(plan) = &mut self.choice
            && let Some(first) = plan.front_mut()
        {
            // If who is waited for waits as well, the plan goes on without the first one.
            let waited = self.waited.take();
            if let Some(waited) = waited.filter(|_| !must || !not_done.has(me)) {
                return waited;
            }
            if let Some(other) = other
                && waited.is_none()
                && not_done.has(other)
            {
                self.waited = Some(me);
                return other;
            }
            first.1 = first.1.saturating_sub(1);
            if first.1 != 0 && !must {
                return me;
            }
            self.cut.push(!must);
            plan.pop_front();
            while let Some(&(to, _)) = plan.front() {
                if not_done.has(to) {
                    return to;
                }
                self.cut.push(false);
                plan.pop_front();
            }
        }
        let others = self.ready.but(Tasks::one(me));
        if must {
            // Round and round, or else with those that wait, as one of them has to find what it waits for.
            let awake = others.behind(me).find(|&n| self.naps[n] <= at);
            let first = awake.or_else(|| others.behind(me).next());
            let to = first.or_else(|| self.waiting.behind(me).next());
            let to = to.unwrap_or(me);
            self.naps[to] = 0;
            return to;
        }
        if others == Tasks::NONE {
            return me;
        }
        match &mut self.choice {
            Choice::Seed {
                state,
                one_in,
                naps,
            } => {
                *state ^= *state << 13;
                *state ^= *state >> 7;
                *state ^= *state << 17;
                let random = *state >> 11;
                // Each time where naps are the most frequent, and long enough there for all that another one does.
                let (naps, long) = if has_looked {
                    (naps.div_ceil(16), [30, 100, 300, 1000])
                } else {
                    (*naps, [10, 30, 100, 1000])
                };
                let napping = naps != 0 && (random >> 20).is_multiple_of(naps);
                if !random.is_multiple_of(*one_in) && !napping {
                    return me;
                }
                let until = &self.naps;
                let awake = || others.behind(me).filter(|&n| until[n] <= at);
                let count = awake().count();
                if count == 0 {
                    return me;
                }
                let to = awake().nth((random / *one_in) as usize % count);
                if napping {
                    self.naps[me] = at + long[(random >> 40) as usize % 4];
                }
                to.unwrap_or(me)
            }
            Choice::Given(picks) => {
                self.others.push((at, others.0));
                let pick = picks.iter().find(|pick| pick.at == at);
                pick.map_or(me, |pick| pick.to)
            }
            Choice::Plan(_) => me,
        }
    }
}

/// Runs a history in every order that has at most `most` switches which nobody had to make. Says how many orders
/// these were.
pub(crate) fn every(most: usize, run: impl Fn(Vec<Pick>) -> Ran) -> usize {
    let mut open = vec![Vec::new()];
    let mut orders = 0;
    while let Some(picks) = open.pop() {
        let ran = run(picks.clone());
        orders += 1;
        if picks.len() == most {
            continue;
        }
        let last = picks.last().map_or(0, |pick: &Pick| pick.at);
        for (at, others) in ran.others.into_iter().filter(|&(at, _)| at > last) {
            for to in (0..8).filter(|to| others >> to & 1 != 0) {
                let mut picks = picks.clone();
                picks.push(Pick { at, to });
                open.push(picks);
            }
        }
    }
    orders
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two tasks add 1 each, by a load and a store with a step between them.
    fn adds(choice: Choice) -> (Ran, u32) {
        let sum = Cell::new(0);
        let add = || {
            step();
            let before = sum.get();
            step();
            sum.set(before + 1);
        };
        let ran = run(choice, false, vec![Box::new(add), Box::new(add)]);
        (ran, sum.get())
    }

    #[test]
    fn every_order_is_tried_and_a_fault_of_order_found() {
        let lost = Cell::new(0);
        for (most, expected) in [(0, false), (1, true)] {
            every(most, |picks| {
                let (ran, sum) = adds(Choice::Given(picks));
                lost.set(lost.get() + u32::from(sum == 1));
                ran
            });
            assert_eq!(lost.get() != 0, expected, "{most} switches");
        }
        let seeds = 1..200;
        let by_seed = |state| {
            adds(Choice::Seed {
                state,
                one_in: 2,
                naps: 0,
            })
            .1
        };
        assert!(seeds.map(by_seed).any(|sum| sum == 1));
    }

    /// The second one has two steps of its own to do before the first one can go on, and does no more.
    #[test]
    fn a_plan_goes_on_where_one_has_waited_for_another() {
        let (steps, seen) = (Cell::new(0), Cell::new(0));
        let waits = || {
            start();
            step();
            while steps.get() < 2 {
                wait_for(1);
            }
            seen.set(steps.get());
        };
        let goes = || {
            for _ in 0..10 {
                step();
                steps.set(steps.get() + 1);
            }
        };
        let plan = [(0, usize::MAX), (1, usize::MAX)];
        let tasks: Vec<Box<dyn FnOnce()>> = vec![Box::new(waits), Box::new(goes)];
        run(Choice::Plan(plan.into()), false, tasks);
        assert_eq!((seen.get(), steps.get()), (2, 10));
    }

    /// The others unwind, so that what they hold is dropped, and one that has not begun doesn't.
    #[test]
    fn who_panics_ends_all_and_is_heard() {
        struct Held<'a>(&'a Cell<u32>);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let (dropped, begun) = (Cell::new(0), Cell::new(0));
        let waits = || {
            let _held = Held(&dropped);
            begun.set(begun.get() + 1);
            loop {
                wait();
            }
        };
        let fails = || {
            step();
            panic!("this one");
        };
        // The first gives its turn to the second, and that has the last one never begin.
        let tasks: Vec<Box<dyn FnOnce()>> = vec![Box::new(waits), Box::new(fails), Box::new(waits)];
        let went = catch_unwind(AssertUnwindSafe(|| {
            run(Choice::Given(Vec::new()), false, tasks);
        }));
        let why = went.expect_err("one has failed");
        assert_eq!(why.downcast_ref(), Some(&"this one"));
        assert_eq!((begun.get(), dropped.get()), (1, 1));
        assert_eq!(
            adds(Choice::Given(Vec::new())).1,
            2,
            "and the next history runs"
        );
    }
}
