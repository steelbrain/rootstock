//! Which ARM instructions a unit is made of, and which of the flags each one's successors read.

#[cfg(feature = "better")]
mod some;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::hint::select_unpredictable;
use core::mem::take;

use a64::{ExcOp, Flow, HintOp, Inst, Mask, Order, Reg, Size, Wb, decode};
use unit::{Ctx, Peek, Words};

use crate::emptied;
use crate::maps::members;
use crate::switch::{pointer, targets};
use crate::system::{DC_ZVA, IC_IVAU, cleans_address, cleans_set};
use crate::vector::rounds::{self, Rounds};

/// The largest table of a branch in the unit, in entries of 4 bytes: one for each word from its first
/// target to its last.
pub(crate) const MOST_PLACES: u32 = 1024;

/// Some words of a page. Most units have them in one or two of its 64 pieces, and nothing looks at the others.
#[derive(Clone, Debug)]
struct Few {
    all: Words,
    /// A bit for each number of `all` that has any.
    pieces: u64,
}

impl Default for Few {
    fn default() -> Few {
        Few {
            all: Words::NONE,
            pieces: 0,
        }
    }
}

impl Few {
    fn clear(&mut self) {
        for piece in members(take(&mut self.pieces)) {
            self.all.0[piece] = 0;
        }
    }

    fn has(&self, word: u32) -> bool {
        self.all.has(word)
    }

    /// Adds a word, which the page has.
    fn add(&mut self, word: u32) {
        self.all.add(word);
        self.pieces |= 1 << (word / 64);
    }

    /// In their order.
    fn iter(&self) -> impl Iterator<Item = u32> {
        members(self.pieces).flat_map(|piece| {
            let words = members(self.all.0[piece]);
            words.map(move |at| (piece * 64 + at) as u32)
        })
    }
}

/// The places of a region's words among its steps, by the count of those before each: no search.
#[derive(Clone, Debug)]
struct Places {
    words: Few,
    /// How many of them are before each 64, where there are any.
    before: [u16; Words::MOST / 64],
    count: u16,
}

impl Default for Places {
    fn default() -> Places {
        Places {
            words: Few::default(),
            before: [0; Words::MOST / 64],
            count: 0,
        }
    }
}

impl Places {
    /// The words are all there.
    fn number(&mut self) {
        self.count = 0;
        for piece in members(self.words.pieces) {
            self.before[piece] = self.count;
            self.count += self.words.all.0[piece].count_ones() as u16;
        }
    }

    fn of(&self, word: i64) -> Option<usize> {
        let word = usize::try_from(word).ok()?;
        let all = self.words.all.0.get(word / 64)?;
        let own = 1 << (word % 64);
        let below = (all & (own - 1)).count_ones() as usize;
        (all & own != 0).then(|| usize::from(self.before[word / 64]) + below)
    }
}

/// One instruction of the region.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Step {
    /// Counted from the request's first.
    pub(crate) word: u32,
    pub(crate) inst: Inst,
    /// Something but the instruction before it leads here, so it has an entry: registers in the plan,
    /// flags saved.
    pub(crate) leader: bool,
    /// The flags that are read before they are written, once this instruction is done. One bit each, as
    /// in [`a64::Mask::nzcv`].
    pub(crate) live: u8,
    /// Those that are read before they are written from here on, this instruction included.
    pub(crate) needs: u8,
    pub(crate) uses: Mask,
    pub(crate) defs: Mask,
    /// Control goes on to the next instruction.
    pub(crate) next: bool,
    pub(crate) kind: Kind,
    pub(crate) jump: Jump,
    /// For a branch through a register whose targets are known, their number in [`Region::switches`], if that is one of the first 256.
    pub(crate) switch: Option<u8>,
    /// The pages of programs are open to EL1 as it starts: [`Region::open_for_users`].
    pub(crate) open: bool,
    /// Its code is not on the way of those that have run: [`Region::put_aside`].
    pub(crate) aside: bool,
    /// Of a conditional branch that was seen: 1 if it went on to the next step, and 2 if to its target.
    pub(crate) went: u8,
    /// It is a [leader](Step::leader) only as it stands aside: whoever comes from elsewhere may have other registers there than
    /// the step before it leaves, and some of what is emitted counts on those.
    pub(crate) follows: bool,
    /// How many instructions the loop has that begins here, if they are at most [`SHORT`], and else 0.
    pub(crate) turns: u8,
    pub(crate) pair: Pair,
}

/// A loop of so many instructions may be one whose code is to lie in one cache line.
const SHORT: usize = 6;

// Many of them are written and read for each unit, and a larger one is copied by a call.
const _: () = assert!(size_of::<Step>() == 64);

impl Step {
    /// Whether what it does, or where it goes, comes between a load-exclusive and its store.
    pub(crate) fn comes_between(&self) -> bool {
        self.pair == Pair::ComesBetween
    }

    /// Whether it may jump somewhere, which the region need not have.
    pub(crate) fn jumps(&self) -> bool {
        self.jump != Jump::NEVER
    }

    /// The place in the region of what it jumps to, if that is one of the region's.
    pub(crate) fn to(&self) -> Option<usize> {
        (self.jump.0 < Jump::OUT.0).then_some(self.jump.0 as usize)
    }

    /// The same, or else `other`: without a branch, which the CPU would often guess wrong.
    pub(crate) fn jump_or(&self, other: usize) -> usize {
        select_unpredictable(self.jump.0 < Jump::OUT.0, self.jump.0 as usize, other)
    }
}

/// A pointer at a place that the code itself names, which one instruction loads and the next one goes to: with ADRP, how a
/// library calls another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pointer {
    /// The word of the load.
    pub(crate) load: u32,
    /// Where the pointer led when it was peeked at: bytes from the first word. `None`: it couldn't be read.
    pub(crate) target: Option<i64>,
}

/// What an instruction does to the flow of control: [`Flow`] without where to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Next,
    Jump,
    Cond,
    Call,
    JumpReg,
    Ret,
    Exception,
}

impl Kind {
    fn of(inst: &Inst, flow: Flow, ctx: Ctx) -> Kind {
        match flow {
            Flow::Next => Kind::Next,
            Flow::Jump(_) => Kind::Jump,
            Flow::Cond(_) => Kind::Cond,
            Flow::Call(_) | Flow::CallReg => Kind::Call,
            Flow::JumpReg => Kind::JumpReg,
            Flow::Ret => Kind::Ret,
            Flow::Exception if is_call(inst, ctx) => Kind::Next,
            Flow::Exception => Kind::Exception,
        }
    }
}

/// What an instruction has to do with a load-exclusive before it whose store-exclusive has not come yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Pair {
    /// Behind it there is none, on no way to here, or it is known that something came between.
    #[default]
    No,
    /// There may be one, and nothing has come between with which the store can't do without the [strict way](pairs).
    Open,
    /// There may be one, and from here on its store is not to go by the value alone: something else comes between, or the way out of the
    /// region, or this is the store and something is left of what was loaded by way of the value. Behind it that is known.
    ComesBetween,
}

/// Where a branch goes whose target is known: to the step at this place in the region, or one of the two below. It is one number, so
/// that asking for the place takes no branch: every third step has another answer than the one before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Jump(u32);

impl Jump {
    /// It is no such branch.
    pub(crate) const NEVER: Jump = Jump(u32::MAX);
    /// Out of the region.
    pub(crate) const OUT: Jump = Jump(u32::MAX - 1);
}

/// Everything reached from an entry.
#[derive(Debug)]
pub(crate) struct Region {
    /// In the order of their addresses.
    pub(crate) steps: Vec<Step>,
    /// The places of the steps that a branch through a register may go to, sorted. No step has the
    /// number of an empty one.
    pub(crate) switches: Vec<Vec<u32>>,
    /// Sorted by their loads.
    pub(crate) pointers: Vec<Pointer>,
    /// The place of the step it is entered at.
    pub(crate) entry: usize,
    /// One of its branches leads back to a step before it, or to itself.
    pub(crate) goes_back: bool,
    /// A branch to there leaves the unit.
    leaves: bool,
    /// Rounds of SHA-512 that are to be done together. Nothing leads into their middle.
    pub(crate) rounds: Option<Box<Rounds>>,
    places: Box<Places>,
    pub(crate) stretches: Stretches,
}

