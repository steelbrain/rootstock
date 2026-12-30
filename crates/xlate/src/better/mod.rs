//! A second version of code that runs often, made at leisure: docs/interfaces.md, section 7.
//!
//! - `trace`: follows one way through the ARM code, over branches, calls and returns, and says what it does with values.
//! - `chain`: comparisons that are made on the condition of others.
//! - `quick`: an instruction that has no form of its own here, by the quick version's code.
//! - `pays`: whether the code is likely to be faster than the quick version's.
//! - `code`: gives registers of the host to these values, and writes the code with its rows.
//!
//! What it makes is a loop: the way from its head back to it, once in front of the loop so that what never changes is known in
//! it, and the ways beside it that are taken often. All others lead out, to the quick version.
//!
//! It runs on one of the monitor's stacks, which are small. So what is large is in boxes, and a function that has some of it in its frame
//! is never inlined: its caller would have that for as long as it runs.

mod chain;
mod code;
mod pays;
mod quick;
mod trace;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::Cell;

use state::Plan;
use unit::{Ctx, EntryPoint, Malformed, Unit};

use crate::asm::{self, Asm};
use code::{Code, END, Head, Side, numbers, operands};
use trace::{Do, Flags, Op, State, Sum, V, Values, Way, follow};

/// What to make a second version of.
#[derive(Clone, Copy)]
pub struct Improve<'a> {
    /// Those of all its pages, one after the other. That of `entry` is the first.
    pub words: &'a [u32],
    /// How far each page is from the first one, in bytes. It is good only where they are.
    pub pages: &'a [i64],
    /// The head of a loop.
    pub entry: u32,
    pub ctx: Ctx,
    /// The words of accesses whose address had a tag.
    pub tagged: &'a [u16],
    pub plan: &'a Plan,
    /// The words that ran one after the other, from `entry` on, some turns of the loop. The region is right whatever this says.
    pub path: &'a [u16],
    /// Whether the path goes round. If not, it is what ran each time that somebody came to `entry`, one time after the other: a function comes
    /// back to its caller at the end, and not to its first word.
    pub loops: bool,
    /// Whether to refuse a loop whose second version is not likely to be faster.
    pub must_pay: bool,
    /// Called again and again, a third of a microsecond apart mostly, and once for each quick unit that is made to compare with: whoever
    /// works here may have something else to do first. It may come back on another CPU.
    pub breathe: &'a dyn Fn(),
}

impl Improve<'_> {
    fn place(&self) -> quick::Place<'_> {
        quick::Place {
            plan: self.plan,
            ctx: self.ctx,
            pages: self.pages,
            breathe: self.breathe,
        }
    }
}

/// Some turns of a loop: the way that most of them took is the main one.
struct Turns<'a> {
    head: u32,
    all: Vec<&'a [u16]>,
    /// How many there were beside them that are too long.
    long: usize,
    /// Where an address had a tag.
    tagged: &'a [u16],
    /// They are turns: each ends at the head. Or they are ways from there to somewhere.
    loops: bool,
    /// Whether what was stored and is loaded again is taken for known also where no register has it any more.
    takes_far: bool,
    /// There was such a value.
    met_far: Cell<bool>,
}

impl<'a> Turns<'a> {
    /// ARM instructions in one at most.
    const LONGEST: usize = 1000;
    const MOST: usize = 32;

    /// The last one is not over, so it doesn't count.
    fn new(asked: &Improve<'a>, loops: bool) -> Turns<'a> {
        let mut turns = asked
            .path
            .split(|&word| u32::from(word) == asked.entry)
            .skip(1)
            .peekable();
        let (mut all, mut long) = (Vec::new(), 0);
        while let Some(turn) = turns.next()
            && (turns.peek().is_some() || !loops)
            && all.len() < Turns::MOST
        {
            if turn.len() < Turns::LONGEST || !loops {
                all.push(turn);
            } else {
                long += 1;
            }
        }
        Turns {
            head: asked.entry,
            all,
            long,
            tagged: asked.tagged,
            loops,
            takes_far: loops,
            met_far: Cell::new(false),
        }
    }

    fn count(&self) -> usize {
        self.all.len()
    }

    /// The `n`th word of one, which begins with the head. `None`: it is over.
    fn word(&self, turn: usize, n: usize) -> Option<u32> {
        let word = self.all[turn].get(n.checked_sub(1)?);
        word.copied().map(u32::from)
    }
}

/// So many of them at most.
const MANY: usize = 8;

/// A way beside the main one, and where it leaves which.
struct Beside {
    from: (usize, usize),
    /// How many of the turns take it.
    turns: usize,
    way: Box<Way>,
}

/// The values at the loop's head that differ from turn to turn.
#[derive(Default)]
struct Changing {
    /// What each is as the loop is come to first, and at the end of each way.
    all: Vec<(V, Vec<Sum>)>,
    /// What is to be added to each in front of the loop for the first sum that it was made for, which it has by itself.
    by: Vec<i64>,
}

impl Changing {
    /// The sum at the head of what is `sums` in front of the loop and at the ways' ends.
    fn sum(&mut self, values: &mut Values, sums: &[Sum]) -> Sum {
        let first = sums[0];
        // Two that are always as far from each other are one.
        let by = if first.of.is_some() { first.add } else { 0 };
        let less: Option<Vec<Sum>> = sums.iter().map(|sum| sum.plus(by.wrapping_neg())).collect();
        let (less, by) = match less {
            Some(less) if sums.iter().all(|sum| sum.of.is_some()) => (less, by),
            _ => (sums.to_vec(), 0),
        };
        let is_it = |((_, known), known_by): (&(V, Vec<Sum>), &i64)| {
            let mut both = known.iter().zip(&less);
            let apart = by.wrapping_sub(*known_by);
            i32::try_from(apart).is_ok()
                && both.all(|(known, less)| known.plus(known_by.wrapping_neg()) == Some(*less))
        };
        let index = self.all.iter().zip(&self.by).position(is_it);
        let index = index.unwrap_or_else(|| {
            self.all.push((values.new_one(false), sums.to_vec()));
            self.by.push(by);
            self.all.len() - 1
        });
        Sum {
            add: by.wrapping_sub(self.by[index]),
            ..Sum::of(self.all[index].0)
        }
    }