impl Region {
    /// Whether the rounds that are to be done together are all there, one after the other.
    fn has_whole_rounds(&self) -> bool {
        self.rounds.as_ref().is_none_or(|all| {
            let first = self.places.of(all.first.into());
            let is_next = |word: u32| {
                let step = self.places.of(word.into()).map(|at| &self.steps[at]);
                step.is_some_and(|step| !step.leader)
            };
            first.is_some() && all.behind_first().all(is_next)
        })
    }

    /// The registers of rounds that are to be done together have no part in the choice of the unit's own places: it is for the
    /// instructions one by one.
    fn leave_out_rounds(&mut self) {
        let Some(all) = &self.rounds else { return };
        let words = all.first..all.behind_first().end;
        for step in &mut self.steps {
            if words.contains(&step.word) {
                (step.uses, step.defs) = Default::default();
            }
        }
    }

    /// The pointer that the instruction at `word` loads and the next one goes to.
    pub(crate) fn pointer(&self, word: u32) -> Option<Pointer> {
        let at = self
            .pointers
            .binary_search_by_key(&word, |pointer| pointer.load);
        at.ok().map(|at| self.pointers[at])
    }

    /// The place of `word` among the steps, for a branch to it.
    pub(crate) fn find(&self, word: i64) -> Option<usize> {
        let place = self.places.of(word);
        place.filter(|&place| !(self.leaves && place == self.entry))
    }

    /// Finds the steps that nothing leads to by the ways that conditional branches were seen to take, on to the next step and to
    /// their targets. A branch that was never seen, or both ways, may go either way.
    pub(crate) fn put_aside(&mut self, [on, to]: [&Words; 2], buffers: &mut Buffers) {
        let Region {
            steps, switches, ..
        } = self;
        for step in steps.iter_mut().filter(|step| step.kind == Kind::Cond) {
            step.went = u8::from(on.has(step.word)) | u8::from(to.has(step.word)) << 1;
        }
        let one = |step: &Step| matches!(step.went, 1 | 2);
        if !steps.iter().any(one) {
            return;
        }
        steps.iter_mut().for_each(|step| step.aside = true);
        let open = &mut buffers.open;
        open.clear();
        open.push(self.entry as u32);
        while let Some(at) = open.pop() {
            let mut at = at as usize;
            while let Some(step) = steps.get_mut(at).filter(|step| step.aside) {
                step.aside = false;
                let (one, word) = (one(step), step.word);
                if !one || to.has(word) {
                    open.extend(step.to().map(|to| to as u32));
                }
                if let Some(switch) = step.switch {
                    open.extend(&switches[usize::from(switch)]);
                }
                if !step.next || one && !on.has(word) {
                    break;
                }
                at += 1;
                if steps.get(at).is_none_or(|next| next.word != word + 1) {
                    break;
                }
            }
        }
        // Whoever goes there comes by a jump, so it begins as every place that jumps lead to.
        for at in 1..steps.len() {
            let [before, step] = [&steps[at - 1], &steps[at]];
            if step.aside && !before.aside && before.next && before.word + 1 == step.word {
                steps[at].follows = !step.leader;
                steps[at].leader = true;
            }
        }
        self.stretches.find(&self.steps);
    }

    /// For EL1: decides where the pages of programs stay open from one LDTR or STTR to the next, as opening
    /// and closing them takes longer than several accesses. They do as long as nothing comes in between that
    /// can't have them open. In a loop that copies, that is from before its first round to after its last.
    pub(crate) fn open_for_users(&mut self) {
        let steps = &mut self.steps;
        if !steps.iter().any(|step| is_users(&step.inst)) {
            return;
        }
        let next = |steps: &[Step], at: usize| {
            let step = &steps[at];
            let follows = |next: &&Step| step.next && next.word == step.word + 1;
            steps.get(at + 1).filter(follows).map(|_| at + 1)
        };
        // Those from which one is reached.
        let mut before = alloc::vec![false; steps.len()];
        loop {
            let mut changed = false;
            for at in (0..steps.len()).rev() {
                let ways = [next(steps, at), steps[at].to()];
                let reached = is_users(&steps[at].inst)
                    || stays_open(&steps[at].inst)
                        && ways.into_iter().flatten().any(|to| before[to]);
                changed |= reached != before[at];
                before[at] = reached;
            }
            if !changed {
                break;
            }
        }
        loop {
            let mut changed = false;
            for at in 0..steps.len() {
                if steps[at].open || is_users(&steps[at].inst) {
                    let ways = [next(steps, at), steps[at].to()];
                    for to in ways.into_iter().flatten().filter(|&to| before[to]) {
                        changed |= !steps[to].open;
                        steps[to].open = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
}

/// An access of EL1 with EL0's rights.
pub(crate) fn is_users(inst: &Inst) -> bool {
    match *inst {
        Inst::Load { user, size, .. } | Inst::Store { user, size, .. } => user && size != Size::Q,
        _ => false,
    }
}

/// Whether an instruction of EL1 may run while the pages of programs are open: it leaves the unit in no way
/// that does not close them, and if it accesses memory, its code sees to it that PAN holds.
fn stays_open(inst: &Inst) -> bool {
    match *inst {
        Inst::Load { size, order, .. } | Inst::Store { size, order, .. } => {
            size != Size::Q && order == Order::No
        }
        Inst::LoadPair { .. }
        | Inst::StorePair { .. }
        | Inst::Prefetch { .. }
        | Inst::Adr { .. }
        | Inst::Adrp { .. }
        | Inst::AddSubImm { .. }
        | Inst::AddSubReg { .. }
        | Inst::AddSubExt { .. }
        | Inst::AddSubCarry { .. }
        | Inst::LogicImm { .. }
        | Inst::LogicReg { .. }
        | Inst::MovWide { .. }
        | Inst::Bitfield { .. }
        | Inst::Extr { .. }
        | Inst::ShiftReg { .. }
        | Inst::Unary { .. }
        | Inst::CondSel { .. }
        | Inst::CondCmpReg { .. }
        | Inst::CondCmpImm { .. }
        | Inst::B { .. }
        | Inst::BCond { .. }
        | Inst::Cbz { .. }
        | Inst::Tbz { .. } => true,
        Inst::Hint { op, .. } => !waits(op),
        _ => false,
    }
}

/// Where control goes after an instruction, as far as the region is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct After {
    /// To the next instruction.
    pub(crate) next: bool,
    /// To this word, which may be outside the request.
    pub(crate) jump: Option<i64>,
}

/// All flags.
pub(crate) const ALL: u8 = 15;

/// What happens after `inst`, at `word`, with this flow. An instruction whose stub never comes back has no
/// successor: the vCPU goes on through a lookup.
pub(crate) fn after(word: u32, inst: &Inst, flow: Flow, ctx: Ctx) -> After {
    let to = |offset: i64| Some(i64::from(word) + offset / 4);
    let (next, jump) = match flow {
        Flow::Next => (comes_back(inst, ctx), None),
        Flow::Jump(offset) => (false, to(offset)),
        Flow::Cond(offset) => (true, to(offset)),
        // The function called is another unit's. It comes back to the next instruction.
        Flow::Call(_) | Flow::CallReg => (true, None),
        Flow::Exception => (is_call(inst, ctx), None),
        Flow::JumpReg | Flow::Ret => (false, None),
    };
    After { next, jump }
}

/// Whether this is a call of EL1 to the machine's firmware. Units answer some of them, and most come back.
pub(crate) fn is_call(inst: &Inst, ctx: Ctx) -> bool {
    let is_hvc = matches!(
        inst,
        Inst::Exc {
            op: ExcOp::Hvc,
            imm: 0
        }
    );
    is_hvc && ctx.has(Ctx::EL1)
}

/// Whether an instruction that branches nowhere is one the runtime goes on after by itself.
fn comes_back(inst: &Inst, ctx: Ctx) -> bool {
    use a64::BarrierOp::{Clrex, Dmb, Dsb, DsbNxs, Isb, Sb};
    match inst {
        Inst::Sys { op, .. } => {
            *op == DC_ZVA
                || ctx.has(Ctx::EL1) && (cleans_address(*op) || cleans_set(*op) || *op == IC_IVAU)
        }
        Inst::Sve(_) | Inst::Sme(_) | Inst::Amx(_) | Inst::WaitUntil { .. } => false,
        Inst::Barrier { op, .. } => match op {
            Dmb | Clrex | Isb | Sb => true,
            Dsb | DsbNxs => ctx.has(Ctx::EL1),
        },
        Inst::Hint { op, .. } => !waits(*op),
        _ => true,
    }
}

/// The hints that aren't taken for nothing.
pub(crate) fn waits(op: HintOp) -> bool {
    matches!(
        op,
        HintOp::Yield | HintOp::Wfe | HintOp::Wfi | HintOp::Sev | HintOp::Sevl
    )
}

/// Whether a unit that has the instruction `word` goes on with the next one, and only code that looks for it there
/// would begin at that.
#[must_use]
pub fn goes_on(word: u32, ctx: Ctx) -> bool {
    let inst = decode(word);
    let flow = inst.flow();
    after(0, &inst, flow, ctx).next && Kind::of(&inst, flow, ctx) != Kind::Call
}

/// Whether functions begin like this. Behind a call, it means that the call does not come back, and what
/// follows it is another function. Where it does come back, the unit is left there.
fn begins_function(inst: &Inst) -> bool {
    matches!(
        *inst,
        Inst::Pac {
            auth: false,
            rd: Reg(30),
            ..
        } | Inst::AddSubImm {
            sf: true,
            sub: true,
            s: false,
            rd: Reg::SP,
            rn: Reg::SP,
            ..
        } | Inst::StorePair {
            rn: Reg::SP,
            wb: Wb::Pre,
            ..
        }
    )
}

/// Whether a word is in one of the groups of arithmetic, accesses and vectors: all of those that are an
/// instruction at all go on with the next word.
const fn is_plain(raw: u32) -> bool {
    let group = raw >> 25 & 15;
    group >= 4 && group & 0b1110 != 0b1010
}

/// [`after`] and [`Kind`] of the word `raw`, at `word`. Most words say it in a few of their bits, and these are all
/// that the way through a region needs. `sure`: a word that [`is_plain`] may be no instruction.
fn ways(raw: u32, word: u32, ctx: Ctx, sure: bool) -> (After, Kind) {
    let to = |words: i32| Some(i64::from(word) + i64::from(words));
    let (next, jump, kind) = if is_plain(raw) && !sure {
        (true, None, Kind::Next)
    } else if raw >> 26 == 0b00_0101 {
        (false, to((raw << 6) as i32 >> 6), Kind::Jump)
    } else if raw >> 26 & 0b01_1111 == 0b01101 {
        // TBZ and TBNZ have fewer bits for it than CBZ and CBNZ.
        let words = if raw >> 25 & 1 != 0 {
            (raw << 13) as i32 >> 18
        } else {
            (raw << 8) as i32 >> 13
        };
        (true, to(words), Kind::Cond)
    } else if raw >> 24 == 0x54 && raw & 0x10 == 0 && raw & 14 != 14 {
        (true, to((raw << 8) as i32 >> 13), Kind::Cond)
    } else {
        let inst = decode(raw);
        let flow = inst.flow();
        return (after(word, &inst, flow, ctx), Kind::of(&inst, flow, ctx));
    };
    (After { next, jump }, kind)
}

/// The words that a region is made of, and what the way through them found.
struct Reached {
    seen: Box<Places>,
    leaders: Box<Few>,
    /// Where the branches through a register with known targets are, and those.
    switches: Vec<(u32, Vec<u32>)>,
    /// The pointers that other such branches go to, and the word that each one's place is computed from.
    pointers: Vec<(u32, Pointer)>,
    rounds: Option<Box<Rounds>>,
}

/// What [`region_from`] works with, kept from one unit to the next so that it takes no memory for each.
#[derive(Clone, Debug, Default)]
pub(crate) struct Buffers {
    steps: Vec<Step>,
    /// Words to go on from.
    open: Vec<u32>,
    stretches: Stretches,
    /// Two sets without a word: to clear one of all pages' words takes longer than most units' way through them.
    places: Option<Box<Places>>,
    leaders: Option<Box<Few>>,
}

impl Buffers {
    /// The region is done with.
    pub(crate) fn take_back(&mut self, region: Region) {
        self.steps = emptied(region.steps);
        self.stretches.all = emptied(region.stretches.all);
        self.stretches.number = emptied(region.stretches.number);
        self.take_back_places(region.places);
    }

    fn take_back_places(&mut self, mut places: Box<Places>) {
        places.words.clear();
        self.places = Some(places);
    }

    fn take_back_leaders(&mut self, mut leaders: Box<Few>) {
        leaders.clear();
        self.leaders = Some(leaders);
    }
}

/// Where a region begins, and what says what its words are.
#[derive(Clone, Copy)]
pub(crate) struct Start<'a> {
    words: &'a [u32],
    entry: u32,
    ctx: Ctx,
    /// See [`ways`].
    sure: bool,
    /// Whether these rounds of SHA-512 are to be done together.
    together: &'a dyn Fn(&Rounds) -> bool,
}

impl<'a> Start<'a> {
    pub(crate) fn new(
        words: &'a [u32],
        entry: u32,
        ctx: Ctx,
        together: &'a dyn Fn(&Rounds) -> bool,
    ) -> Start<'a> {
        Start {
            words,
            entry,
            ctx,
            sure: false,
            together,
        }
    }
}

/// Few pairs of a load-exclusive and its store have more words between them.
const PAIR: u32 = 16;

/// Whether a word is a load-exclusive, which has bit 22, or a store-exclusive.
const fn is_exclusive(raw: u32) -> bool {
    raw >> 24 & 0x3f == 0b00_1000 && raw >> 23 & 1 == 0 && (raw >> 21 & 1 == 0 || raw >> 31 != 0)
}

/// Whether a word reached straight on from `start` is in front of where the store-exclusive of the last load-exclusive may be.
/// It looks back, as few units come to where another begins, and all of them go through their words.
#[cold]
fn is_in_pair(words: &[u32], start: u32, word: u32) -> bool {
    let from = start.max(word.saturating_sub(PAIR - 1));
    let before = &words[from as usize..word as usize];
    let last = before.iter().rev().find(|&&raw| is_exclusive(raw));
    last.is_some_and(|raw| raw >> 22 & 1 != 0)
}

/// All that is reached from the entry, `limit` words at most, without going through a word of `ends`: another unit begins
/// there. Loops that go around the entry end at it if the second set has it.
fn reached(
    from: Start<'_>,
    limit: u32,
    ends: [&Words; 2],
    peek: &mut dyn Peek,
    buffers: &mut Buffers,
) -> Reached {
    let Start {
        words,
        entry,
        ctx,
        sure,
        ..
    } = from;
    let mut places = buffers.places.take().unwrap_or_default();
    let mut leaders = buffers.leaders.take().unwrap_or_default();
    let seen = &mut places.words;
    let open = &mut buffers.open;
    let inside = |word: i64| {
        u32::try_from(word)
            .ok()
            .filter(|&w| (w as usize) < words.len())
    };
    leaders.add(entry);
    let mut switches = Vec::new();
    let mut pointers = Vec::new();
    open.clear();
    open.push(entry);
    let [ends, splits] = ends;
    // What is in front of an entry that is left when somebody comes back to it would go on into it.
    let is_left = splits.has(entry);
    // Where the unit ends inside a pair of exclusives, others may do anything there, and what is to be right then takes long.
    let is_end = |word: u32, start: u32| {
        word != entry
            && (ends.has(word) && !is_in_pair(words, start, word)
                || splits.has(word)
                || is_left && word < entry)
    };
    let mut count = 0;
    // The first rounds of SHA-512, if they are to be done together: they count as one instruction.
    let mut together: Option<Box<Rounds>> = None;
    let mut may_have = true;
    while let Some(start) = open.pop() {
        let mut word = start;
        while let Some(&raw) = words.get(word as usize)
            && !seen.has(word)
            && !is_end(word, start)
            && count < limit
        {
            seen.add(word);
            if may_have && rounds::is_sha512h(raw) {
                may_have = false;
                let found = rounds::rounds(words, start, word);
                together = found.filter(from.together).map(Box::new);
            }
            count += 1;
            if let Some(all) = &together
                && all.behind_first().contains(&word)
            {
                count -= 1;
            }
            let (after, kind) = ways(raw, word, ctx, sure);
            if kind == Kind::JumpReg {
                let targets = targets(words, word, peek);
                if targets.is_empty() {
                    pointers.extend(pointer(words, start, word, peek));
                } else {
                    targets.iter().for_each(|&to| leaders.add(to));
                    open.extend(&targets);
                    switches.push((word, targets));
                }
            }
            if let Some(target) = after.jump.and_then(inside) {
                leaders.add(target);
                open.push(target);
            }
            if !after.next {
                break;
            }
            word += 1;
            if kind == Kind::Call
                && let Some(&next) = words.get(word as usize)
            {
                if begins_function(&decode(next)) {
                    break;
                }
                leaders.add(word);
            }
        }
    }
    places.number();
    Reached {
        seen: places,
        leaders,
        switches,
        pointers,
        rounds: together,
    }
}

/// Everything reached from `entry` without leaving `words`, up to `limit` instructions, but for the words in `ends`
/// and what is reached from those alone.
#[cfg(test)]
pub(crate) fn region(
    words: &[u32],
    entry: u32,
    limit: u32,
    ctx: Ctx,
    ends: [&Words; 2],
    peek: &mut dyn Peek,
    buffers: &mut Buffers,
) -> Region {
    let from = Start::new(words, entry, ctx, &|_| false);
    region_from(from, limit, ends, peek, buffers)
}

/// The same, with rounds of SHA-512 done together where [`Start::together`] says so.
pub(crate) fn region_from(
    mut from: Start<'_>,
    limit: u32,
    ends: [&Words; 2],
    peek: &mut dyn Peek,
    buffers: &mut Buffers,
) -> Region {
    loop {
        let reached = reached(from, limit, ends, peek, buffers);
        let leaves = ends[1].has(from.entry);
        let Some(mut region) = steps(from, reached, leaves, buffers) else {
            from.sure = true;
            continue;
        };
        if region.has_whole_rounds() {
            region.leave_out_rounds();
            return region;
        }
        // Something leads into their middle, or ends the unit there.
        from.together = &|_| false;
        buffers.take_back(region);
    }
}

/// The region of these words, which a branch to the entry leaves if `leaves`. `None`: one of them is no instruction, which was not known on
/// the way through it.
fn steps(from: Start<'_>, reached: Reached, leaves: bool, buffers: &mut Buffers) -> Option<Region> {
    let Start {
        words,
        entry,
        ctx,
        sure,
        ..
    } = from;
    let Reached {
        seen: places,
        leaders,
        switches: mut branches,
        pointers,
        rounds,
    } = reached;
    for (_, targets) in &mut branches {
        // Some may have been too many for the limit.
        targets.retain(|&to| places.of(to.into()).is_some() && !(leaves && to == entry));
        // They are sorted. A branch over more than that goes by a lookup, and so is no switch to anyone: what
        // comes before it has to leave the registers where a lookup's target has them.
        if let [first, .., last] = targets[..]
            && last - first >= MOST_PLACES
        {
            targets.clear();
        }
    }
    // The base is what it is said to be only on the way straight on from ADRP.
    let straight = |&(from, pointer): &(u32, Pointer)| {
        let is_on_the_way = |word: u32| places.of(word.into()).is_some() && !leaders.has(word);
        (from + 1..=pointer.load + 1)
            .all(is_on_the_way)
            .then_some(pointer)
    };
    let mut pointers: Vec<Pointer> = pointers.iter().filter_map(straight).collect();
    pointers.sort_unstable_by_key(|pointer| pointer.load);
    let mut steps = take(&mut buffers.steps);
    steps.clear();
    steps.reserve(places.count.into());
    let mut goes_back = false;
    let mut is_sure = true;
    let mut has_pairs = false;
    for word in places.words.iter() {
        let raw = words[word as usize];
        let inst = decode(raw);
        let is_none = matches!(inst, Inst::Undefined(_));
        has_pairs |= begins_pair(&inst);
        // A call has its function's number in X0, and its answer.
        let mut own = Mask::default();
        let (after, kind) = if is_plain(raw) && !is_none {
            let next = After {
                next: true,
                jump: None,
            };
            (next, Kind::Next)
        } else if is_plain(raw) && !sure {
            is_sure = false;
            break;
        } else {
            own.x = is_call(&inst, ctx).into();
            let flow = inst.flow();
            (after(word, &inst, flow, ctx), Kind::of(&inst, flow, ctx))
        };
        let switch = if kind == Kind::JumpReg {
            let own = branches.iter().position(|&(at, _)| at == word);
            own.filter(|&at| !branches[at].1.is_empty())
                .and_then(|at| u8::try_from(at).ok())
        } else {
            None
        };
        steps.push(Step {
            word,
            inst,
            leader: leaders.has(word),
            live: ALL,
            needs: 0,
            uses: inst.uses() | own,
            defs: inst.defs() | own,
            next: after.next,
            kind,
            jump: match after.jump {
                Some(to) if leaves && to == i64::from(entry) => Jump::OUT,
                Some(to) => places.of(to).map_or(Jump::OUT, |place| Jump(place as u32)),
                None => Jump::NEVER,
            },
            switch,
            open: false,
            aside: false,
            went: 0,
            follows: false,
            turns: 0,
            pair: Pair::No,
        });
        let at = steps.len() - 1;
        let to = steps[at].jump.0 as usize;
        if to <= at {
            goes_back = true;
            if at - to < SHORT {
                steps[to].turns = (at - to) as u8 + 1;
            }
        }
    }
    buffers.take_back_leaders(leaders);
    if !is_sure {
        buffers.steps = steps;
        buffers.take_back_places(places);
        return None;
    }
    let mut stretches = take(&mut buffers.stretches);
    stretches.find(&steps);
    flags(&mut steps, goes_back, &mut stretches);
    let place = |to: u32| places.of(to.into()).unwrap_or_default() as u32;
    let switches = branches.into_iter().map(|(_, mut targets)| {
        targets.iter_mut().for_each(|to| *to = place(*to));
        targets
    });
    let switches: Vec<Vec<u32>> = switches.collect();
    if has_pairs {
        pairs(&mut steps);
    }
    Some(Region {
        steps,
        switches,
        pointers,
        entry: places.of(entry.into()).unwrap_or_default(),
        goes_back,
        leaves,
        rounds,
        places,
        stretches,
    })
}

/// Whether an instruction is a load-exclusive.
pub(crate) fn begins_pair(inst: &Inst) -> bool {
    matches!(inst, Inst::LoadEx { .. } | Inst::LoadExPair { .. })
}

/// Whether it is a store-exclusive.
fn stores_pair(inst: &Inst) -> bool {
    matches!(inst, Inst::StoreEx { .. } | Inst::StoreExPair { .. })
}

/// Whether it is what ends one's hold: the store, or CLREX.
fn ends_pair(inst: &Inst) -> bool {
    let clears = matches!(
        inst,
        Inst::Barrier {
            op: a64::BarrierOp::Clrex,
            ..
        }
    );
    clears || stores_pair(inst)
}

/// What is known of the registers and flags between a load-exclusive and its store.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Held {
    /// What hangs on the value that the load-exclusive has read.
    old: Mask,
    /// What hangs on something that was loaded by an address that hangs on that value.
    by_it: Mask,
    /// Something of `old` was stored, and may be loaded again.
    is_stored: bool,
}

impl Held {
    fn with(self, other: Held) -> Held {
        Held {
            old: self.old | other.old,
            by_it: self.by_it | other.by_it,
            is_stored: self.is_stored | other.is_stored,
        }
    }