    /// The same with a number in place of each of these values.
    fn shape(&self, arm: &[Sum; 32], flags: Flags) -> ([Sum; 32], Flags) {
        let place = |sum: Sum| {
            let index = self.all.iter().position(|one| Some(one.0) == sum.of);
            index.map_or(sum, |index| Sum {
                of: Some(V(u32::MAX - index as u32)),
                ..sum
            })
        };
        (arm.map(place), flags.with_sums(place))
    }
}

/// Why there is no second version, and the word where that was seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum No {
    /// Code goes in single steps there.
    Context,
    /// The list of the pages has not all of them, or not the first one in front.
    Pages,
    /// The path has no whole turn.
    Turns,
    /// Here, the first way through the loop has an instruction that isn't known, or goes on elsewhere than the path.
    First(u32),
    /// The same for the way of the turns behind it.
    Turn(u32),
    /// What differs from turn to turn is never settled.
    Changing,
    /// The first instruction may leave in front of itself, and the vCPU would come back to it for ever.
    Head(u32),
    /// A value was nowhere here.
    Nowhere(u32),
    /// The quick version is likely to be as fast.
    Slower,
    /// The unit has a fault.
    Unit(Malformed),
}

/// Makes a region of a loop. It is entered at `asked.entry`, or if that is none to begin with, at one of the next words that a branch
/// has led to, where a quick unit begins too: `out` has it. If the path has no whole turn, or one that can't be followed, the region is
/// the way from `asked.entry` to where that ends, which is at the return from the function that it is in at the latest. If there is no
/// region, `out` stays empty.
///
/// # Errors
///
/// There is nothing that it knows how to make better. If the path has a loop, this says why that has none.
pub fn improve(asked: &Improve<'_>, out: &mut Unit) -> Result<(), No> {
    // It gives registers away that a wide machine needs.
    if asked.plan.wide
        || asked.ctx.has(Ctx::SINGLE_STEP)
        // Nor does it follow Intel's flags.
        || asked.ctx.has(Ctx::INTEL_FLAGS)
        || asked.entry as usize >= asked.words.len()
    {
        return Err(No::Context);
    }
    // The last page may have fewer.
    let listed = asked.pages.len() * quick::Place::WORDS as usize;
    if asked.pages.first() != Some(&0) || asked.words.len() > listed {
        return Err(No::Pages);
    }
    let no = match asked.loops.then(|| loop_of(asked)) {
        Some(Ok(unit)) => {
            *out = unit;
            return Ok(());
        }
        Some(Err(no)) => no,
        None => No::Turns,
    };
    if !matches!(no, No::Turns | No::First(_) | No::Turn(_) | No::Changing) {
        return Err(no);
    }
    let way = made_from(asked, false).map(|unit| *out = unit);
    // If only the gain is missing, there may be another way that has it.
    way.map_err(|why| match (no, why) {
        (No::Turns, _) | (_, No::Slower) => why,
        _ => no,
    })
}

fn loop_of(asked: &Improve<'_>) -> Result<Unit, No> {
    /// So many are tried.
    const HEADS: usize = 8;
    let ways = asked
        .path
        .array_windows()
        .skip_while(|way| u32::from(way[0]) != asked.entry);
    let far = ways.filter(|[from, to]| to.checked_sub(1) != Some(*from));
    // A region begins in the first of its pages.
    let heads = far
        .map(|way| u32::from(way[1]))
        .filter(|&head| head < quick::Place::WORDS);
    let mut last = No::Turns;
    for entry in core::iter::once(asked.entry).chain(heads).take(HEADS) {
        match made_from(&Improve { entry, ..*asked }, true) {
            Err(no @ No::Head(_)) => last = no,
            done => return done,
        }
    }
    Err(last)
}

fn made_from(asked: &Improve<'_>, loops: bool) -> Result<Unit, No> {
    let mut turns = Turns::new(asked, loops);
    if turns.count() == 0 {
        return Err(No::Turns);
    }
    let all = made(asked, &turns);
    if !loops || !turns.met_far.get() {
        return all.map(|made| made.0);
    }
    turns.takes_far = false;
    match (all, made(asked, &turns)) {
        (Ok((all, cost)), Ok((_, other))) if cost <= other => Ok(all),
        (_, Ok((some, _))) => Ok(some),
        (all, Err(_)) => all.map(|made| made.0),
    }
}

/// The unit, and what it costs.
fn made(asked: &Improve<'_>, turns: &Turns<'_>) -> Result<(Unit, usize), No> {
    let loops = turns.loops;
    let mut values = Values::default();
    let region = if loops {
        Region::new(asked, turns, &mut values)?
    } else {
        Region::of_way(asked, turns, &mut values)
    };
    if region.first.met.is_empty() {
        return Err(No::First(asked.entry));
    }
    // With all that fits in registers. If something had to go for another, the other way is worth a try: which is quicker says the
    // code.
    let mut others = values.clone();
    let first = region.code(asked, &mut values, true);
    let made = if loops && !matches!(first, Ok(Made { is_full: false, .. })) {
        match (first, region.code(asked, &mut others, false)) {
            (Ok(first), Ok(second)) if first.cost <= second.cost => first,
            (_, Ok(second)) => second,
            (first, Err(_)) => first?,
        }
    } else {
        first?
    };
    if asked.must_pay && !region.pays(asked, turns, &made.bytes) {
        return Err(No::Slower);
    }
    let Made {
        mut unit,
        cost,
        mut words,
        ..
    } = made;
    words.sort_unstable();
    words.dedup();
    for word in words {
        match unit.used.last_mut() {
            Some(last) if last.end == word => last.end += 1,
            _ => unit.used.push(word..word + 1),
        }
    }
    unit.entries.push(EntryPoint {
        word: asked.entry,
        host: 0,
    });
    unit.check().map_err(No::Unit)?;
    Ok((unit, cost))
}

/// What came of a region.
struct Made {
    unit: Unit,
    /// The words that it was made from, and those that ways out lead to.
    words: Vec<u32>,
    /// How many instructions of the host all the turns take together.
    cost: usize,
    /// The bytes of the main way's code, and of each beside it.
    bytes: Vec<usize>,
    /// There were too few registers.
    is_full: bool,
}

struct Region {
    /// How many turns the path has.
    turns: usize,
    /// What the registers have as the region is entered.
    start: Box<[Sum; 32]>,
    /// The first turn, in front of the loop, or the way that is all there is.
    first: Box<Way>,
    loops: bool,
    /// What they have at the loop's head.
    arm: Box<[Sum; 32]>,
    flags: Flags,
    turn: Box<Way>,
    beside: Vec<Beside>,
    changing: Changing,
}

impl Region {
    #[inline(never)]
    fn new(asked: &Improve<'_>, turns: &Turns<'_>, values: &mut Values) -> Result<Region, No> {
        let start: Box<[Sum; 32]> =
            Box::new(core::array::from_fn(|_| Sum::of(values.new_one(false))));
        let place = asked.place();
        let go =
            |values: &mut Values, from: &State| follow(asked.words, place, turns, values, from);
        let state = State::new(&start, Flags::Saved, turns);
        let first = go(values, &state);
        if !first.closes {
            return Err(No::First(first.last()));
        }
        let (mut arm, mut flags) = (Box::new(first.arm), first.flags);
        let mut before = Changing::default();
        // A register that stays in one round may change in the next, as another that it comes from does.
        for _ in 0..8 {
            let turn = go(values, &State::new(&arm, flags, turns));
            if !turn.closes {
                return Err(No::Turn(turn.last()));
            }
            let mut beside = Vec::new();
            besides(&turn, 1, true, &mut beside, &mut |from| go(values, from));
            let ends: Vec<&Way> = core::iter::once(&*turn)
                .chain(beside.iter().map(|one| &*one.way))
                .collect();
            let mut changing = Changing::default();
            let mut at_head = |values: &mut Values, was: Sum, first: Sum, last: Vec<Sum>| {
                if was == first && last.iter().all(|sum| *sum == first) {
                    return first;
                }
                let mut all = Vec::from([first]);
                all.extend(last);
                changing.sum(values, &all)
            };
            let new: Box<[Sum; 32]> = Box::new(core::array::from_fn(|register| {
                let last = ends.iter().map(|way| way.arm[register]).collect();
                at_head(values, arm[register], first.arm[register], last)
            }));
            let shape = |flags: Flags| flags.with_sums(|_| Sum::ZERO);
            let mut all = ends.iter().map(|way| way.flags).chain([flags]);
            let new_flags = if all.all(|flags| shape(flags) == shape(first.flags)) {
                let mut at = 0;
                let was: Vec<Sum> = flags.sums().collect();
                first.flags.with_sums(|sum| {
                    let last = ends.iter().filter_map(|way| way.flags.sums().nth(at));
                    let last = last.collect();
                    at += 1;
                    at_head(values, was[at - 1], sum, last)
                })
            } else {
                Flags::Saved
            };
            if changing.shape(&new, new_flags) == before.shape(&arm, flags) {
                // `turn` was made with the values of the round before, of which these are the same.
                let all = before
                    .all
                    .iter()
                    .zip(changing.all)
                    .map(|(was, now)| (was.0, now.1));
                return Ok(Region {
                    turns: turns.count(),
                    start,
                    first,
                    loops: true,
                    arm,
                    flags,
                    turn,
                    beside,
                    changing: Changing {
                        all: all.collect(),
                        by: before.by,
                    },
                });
            }
            (arm, flags, before) = (new, new_flags, changing);
        }
        Err(No::Changing)
    }