    /// Nothing of these registers and flags is left.
    fn without(self, gone: Mask) -> Held {
        let left = |mask: Mask| Mask {
            x: mask.x & !gone.x,
            v: mask.v & !gone.v,
            nzcv: mask.nzcv & !gone.nzcv,
        };
        Held {
            old: left(self.old),
            by_it: left(self.by_it),
            ..self
        }
    }
}

/// Fills in [`Step::pair`].
///
/// A store-exclusive goes by the value alone, and so may succeed though others have written there and put the old value back. Then what
/// was loaded by way of that value can be out of date: whoever takes the first node off a list loads that node's `next`, and whoever takes a
/// number out of a ring loads it from the place that the value names. So it goes the strict way if anything of such a load is left as it
/// stores: if a register or a flag hangs on one, whether anybody reads it or not, or if there was a branch on one from which both ways lead to a store.
///
/// All other pairs go by the value. One that loads by an address which has nothing to do with the value, or stores in between, does what
/// compilers make of a loop of a load and a compare-and-exchange for a CPU without LSE. The same source is built with a compare-and-exchange for all
/// others, and is right there, where only the value is looked at. So is a load by way of the value which has only decided whether to go on to the store
/// at all, and is forgotten: an object's count goes up unless a flag of its class says no.
///
/// All else that comes between is strict, and so is what can't be followed here.
fn pairs(steps: &mut [Step]) {
    // For each step that a load-exclusive's hold may reach.
    let mut before: Vec<Option<Held>> = alloc::vec![None; steps.len()];
    loop {
        let mut changed = false;
        for at in 0..steps.len() {
            let step = &steps[at];
            let after = if begins_pair(&step.inst) {
                Some(Held {
                    old: step.defs,
                    ..Held::default()
                })
            } else {
                before[at].and_then(|held| behind(steps, at, held))
            };
            let pair = match (after, before[at]) {
                (Some(_), _) => Pair::Open,
                (None, Some(held))
                    if !ends_pair(&step.inst)
                        || stores_pair(&step.inst) && held.by_it != Mask::default() =>
                {
                    Pair::ComesBetween
                }
                (None, _) => Pair::No,
            };
            let ways = [straight_on(steps, at), step.to()];
            steps[at].pair = pair;
            let Some(held) = after else {
                continue;
            };
            for to in ways.into_iter().flatten() {
                let all = before[to].map_or(held, |known| known.with(held));
                changed |= before[to] != Some(all);
                before[to] = Some(all);
            }
        }
        if !changed {
            return;
        }
    }
}

/// What is known behind the step at `at` if this is `held` before it, or `None` if the hold ends there or its store has to go the strict way.
fn behind(steps: &[Step], at: usize, held: Held) -> Option<Held> {
    let step = &steps[at];
    if ends_pair(&step.inst) {
        return None;
    }
    let is_empty = held.by_it == Mask::default();
    let by_it = meet(step.uses, held.by_it);
    let by_old = meet(step.uses, held.old);
    let goes_on = match step.kind {
        Kind::Next => step.next,
        Kind::Jump => step.to().is_some(),
        Kind::Cond => {
            let leads = |to: Option<usize>| to.is_some_and(|to| leads_to_store(steps, to));
            !(by_it && leads(straight_on(steps, at)) && leads(step.to()))
        }
        Kind::Call | Kind::JumpReg | Kind::Ret | Kind::Exception => false,
    };
    let (loads, stores) = match step.inst.access() {
        None => (false, false),
        // An atomic does both, and one without bytes is for tags or a cache.
        Some(access) if access.user || access.load == access.store || access.bytes == 0 => {
            return None;
        }
        Some(access) => (access.load, access.store),
    };
    // What these read and write is not all in a mask.
    let is_unknown = match step.inst {
        Inst::Undefined(_) | Inst::Sve(_) | Inst::Sme(_) | Inst::Amx(_) => true,
        Inst::Sys { .. } | Inst::Load64 { .. } | Inst::TagBulk { .. } => loads || stores,
        // And what a register of the system has from the value is not followed.
        Inst::Msr { .. }
        | Inst::MsrImm { .. }
        | Inst::Mrs { .. }
        | Inst::Sysl { .. }
        | Inst::Exc { .. } => !is_empty || by_old,
        // It may set a flag of FPSR.
        _ => by_it && (step.uses.v | step.defs.v) != 0,
    };
    if !goes_on || is_unknown || stores && by_it {
        return None;
    }
    let mut after = held.without(step.defs);
    if by_it || loads && by_old {
        after.by_it = after.by_it | step.defs;
    } else if by_old || loads && held.is_stored || is_flags(&step.inst) {
        after.old = after.old | step.defs;
    }
    after.is_stored |= stores && by_old;
    Some(after)
}

/// Whether it reads what may be the flags, as another register.
fn is_flags(inst: &Inst) -> bool {
    use a64::SysReg;
    let of_thread = [SysReg::TPIDR_EL0, SysReg::TPIDRRO_EL0, SysReg::TPIDR_EL1];
    matches!(inst, Inst::Mrs { reg, .. } if !of_thread.contains(reg))
}

fn meet(a: Mask, b: Mask) -> bool {
    a.x & b.x != 0 || a.v & b.v != 0 || a.nzcv & b.nzcv != 0
}

/// The step that comes next if this one doesn't jump, if the region has it.
fn straight_on(steps: &[Step], at: usize) -> Option<usize> {
    let on = steps.get(at + 1)?;
    (steps[at].next && on.word == steps[at].word + 1).then_some(at + 1)
}

/// Whether some way from this step comes to a store-exclusive before another load-exclusive or a CLREX.
fn leads_to_store(steps: &[Step], from: usize) -> bool {
    let mut seen = alloc::vec![false; steps.len()];
    let mut left = Vec::from([from]);
    while let Some(at) = left.pop() {
        let step = &steps[at];
        if core::mem::replace(&mut seen[at], true) || begins_pair(&step.inst) {
            continue;
        }
        if stores_pair(&step.inst) {
            return true;
        }
        if ends_pair(&step.inst) {
            continue;
        }
        left.extend(straight_on(steps, at));
        left.extend(step.to());
    }
    false
}

/// Steps that control goes through from the first to the last, and what they do with the flags.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stretch {
    /// The place of the last.
    pub(crate) last: u32,
    /// The stretch that a branch at the end leads to, or any if none does.
    to: u16,
    /// Those that are read in it before they are written, and those that aren't written.
    uses: u8,
    keeps: u8,
    /// Those that are read behind it for all that is known, whatever is in the region.
    always: u8,
    /// All, if control goes on to the next stretch, and if a branch leads to `to`.
    next: u8,
    jumps: u8,
    /// Those that are read before they are written from its first step on.
    needs: u8,
}