    /// Without a loop: from the head to where the path ends or can't be followed.
    #[inline(never)]
    fn of_way(asked: &Improve<'_>, turns: &Turns<'_>, values: &mut Values) -> Region {
        let start: Box<[Sum; 32]> =
            Box::new(core::array::from_fn(|_| Sum::of(values.new_one(false))));
        let place = asked.place();
        let mut go = |from: &State| follow(asked.words, place, turns, values, from);
        let first = go(&State::new(&start, Flags::Saved, turns));
        let mut beside = Vec::new();
        besides(&first, 0, false, &mut beside, &mut go);
        let turn = Way {
            arm: *start,
            flags: Flags::Saved,
            ops: Vec::new(),
            closes: false,
            end: first.end,
            met: Vec::new(),
            looked_at: Vec::new(),
        };
        Region {
            turns: turns.count(),
            arm: start.clone(),
            start,
            first,
            loops: false,
            flags: Flags::Saved,
            turn: Box::new(turn),
            beside,
            changing: Changing::default(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Way> + Clone {
        let beside = self.beside.iter().map(|one| &*one.way);
        [&*self.first, &*self.turn].into_iter().chain(beside)
    }

    /// The code. `keeps` is what [`Code::head`] says.
    #[inline(never)]
    fn code(&self, asked: &Improve<'_>, values: &mut Values, keeps: bool) -> Result<Made, No> {
        let all = self
            .all()
            .flat_map(|way| way.met.iter().chain(&way.looked_at));
        let mut words: Vec<u32> = all.copied().collect();
        let mut buffers = asm::Buffers::default();
        let asm = Asm::new(asked.plan.vector_scratch(), Vec::new(), &mut buffers);
        let mut code = Code::new(asm, asked.place(), values, &self.start);
        let uses = self.uses(asked.breathe);
        let mut ops = self.all().skip(1).flat_map(|way| &way.ops);
        if ops.any(|op| matches!(op.what, Do::FetchAdd { .. } | Do::Exchange { .. })) {
            // An atomic instruction waits until all stores in front of it are over.
            code.store_costs = 8;
        }
        let mut cost = 0;
        let mut bytes = Vec::new();
        let head = if self.loops {
            let head = self.main(asked, &mut code, &uses, keeps, &mut cost);
            bytes.push((code.asm.position() - head.start) as usize);
            Some(head)
        } else {
            let others: usize = self.beside.iter().map(|one| one.turns).sum();
            self.number(&mut code, &self.first, 0, 0);
            code.emit(&self.first.ops, 0, &mut []);
            words.push(self.first.end.0);
            code.leave(self.first.end.0, self.first.end.1);
            cost = code.count * self.turns.saturating_sub(others);
            bytes.push(code.asm.position() as usize);
            None
        };
        // Then the ways beside it, and at the end those out.
        let mut out = Vec::new();
        let mut sides: VecDeque<Side> = code.sides.drain(..).collect();
        while let Some(side) = sides.pop_front() {
            // Nor may one that the region goes on with: if it leads elsewhere again, it leaves there too, with nothing done.
            if side.from.0 == 0 && side.target == asked.place().byte(asked.entry) {
                let op = &self.first.ops[side.from.1];
                let goes = matches!(op.what, Do::If { .. } | Do::Tests { .. });
                if op.word == asked.entry && !goes {
                    return Err(No::Head(asked.entry));
                }
            }
            let Some(hot) = self.beside.iter().position(|one| one.from == side.from) else {
                out.push(side);
                continue;
            };
            let Beside { way, turns, .. } = &self.beside[hot];
            let before = code.count;
            let start = code.align();
            code.begin(&side);
            code.forget_uses();
            self.number(&mut code, way, hot + 2, 0);
            code.way = hot + 2;
            if let Some(head) = &head {
                self.at_end(&mut code, hot + 1, &uses);
                let mut ends = self.ends(hot + 1);
                code.emit(&way.ops, 0, &mut ends);
                code.back(head, &ends);
            } else {
                code.emit(&way.ops, 0, &mut []);
                words.push(way.end.0);
                code.leave(way.end.0, way.end.1);
            }
            cost += (code.count - before) * turns;
            // In the order of `beside`, whatever comes in between.
            bytes.resize(bytes.len().max(hot + 2), 0);
            bytes[hot + 1] = (code.asm.position() - start) as usize;
            sides.extend(code.sides.drain(..));
        }
        code.forget_uses();
        for side in out {
            (asked.breathe)();
            words.push(side.word);
            code.begin(&side);
            code.leave(side.word, side.target);
        }
        if let Some(word) = code.failed {
            return Err(No::Nowhere(word));
        }
        let unit = Unit {
            side: code.rows,
            maps: code.maps,
            exits: code.exits,
            relocs: code.relocs,
            code: code.asm.finish(&mut buffers),
            is_region: true,
            ..Unit::default()
        };
        Ok(Made {
            unit,
            words,
            cost,
            bytes,
            is_full: code.is_full,
        })
    }

    /// The code in front of the loop, and that of the main way.
    #[inline(never)]
    fn main(
        &self,
        asked: &Improve<'_>,
        code: &mut Code<'_>,
        uses: &[V],
        keeps: bool,
        cost: &mut usize,
    ) -> Head {
        // In front of the loop.
        let top = code.number(&self.first.ops, 0);
        self.number(code, &self.turn, 1, top);
        let changing = self.changing.all.iter();
        let new: Vec<(V, Sum, bool)> = changing
            .map(|(value, sums)| (*value, sums[0], uses.contains(value)))
            .collect();
        for (_, first, used) in &new {
            if let (Some(first), true) = (first.of, used) {
                code.used(first, top);
            }
        }
        self.at_end(code, 0, uses);
        code.emit(&self.first.ops, 0, &mut []);
        code.at = top;
        code.head(&new, &self.arm, self.flags, asked.entry, keeps);
        code.is_full = false;
        let head = Head {
            now: Box::new(code.now.clone()),
            homes: Box::new(code.homes()),
            word: asked.entry,
            start: code.align(),
        };
        let ways = 1 + self.beside.len();
        for (value, sum) in (0..ways).flat_map(|way| self.ends(way)) {
            if let (Some(new), 0, Some(host)) = (sum.of, sum.add, code.register_of(value)) {
                code.wish(new, host);
            }
        }
        code.way = 1;
        let before = code.count;
        let mut ends = self.ends(0);
        code.emit(&self.turn.ops, top, &mut ends);
        code.back(&head, &ends);
        let from_main = self.beside.iter().filter(|one| one.from.0 == 1);
        let others: usize = from_main.map(|one| one.turns).sum();
        *cost = (code.count - before) * self.turns.saturating_sub(others);
        head
    }

    /// Notes when a way's code uses values, and that where another way leaves it, all that one needs has to be there.
    fn number(&self, code: &mut Code<'_>, way: &Way, number: usize, start: u32) {
        code.number(&way.ops, start);
        for (index, one) in self.beside.iter().enumerate() {
            if one.from.0 == number {
                let at = start + 2 * (one.from.1 as u32 + 1);
                let needs = self.needs(index);
                needs.into_iter().for_each(|value| code.used(value, at));
            }
        }
    }

    /// The values that a way beside another one, and those beside it, have from in front of it.
    fn needs(&self, index: usize) -> Vec<V> {
        let one = &self.beside[index];
        let mut all: Vec<V> = one
            .way
            .ops
            .iter()
            .flat_map(|op| operands(&op.what))
            .collect();
        all.extend(self.ends(index + 1).iter().filter_map(|end| end.1.of));
        for (other, beside) in self.beside.iter().enumerate() {
            if beside.from.0 == index + 2 {
                all.extend(self.needs(other));
            }
        }
        without_results(&mut all, one.way.ops.iter());
        all
    }

    /// What the changing values become at the end of a way: 0 is the main one.
    fn ends(&self, way: usize) -> Vec<(V, Sum)> {
        let all = self.changing.all.iter();
        all.map(|(value, sums)| (*value, sums[way + 1])).collect()
    }

    /// The values that the loop's code uses and has not made.
    fn uses(&self, breathe: &dyn Fn()) -> Vec<V> {
        let ops = || {
            let ops = self.all().skip(1).flat_map(|way| &way.ops);
            ops.inspect(|_| breathe())
        };
        let code = ops().filter(|op| !matches!(op.what, Do::Set { .. }));
        let mut all: Vec<V> = code.flat_map(|op| operands(&op.what)).collect();
        all.extend(self.flags.sums().filter_map(|sum| sum.of));
        without_results(&mut all, ops());
        all.sort_unstable();
        all.dedup();
        all
    }

    /// Notes what is needed at the end of a way: what the changing values become, and what else the next turn has.
    fn at_end(&self, code: &mut Code<'_>, way: usize, uses: &[V]) {
        let changing = |value: V| self.changing.all.iter().any(|one| one.0 == value);
        let new = self.ends(way).into_iter().filter_map(|(_, sum)| sum.of);
        let told = self.arm.iter().filter_map(|sum| sum.of);
        let stay = uses
            .iter()
            .copied()
            .chain(told)
            .filter(|&value| !changing(value));
        for value in new.chain(stay) {
            code.used(value, END);
        }
        // The next turn needs these again.
        let ops = self.all().skip(1).flat_map(|way| &way.ops);
        for sum in ops.flat_map(|op| numbers(&op.what)) {
            if sum.of.is_none() {
                code.used_number(sum, END);
            }
        }
    }
}

/// Follows the ways that leave `way` often, and those that leave them, as far as they come back to the head if there are `loops`.
fn besides(
    way: &Way,
    number: usize,
    loops: bool,
    all: &mut Vec<Beside>,
    go: &mut impl FnMut(&State) -> Box<Way>,
) {
    let mut found = Vec::new();
    for (index, op) in way.ops.iter().enumerate() {
        if let Do::If { then, .. } | Do::Tests { then, .. } | Do::Is { then, .. } = &op.what
            && !then.turns.is_empty()
            && all.len() + found.len() < MANY
        {
            let way = go(then);
            if way.closes || !loops {
                found.push(Beside {
                    from: (number, index),
                    turns: then.turns.len(),
                    way,
                });
            }
        }
    }
    let first = all.len();
    let count = found.len();
    all.extend(found);
    for index in first..first + count {
        // Its own is at `index + 1` among the ways of the loop, of which the main one is the first.
        let ops = core::mem::take(&mut all[index].way.ops);
        let way = Box::new(Way {
            ops,
            met: Vec::new(),
            looked_at: Vec::new(),
            ..*all[index].way
        });
        besides(&way, index + 2, loops, all, go);
        all[index].way.ops = way.ops;
    }
}

/// Takes out what some operations make.
fn without_results<'a>(all: &mut Vec<V>, ops: impl Iterator<Item = &'a Op>) {
    let mut made: Vec<V> = ops.flat_map(|op| results(&op.what)).collect();
    made.sort_unstable();
    all.retain(|value| made.binary_search(value).is_err());
}

/// The values that an operation makes.
fn results(what: &Do) -> Vec<V> {
    match *what {
        Do::Two { out, .. }
        | Do::Low { out, .. }
        | Do::Sign { out, .. }
        | Do::Unary { out, .. }
        | Do::Load { out, .. }
        | Do::FetchAdd { out, .. }
        | Do::Exchange { out, .. }
        | Do::Select { out, .. } => Vec::from([out]),
        Do::LoadTwo { out, .. } => out.to_vec(),
        Do::Quick(ref quick) => quick.gives.iter().map(|give| give.1).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use a64_tests::sha512::{Block, Choice};
    use state::Features;
    use unit::Made;

    use super::*;

    /// The loop of the case `send` of `bare`: a function that sends two messages and counts references, called for each.
    const SENDS: [(usize, &[u32]); 9] = [
        (
            0x5,
            &[
                0x5282_0341,
                0xaa16_03e0,
                0xaa15_03e2,
                0x9400_00f8,
                0x8b00_0273,
                0x9100_a2d6,
                0xf100_06f7,
                0x54ff_ff21,
            ],
        ),
        (
            0x20,
            &[
                0xa9bd_7bfd,
                0xf900_0bf5,
                0xa902_4ff4,
                0x9100_03fd,
                0xaa02_03f3,
                0x5282_0461,
                0xd280_0002,
                0x9400_00d9,
                0xaa00_03f4,
                0x9400_00ed,
                0x5282_0101,
                0xaa13_03e2,
                0x9400_00d4,
                0xaa00_03f5,
                0xaa14_03e0,
                0x9400_00ee,
                0x8b13_02a0,
                0xa942_4ff4,
                0xf940_0bf5,
                0xa8c3_7bfd,
                0xd65f_03c0,
            ],
        ),
        (
            0x100,
            &[
                0xa9bf_7bfd,
                0x9100_03fd,
                0xf940_0008,
                0x927d_ad08,
                0x4a41_0c29,
                0x9240_0d2b,
                0xf840_8509,
                0x1400_0003,
                0x9100_056b,
                0xb400_014a,
                0x8a09_016b,
                0x8b0b_110c,
                0xf940_018a,
                0xeb0a_003f,
                0x54ff_ff41,
                0xf940_0583,
                0xb4ff_ff03,
                0xa8c1_7bfd,
                0xd61f_0060,
            ],
        ),
        (
            0x116,
            &[
                0xa9bf_7bfd,
                0x9100_03fd,
                0x9100_2008,
                0x5280_0029,
                0xf829_0108,
                0xa8c1_7bfd,
                0xd65f_03c0,
                0xa9bf_7bfd,
                0x9100_03fd,
                0x9100_2008,
                0x9280_0009,
                0xf869_0108,
                0xb500_0048,
            ],
        ),
        (0x124, &[0xa8c1_7bfd, 0xd65f_03c0]),
        (0x138, &[0xf940_1000, 0xd65f_03c0]),
        (0x13c, &[0xf940_0800, 0xd65f_03c0]),
        (0x140, &[0xa941_2408, 0xca09_0100, 0xd65f_03c0]),
        (0x144, &[0xf940_0c00, 0x8b02_0000, 0xd65f_03c0]),
    ];
    /// What every turn has before and behind the method that the second message goes to.
    const BEFORE: [(u16, u16); 13] = [
        (0x5, 4),
        (0x100, 8),
        (0x10a, 5),
        (0x108, 11),
        (0x20, 8),
        (0x100, 8),
        (0x10a, 9),
        (0x138, 2),
        (0x28, 2),
        (0x116, 7),
        (0x2a, 3),
        (0x100, 8),
        (0x10a, 9),
    ];
    const METHODS: [(u16, u16); 3] = [(0x144, 3), (0x140, 3), (0x13c, 2)];
    const BEHIND: [(u16, u16); 5] = [(0x2d, 3), (0x11d, 6), (0x124, 2), (0x30, 5), (0x9, 4)];

    #[test]
    fn a_loop_that_sends_messages_has_a_second_version() {
        let mut words = vec![0; 1024];
        for (at, some) in SENDS {
            words[at..at + some.len()].copy_from_slice(some);
        }
        let mut path = Vec::new();
        for method in [0, 1, 0, 2, 0, 1, 2, 0, 0, 1] {
            let runs = BEFORE.iter().chain([&METHODS[method]]).chain(&BEHIND);
            path.extend(runs.flat_map(|&(at, count)| at..at + count));
        }
        for plan in [
            Plan::new(Features::default()),
            Plan::for_macos(Features::default()),
        ] {
            let asked = Improve {
                words: &words,
                pages: &[0],
                entry: 5,
                ctx: Ctx(0),
                tagged: &[],
                plan: &plan,
                path: &path,
                loops: true,
                must_pay: true,
                breathe: &|| (),
            };
            let mut unit = Unit::default();
            assert_eq!(improve(&asked, &mut unit), Ok(()));
            assert!(unit.is_region);
        }
    }

    #[test]
    fn a_way_goes_through_more_frames_than_there_are_places_for() {
        /// Functions that each save registers of the caller's and call the next. The first makes values of its own.
        const FUNCTIONS: [[u32; 11]; 2] = [
            [
                0xa9be_7bfd, // stp x29, x30, [sp, #-32]!
                0xa901_4ff4, // stp x20, x19, [sp, #16]
                0x9100_03fd, // mov x29, sp
                0xaa00_03f3, // mov x19, x0
                0xd240_0014, // eor x20, x0, #1
                0x9400_0006, // bl, to behind this one
                0xca14_0000, // eor x0, x0, x20
                0x8b13_0000, // add x0, x0, x19
                0xa941_4ff4, // ldp x20, x19, [sp, #16]
                0xa8c2_7bfd, // ldp x29, x30, [sp], #32
                0xd65f_03c0, // ret
            ],
            [
                0xa9be_7bfd, // stp x29, x30, [sp, #-32]!
                0xf900_0bf3, // str x19, [sp, #16]
                0x9100_03fd, // mov x29, sp
                0xaa00_03f3, // mov x19, x0
                0x9100_0c00, // add x0, x0, #3
                0x9400_0006, // bl, to behind this one
                0x8b00_0408, // add x8, x0, x0, lsl #1
                0x8b13_0100, // add x0, x8, x19
                0xf940_0bf3, // ldr x19, [sp, #16]
                0xa8c2_7bfd, // ldp x29, x30, [sp], #32
                0xd65f_03c0, // ret
            ],
        ];
        const LEAF: [u32; 6] = [
            0xa9bf_7bfd, // stp x29, x30, [sp, #-16]!
            0x9100_03fd, // mov x29, sp
            0x5280_0068, // mov w8, #3
            0xaa00_0900, // orr x0, x8, x0, lsl #2
            0xa8c1_7bfd, // ldp x29, x30, [sp], #16
            0xd65f_03c0, // ret
        ];
        for (function, depth) in [(0, 14), (1, 14), (1, 30)] {
            let mut words = FUNCTIONS[function].repeat(depth);
            words.extend(LEAF);
            let down = (0..depth).flat_map(|at| at * 11..at * 11 + 6);
            let up = (0..depth).rev().flat_map(|at| at * 11 + 6..at * 11 + 11);
            let turn = down.chain(depth * 11..words.len()).chain(up);
            let path: Vec<u16> = turn.map(|word| word as u16).collect();
            let plan = Plan::for_macos(Features::default());
            let asked = Improve {
                words: &words,
                pages: &[0],
                entry: 0,
                ctx: Ctx(0),
                tagged: &[],
                plan: &plan,
                path: &path.repeat(4),
                loops: false,
                must_pay: true,
                breathe: &|| (),
            };
            let mut unit = Unit::default();
            let made = improve(&asked, &mut unit);
            assert_eq!(made, Ok(()), "{function} {depth}");
            // It goes back to its caller by the quick version's return, and doesn't ask whether that is its own first word.
            assert!(unit.exits.iter().all(|exit| exit.target != 0));
            let whole = depth * 11 + 6 < 200;
            assert!(
                !whole
                    || unit.used.iter().map(ExactSizeIterator::len).sum::<usize>() == words.len()
            );
        }
    }

    #[test]
    fn a_loops_pages_may_lie_anywhere() {
        const PAGE: usize = 4096;
        const FAR: usize = PAGE + 7;
        // The function's page, the second of the list: before the loop's, right behind it, and with two in between.
        for distance in [-16384, 16384, 49152i64] {
            let far = distance / 4 + 7;
            let bl = 0x9400_0000 | ((far - 1) as u32 & 0x3ff_ffff);
            let mut words = vec![0; 2 * PAGE];
            // The loop: bl, subs x2, x2, #1, b.ne to the first.
            (words[1], words[2], words[3]) = (bl, 0xf100_0442, 0x54ff_ffc1);
            // ldr x4, [x0], tbz w4, #0, to 32 KiB before, str x4, [x1], ret
            let function = [0xf940_0004, 0x3604_0004, 0xf900_0024, 0xd65f_03c0];
            words[FAR..FAR + 4].copy_from_slice(&function);
            let turn = [1, FAR, FAR + 1, FAR + 2, FAR + 3, 2, 3].map(|word| word as u16);
            let plan = Plan::new(Features::default());
            let asked = Improve {
                words: &words,
                pages: &[0, distance],
                entry: 1,
                ctx: Ctx(0),
                tagged: &[],
                plan: &plan,
                path: &turn.repeat(4),
                loops: true,
                must_pay: true,
                breathe: &|| (),
            };
            let mut unit = Unit::default();
            assert_eq!(improve(&asked, &mut unit), Ok(()), "{distance}");
            assert_eq!(unit.used, [1..5, FAR as u32..FAR as u32 + 4]);
            let mut to: Vec<i64> = unit.exits.iter().map(|exit| exit.target).collect();
            to.sort_unstable();
            to.dedup();
            // Behind the loop, and where the function goes on otherwise.
            let mut ways = [16, (far + 1) * 4 - (1 << 15)];
            ways.sort_unstable();
            assert_eq!(to, ways, "{distance}");
            // The return address is of the loop's page.
            let made = unit.maps.iter().flat_map(|map| &map.made);
            let mut returns = made.filter_map(|&(register, made)| match made {
                Made::Pc(at) if register == 30 => Some(at),
                _ => None,
            });
            assert!(returns.clone().count() > 0 && returns.all(|at| at == 8));
        }
    }

    /// Whether there is a region of a loop with a comparison, the word, and a branch back.
    fn is_known(word: u32) -> bool {
        const NOP: u32 = 0xd503_201f;
        let mut words = vec![NOP; 16];
        // cmp x3, x4; the word; cbnz x5, back
        (words[4], words[5], words[6]) = (0xeb04_007f, word, 0xb5ff_ffc5);
        let plan = Plan::for_macos(Features::SHA);
        let asked = Improve {
            words: &words,
            pages: &[0],
            entry: 4,
            ctx: Ctx(0),
            tagged: &[],
            plan: &plan,
            path: &[4, 5, 6, 4, 5, 6, 4, 5, 6, 4],
            loops: true,
            must_pay: false,
            breathe: &|| (),
        };
        made_from(&asked, true).is_ok()
    }

    #[test]
    fn a_loop_whose_rounds_the_quick_version_does_together_has_no_second_one() {
        let block = Block::new(&Choice::USUAL);
        let back = block.words.iter().position(|word| word >> 24 == 0x54);
        let back = back.unwrap() as u16;
        // From behind the four loads of the state to the branch back.
        let turn: Vec<u16> = (4..=back).collect();
        let plan = Plan::for_macos(Features::default());
        let mut asked = Improve {
            words: &block.words,
            pages: &[0],
            entry: 4,
            ctx: Ctx(0),
            tagged: &[],
            plan: &plan,
            path: &turn.repeat(4),
            loops: true,
            must_pay: false,
            breathe: &|| (),
        };
        assert!(made_from(&asked, true).is_err());
        // One word less in the row, and they are done one by one there.
        let mut words = block.words.clone();
        words[block.rounds.start as usize + 100] = 0xd503_201f;
        asked.words = &words;
        assert_eq!(made_from(&asked, true).map(drop), Ok(()));
    }

    /// The way is as long as one may be, and nobody reads the last one's flags, as the second word behind it says. A page whose word there
    /// is another one now has no use for this region. The first word behind is in the list anyway, as where the way out leads.
    #[test]
    fn a_region_is_made_from_the_words_behind_it_that_its_flags_rely_on() {
        const LONGEST: u32 = 256;
        // add x0, x0, x1
        let mut words = vec![0x8b01_0000; LONGEST as usize + 4];
        words[LONGEST as usize - 1] = 0x1e61_2000; // fcmp d0, d1
        words[LONGEST as usize + 1] = 0xeb01_001f; // cmp x0, x1
        let path: Vec<u16> = (0..words.len() as u16).collect();
        let plan = Plan::for_macos(Features::default());
        let asked = Improve {
            words: &words,
            pages: &[0],
            entry: 0,
            ctx: Ctx(0),
            tagged: &[],
            plan: &plan,
            path: &path.repeat(3),
            loops: false,
            must_pay: false,
            breathe: &|| (),
        };
        let mut unit = Unit::default();
        assert_eq!(improve(&asked, &mut unit), Ok(()));
        let to: Vec<i64> = unit.exits.iter().map(|exit| exit.target).collect();
        assert_eq!(to, [i64::from(LONGEST) * 4], "it ends behind the fcmp");
        let used: Vec<u32> = unit.used.into_iter().flatten().collect();
        assert!(used.into_iter().eq(0..LONGEST + 2), "with the cmp");
    }

    #[test]
    fn a_way_that_is_as_fast_in_the_quick_version_does_not_pay() {
        const NOP: u32 = 0xd503_201f;
        // The last one is svc, where a way ends.
        let words = [NOP, NOP, NOP, 0xd400_0001];
        let plan = Plan::for_macos(Features::default());
        let mut asked = Improve {
            words: &words,
            pages: &[0],
            entry: 0,
            ctx: Ctx(0),
            tagged: &[],
            plan: &plan,
            path: &[0, 1, 2, 3].repeat(8),
            loops: false,
            must_pay: true,
            breathe: &|| (),
        };
        let mut unit = Unit::default();
        assert_eq!(improve(&asked, &mut unit), Err(No::Slower));
        asked.must_pay = false;
        assert_eq!(improve(&asked, &mut unit), Ok(()));
    }

    #[test]
    fn what_a_region_can_have() {
        let known = [
            0x8b01_0000, // add x0, x0, x1
            0x9a01_0000, // adc x0, x0, x1
            0xba01_0000, // adcs x0, x0, x1
            0xda01_0002, // sbc x2, x0, x1
            0x9ac1_2c00, // ror x0, x0, x1
            0xdac0_0420, // rev16 x0, x1
            0x9ac1_0800, // udiv x0, x0, x1
            0x9bc1_7c00, // umulh x0, x0, x1
            0xdac1_47e0, // xpacd x0
            0xfa40_1804, // ccmp x0, #0, #4, ne
            0xd53b_d060, // mrs x0, tpidrro_el0
            0x3cc1_0400, // ldr q0, [x0], #16
            0x4e20_1c20, // and v0.16b, v1.16b, v0.16b
            0x5e01_4020, // sha256h q0, q1, v1.4s
            0x0e01_3c20, // umov w0, v1.b[0]
            0x1e61_2000, // fcmp d0, d1
            0xf860_0020, // ldaddl x0, x0, [x1]
        ];
        let not: Vec<u32> = known.into_iter().filter(|&word| !is_known(word)).collect();
        assert!(not.is_empty(), "{not:x?}");
        let unknown = [
            0xd400_0001, // svc
            0xd500_41bf, // msr spsel, #1
            0xd51b_d040, // msr tpidr_el0, x0
            0xd69f_03e0, // eret
        ];
        assert!(
            !unknown.into_iter().any(is_known),
            "it asks the host for something"
        );
    }
}