/// All of a region's, by their places. A leader begins one, and what leads elsewhere ends one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stretches {
    pub(crate) all: Vec<Stretch>,
    /// The number of each step's, and behind them that of one that isn't there.
    pub(crate) number: Vec<u16>,
}

/// Every bit or none. Flags that are chosen by it are chosen without a branch: where control goes the CPU would guess wrong at the end of
/// nearly every stretch.
const fn all_if(is: bool) -> u8 {
    u8::MAX * is as u8
}

impl Stretches {
    pub(crate) fn find(&mut self, steps: &[Step]) {
        let Stretches { all, number } = self;
        all.clear();
        all.resize(steps.len(), Stretch::default());
        number.clear();
        // How many there are so far, and the word that would go on with the last, or one that no step has.
        let (mut count, mut goes_on) = (0, u32::MAX);
        let (mut uses, mut keeps) = (0, u8::MAX);
        number.extend(steps.iter().enumerate().map(|(at, step)| {
            let begins = step.leader | (step.word != goes_on);
            let is_open = step.next & !step.jumps();
            goes_on = select_unpredictable(is_open, step.word + 1, u32::MAX);
            (uses, keeps) = (uses & all_if(!begins), keeps | all_if(begins));
            uses |= step.uses.nzcv & keeps;
            keeps &= !step.defs.nzcv;
            count += usize::from(begins);
            let its = &mut all[count - 1];
            // The next step of the same one writes them again.
            (its.last, its.uses, its.keeps) = (at as u32, uses, keeps);
            count as u16 - 1
        }));
        all.truncate(count);
        number.push(count as u16);
    }
}

/// Fills in [`Step::live`] and [`Step::needs`]. Whoever comes after the region may read every flag.
fn flags(steps: &mut [Step], goes_back: bool, stretches: &mut Stretches) {
    let Stretches { all, number } = stretches;
    for stretch in &mut *all {
        let at = stretch.last as usize;
        let step = &steps[at];
        let next = steps.get(at + 1).map_or(u32::MAX, |next| next.word);
        // What a called function does with them is not known, nor what comes behind a step that goes nowhere. What comes behind a call is a
        // leader.
        let is_known = step.kind != Kind::Call && next == step.word + 1;
        let is_read =
            (step.next & !is_known) | (!step.next & !step.jumps()) | (step.jump == Jump::OUT);
        stretch.always = ALL & all_if(is_read);
        stretch.next = all_if(step.next);
        stretch.jumps = all_if(step.jump.0 < Jump::OUT.0);
        stretch.to = number[step.jump_or(at)];
    }
    // The end of a loop comes before its start, so again until nothing changes.
    let mut changes = true;
    while changes {
        changes = false;
        let mut behind = ALL;
        for at in (0..all.len()).rev() {
            let its = all[at];
            behind = its.uses | its.keeps & its.live(behind, all);
            changes |= goes_back & (behind != its.needs);
            all[at].needs = behind;
        }
    }
    let (mut behind, mut end) = (ALL, steps.len());
    for (number, its) in all.iter().enumerate().rev() {
        let start = number
            .checked_sub(1)
            .map_or(0, |before| all[before].last as usize + 1);
        let mut live = its.live(behind, all);
        for step in steps[start..end].iter_mut().rev() {
            step.live = live;
            live = step.uses.nzcv | live & !step.defs.nzcv;
            step.needs = live;
        }
        (behind, end) = (live, start);
    }
}

impl Stretch {
    /// The flags that are read behind it before they are written, if `behind` are those that the next one needs.
    fn live(&self, behind: u8, all: &[Stretch]) -> u8 {
        self.always | self.next & behind | self.jumps & all[usize::from(self.to)].needs
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use unit::NoPeek;

    use super::*;

    fn reach(words: &[u32], entry: u32, limit: u32) -> Vec<Step> {
        reach_in(words, entry, limit, Ctx::EL1)
    }

    fn reach_in(words: &[u32], entry: u32, limit: u32, ctx: Ctx) -> Vec<Step> {
        region(
            words,
            entry,
            limit,
            ctx,
            [&Words::NONE; 2],
            &mut NoPeek,
            &mut Buffers::default(),
        )
        .steps
    }

    const RET: u32 = 0xd65f_03c0;
    const NOP: u32 = 0xd503_201f;
    /// `cmp x0, x1`
    const CMP: u32 = 0xeb01_001f;
    /// `b.eq`, `b` and `bl` by so many words.
    const fn b_eq(words: i32) -> u32 {
        0x5400_0000 | (words as u32 & 0x7_ffff) << 5
    }
    const fn b(words: i32) -> u32 {
        0x1400_0000 | words as u32 & 0x03ff_ffff
    }
    const fn bl(words: i32) -> u32 {
        0x9400_0000 | words as u32 & 0x03ff_ffff
    }

    #[test]
    fn words_by_pieces_are_the_same_words() {
        const MOST: u32 = Words::MOST as u32;
        let (mut few, mut all) = (Few::default(), Words::NONE);
        let mut at = 7;
        for step in 0..500 {
            at = (at * 1103 + 12345) % MOST;
            few.add(at);
            all.add(at);
            let is_there = |piece: usize| few.pieces >> piece & 1 != 0;
            assert_eq!(few.all, all, "step {step}");
            assert!((0..64).all(|piece| is_there(piece) == (all.0[piece] != 0)));
        }
        let its = |of: &dyn Fn(u32) -> bool| (0..MOST).filter(|&word| of(word)).collect::<Vec<_>>();
        assert_eq!(few.iter().collect::<Vec<_>>(), its(&|word| all.has(word)));
        let mut places = Places {
            words: few,
            ..Places::default()
        };
        places.number();
        for (place, word) in (0..).zip(its(&|word| all.has(word))) {
            assert_eq!(places.of(word.into()), Some(place));
        }
        places.words.clear();
        assert_eq!(places.words.all, Words::NONE);
    }

    #[test]
    fn a_word_says_where_it_leads_as_its_instruction_does() {
        let told = |raw: u32| {
            let inst = decode(raw);
            let flow = inst.flow();
            (
                after(100, &inst, flow, Ctx::EL1),
                Kind::of(&inst, flow, Ctx::EL1),
            )
        };
        let mut raw = 1u32;
        for at in 0..4_000_000u32 {
            raw = raw.wrapping_mul(0x9e37_79b1).wrapping_add(0x7f4a_7c15);
            // Half of them in the group of branches and what is left of the system's.
            let raw = if at % 2 == 0 {
                raw
            } else {
                raw & 0xe3ff_ffff | 0x1400_0000
            };
            assert_eq!(ways(raw, 100, Ctx::EL1, true), told(raw), "{raw:#010x}");
            if !matches!(decode(raw), Inst::Undefined(_)) {
                assert_eq!(ways(raw, 100, Ctx::EL1, false), told(raw), "{raw:#010x}");
            }
        }
    }

    #[test]
    fn nothing_comes_after_a_word_that_is_no_instruction() {
        // `add w0, w1, w2, lsl #32`, which looks like one.
        let code = [NOP, 0x0b02_8020, NOP, RET];
        let steps = reach(&code, 0, 100);
        assert_eq!(words(&steps), [0, 1]);
    }

    fn words(steps: &[Step]) -> Vec<u32> {
        steps.iter().map(|step| step.word).collect()
    }
    fn leaders(steps: &[Step]) -> Vec<u32> {
        let leaders = steps.iter().filter(|step| step.leader);
        leaders.map(|step| step.word).collect()
    }

    #[test]
    fn a_region_is_what_the_entry_reaches_without_calls() {
        //            0    1        2    3        4    5    6
        let code = [RET, b_eq(3), NOP, bl(-3), RET, NOP, RET];
        let steps = reach(&code, 1, 100);
        assert_eq!(words(&steps), [1, 2, 3, 4]);
        assert_eq!(leaders(&steps), [1, 4]);
        let steps = reach(&code, 5, 100);
        assert_eq!(words(&steps), [5, 6]);
    }

    #[test]
    fn a_region_goes_on_behind_a_call_of_the_kernels_to_the_firmware() {
        const HVC: u32 = 0xd400_0002;
        const HVC_1: u32 = 0xd400_0022;
        const SMC: u32 = 0xd400_0003;
        for (word, ctx, all) in [
            (HVC, Ctx::EL1, true),
            (HVC, Ctx(0), false),
            (HVC_1, Ctx::EL1, false),
            (SMC, Ctx::EL1, false),
        ] {
            let code = [word, NOP, RET];
            let region = region(
                &code,
                0,
                100,
                ctx,
                [&Words::NONE; 2],
                &mut NoPeek,
                &mut Buffers::default(),
            );
            let expected: &[u32] = if all { &[0, 1, 2] } else { &[0] };
            assert_eq!(words(&region.steps), expected, "{word:#x} {ctx:?}");
            assert_eq!(goes_on(word, ctx), all);
        }
    }

    #[test]
    fn a_region_ends_where_it_is_told_to() {
        //          0    1        2    3      4    5
        let code = [NOP, b_eq(3), NOP, b(-2), NOP, RET];
        let mut ends = Words::NONE;
        let mut reach = |entry, end| {
            ends.add(end);
            let region = region(
                &code,
                entry,
                100,
                Ctx::EL1,
                [&ends, &Words::NONE],
                &mut NoPeek,
                &mut Buffers::default(),
            );
            let jumps = region.steps.iter().map(|step| step.jump);
            (words(&region.steps), jumps.collect::<Vec<_>>())
        };
        let (never, out) = (Jump::NEVER, Jump::OUT);
        // Its first word is there, whoever else begins at it.
        let all = vec![never, Jump(4), never, Jump(1), never, never];
        assert_eq!(reach(0, 0), (vec![0, 1, 2, 3, 4, 5], all));
        assert_eq!(
            reach(0, 4),
            (vec![0, 1, 2, 3], vec![never, out, never, Jump(1)])
        );
        assert_eq!(reach(2, 1), (vec![2, 3], vec![never, out]));
    }

    #[test]
    fn a_loop_ends_where_another_unit_begins() {
        //          0    1    2    3         4
        let code = [NOP, CMP, NOP, b_eq(-2), RET];
        let some = |ends: &[u32]| {
            let mut words = Words::NONE;
            ends.iter().for_each(|&end| words.add(end));
            words
        };
        let of = |entry, ends: &[u32], splits: &[u32]| {
            let steps = region(
                &code,
                entry,
                100,
                Ctx::EL1,
                [&some(ends), &some(splits)],
                &mut NoPeek,
                &mut Buffers::default(),
            )
            .steps;
            let words: Vec<u32> = steps.iter().map(|step| step.word).collect();
            let out = steps.iter().filter(|step| step.jump == Jump::OUT).count();
            (words, leaders(&steps), out)
        };
        let reach = |entry, ends| {
            let (words, leaders, _) = of(entry, ends, &[]);
            (words, leaders)
        };
        // The one that begins in the middle of it has all of it.
        assert_eq!(reach(0, &[2]), (vec![0, 1], vec![0]));
        assert_eq!(reach(1, &[2, 3, 4]), (vec![1], vec![1]));
        // It is theirs.
        assert_eq!(reach(0, &[1]), (vec![0], vec![0]));
        // The way back to it, from its middle.
        assert_eq!(reach(2, &[1]), (vec![2, 3, 4], vec![2]));
        assert_eq!(reach(2, &[1, 3, 4]), (vec![2], vec![2]));
        // Where a second version begins, its own unit is left too.
        assert_eq!(of(0, &[], &[2]), (vec![0, 1], vec![0], 0));
        assert_eq!(of(1, &[1], &[1]), (vec![1, 2, 3, 4], vec![1], 1));
        assert_eq!(of(2, &[], &[2]), (vec![2, 3, 4], vec![2], 1));
    }

    #[test]
    fn a_function_behind_a_call_is_not_part_of_the_region() {
        // PACIBSP; SUB SP, SP, #64; STP X29, X30, [SP, #-16]!
        for begins in [0xd503_237f, 0xd101_03ff, 0xa9bf_7bfd] {
            assert_eq!(words(&reach(&[NOP, bl(9), begins, RET], 0, 100)), [0, 1]);
            assert_eq!(words(&reach(&[NOP, begins, RET], 0, 100)), [0, 1, 2]);
        }
    }

    #[test]
    fn a_branch_out_of_the_words_ends_the_region() {
        let steps = reach(&[NOP, b_eq(100), b(-5)], 0, 100);
        assert_eq!(words(&steps), [0, 1, 2]);
        assert_eq!(leaders(&steps), [0]);
        assert_eq!(words(&reach(&[NOP, NOP], 1, 100)), [1]);
    }

    #[test]
    fn the_limit_holds_however_long_the_code_is() {
        assert_eq!(words(&reach(&[NOP; 50], 3, 4)), [3, 4, 5, 6]);
    }

    #[test]
    fn a_loop_around_another_knows_what_flags_that_one_reads() {
        /// `cbnz x0` by so many words.
        const fn cbnz(words: i32) -> u32 {
            0xb500_0000 | (words as u32 & 0x7_ffff) << 5
        }
        // The inner loop, from 1 to 3, is entered at its end, so only the way back in it leads to who reads Z.
        let code = [b(3), b_eq(4), CMP, cbnz(-2), cbnz(-4), CMP, RET];
        let live = reach(&code, 0, 100)
            .iter()
            .map(|step| step.live)
            .collect::<Vec<_>>();
        assert_eq!(live, [Mask::Z, 0, Mask::Z, Mask::Z, Mask::Z, ALL, ALL]);
    }

    /// Loops in each other, beside each other and entered in their middle, against the plain way to find it: again and again over all steps.
    #[test]
    fn flags_are_live_where_some_way_on_reads_them() {
        const CSEL: u32 = 0x9a82_0020; // csel x0, x1, x2, eq
        const ADC: u32 = 0x9a02_0020; // adc x0, x1, x2
        const LEN: i32 = 24;
        let mut raw = 1u32;
        let mut random = |below: u32| {
            raw = raw.wrapping_mul(0x9e37_79b1).wrapping_add(0x7f4a_7c15);
            (raw >> 16) % below
        };
        const MRS: u32 = 0xd53b_4200; // mrs x0, nzcv
        let mut loops = 0;
        for _ in 0..3_000 {
            let word = |at: i32| {
                let to = random(LEN as u32) as i32 - at;
                [
                    NOP,
                    NOP,
                    CMP,
                    CSEL,
                    ADC,
                    MRS,
                    b(to),
                    b_eq(to),
                    b_eq(to),
                    b_eq(to),
                    bl(100),
                    RET,
                ][random(12) as usize]
            };
            let code: Vec<u32> = (0..LEN).map(word).collect();
            let steps = reach_in(&code, 0, 100, Ctx::EL1);
            let mut needs = vec![0; steps.len()];
            let live = |needs: &[u8], at: usize| {
                let step: &Step = &steps[at];
                let next = straight_on(&steps, at).map_or(ALL, |next| needs[next]);
                let next = if step.next { next } else { 0 };
                match step.kind {
                    Kind::Next | Kind::Cond | Kind::Jump => {
                        next | step.to().map_or(0, |to| needs[to])
                    }
                    _ => ALL,
                }
            };
            for _ in 0..=steps.len() {
                for at in 0..steps.len() {
                    needs[at] = steps[at].uses.nzcv | live(&needs, at) & !steps[at].defs.nzcv;
                }
            }
            for (at, step) in steps.iter().enumerate() {
                assert_eq!(
                    (step.live, step.needs),
                    (live(&needs, at), needs[at]),
                    "{at} of {code:x?}"
                );
                let back = |from: &usize| steps[*from].to() == Some(at);
                let last = (at..steps.len().min(at + SHORT)).rev().find(back);
                assert_eq!(
                    usize::from(step.turns),
                    last.map_or(0, |last| last - at + 1)
                );
                loops += u32::from(last.is_some());
            }
        }
        assert!(loops > 1_000, "{loops}");
    }

    #[test]
    fn flags_live_from_their_writing_to_their_last_reading() {
        let live = |code: &[u32]| -> Vec<u8> {
            let steps = reach(code, 0, 100);
            steps.iter().map(|step| step.live).collect()
        };
        const Z: u8 = Mask::Z;
        // Both ways lead to another CMP.
        assert_eq!(live(&[CMP, NOP, b_eq(1), CMP, RET])[..4], [Z, Z, 0, ALL]);
        // One of them leaves.
        assert_eq!(live(&[CMP, b_eq(9), CMP, RET])[..3], [ALL, ALL, ALL]);
        // Around a loop: the second round reads what the first wrote.
        assert_eq!(live(&[CMP, b_eq(2), b(-1), CMP, RET])[..3], [Z, Z, Z]);
    }

    /// Which instructions start with the pages of programs open.
    fn open(code: &[u32]) -> Vec<bool> {
        let mut region = region(
            code,
            0,
            100,
            Ctx::EL1,
            [&Words::NONE; 2],
            &mut NoPeek,
            &mut Buffers::default(),
        );
        region.open_for_users();
        region.steps.iter().map(|step| step.open).collect()
    }

    #[test]
    fn the_pages_of_programs_stay_open_from_one_access_to_the_next() {
        const LDTR: u32 = 0xf840_0802;
        const LDR: u32 = 0xf940_0003;
        const DSB: u32 = 0xd503_3b9f;
        // No longer than to the last one, and not over what may leave the unit.
        assert_eq!(
            open(&[LDTR, LDR, LDTR, LDR, RET]),
            [false, true, true, false, false]
        );
        assert_eq!(open(&[LDTR, bl(9), LDTR, RET]), [false; 4]);
        assert_eq!(open(&[LDTR, DSB]), [false; 2]);
        assert_eq!(open(&[LDR, CMP, RET]), [false; 3]);
        // Around a loop, from its start on, but not on the way there.
        let copy = [NOP, LDTR, LDR, CMP, b_eq(-3), LDR, RET];
        assert_eq!(open(&copy), [false, true, true, true, true, false, false]);
        // A branch over an access may lead to another.
        let both = [LDTR, b_eq(2), LDTR, LDTR, RET];
        assert_eq!(open(&both), [false, true, true, true, false]);
    }

    const LDXR: u32 = 0xc85f_7c02;
    const STXR: u32 = 0xc803_7c02;
    const LDADD: u32 = 0xf823_0024; // ldadd x3, x4, [x1]

    fn pairs(words: &[u32]) -> Vec<Pair> {
        let steps = reach(words, 0, 100);
        assert_eq!(steps.len(), words.len());
        steps.iter().map(|step| step.pair).collect()
    }

    #[test]
    fn the_first_atomic_between_a_pair_of_exclusives_comes_between() {
        use Pair::{ComesBetween, No, Open};
        let clrex = 0xd503_3f5f;
        assert_eq!(
            pairs(&[LDADD, LDXR, NOP, STXR, LDADD, RET]),
            [No, Open, Open, No, No, No]
        );
        assert_eq!(
            pairs(&[LDXR, LDADD, LDADD, STXR, RET]),
            [Open, ComesBetween, No, No, No]
        );
        assert_eq!(pairs(&[LDXR, clrex, LDADD, RET]), [Open, No, No, No]);
        assert_eq!(
            pairs(&[LDXR, LDXR, LDADD, RET]),
            [Open, Open, ComesBetween, No]
        );
        // The ways out: a call, a return, and an instruction that the runtime goes on after.
        assert_eq!(
            pairs(&[LDXR, bl(9), STXR, RET]),
            [Open, ComesBetween, No, No]
        );
        assert_eq!(pairs(&[LDXR, RET]), [Open, ComesBetween]);
        // One of two ways to the exclusive has an atomic, and one of two ways to a store has none before it.
        assert_eq!(
            pairs(&[LDXR, b_eq(2), LDADD, STXR, RET]),
            [Open, Open, ComesBetween, No, No]
        );
        assert_eq!(
            pairs(&[LDXR, b_eq(2), LDADD, LDADD, RET]),
            [Open, Open, ComesBetween, ComesBetween, No]
        );
        // By a jump back.
        assert_eq!(
            pairs(&[b(3), LDADD, RET, LDXR, b(-3)]),
            [No, ComesBetween, No, Open, Open]
        );
        // A load is one only where the store comes and something is left of it.
        const LDR: u32 = 0xf940_0044; // ldr x4, [x2]
        const MOV: u32 = 0xaa03_03e4; // mov x4, x3
        assert_eq!(
            pairs(&[LDXR, LDR, LDR, STXR, RET]),
            [Open, Open, Open, ComesBetween, No]
        );
        assert_eq!(
            pairs(&[LDXR, LDR, MOV, STXR, RET]),
            [Open, Open, Open, No, No]
        );
        assert_eq!(pairs(&[LDXR, LDR, clrex, RET]), [Open, Open, No, No]);
    }

    /// By `ldxr x2, [x0]` and `stxr w3, x2, [x0]`.
    #[test]
    fn a_store_exclusive_is_strict_where_something_loaded_by_way_of_the_value_is_left() {
        const LDR_X4_X2: u32 = 0xf940_0044;
        const LDR_X5_X1: u32 = 0xf940_0025;
        const LDR_X6_X5: u32 = 0xf940_00a6;
        const LDR_X4_X2_X1: u32 = 0xf861_6844; // ldr x4, [x2, x1]
        const LDR_X4_X1_X2: u32 = 0xf862_6824; // ldr x4, [x1, x2]
        const ORR_X2_X5: u32 = 0xaa05_0042; // orr x2, x2, x5
        const STR_X2_SP: u32 = 0xf900_03e2;
        const STR_X4_SP: u32 = 0xf900_03e4;
        const STR_X3_X2: u32 = 0xf900_0043; // str x3, [x2]
        const STR_X3_X4: u32 = 0xf900_0083;
        const LDR_X5_SP: u32 = 0xf940_03e5;
        const LDRB_X5: u32 = 0x3940_00a5; // ldrb w5, [x5]
        const MRS_THREAD: u32 = 0xd53b_d065; // mrs x5, tpidrro_el0
        const MRS_FLAGS: u32 = 0xd53b_4205; // mrs x5, nzcv
        const CMP_X2: u32 = 0xeb01_005f; // cmp x2, x1
        const FORGET: u32 = 0xd280_0006; // mov x6, #0
        let is_strict = |between: &[u32]| {
            let words = [&[LDXR], between, &[STXR, RET]].concat();
            pairs(&words).contains(&Pair::ComesBetween)
        };
        // A list's next node, and what a ring has at a place.
        assert!(is_strict(&[LDR_X4_X2]));
        assert!(is_strict(&[LDR_X4_X2_X1]));
        assert!(is_strict(&[LDR_X4_X1_X2]));
        // A word whose address the value has no part in: a flag of a new class, or by way of a pointer to it.
        assert!(!is_strict(&[LDR_X5_X1, ORR_X2_X5]));
        assert!(!is_strict(&[LDR_X5_X1, LDR_X6_X5]));
        // What a thread has for itself, as the number that it writes into a lock.
        assert!(!is_strict(&[MRS_THREAD, LDR_X6_X5]));
        // The value goes to the stack and back, and is still what it was. A load by it is as before.
        assert!(!is_strict(&[STR_X2_SP, LDR_X5_SP, ORR_X2_X5]));
        assert!(is_strict(&[STR_X2_SP, LDR_X5_SP, LDR_X6_X5]));
        assert!(!is_strict(&[LDR_X5_SP, LDR_X6_X5]));
        assert!(is_strict(&[CMP_X2, MRS_FLAGS, LDR_X6_X5]));
        const MSR_THREAD: u32 = 0xd51b_d042; // msr tpidr_el0, x2
        assert!(is_strict(&[MSR_THREAD, MRS_THREAD ^ 0x20, LDR_X6_X5]));
        // Whoever puts a node in front of a list writes the old first one into it.
        assert!(!is_strict(&[STR_X3_X2]));
        // Something that was loaded by way of the value goes to memory, or says where.
        assert!(is_strict(&[LDR_X4_X2, STR_X4_SP, FORGET ^ 2]));
        assert!(is_strict(&[LDR_X4_X2, STR_X3_X4]));
        // It is forgotten, or something is left that was made of it.
        assert!(!is_strict(&[STR_X2_SP, LDR_X5_SP, LDR_X6_X5, FORGET]));
        assert!(is_strict(&[STR_X2_SP, LDR_X5_SP, LDRB_X5, FORGET]));
    }

    #[test]
    fn no_unit_ends_inside_a_pair_as_another_begins_there() {
        let words = [LDXR, CMP, b_eq(2), STXR, NOP, RET];
        let mut ends = Words::NONE;
        (1..=4).for_each(|word| ends.add(word));
        let made = |entry| {
            let ends = [&ends, &Words::NONE];
            let buffers = &mut Buffers::default();
            let region = region(&words, entry, 100, Ctx::EL1, ends, &mut NoPeek, buffers);
            region
                .steps
                .iter()
                .map(|step| step.word)
                .collect::<Vec<_>>()
        };
        assert_eq!(made(0), [0, 1, 2, 3]);
        assert_eq!(made(1), [1]);
    }

    #[test]
    fn the_words_of_exclusives_are_known_by_their_bits() {
        let mut raw = 1u32;
        for _ in 0..2_000_000 {
            raw = raw.wrapping_mul(0x9e37_79b1).wrapping_add(0x7f4a_7c15);
            let raw = raw & 0xc0ff_ffff | 0x0800_0000;
            let inst = decode(raw);
            let is_store = stores_pair(&inst);
            if begins_pair(&inst) || is_store {
                assert!(
                    is_exclusive(raw) && (raw >> 22 & 1 != 0) != is_store,
                    "{raw:#x}"
                );
            } else {
                assert!(
                    !is_exclusive(raw) || matches!(inst, Inst::Undefined(_)),
                    "{raw:#x}"
                );
            }
        }
    }
}
