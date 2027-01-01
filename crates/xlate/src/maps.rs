//! Which host registers hold which ARM registers in each part of a unit.
//!
//! The plan has places for some general registers, and for vector ones, which hold wherever units meet, and
//! leaves [`OWN`] to each unit. A part of a unit may also use the homes of the plan for registers that
//! it needs more. A part is the whole region, or a loop in it: all from the target of a branch backwards to
//! that branch, if the one leads to the other. Many compilers put a loop's condition behind the rest and enter it
//! there. Then it is all between the first and the last instruction of a way round. If a loop is more than that, or
//! not a loop at all, that costs time and nothing else. What lies between two borders is a part too, as other homes cost
//! nothing there.
//!
//! A register that the plan has elsewhere or nowhere is loaded where it is read first, and not before: at the
//! **borders**, which are calls, returns and whatever else leaves the unit, everything is as the plan has it.
//! It goes back to the vCPU there if it may have changed. Where ways meet, all of them bring those registers
//! that are read before they are written or a border comes, if one of the ways has them. One that is written
//! first stays in hand if the way that is taken most has it, as it needn't be stored then.
//!
//! What is to be moved on the way to a branch's target is moved before the branch if it is little ([`Maps::lean`]).
//!
//! A part starts from the homes around it. It then takes in the register that gains most, in place of the one
//! it uses least or in a home that is free, as long as that saves more than the moves cost. Each use and each
//! move counts as often as it is likely to happen: a loop goes round [`TURNS`] times, and a branch goes
//! either way as often. But one that leads to the end of an engine's fast code is taken one time in [`RARE`]: engines for
//! JavaScript put such a check of a sum, an index or a kind behind every other instruction, and hardly any is ever met. So is one that leaves a
//! loop and the unit: a compiler that makes traces of a program as it runs, as LuaJIT, has its guards so.

use alloc::vec::Vec;
use core::cmp::Reverse;
use core::hint::select_unpredictable;
use core::mem::{replace, take};
use core::ops::Range;

use a64::{ExcOp, Inst, Mask};
use state::host::OWN;
use unit::{Home, MapId, RegisterMap};

use crate::region::{Kind, Region, Step};
use crate::{emptied, empty};

/// How often a loop is taken to go round. In programs that call much, a branch back is taken every other time.
const TURNS: u32 = 2;
/// What stands for once.
const ONCE: u32 = 1 << 9;
/// A check fails once in so many times: [`Block::fails`].
const RARE: u32 = 16;
/// Such a call has at most one instruction in front, which takes back a sum.
const SHORT: usize = 2;
/// The most often anything is taken to happen. The uses in the largest region then add up in 32 bits.
const MOST: u32 = ONCE << 9;
/// A region with fewer instructions, and without a loop, is left in the plan.
const SMALL: usize = 6;
/// Fewer instructions between two borders are left in the homes around them. With 6 here Go's code gets 0.6 % shorter, others' no
/// shorter, and a unit takes 2 % longer to make.
const FEW: usize = 16;
/// A long stretch that uses more vector registers than have a home is cut into parts of so many instructions, each with homes of its own.
const PIECE: usize = 48;
/// In a loop of at most so many instructions a turn may be shorter than the way of 16 bytes to memory and back, which takes 5 to 9 cycles.
const TIGHT: usize = 64;
/// There a register that each turn has from the one before counts as so many others, as in memory that way is on the chain of all turns.
const CARRIED: u32 = 8;
/// With all of them at home the rest may be used so many times as often as one of them, outside: on Zen 4 each read and write of a sum in memory
/// made a turn 6.5 cycles longer, and each access to another register 0.8.
const OTHERS: u32 = 6;
/// So many registers are stored or loaded before a branch, and more on the way to its target.
const LEAN: u32 = 2;

/// A set of registers: X0 to X30 and SP in the lower half, and V0 to V31 in the upper one.
pub(crate) type Set = u64;
/// All vector registers.
const VECTORS: Set = !0 << 32;

const fn set(mask: Mask) -> Set {
    mask.x as Set | (mask.v as Set) << 32
}

/// Every register, or none: what is chosen by it is chosen without a branch, which the CPU would guess wrong in every third block of a program.
fn all_if(is: bool) -> Set {
    select_unpredictable(is, !0, 0)
}

/// Adds it or not, without a branch as well.
fn push_if<T: Copy>(all: &mut Vec<T>, it: T, is: bool) {
    let len = all.len();
    all.push(it);
    all.truncate(len + usize::from(is));
}

/// The members of a set.
pub(crate) fn members(mut set: Set) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let first = set.trailing_zeros() as usize;
        set &= set.checked_sub(1)?;
        Some(first)
    })
}

/// The homes that a part gives to registers, which have them while a [`Held`] says so.
#[derive(Clone, Debug)]
struct Homes {
    /// The host register of each, or [`NONE`]. One without a home here has that of the plan, as it may still
    /// be there.
    of: [u8; 64],
    /// Those with a home that the plan has elsewhere or nowhere.
    own: Set,
    /// Those that are where the plan has them.
    plan: Set,
}

/// In [`Homes::of`]: no host register.
const NONE: u8 = u8::MAX;

impl Homes {
    fn of_plan(plan: &RegisterMap) -> Homes {
        let (mut of, mut all) = ([NONE; 64], 0);
        for (at, home) in plan.x.iter().chain(&plan.v).enumerate() {
            if let Home::Reg(host) = home {
                of[at] = *host;
                all |= 1 << at;
            }
        }
        Homes {
            of,
            own: 0,
            plan: all,
        }
    }

    fn host(&self, register: usize) -> Option<u8> {
        Some(self.of[register]).filter(|&host| host != NONE)
    }
}

/// Where the registers are at some point: those in neither set are in the vCPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    /// The number of the homes that `own` speaks of.
    part: u16,
    /// Those that are where the plan has them.
    pub(crate) plan: Set,
    /// Those that are where the part has them, and the plan doesn't.
    pub(crate) own: Set,
    /// Of `own`, those that may have changed since they came from the vCPU. Of `plan`, all may.
    pub(crate) changed: Set,
}

impl Held {
    /// Those in a register of the host.
    const fn all(&self) -> Set {
        self.own | self.plan
    }

    /// Those whose place in the vCPU may have an old value.
    const fn stale(&self) -> Set {
        self.plan | self.own & self.changed
    }

    /// These have new values.
    pub(crate) const fn wrote(&mut self, registers: Mask) {
        self.changed |= set(registers) & self.own;
    }
}

/// What [`Maps::way`] finds between two places.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Way {
    /// Those to be stored, from where they are at the start.
    pub(crate) stores: Set,
    /// Those to be loaded then, to where they are at the end.
    pub(crate) loads: Set,
    /// Where the registers are in between.
    pub(crate) between: Held,
}

impl Way {
    /// Whether there is nothing to do.
    pub(crate) const fn is_none(&self) -> bool {
        self.stores | self.loads == 0
    }
}

/// The maps of a region.
#[derive(Debug)]
pub(crate) struct Maps {
    /// The first is the plan's.
    homes: Vec<Homes>,
    /// For each step, the number of its part's homes.
    part: Vec<u16>,
    /// For the steps where ways meet or another part begins, the number of the state that all ways there
    /// bring, and [`FREE`] for the others.
    fixed: Vec<u16>,
    states: Vec<Held>,
    /// The conditional branches before which what the way to their target needs may be done, by their steps in order,
    /// and what the loop writes that each is in.
    leans: Vec<(u32, Set)>,
    /// The maps that rows name.
    named: Vec<RegisterMap>,
    /// [`IDS`] of them, each at a place that [`Held`] says. One that has lost its place gets another number. Not in here, as this is moved
    /// several times while an emitter is made.
    ids: Vec<(Held, MapId)>,
    /// What [`Maps::id`] made last, and its place in `named`.
    last: Option<(Held, usize)>,
    /// What it was asked for last, and its answer.
    asked: (Held, MapId),
}

/// The number of the plan's homes, and of its state.
const PLAN: u16 = 0;
/// How many maps are found again.
const IDS: usize = 32;
/// In [`Maps::fixed`]: the only way there is from the step before, which leaves the registers anywhere.
const FREE: u16 = u16::MAX;

/// The map of no register.
const NOWHERE: RegisterMap = RegisterMap {
    x: [Home::Slot; 32],
    v: [Home::Slot; 32],
    made: Vec::new(),
};

/// Puts into a map, where it says of `others` something else, where the registers are.
fn put(held: &Held, others: Set, homes: &[Homes], map: &mut RegisterMap) {
    let homes = &homes[usize::from(held.part)];
    for at in members(others) {
        let home = match at.checked_sub(32) {
            None => &mut map.x[at],
            Some(at) => &mut map.v[at],
        };
        *home = if held.all() >> at & 1 != 0 {
            Home::Reg(homes.of[at])
        } else {
            Home::Slot
        };
    }
}

impl Maps {
    fn new(plan: &RegisterMap, steps: &[Step], buffers: &mut Buffers) -> Maps {
        let homes = buffers.plan.get_or_insert_with(|| Homes::of_plan(plan));
        debug_assert_eq!(homes.of, Homes::of_plan(plan).of, "another plan");
        let homes = homes.clone();
        let held = Held {
            part: PLAN,
            plan: homes.plan,
            own: 0,
            changed: 0,
        };
        let fixed = |step: &Step| if step.leader { PLAN } else { FREE };
        let mut maps = Maps {
            homes: take(&mut buffers.homes),
            part: take(&mut buffers.part),
            fixed: take(&mut buffers.fixed),
            states: take(&mut buffers.states),
            leans: take(&mut buffers.leans),
            named: Vec::new(),
            ids: take(&mut buffers.ids),
            last: None,
            asked: (held, MapId::PLAN),
        };
        maps.ids.resize(IDS, (held, MapId::PLAN));
        maps.homes.push(homes);
        maps.part.resize(steps.len(), PLAN);
        maps.fixed.extend(steps.iter().map(fixed));
        maps.states.push(held);
        maps
    }

    /// Every register where the plan has it.
    pub(crate) fn plan(&self) -> Held {
        self.states[usize::from(PLAN)]
    }

    /// Where the registers are at a step to which several ways lead, or a new part begins. `None`: where the
    /// step before it leaves them.
    pub(crate) fn fixed(&self, step: usize) -> Option<Held> {
        self.states.get(usize::from(self.fixed[step])).copied()
    }

    /// Whether the steps are in the same part.
    pub(crate) fn same_part(&self, a: usize, b: usize) -> bool {
        self.part[a] == self.part[b]
    }

    /// The host register that has a register, if one has.
    pub(crate) fn host(&self, held: &Held, register: usize) -> Option<u8> {
        if (held.own | held.plan) >> register & 1 == 0 {
            return None;
        }
        self.homes[usize::from(held.part)].host(register)
    }

    /// Those registers of the plan whose homes the part gives to `registers`.
    fn in_the_way(&self, part: u16, registers: Set) -> Set {
        let homes = &self.homes[usize::from(part)];
        let taken = |of: Set| {
            let hosts = members(registers & of).filter_map(|at| homes.host(at));
            hosts.fold(0u32, |all, host| all | 1 << host)
        };
        let [plan, taken_x, taken_v] = [
            u64::from(taken(!0) != 0),
            u64::from(taken(!VECTORS)),
            u64::from(taken(VECTORS)),
        ];
        if plan == 0 {
            return 0;
        }
        let all = &self.homes[usize::from(PLAN)];
        let is_taken = |&at: &usize| {
            let taken = if at < 32 { taken_x } else { taken_v };
            all.host(at).is_some_and(|host| taken >> host & 1 != 0)
        };
        let out = members(all.plan & !homes.plan).filter(is_taken);
        out.fold(0, |all, at| all | 1 << at)
    }

    /// Where the registers are to be before a step that reads `uses` and writes `defs`, if they are `now`
    /// where the step before it has left them: what it reads is at home, and the homes of what it only writes
    /// are free. The second is what may come home by being written. `None`: as they are.
    pub(crate) fn before(
        &self,
        now: &Held,
        step: usize,
        uses: Mask,
        defs: Mask,
    ) -> Option<(Held, Set)> {
        let part = self.part[step];
        let homes = &self.homes[usize::from(part)];
        let out = (set(uses) | set(defs)) & homes.own & !now.own;
        if out == 0 {
            return None;
        }
        let come = out & set(uses);
        let gains = out & !come;
        debug_assert!(now.own == 0 || now.part == part, "from another part");
        let out = self.in_the_way(part, come | gains);
        let to = Held {
            part,
            plan: now.plan & !out,
            own: now.own | come,
            changed: now.changed & now.own,
        };
        Some((to, gains))
    }

    /// Those of `registers` that a step's part has a home for which nothing is in.
    pub(crate) fn free_homes(&self, now: &Held, step: usize, registers: Mask) -> Set {
        let part = self.part[step];
        let own = set(registers) & self.homes[usize::from(part)].own & !now.own;
        let taken = |&at: &usize| self.in_the_way(part, 1 << at) & now.plan == 0;
        members(own).filter(taken).fold(0, |all, at| all | 1 << at)
    }

    /// The home that a step's part has for a register.
    pub(crate) fn own_host(&self, step: usize, register: usize) -> Option<u8> {
        self.homes[usize::from(self.part[step])].host(register)
    }

    /// `register` came to its home in the step's part by being written.
    pub(crate) fn came_home(&self, held: &mut Held, step: usize, register: usize) {
        held.part = self.part[step];
        held.own |= 1 << register;
        held.changed |= 1 << register;
    }

    /// Where the registers are to be before a conditional branch, if they are `now` as the step before it has left
    /// them, so that nothing is left to do on the way to its target, which has them `there`: what the vCPU lacks is
    /// stored, and what is missing comes home. `None`: as they are.
    ///
    /// Done on the way it would be in a piece at the unit's end, and that is a jump more. Before the branch it is done on
    /// the other way too: so only little, not for a way that ends the program, and no store that the loop makes
    /// again each time round.
    pub(crate) fn lean(&self, now: &Held, step: usize, to: Option<usize>) -> Option<Held> {
        let at = self
            .leans
            .binary_search_by_key(&step, |&(at, _)| at as usize);
        let (_, writes) = self.leans[at.ok()?];
        let there = to.map_or(Some(self.plan()), |to| self.fixed(to))?;
        let Way { stores, loads, .. } = self.way(now, &there);
        let is_back = to.is_some_and(|to| to <= step);
        let part = self.part[step];
        // The steps behind the branch are in the branch's part, or say where the registers are.
        let is_at_home = part == there.part && (now.own == 0 || now.part == part);
        if stores | loads == 0
            || stores.count_ones() + loads.count_ones() > LEAN
            || stores & (now.plan | if is_back { 0 } else { writes }) != 0
            || loads != 0 && (!is_at_home || loads & (there.plan | now.own) != 0)
            || self.in_the_way(there.part, loads) & now.plan != 0
        {
            return None;
        }
        let before = Held {
            part: if loads == 0 { now.part } else { part },
            own: now.own | loads,
            changed: now.changed & !stores,
            ..*now
        };
        self.way(&before, &there).is_none().then_some(before)
    }

    /// Whether every register is where the plan has it, as whoever comes from another unit has them.
    pub(crate) fn is_plan(&self, held: &Held) -> bool {
        held.own == 0 && held.plan == self.plan().plan
    }

    /// What is to be done between two places.
    pub(crate) fn way(&self, from: &Held, to: &Held) -> Way {
        let mut same = from.plan & to.plan;
        let both = from.own & to.own;
        if from.part == to.part {
            same |= both;
        } else {
            let [a, b] = [from, to].map(|held| &self.homes[usize::from(held.part)]);
            let stay = members(both).filter(|&at| a.of[at] == b.of[at]);
            same |= stay.fold(0, |all, at| all | 1 << at);
        }
        let stores = from.stale() & !(same & to.stale());
        Way {
            stores,
            loads: (to.plan | to.own) & !same,
            between: Held {
                plan: from.plan & same,
                own: from.own & same,
                ..*from
            },
        }
    }

    /// The number by which a row says where the registers are: most often where the row before it has them.
    pub(crate) fn id(&mut self, held: &Held) -> MapId {
        let (known, id) = &self.asked;
        if known.plan == held.plan && known.own == held.own && known.part == held.part {
            return *id;
        }
        let id = self.other_id(held);
        self.asked = (*held, id);
        id
    }

    fn other_id(&mut self, held: &Held) -> MapId {
        let of = |held: &Held| (held.plan, held.own, held.part);
        // Most differ from others in one register of the unit's own, or in one of the plan's.
        let hash = (held.own ^ held.plan.rotate_left(17)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let place = (hash >> 40) as usize % IDS;
        let (known, id) = self.ids[place];
        if of(&known) == of(held) {
            return id;
        }
        let id = if self.is_plan(held) {
            MapId::PLAN
        } else {
            // It differs in few registers from the one before. It is made where it stays, as a map is large.
            let at = self.named.len();
            let last = self.last.filter(|(last, _)| last.part == held.part);
            let others = match last.filter(|&(_, last)| last < at) {
                Some((last, place)) => {
                    self.named.extend_from_within(place..=place);
                    last.all() ^ held.all()
                }
                None => {
                    self.named.push(NOWHERE);
                    held.all()
                }
            };
            put(held, others, &self.homes, &mut self.named[at]);
            self.last = Some((*held, at));
            MapId(at as u16 + 1)
        };
        self.ids[place] = (*held, id);
        id
    }

    /// The same as rows have it.
    pub(crate) fn map(&self, held: &Held) -> RegisterMap {
        let mut map = NOWHERE;
        put(held, held.all(), &self.homes, &mut map);
        map
    }

    /// The memory for the maps that rows name, which is empty.
    pub(crate) fn name_in(&mut self, memory: Vec<RegisterMap>) {
        self.named = memory;
    }

    /// The number of a map that rows are to name.
    pub(crate) fn name(&mut self, map: RegisterMap) -> MapId {
        self.named.push(map);
        MapId(self.named.len() as u16)
    }

    /// All but the plan's, as a unit has them.
    pub(crate) fn finish(&mut self, out: &mut Vec<RegisterMap>, buffers: &mut Buffers) {
        *out = take(&mut self.named);
        buffers.homes = emptied(take(&mut self.homes));
        buffers.part = emptied(take(&mut self.part));
        buffers.fixed = emptied(take(&mut self.fixed));
        buffers.states = emptied(take(&mut self.states));
        buffers.leans = emptied(take(&mut self.leans));
        buffers.ids = emptied(take(&mut self.ids));
    }
}

/// The whole region, a loop, or what lies between two borders.
#[derive(Clone, Debug)]
struct Part {
    start: usize,
    end: usize,
    /// The number of the block that a loop is entered at, or [`NO_LOOP`].
    head: usize,
    /// The one around it, which comes before it.
    parent: usize,
    /// For each register, in the order of [`Set`], how often it is read or written, and in the upper half how often it is loaded or
    /// stored if it has a home in the part. The second is not counted for one that the plan has a home for.
    counts: [u64; 64],
    /// How often it is stored or loaded on the ways into the part and out of it, if it has a home on one side only. Not counted for one
    /// that the plan has a home for.
    crosses: [u32; 64],
    /// Those that are read or written at all.
    used: Set,
    /// How often control comes from the part around it or goes there.
    ways: u32,
    /// How often control comes from the plan or goes there, those inside it included.
    plan: u32,
    /// The number of its homes.
    homes: u16,
    /// What is written in it. Of the whole region it doesn't say that.
    writes: Set,
    /// The vector registers that each turn of a [`TIGHT`] loop has from the one before, or of the one around a [`PIECE`].
    carried: Set,
}

/// In [`Part::head`]: this is none.
const NO_LOOP: usize = usize::MAX;
/// The same of a [`PIECE`].
const OF_STRETCH: usize = NO_LOOP - 1;

impl Part {
    fn new(start: usize, end: usize, head: usize, parent: usize) -> Part {
        Part {
            start,
            end,
            head,
            parent,
            counts: [0; 64],
            crosses: [0; 64],
            used: 0,
            ways: 0,
            plan: 0,
            homes: PLAN,
            writes: 0,
            carried: 0,
        }
    }

    const fn is_loop(&self) -> bool {
        self.head < OF_STRETCH
    }

    /// It is a [`PIECE`] of a stretch.
    const fn is_piece(&self) -> bool {
        self.head == OF_STRETCH
    }

    fn has(&self, step: usize) -> bool {
        (self.start..self.end).contains(&step)
    }

    fn uses(&self, register: usize) -> u32 {
        self.counts[register] as u32
    }

    fn moves(&self, register: usize) -> u32 {
        (self.counts[register] >> 32) as u32
    }

    /// These `carried` ones, or none of them if the registers in `plan` are all that the part uses, or if so many homes are too few for
    /// them or leave out others that are used too often for that. One of them outside makes a turn as long as all of them there, so it is
    /// all or none.
    fn first_home(&self, carried: Set, plan: Set) -> Set {
        let homes = plan.count_ones() as usize;
        let count = carried.count_ones() as usize;
        let used = self.used & VECTORS;
        if carried == 0 || count > homes || used & !plan == 0 {
            return 0;
        }
        if used.count_ones() as usize <= homes {
            return carried;
        }
        let mut others = [0; 32];
        for at in members(used & !carried) {
            others[at - 32] = self.uses(at);
        }
        others.sort_unstable_by(|a, b| b.cmp(a));
        let outside: u32 = others[homes - count..].iter().sum();
        let least = members(carried).map(|at| self.uses(at)).min();
        let is_worth = least.is_some_and(|least| outside <= least.saturating_mul(OTHERS));
        all_if(is_worth) & carried
    }

    /// These are loaded or stored so often more.
    fn add_moves(&mut self, registers: Set, often: u32) {
        for at in members(registers) {
            self.counts[at] += u64::from(often) << 32;
        }
    }

    /// What it uses and moves more, from the sums of a block that runs so often. `loads` and `stores` are moves.
    fn add(&mut self, sums: Sums, [loads, stores]: [Set; 2], often: u32) {
        let Sums([ones, twos, fours, eights]) = sums;
        let used = ones | twos | fours | eights;
        self.used |= used;
        for at in members(used | loads | stores) {
            let bit = |set: Set| set >> at & 1;
            let uses = bit(ones) + 2 * bit(twos) + 4 * bit(fours) + 8 * bit(eights);
            let moves = bit(loads) + bit(stores);
            self.counts[at] += u64::from(often) * (uses | moves << 32);
        }
    }
}

/// For each register, how often it was seen, up to 15 times: the numbers' lowest bits, and then the others. This
/// adds two sets without a loop over their members, whose number the CPU would have to guess.
#[derive(Clone, Copy, Debug, Default)]
struct Sums([Set; 4]);

impl Sums {
    /// So many times two sets fit.
    const PAIRS: usize = 7;
    /// And so many times three.
    const THREES: usize = 5;

    fn add(&mut self, a: Set, b: Set) {
        let [ones, twos, fours, eights] = &mut self.0;
        let first = *ones & (a ^ b) | a & b;
        *ones ^= a ^ b;
        let second = *twos & first;
        *twos ^= first;
        let third = *fours & second;
        *fours ^= second;
        *eights ^= third;
    }
}

/// One of [`Region::stretches`]. Whatever is a border, or leads elsewhere, is the last one.
#[derive(Clone, Debug, Default)]
struct Block {
    start: usize,
    end: usize,
    /// The numbers of the next one and of the one its branch leads to, if it leads there, or else of the one behind all.
    to: [u16; 2],
    /// The others it leads to, in [`Blocks::ways`]: the targets of a switch.
    more: Range<u32>,
    /// How often each of the two ways is taken.
    shares: [u32; 2],
    /// How many ways out of it lead out of the region.
    out: u32,
    /// It ends in a conditional branch, and one leads to it.
    cond: bool,
    checked: bool,
    /// It is one of several calls in a row, each led to by a branch of its own: where the checks of an engine's fast code go that
    /// fail.
    fails: bool,
    /// [`Step::went`] of its last one.
    went: u8,
    /// It ends the program, or leads only to what does, or stands aside: so it hardly ever runs.
    dies: bool,
    /// The innermost loop around it is entered here.
    goes_round: bool,
    /// How often it runs.
    often: u32,
    /// How often it leaves the region at its end.
    leaves: u32,
    /// Its innermost part.
    part: usize,
    /// How far [`order`] is with it.
    seen: Seen,
    /// How often each register is read or written in the last few instructions.
    sums: Sums,
    /// Those read or written in it, those written, and those read before they are written.
    used: Set,
    defs: Set,
    reads: Set,
    /// It ends in a border.
    border: bool,
    /// It is a [`PIECE`] of a stretch.
    piece: bool,
    /// Of what comes in: those that are read before they are written or a border comes, on one of the ways
    /// on from here, and those that are written before they are read.
    wanted: Set,
    replaced: Set,
    /// The block that most often leads here, and how often.
    main: u16,
    most: u32,
    /// What is in hand on the way from that one, and on any of the ways. Of the latter, what may have changed.
    from_main: Set,
    from_some: Set,
    from_changed: Set,
    /// If a loop is entered here, where it begins and ends and what is written in it. Else that is all.
    loop_start: usize,
    loop_end: usize,
    loop_writes: Set,
    /// Those that all ways here bring, and of these the ones that may have changed.
    comes: Set,
    changed: Set,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Seen {
    #[default]
    No,
    Open,
    Done,
}

impl Block {
    /// Those in hand at its end.
    fn has(&self) -> Set {
        (self.used | self.comes) & all_if(!self.border)
    }

    /// Of these, the ones that may have changed.
    fn changes(&self) -> Set {
        (self.defs | self.changed) & all_if(!self.border)
    }
}

/// In [`Block::main`]: what comes from outside of the region.
const NOBODY: u16 = u16::MAX;

#[derive(Clone, Debug, Default)]
struct Blocks {
    /// By their addresses, and behind them one that stands for a way that isn't there: so each has two. What is noted
    /// of that one is never asked for.
    all: Vec<Block>,
    /// The ways that some have beside these, and how often each is taken.
    ways: Vec<u16>,
    shares: Vec<u32>,
    /// If some stretches are cut, the number of the first block of each, and behind them that of none.
    firsts: Vec<u16>,
    /// Whether [`Block::fails`] says so of some.
    has_checks: bool,
}

impl Block {
    fn new(start: usize, end: usize, piece: bool) -> Block {
        Block {
            start,
            end,
            piece,
            main: NOBODY,
            loop_writes: !0,
            ..Block::default()
        }
    }
}

impl Blocks {
    fn real(&self) -> &[Block] {
        &self.all[..self.all.len() - 1]
    }

    /// The numbers of the blocks that one leads to beside its two.
    fn more(&self, block: usize) -> &[u16] {
        let Range { start, end } = self.all[block].more;
        &self.ways[start as usize..end as usize]
    }
}

/// What [`choose`] works with, kept from one unit to the next so that it takes no memory for each.
#[derive(Clone, Debug, Default)]
pub(crate) struct Buffers {
    blocks: Blocks,
    /// Blocks, each behind those that lead to it.
    order: Vec<u16>,
    /// The ways back.
    back: Vec<(u16, u16)>,
    /// The way to where the search is, each with how many of its ways on have been taken.
    way: Vec<(u16, u16)>,
    /// Of each loop, the first and the last block, and the one where it is entered.
    loops: Vec<(u16, u16, u16)>,
    /// Where each part begins and ends, and its [`Part::head`].
    ranges: Vec<(usize, usize, usize)>,
    /// Where parts between two borders may begin and end.
    cuts: Vec<usize>,
    parts: Vec<Part>,
    gains: Vec<u64>,
    /// The plan's homes, once they were asked for. All units that these are for have one plan.
    plan: Option<Homes>,
    /// Those of [`Maps`].
    homes: Vec<Homes>,
    part: Vec<u16>,
    fixed: Vec<u16>,
    states: Vec<Held>,
    leans: Vec<(u32, Set)>,
    ids: Vec<(Held, MapId)>,
}

impl Buffers {
    /// The choice is made, and the emitter needs memory of its own.
    fn empty(&mut self) {
        let Blocks {
            all,
            ways,
            shares,
            firsts,
            has_checks: _,
        } = &mut self.blocks;
        empty(firsts);
        empty(all);
        empty(ways);
        empty(shares);
        empty(&mut self.order);
        empty(&mut self.back);
        empty(&mut self.way);
        empty(&mut self.parts);
        empty(&mut self.loops);
        empty(&mut self.ranges);
        empty(&mut self.cuts);
        empty(&mut self.gains);
    }
}

/// Chooses the maps of a region that is entered at the step `entry`.
pub(crate) fn choose(
    region: &Region,
    entry: usize,
    plan: &RegisterMap,
    // The host registers of a unit's own that it has for something else, a bit for each.
    kept: u32,
    buffers: &mut Buffers,
) -> Maps {
    let steps = &region.steps[..];
    let mut maps = Maps::new(plan, steps, buffers);
    let branches_back = |(at, step): (usize, &Step)| step.to().is_some_and(|to| to <= at);
    if steps.len() < SMALL && !steps.iter().enumerate().any(branches_back) {
        return maps;
    }
    let has_few = maps.homes[usize::from(PLAN)].plan & VECTORS;
    let used = vectors_of(region);
    let lacks = lacks_homes(used, has_few);
    // SHA-512's rounds count on each instruction of a stretch.
    let cuts = lacks && steps.len() >= 2 * PIECE && region.rounds.is_none();
    let first = blocks(region, entry, cuts, &mut buffers.blocks);
    order(first, buffers);
    parts(steps.len(), buffers);
    let Buffers {
        blocks,
        order,
        back,
        parts,
        gains,
        ..
    } = buffers;
    frequencies(blocks, order, first, parts);
    let is_at_home = used & !has_few == 0;
    scan(blocks, parts, steps, all_if(!is_at_home) & VECTORS);
    flow(blocks, order, parts, back);
    count(blocks, parts, maps.homes[usize::from(PLAN)].plan);
    for at in 0..parts.len() {
        // A piece of a stretch goes on with the homes of the one before, but not with a loop's behind that.
        let before = at.checked_sub(1).filter(|&before| {
            let [before, part] = [before, at].map(|at| &parts[at]);
            let is_same = before.end == part.start && before.parent == part.parent;
            before.is_piece() && part.is_piece() && is_same
        });
        let around = parts[before.unwrap_or(parts[at].parent)].homes;
        let part = &parts[at];
        parts[at].carried = if part.is_piece() {
            parts[part.parent].carried
        } else if part.is_loop() && part.end - part.start <= TIGHT {
            part.first_home(
                blocks.all[part.head].wanted & part.writes & VECTORS,
                has_few,
            )
        } else {
            0
        };
        parts[at].homes = own(&parts[at], around, kept, &mut maps.homes, gains);
    }
    if maps.homes.len() != 1 {
        fix(&mut maps, blocks, parts);
    }
    buffers.empty();
    maps
}

/// Whether the registers are where the plan has them when this has been done, or as it is.
pub(crate) fn is_border(step: &Step) -> bool {
    match step.kind {
        Kind::Next | Kind::Jump | Kind::Cond => false,
        Kind::Call | Kind::Ret => true,
        Kind::JumpReg => step.switch.is_none(),
        Kind::Exception => is_system(&step.inst),
    }
}

/// Whether a host may go on in another unit from here, without a look at this one's rows.
pub(crate) fn is_system(inst: &Inst) -> bool {
    matches!(inst, Inst::Exc { op: ExcOp::Svc, .. } | Inst::Eret { .. })
}

/// Goes through each block once, and notes what doesn't depend on the ways to it.
/// Of the registers in `dear` a write counts as two uses. In the vCPU it is a store, of which a CPU does fewer in a cycle than loads, and what is
/// read behind it waits for it, where a read alone is a load that is part of the instruction.
fn scan(blocks: &mut Blocks, parts: &mut [Part], steps: &[Step], dear: Set) {
    let most = if dear == 0 { Sums::PAIRS } else { Sums::THREES };
    for block in &mut blocks.all {
        let own = &steps[block.start..block.end];
        let mut sums = Sums::default();
        let mut room = most;
        for step in own {
            if room == 0 {
                parts[block.part].add(take(&mut sums), [0; 2], block.often);
                room = most;
            }
            room -= 1;
            let (uses, defs) = (set(step.uses), set(step.defs));
            sums.add(uses, defs);
            if dear != 0 {
                sums.add(defs & dear, 0);
            }
            block.reads |= uses & !block.used;
            block.used |= uses | defs;
            block.defs |= defs;
        }
        block.sums = sums;
        debug_assert!(own.iter().rev().skip(1).all(|step| !is_border(step)));
    }
}

/// Finds what is in hand where each block begins. `back` are the ways back, from one block to another. What
/// they lead through is gone through twice, and what isn't settled by then costs a move too many.
fn flow(blocks: &mut Blocks, order: &[u16], parts: &mut [Part], back: &[(u16, u16)]) {
    // From the first place in the order that a way leads back to, to the last that one comes from.
    let place = |block: u16| order.iter().position(|&at| at == block);
    let first = back.iter().filter_map(|&(_, to)| place(to)).min();
    let last = back.iter().filter_map(|&(from, _)| place(from)).max();
    let loops = first.zip(last).map(|(first, last)| first..last + 1);
    backwards(blocks, order);
    if let Some(loops) = loops.clone() {
        backwards(blocks, &order[loops]);
    }
    let mut at = 0;
    for number in 1..parts.len() {
        if !parts[number].is_loop() {
            parts[number].writes = parts[parts[number].parent].writes;
            continue;
        }
        let part = &mut parts[number];
        while blocks.all[at].start != part.start {
            at += 1;
        }
        let inside = blocks.all[at..].iter().take_while(|b| b.start < part.end);
        let writes = inside.fold(0, |all, block| all | block.defs);
        let head = &mut blocks.all[part.head];
        (head.loop_start, head.loop_end) = (part.start, part.end);
        head.loop_writes = writes;
        part.writes = writes;
    }
    forwards(blocks, order);
    if let Some(loops) = loops {
        forwards(blocks, &order[loops.start..]);
    }
}

/// [`Block::wanted`] and [`Block::replaced`], from what the blocks behind it say.
fn backwards(blocks: &mut Blocks, order: &[u16]) {
    for &at in order.iter().rev() {
        let at = usize::from(at);
        let of = |to: u16| {
            let to = &blocks.all[usize::from(to)];
            (to.wanted, to.replaced)
        };
        let [(a, b), (c, d)] = blocks.all[at].to.map(of);
        let (mut wanted, mut replaced) = (a | c, b | d);
        for &to in blocks.more(at) {
            let (a, b) = of(to);
            (wanted, replaced) = (wanted | a, replaced | b);
        }
        let block = &mut blocks.all[at];
        // Behind a border nothing is in hand, so nothing goes through.
        let through = !block.used & all_if(!block.border);
        block.wanted = block.reads | wanted & through;
        block.replaced = block.defs & !block.reads | replaced & through;
    }
}

/// [`Block::comes`] and [`Block::changed`], from what the blocks before it leave.
fn forwards(blocks: &mut Blocks, order: &[u16]) {
    for &at in order {
        let block = &mut blocks.all[usize::from(at)];
        // One that is written next would be stored for nothing on the ways that have it, so it is worth a
        // load on those that don't.
        block.comes = block.from_some & block.wanted | block.from_main & block.replaced;
        block.changed = block.from_changed & block.comes;
        let (has, changed, start) = (block.has(), block.changes(), block.start);
        let (two, more) = (block.to, block.more.clone());
        let mut leave = |to: u16| {
            let to = &mut blocks.all[usize::from(to)];
            to.from_some |= has;
            let is_main = all_if(to.main == at);
            to.from_main = to.from_main & !is_main | has & is_main;
            // What a loop doesn't write is stored on the way in, not at each border in it.
            let is_inside = (to.loop_start <= start) & (start < to.loop_end);
            to.from_changed |= changed & (to.loop_writes | all_if(is_inside));
        };
        two.into_iter().for_each(&mut leave);
        for way in more {
            leave(blocks.ways[way as usize]);
        }
    }
}

/// Says for each step that needs it where the registers are.
fn fix(maps: &mut Maps, blocks: &Blocks, parts: &[Part]) {
    // Those inside others come behind them.
    for part in parts {
        maps.part[part.start..part.end].fill(part.homes);
    }
    let mut before = PLAN;
    for block in blocks.real() {
        let part = parts[block.part].homes;
        let to = block.to[1];
        let dies = (usize::from(to) != blocks.real().len()) & blocks.all[usize::from(to)].dies;
        let lean = (block.end as u32 - 1, parts[block.part].writes);
        push_if(&mut maps.leans, lean, block.cond & !dies);

        let homes = &maps.homes[usize::from(part)];
        let own = block.comes & homes.own;
        let held = Held {
            part,
            plan: homes.plan,
            own,
            changed: block.changed & own,
        };
        let fixed = &mut maps.fixed[block.start];
        let is_fixed = (*fixed != FREE) | (part != before);
        *fixed = select_unpredictable(is_fixed, maps.states.len() as u16, FREE);
        // Looking for one that is the same would take longer than they save.
        push_if(&mut maps.states, held, is_fixed);
        before = part;
    }
}

/// The vector registers that the region uses.
fn vectors_of(region: &Region) -> Set {
    let used = |all, step: &Step| all | step.uses.v | step.defs.v;
    Set::from(region.steps.iter().fold(0u32, used)) << 32
}

/// Whether there are more of them than the plan has homes for.
const fn lacks_homes(used: Set, homes: Set) -> bool {
    used.count_ones() > homes.count_ones()
}

/// Finds the blocks, and gives the number of the one that begins at `entry`.
fn blocks(region: &Region, entry: usize, cuts: bool, blocks: &mut Blocks) -> usize {
    let steps = &region.steps[..];
    let Blocks {
        all, ways, firsts, ..
    } = blocks;
    all.clear();
    ways.clear();
    firsts.clear();
    let number = &region.stretches.number[..];
    let mut start = 0;
    for stretch in &region.stretches.all {
        let end = stretch.last as usize + 1;
        push_if(firsts, all.len() as u16, cuts);
        while cuts && end - start >= 2 * PIECE {
            let next = start + PIECE;
            all.push(Block::new(replace(&mut start, next), next, true));
        }
        let is_last = firsts
            .last()
            .is_some_and(|&at| usize::from(at) != all.len());
        all.push(Block::new(replace(&mut start, end), end, is_last));
    }
    let none = all.len() as u16;
    push_if(firsts, none, cuts);
    // The first block of a stretch.
    let number = |step: usize| {
        let stretch = number[step];
        firsts.get(usize::from(stretch)).copied().unwrap_or(stretch)
    };
    let first = number(entry);
    // Whether the last one was a short call, and whether two such came one after the other: few units have that.
    let (mut is_short, mut has_rows) = (false, false);
    for (at, block) in all.iter_mut().enumerate() {
        let last = &steps[block.end - 1];
        let next = steps.get(block.end);
        let is_next = next.is_some_and(|next| next.word == last.word + 1);
        let next = if last.next && is_next {
            at as u16 + 1
        } else {
            none
        };
        let jump = number(last.jump_or(steps.len()));
        block.to = [next, jump];
        let first = ways.len() as u32;
        if let Some(switch) = last.switch {
            let targets = region.switches[usize::from(switch)].iter();
            ways.extend(targets.map(|&to| number(to as usize)));
        }
        block.more = first..ways.len() as u32;
        // What goes to a register's address, returns or raises an exception leaves in one way too.
        let brk = last.kind == Kind::Exception
            && matches!(
                last.inst,
                Inst::Undefined(_) | Inst::Exc { op: ExcOp::Brk, .. }
            );
        // A call that nothing comes behind doesn't come back.
        block.border = is_border(last);
        block.dies = brk || calls(last) && !is_next || last.aside;
        // Where a branch with known targets goes to another one is not worth a guess.
        let all = u32::from(last.next) + u32::from(last.jumps());
        let known = u32::from(next != none) + u32::from(jump != none);
        block.out = all
            .max(1)
            .saturating_sub(known + (block.more.end - block.more.start));
        (block.cond, block.went) = (last.kind == Kind::Cond, last.went);
        let was_short = is_short;
        is_short = calls(last) && block.end - block.start <= SHORT;
        has_rows |= was_short && is_short;
    }
    blocks.has_checks = has_rows && find_checks(steps, all);
    all.push(Block {
        dies: true,
        seen: Seen::Done,
        ..Block::default()
    });
    blocks.shares.clear();
    blocks.shares.resize(blocks.ways.len(), 0);
    usize::from(first)
}

/// Finds the calls that [checks](Block::fails) lead to, and says if there are some.
fn find_checks(steps: &[Step], all: &mut [Block]) -> bool {
    for at in 0..all.len() {
        let Block { cond, to, .. } = all[at];
        if cond && let Some(to) = all.get_mut(usize::from(to[1])) {
            to.checked = true;
        }
    }
    // Calls that a program makes one after the other look the same, but no branch leads to the second.
    let fails = |block: &Block| {
        block.checked && block.end - block.start <= SHORT && calls(&steps[block.end - 1])
    };
    let mut has_some = false;
    for at in 1..all.len() {
        if fails(&all[at - 1]) && fails(&all[at]) {
            (all[at - 1].fails, all[at].fails) = (true, true);
            has_some = true;
        }
    }
    has_some
}

fn calls(step: &Step) -> bool {
    step.kind == Kind::Call
}

/// Finds the blocks that `first` leads to, each behind those that lead to it, but for the ways back: from a
/// block to one that the way to it went through.
fn order(first: usize, buffers: &mut Buffers) {
    let Buffers {
        blocks,
        order,
        back,
        way,
        loops,
        ..
    } = buffers;
    order.clear();
    back.clear();
    loops.clear();
    way.clear();
    way.push((first as u16, 0));
    blocks.all[first].seen = Seen::Open;
    while let Some((at, taken)) = way.last_mut() {
        let (at, number) = (*at, usize::from(*taken));
        let block = &blocks.all[usize::from(at)];
        let to = match block.to.get(number) {
            Some(&to) => to,
            None => match blocks.more(usize::from(at)).get(number - 2) {
                Some(&to) => to,
                None => {
                    blocks.all[usize::from(at)].seen = Seen::Done;
                    order.push(at);
                    way.pop();
                    continue;
                }
            },
        };
        *taken += 1;
        let seen = &mut blocks.all[usize::from(to)].seen;
        match *seen {
            Seen::No => {
                *seen = Seen::Open;
                way.push((to, 0));
            }
            Seen::Open => {
                back.push((at, to));
                // One that is entered in its middle comes back there from what lies before.
                let (mut first, mut last) = (at.min(to), at.max(to));
                if at < to {
                    let round = way.iter().rev().map(|&(block, _)| block);
                    for block in round.take_while(|&block| block != to) {
                        (first, last) = (first.min(block), last.max(block));
                    }
                }
                loops.push((first, last, to));
            }
            Seen::Done => {}
        }
    }
    order.reverse();
}

/// Finds the parts, each behind the one around it, by their starts.
fn parts(len: usize, buffers: &mut Buffers) {
    let Buffers {
        blocks,
        parts,
        loops,
        ..
    } = buffers;
    parts.clear();
    parts.push(Part::new(0, len, NO_LOOP, 0));
    loops.sort_unstable_by_key(|&(first, last, _)| (first, Reverse(last)));
    let mut inner = 0;
    for &mut (first, last, head) in loops {
        let [first, last, head] = [first, last, head].map(usize::from);
        let (start, end) = (blocks.all[first].start, blocks.all[last].end);
        while parts[inner].end <= start {
            inner = parts[inner].parent;
        }
        if inner != 0 && parts[inner].start == start {
            // The same loop, by another way back.
            continue;
        }
        // One that begins inside another ends there too.
        let mut around = inner;
        while parts[around].end < end {
            parts[around].end = end;
            around = parts[around].parent;
        }
        parts.push(Part::new(start, end, head, inner));
        inner = parts.len() - 1;
    }
    between_borders(len, buffers);
}

/// Adds what lies between two borders. Of a loop with a border in it, the start and the end divide it as borders do, so each part is inside
/// another or beside it.
fn between_borders(len: usize, buffers: &mut Buffers) {
    let Buffers {
        blocks,
        parts,
        ranges,
        cuts,
        ..
    } = buffers;
    cuts.clear();
    for block in blocks.real() {
        push_if(cuts, block.end, block.border);
    }
    let borders = cuts.len();
    ranges.clear();
    for part in &parts[1..] {
        ranges.push((part.start, part.end, part.head));
        // The first border behind its start.
        let first = cuts[..borders].partition_point(|&border| border <= part.start);
        if cuts[..borders]
            .get(first)
            .is_some_and(|&border| border <= part.end)
        {
            cuts.extend([part.start, part.end]);
        }
    }
    cuts.extend([0, len]);
    cuts.sort_unstable();
    let loops = ranges.len();
    for ends in cuts.windows(2) {
        let own = (ends[0], ends[1]);
        let is_known = own == (0, len)
            || ranges[..loops]
                .iter()
                .any(|&(start, end, _)| (start, end) == own);
        if own.1 - own.0 >= FEW && !is_known {
            ranges.push((own.0, own.1, NO_LOOP));
        }
    }
    for block in blocks.real() {
        push_if(ranges, (block.start, block.end, OF_STRETCH), block.piece);
    }
    if ranges.len() == loops {
        return;
    }
    ranges.sort_unstable_by_key(|&(start, end, _)| (start, Reverse(end)));
    parts.truncate(1);
    let mut inner = 0;
    for &mut (start, end, head) in ranges {
        while parts[inner].end <= start {
            inner = parts[inner].parent;
        }
        debug_assert!(
            end <= parts[inner].end,
            "a part that ends behind the one around it"
        );
        parts.push(Part::new(start, end, head, inner));
        inner = parts.len() - 1;
    }
}

/// Fills in how often each block runs, and each part's ways in and out.
fn frequencies(blocks: &mut Blocks, order: &[u16], first: usize, parts: &mut [Part]) {
    let has_loops = parts.len() != 1;
    if has_loops {
        let (mut part, mut next) = (0, 1);
        let real = blocks.all.len() - 1;
        for block in &mut blocks.all[..real] {
            while parts[part].end <= block.start {
                part = parts[part].parent;
            }
            while parts
                .get(next)
                .is_some_and(|next| next.start == block.start)
            {
                part = next;
                next += 1;
            }
            block.part = part;
        }
        for (number, part) in parts.iter().enumerate().filter(|(_, part)| part.is_loop()) {
            let head = &mut blocks.all[part.head];
            let mut around = head.part;
            while around != 0 && !parts[around].is_loop() {
                around = parts[around].parent;
            }
            head.goes_round = around == number;
        }
    }
    for &at in order.iter().rev() {
        let at = usize::from(at);
        let Block {
            out, dies, to: two, ..
        } = blocks.all[at];
        let die = |to: u16| blocks.all[usize::from(to)].dies;
        let all_die = die(two[0]) & die(two[1]) && blocks.more(at).iter().all(|&to| die(to));
        blocks.all[at].dies = dies | (out == 0) & all_die;
    }
    let Blocks {
        all,
        ways,
        shares,
        has_checks,
        ..
    } = blocks;
    let all = &mut all[..];
    let none = all.len() - 1;
    (all[first].often, all[first].most) = (ONCE, ONCE);
    parts[all[first].part].plan = ONCE;
    for &number in order {
        let block = &mut all[usize::from(number)];
        // From here on, that it is done.
        block.seen = Seen::No;
        let turns = [1, TURNS][usize::from(block.goes_round)];
        block.often = (block.often * turns).clamp(1, MOST);
        let Block {
            start,
            to: two,
            out,
            cond,
            went,
            often,
            part,
            border,
            ..
        } = *block;
        let more = block.more.start as usize..block.more.end as usize;
        // Of the ways that it has, one that was seen to be taken when the other was not is the only one.
        let only = matches!(went, 1 | 2).then_some(usize::from(went == 2));
        let lives = |to: u16| u32::from(!all[usize::from(to)].dies);
        let (out, lives) = match only {
            None => {
                let more = ways[more.clone()].iter().map(|&to| lives(to));
                (out, lives(two[0]) + lives(two[1]) + more.sum::<u32>())
            }
            Some(way) => {
                let is_out = out != 0 && usize::from(two[way]) == none;
                (is_out.into(), lives(two[way]))
            }
        };
        // One of its two ways is a check that fails.
        let is_check = *has_checks && cond && went == 0 && out + lives == 2 && {
            let fails = |to: u16| {
                let to = &all[usize::from(to)];
                usize::from(!to.dies && to.fails)
            };
            let more = ways[more.clone()].iter().map(|&to| fails(to));
            fails(two[0]) + fails(two[1]) + more.sum::<usize>() == 1
        };
        // One leaves a loop and the unit, and the other stays in the loop: a compiler that makes traces as a program runs has such a guard
        // behind nearly every load and sum.
        let is_way_out = !is_check && cond && went == 0 && out == 1 && lives == 1 && {
            let mut around = part;
            while around != 0 && !parts[around].is_loop() {
                around = parts[around].parent;
            }
            let stays = |to: u16| parts[around].has(all[usize::from(to)].start);
            around != 0
                && two
                    .into_iter()
                    .any(|to| usize::from(to) != none && stays(to))
        };
        let [each, rare] = match out + lives {
            _ if is_check || is_way_out => [often - often / RARE, often / RARE],
            0 | 1 => [often; 2],
            2 => [often / 2; 2],
            all => [often / all; 2],
        };
        let gone = out * if is_way_out { rare } else { each };
        parts[part].plan += gone;
        all[usize::from(number)].leaves = gone;
        // Behind a border everything is as the plan has it, whatever part comes.
        let moves = u32::from(!border);
        let mut take = |to: u16| {
            let to = &mut all[usize::from(to)];
            // Each time round takes one of the ways, but a way out only the last.
            let mut share = [each, rare, 0, 0][usize::from(to.fails) | usize::from(to.dies) << 1];
            if to.part != part && share != 0 {
                let mut inner = part;
                while !parts[inner].has(to.start) {
                    if parts[inner].is_loop() {
                        share = (often / TURNS).min(share);
                    }
                    parts[inner].ways += share * moves;
                    inner = parts[inner].parent;
                }
                let mut into = to.part;
                while into != inner && !parts[into].has(start) {
                    parts[into].ways += share * moves;
                    into = parts[into].parent;
                }
            }
            // A loop's way back rather than the way in: a loop that matters goes round more often than it is taken to here.
            let weight = share << u32::from(to.seen == Seen::No);
            to.main = select_unpredictable(weight >= to.most, number, to.main);
            to.most = to.most.max(weight);
            to.often += share * u32::from(to.seen != Seen::No);
            share
        };
        let taken = match only {
            None => two.map(&mut take),
            Some(0) => [take(two[0]), 0],
            Some(_) => [0, take(two[1])],
        };
        for way in more {
            shares[way] = take(ways[way]);
        }
        all[usize::from(number)].shares = taken;
    }
}

/// Counts for the parts that this way leaves what of these registers has to be stored, and for those that it enters what has to be loaded.
fn cross(parts: &mut [Part], from: &Block, to: &Block, of: Set, share: u32) {
    let (stores, loads) = (from.changes() & to.changed & of, to.comes & from.has() & of);
    let mut add = |part: usize, registers: Set| {
        for at in members(registers) {
            parts[part].crosses[at] += share;
        }
        parts[part].parent
    };
    let (mut out, mut into) = (from.part, to.part);
    // Parts have the numbers of those around them before their own.
    while out != into {
        if out > into {
            out = add(out, stores);
        } else {
            into = add(into, loads);
        }
    }
}

/// Counts what depends on the ways to each block, and adds to each part what the ones inside it have. What is moved counts for those
/// registers alone that aren't in `plan`: [`exchange`] asks for no others.
fn count(blocks: &Blocks, parts: &mut [Part], plan: Set) {
    for block in blocks.real() {
        let (has, changed) = (block.has(), block.changes());
        // At a border it goes to the vCPU, wherever it was written.
        let stores = (block.defs | block.changed) & all_if(block.border);
        let loads = block.reads & !block.comes;
        let part = &mut parts[block.part];
        part.add(block.sums, [loads & !plan, stores & !plan], block.often);
        part.add_moves(changed & !plan & all_if(block.leaves != 0), block.leaves);
        let mut lead = |to: u16, share: u32| {
            let to = &blocks.all[usize::from(to)];
            let of = !plan & all_if(share != 0);
            let moves = to.comes & !has | changed & !to.changed;
            parts[block.part].add_moves(moves & of, share);
            if to.part != block.part && !block.border {
                cross(parts, block, to, of, share);
            }
        };
        lead(block.to[0], block.shares[0]);
        lead(block.to[1], block.shares[1]);
        for way in block.more.clone() {
            let way = way as usize;
            lead(blocks.ways[way], blocks.shares[way]);
        }
        let next = usize::from(block.to[0]);
        if block.border && next < blocks.real().len() {
            // It is left, and what comes behind it entered.
            parts[block.part].plan += block.often;
            parts[blocks.all[next].part].plan += block.often;
        }
    }
    for at in (1..parts.len()).rev() {
        let (before, rest) = parts.split_at_mut(at);
        let (part, around) = (&rest[0], &mut before[rest[0].parent]);
        for (all, counts) in around.counts.iter_mut().zip(part.counts) {
            *all += counts;
        }
        around.used |= part.used;
        around.plan += part.plan;
    }
}

/// The number of the homes for a part, from those around it.
fn own(part: &Part, around: u16, kept: u32, homes: &mut Vec<Homes>, gains: &mut Vec<u64>) -> u16 {
    let from = &homes[usize::from(around)];
    if part.used & !(from.own | from.plan) == 0 {
        return around;
    }
    let mut own = from.clone();
    let plan = &homes[usize::from(PLAN)];
    let mut any = false;
    let classes = [!VECTORS, VECTORS];
    for &class in &classes[usize::from(part.is_piece())..] {
        any |= exchange(part, &mut own, plan, class, kept, gains);
    }
    if !any {
        return around;
    }
    homes.push(own);
    homes.len() as u16 - 1
}

/// Who has the host registers of a class, and what each loses without.
struct Hosts {
    taken: u32,
    loss: [u32; 32],
    who: [u8; 32],
}

impl Hosts {
    fn give(&mut self, host: u8, loss: u32, who: usize) {
        let at = usize::from(host);
        self.taken |= 1 << host;
        (self.loss[at], self.who[at]) = (loss, who as u8);
    }

    /// The one whose loss is the least, the first of several.
    fn least(&self) -> Option<u8> {
        let all = members(self.taken.into());
        all.min_by_key(|&host| self.loss[host])
            .map(|host| host as u8)
    }
}

/// Gives host registers to those of a class that gain most. False: to none.
fn exchange(
    part: &Part,
    own: &mut Homes,
    plan: &Homes,
    class: Set,
    kept: u32,
    gains: &mut Vec<u64>,
) -> bool {
    let uses = |at: usize| {
        let weight = if part.carried >> at & 1 != 0 {
            CARRIED
        } else {
            1
        };
        part.uses(at).saturating_mul(weight)
    };
    let gain = |at: usize| uses(at).saturating_sub(part.moves(at));
    // One that has none around the part comes in and goes out besides.
    let gain_alone = |at: usize| gain(at).saturating_sub(part.crosses[at]);
    // What one that has a home loses without it: its uses, and the moves out and in at each border, or at
    // the ways in and out of the part.
    let loss = |at: usize, in_plan: bool| {
        if in_plan {
            uses(at).saturating_add(part.ways).saturating_add(part.plan)
        } else {
            gain(at).saturating_add(part.crosses[at])
        }
    };
    let held = (own.own | own.plan) & class;
    // The one that gains most comes last, and of two that are as good the first one.
    gains.clear();
    for at in members(part.used & !held & class) {
        let gain = if plan.host(at).is_some() {
            uses(at)
        } else {
            gain_alone(at)
        };
        if gain != 0 {
            gains.push(u64::from(gain) << 6 | (63 - at as u64));
        }
    }
    if gains.is_empty() {
        return false;
    }
    gains.sort_unstable();
    let mut hosts = Hosts {
        taken: 0,
        loss: [0; 32],
        who: [0; 32],
    };
    for at in members(held) {
        if let Some(host) = own.host(at) {
            hosts.give(host, loss(at, own.plan >> at & 1 != 0), at);
        }
    }
    let free = |taken: u32| {
        let mut free = OWN.into_iter().filter(|_| class != VECTORS);
        free.find(|&host| (taken | kept) >> host & 1 == 0)
    };
    let mut any = false;
    let mut full = false;
    for &gain in gains.iter().rev() {
        let (gains, new) = ((gain >> 6) as u32, 63 - (gain & 63) as usize);
        // One that the plan has at home goes there or nowhere.
        let only = plan.host(new);
        let host = match only {
            Some(host) => host,
            None if full => continue,
            None => {
                let Some(host) = free(hosts.taken).or_else(|| hosts.least()) else {
                    break;
                };
                host
            }
        };
        if hosts.taken >> host & 1 != 0 {
            let old = usize::from(hosts.who[usize::from(host)]);
            if gains <= hosts.loss[usize::from(host)] {
                // Those that come later gain less.
                full |= only.is_none();
                continue;
            }
            own.of[old] = plan.of[old];
            own.own &= !(1 << old);
            own.plan &= !(1 << old);
        }
        own.of[new] = host;
        if only.is_some() {
            own.plan |= 1 << new;
        } else {
            own.own |= 1 << new;
        }
        hosts.give(host, loss(new, only.is_some()), new);
        any = true;
    }
    any
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use state::{Features, Plan};
    use unit::{Ctx, NoPeek};

    use super::*;
    use crate::region::{self, region};

    const RET: u32 = 0xd65f_03c0;
    /// `add x4, x5, x6`: none of them is in a host register by the plan.
    const ADD: u32 = 0x8b06_00a4;
    /// `cbnz x4, .` and `b .`, by so many words.
    const fn cbnz(words: i32) -> u32 {
        0xb500_0004 | (words as u32 & 0x7_ffff) << 5
    }
    const fn b(words: i32) -> u32 {
        0x1400_0000 | words as u32 & 0x03ff_ffff
    }

    fn reach(code: &[u32]) -> Region {
        let buffers = &mut region::Buffers::default();
        region(
            code,
            0,
            400,
            Ctx(0),
            [&unit::Words::NONE; 2],
            &mut NoPeek,
            buffers,
        )
    }

    /// The blocks and the parts.
    fn parted(code: &[u32]) -> (Blocks, Vec<Part>) {
        parted_region(&reach(code))
    }

    fn parted_region(region: &Region) -> (Blocks, Vec<Part>) {
        let mut buffers = Buffers::default();
        let first = blocks(region, 0, false, &mut buffers.blocks);
        order(first, &mut buffers);
        parts(region.steps.len(), &mut buffers);
        let Buffers {
            mut blocks,
            order,
            mut parts,
            ..
        } = buffers;
        frequencies(&mut blocks, &order, first, &mut parts);
        (blocks, parts)
    }

    fn found(code: &[u32]) -> Vec<(usize, usize, usize)> {
        let (_, parts) = parted(code);
        parts.iter().map(|p| (p.start, p.end, p.parent)).collect()
    }

    fn often(code: &[u32]) -> Vec<(usize, u32)> {
        let (blocks, _) = parted(code);
        blocks.real().iter().map(|b| (b.start, b.often)).collect()
    }

    #[test]
    fn a_loop_keeps_what_it_uses_in_host_registers() {
        let code = [ADD, ADD, ADD, ADD, cbnz(-3), RET];
        let plan = Plan::new(Features::default()).map;
        let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
        let there = maps.fixed(1).unwrap();
        for used in [4, 5, 6] {
            assert!(maps.host(&there, used).is_some(), "x{used}");
        }
        assert_eq!(
            there.changed,
            1 << 4,
            "x4 alone is written, and is not stored each time round"
        );
    }

    /// A sum over two tables as an engine for JavaScript makes it: a check of each sum and of each index leads out, to a call that
    /// ends the function's fast code.
    #[test]
    fn a_loop_with_checks_keeps_its_counter_in_a_host_register() {
        /// `b.vs .` and `b.hs .`, by so many words.
        const fn vs(words: u32) -> u32 {
            0x5400_0006 | words << 5
        }
        const fn hs(words: u32) -> u32 {
            0x5400_0002 | words << 5
        }
        const LOOP: [u32; 18] = [
            0x2b06_00aa, // adds w10, w5, w6
            vs(17),
            0x6b07_015f, // cmp w10, w7
            hs(16),
            0xb86a_586b, // ldr w11, [x3, w10, uxtw #2]
            0x2b0c_00aa, // adds w10, w5, w12
            vs(14),
            0x6b07_015f, // cmp w10, w7
            hs(13),
            0xb86a_588d, // ldr w13, [x4, w10, uxtw #2]
            0x2b0d_016b, // adds w11, w11, w13
            vs(11),
            0x0b0b_01ce, // add w14, w14, w11
            0x1100_04a5, // add w5, w5, #1
            0x7101_80bf, // cmp w5, #96
            0x54ff_fe2b, // b.lt to the first
            RET,
            RET,
        ];
        let mut code = LOOP.to_vec();
        code.extend([CALL; 5]);
        for plan in [Plan::new, Plan::for_macos] {
            let plan = plan(Features::default()).map;
            let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
            let there = maps.fixed(0).unwrap();
            // And what is made anew in each turn isn't stored for the next one either.
            for (used, what) in [(5, "counter"), (14, "sum"), (10, "index"), (11, "element")] {
                assert!(maps.host(&there, used).is_some(), "the {what} is in memory");
                let is_kept = (there.plan | there.changed) >> used & 1 != 0;
                assert!(is_kept, "the {what} is stored each time round");
            }
        }
        // Its end is reached nearly as often as its start, though five ways lead out before.
        let runs = often(&code);
        assert!(runs[5].1 > TURNS * ONCE * 2 / 3, "{runs:?}");
        // Two calls that a program makes one behind the other are no such place.
        let runs = often(&[cbnz(3), ADD, RET, CALL, CALL, RET]);
        assert_eq!(runs[2], (3, ONCE / 2));
    }

    #[test]
    fn a_branch_that_was_seen_goes_where_it_went() {
        let code = [ADD, cbnz(3), ADD, RET, ADD, RET];
        // Whether it went on, and whether to its target.
        let often = |went: [bool; 2]| {
            let mut seen = [unit::Words::NONE; 2];
            for (seen, _) in seen.iter_mut().zip(went).filter(|(_, went)| *went) {
                seen.add(1);
            }
            let mut region = reach(&code);
            region.put_aside([&seen[0], &seen[1]], &mut region::Buffers::default());
            let (blocks, _) = parted_region(&region);
            [blocks.all[1].often, blocks.all[2].often]
        };
        assert_eq!(often([false, false]), [ONCE / 2; 2]);
        assert_eq!(often([true, true]), [ONCE / 2; 2]);
        assert_eq!(often([true, false]), [ONCE, 1]);
        assert_eq!(often([false, true]), [1, ONCE]);
    }

    /// A loop with its condition behind the rest, where it is entered.
    const ENTERED_AT_ITS_END: [u32; 7] = [b(4), ADD, ADD, ADD, ADD, cbnz(-4), RET];

    #[test]
    fn a_loop_that_is_entered_at_its_end_is_a_part_like_others() {
        assert_eq!(found(&ENTERED_AT_ITS_END), [(0, 7, 0), (1, 6, 0)]);
        // Where it is entered comes once more than the rest.
        let runs = [(0, 1), (1, 1), (4, TURNS), (6, 1)];
        let runs = runs.map(|(at, runs)| (at, runs * ONCE));
        assert_eq!(often(&ENTERED_AT_ITS_END), runs);
        let plan = Plan::new(Features::default()).map;
        let maps = choose(
            &reach(&ENTERED_AT_ITS_END),
            0,
            &plan,
            0,
            &mut Buffers::default(),
        );
        for start in [1, 4] {
            let there = maps.fixed(start).unwrap();
            for used in [4, 5, 6] {
                assert!(maps.host(&there, used).is_some(), "x{used} at {start}");
            }
        }
    }

    #[test]
    fn a_loop_entered_in_its_middle_that_holds_another_is_around_it() {
        // Into the middle, and there a loop of one block; then back to the first ADD.
        let code = [b(2), ADD, ADD, cbnz(-1), ADD, cbnz(-4), RET];
        assert_eq!(found(&code), [(0, 7, 0), (1, 6, 0), (2, 4, 1)]);
    }

    #[test]
    fn what_a_loop_with_a_call_only_reads_is_stored_before_it() {
        /// `mov x5, x0`, `bl` far away, and `add x4, x4, x5`.
        const CODE: [u32; 7] = [
            0xaa00_03e5,
            0x8b05_0084,
            0x9400_1000,
            0x8b05_0084,
            cbnz(-3),
            ADD,
            RET,
        ];
        let plan = Plan::new(Features::default()).map;
        let maps = choose(&reach(&CODE), 0, &plan, 0, &mut Buffers::default());
        let there = maps.fixed(1).unwrap();
        assert_eq!(there.own >> 4 & 0b11, 0b11, "both are in hand");
        assert_eq!(there.changed >> 4 & 0b11, 0b01);
    }

    #[test]
    fn a_block_behind_the_end_that_branches_back_is_no_loop() {
        // CBNZ to the last ADD, which goes back to behind the CBNZ.
        assert_eq!(
            found(&[ADD, cbnz(4), ADD, ADD, RET, ADD, b(-4)]),
            [(0, 7, 0)]
        );
    }

    /// `add x9, x10, x11`, and `bl` far away.
    const OTHER: u32 = 0x8b0b_0149;
    const CALL: u32 = 0x9400_1000;

    #[test]
    fn what_lies_between_two_calls_has_homes_of_its_own() {
        let mut code = [[ADD; 15], [OTHER; 15], [ADD; 15]]
            .map(|few| [&few[..], &[CALL]].concat())
            .concat();
        code.push(RET);
        assert_eq!(
            found(&code),
            [(0, 49, 0), (0, 16, 0), (16, 32, 0), (32, 48, 0)]
        );
        let plan = Plan::new(Features::default()).map;
        let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
        for (from, registers) in [(0, [4, 5, 6]), (16, [9, 10, 11]), (32, [4, 5, 6])] {
            for register in registers {
                assert!(
                    maps.own_host(from, register).is_some(),
                    "x{register} at {from}"
                );
            }
        }
        // Nothing is moved from one to the next: a call finds all where the plan has it.
        for from in [16, 32] {
            assert_eq!(maps.fixed(from).unwrap().own, 0);
        }
    }

    /// `add v.4s` of 13 vector registers from `first` on, each written from the two behind it.
    fn vectors(first: u32, count: usize) -> Vec<u32> {
        let of = |at: u32| first + at % 13;
        let word = |at: u32| 0x4ea0_8400 | of(at + 2) << 16 | of(at + 1) << 5 | of(at);
        (0..count as u32).map(word).collect()
    }

    #[test]
    fn a_long_stretch_gives_homes_to_the_vectors_that_each_piece_uses() {
        let few = PIECE as u32;
        let code = [vectors(0, PIECE), vectors(19, 2 * PIECE), vec![RET]].concat();
        let region = reach(&code);
        let choose = |features| {
            let plan = Plan::new(features).map;
            choose(&region, 0, &plan, 0, &mut Buffers::default())
        };
        let maps = choose(Features::default());
        for (from, first) in [(0, 0), (few, 19), (2 * few, 19)] {
            let at_home = |at: &usize| maps.own_host(from as usize, 32 + at).is_some();
            assert_eq!((first..first + 13).filter(at_home).count(), 13, "{from}");
        }
        // There are more homes than it uses.
        let homes = choose(Features::AVX512).homes[usize::from(PLAN)].plan & VECTORS;
        assert!(!lacks_homes(vectors_of(&region), homes));
    }

    /// Those that have a home in the part of the first step.
    fn at_home(maps: &Maps) -> Set {
        let homes = &maps.homes[usize::from(maps.part[0])];
        homes.own | homes.plan
    }

    /// A sum in memory would make each turn wait for the one before to come back from there, and a factor in memory makes nobody wait.
    #[test]
    fn a_sum_that_goes_round_a_tight_loop_is_at_home_before_factors_that_are_used_more_often() {
        // fmla v0.4s, v2.4s, v3.4s; eor v1.16b of two of 14 others, each of which is read three times; and cbnz.
        let others: Vec<u32> = (2..8).chain(16..24).collect();
        let mut code = vec![0x4e20_cc00 | 3 << 16 | 2 << 5];
        code.extend((0..21).map(|at| {
            let [n, m] = [at * 2, at * 2 + 1].map(|at: usize| others[at % others.len()]);
            0x6e20_1c01 | m << 16 | n << 5
        }));
        code.extend([cbnz(-(code.len() as i32)), RET]);
        let plan = Plan::new(Features::default()).map;
        let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
        let home = at_home(&maps);
        assert!(home >> 32 & 1 != 0);
        assert!(others.iter().any(|other| home >> (32 + other) & 1 == 0));
    }

    /// What a compiler makes that follows a program as it runs: behind each sum of integers a guard leaves the loop for code that is not in
    /// the unit, and nearly none is ever taken.
    #[test]
    fn a_trace_with_guards_has_homes_for_all_that_goes_round() {
        /// `b.vs .`, by more words than there are.
        const AWAY: u32 = 0x5400_0006 | 1 << 15 << 5;
        // adds w5, w5, #1 and a guard, five times; scvtf d14, w5; fmul d14, d14, d13; fadd d15, d14, d15; and cbnz.
        let mut code = [0x3100_04a5, AWAY].repeat(5);
        code.extend([0x1e62_00ae, 0x1e6d_09ce, 0x1e6f_29cf]);
        code.extend([cbnz(-(code.len() as i32)), RET]);
        for features in [Features::default(), Features::AVX512] {
            let plan = Plan::new(features).map;
            let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
            let home = at_home(&maps);
            for (used, what) in [(5, "counter"), (32 + 15, "sum"), (32 + 14, "product")] {
                assert!(
                    home >> used & 1 != 0,
                    "the {what} is in memory: {features:?}"
                );
            }
        }
    }

    /// So many rows of input by eight columns of weights: 2 sums for each row, 1 register of input, which is read by lanes, and 2 of weights.
    fn matrices(rows: u32) -> Vec<u32> {
        let sum = |at: u32| if at < 8 { at } else { at + 8 };
        let input = |row: u32| if row < 5 { 28 - row } else { row + 3 };
        let mut code: Vec<u32> = (0..rows)
            .map(|row| 0x3dc0_0000 | row << 10 | input(row))
            .collect();
        for lane in 0..4 {
            // ldp q29, q30, [x1]; and fmla by the lane.
            code.push(0xad40_0000 | 30 << 10 | 1 << 5 | 29);
            for at in 0..2 * rows {
                let lane = (lane & 1) << 21 | (lane >> 1) << 11;
                code.push(0x4f80_1000 | lane | input(at / 2) << 16 | (29 + at % 2) << 5 | sum(at));
            }
        }
        code.extend([cbnz(-(code.len() as i32)), RET]);
        code
    }

    /// With 12 sums at home there is one home left for 8 others, which are read 96 times a turn: from memory all of that took longer than
    /// the way of two sums through it.
    #[test]
    fn sums_come_first_only_where_they_leave_enough_homes_for_what_is_added() {
        let away = |rows: u32| {
            let code = matrices(rows);
            let plan = Plan::new(Features::default()).map;
            let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
            let home = |register: u32| at_home(&maps) >> (32 + register) & 1 != 0;
            let sums = (0..2 * rows).map(|at| if at < 8 { at } else { at + 8 });
            let out = sums.filter(|&sum| !home(sum)).count();
            let weights = [29, 30].map(home);
            (out, weights)
        };
        assert_eq!(away(4), (0, [true; 2]));
        let (out, weights) = away(6);
        assert!(out > 0);
        assert_eq!(weights, [true; 2]);
    }

    /// Of 16 sums, each read and written four times a turn, and 8 rows of input, each read eight times and written once: as many accesses, but
    /// the input's are nearly all loads.
    #[test]
    fn what_is_written_often_is_at_home_before_what_is_read_as_often() {
        let code = matrices(8);
        assert!(code.len() > TIGHT);
        let plan = Plan::new(Features::default()).map;
        let home = at_home(&choose(&reach(&code), 0, &plan, 0, &mut Buffers::default())) >> 32;
        // V8 to V10 and V24 to V28 have the input.
        assert_eq!(home & 0x1f00_0700, 0, "input: {home:#x}");
        assert_eq!((home & 0xff_00ff).count_ones(), 11, "sums: {home:#x}");
    }

    #[test]
    fn a_long_stretch_behind_a_loop_does_not_have_the_loops_homes() {
        // The loop uses other general registers than what is around it, and those there more often.
        let mut code = vec![ADD; 2];
        code.push(OTHER);
        code.extend(vectors(19, 2 * PIECE));
        code.push(cbnz(-(2 * PIECE as i32 + 1)));
        let behind = code.len();
        code.extend([&[ADD; 60][..], &vectors(19, 2 * PIECE), &[RET]].concat());
        let plan = Plan::new(Features::default()).map;
        let maps = choose(&reach(&code), 0, &plan, 0, &mut Buffers::default());
        let general =
            |from| -> Vec<Option<u8>> { (0..32).map(|at| maps.own_host(from, at)).collect() };
        assert_ne!(general(behind - 1), general(0));
        for from in behind..code.len() {
            assert_eq!(general(from), general(0), "{from}");
        }
    }

    #[test]
    fn a_loop_with_a_call_is_divided_and_one_without_is_not() {
        let around = [cbnz(-8), RET];
        let code =
            |inside: u32| [&[ADD, ADD, ADD, ADD][..], &[inside], &[ADD; 3], &around].concat();
        assert_eq!(found(&code(ADD)), [(0, 10, 0), (0, 9, 0)]);
        // What is left of it behind the call is too little for a part.
        assert_eq!(found(&code(CALL)), [(0, 10, 0), (0, 9, 0)]);
        let long = [&[ADD; 15][..], &[CALL], &[OTHER; 16], &[cbnz(-32), RET]].concat();
        assert_eq!(
            found(&long),
            [(0, 34, 0), (0, 33, 0), (0, 16, 1), (16, 33, 1)]
        );
        // The loop goes round twice, though a part begins with it.
        assert_eq!(often(&long)[0], (0, TURNS * ONCE));
    }

    #[test]
    fn a_loop_in_a_loop_is_a_part_of_its_own() {
        let code = [ADD, ADD, ADD, cbnz(-1), cbnz(-3), RET];
        assert_eq!(found(&code), [(0, 6, 0), (1, 5, 0), (2, 4, 1)]);
        let runs = [(0, 1), (1, TURNS), (2, TURNS * TURNS), (4, TURNS), (5, 1)];
        assert_eq!(often(&code), runs.map(|(at, runs)| (at, runs * ONCE)));
        let (_, parts) = parted(&code);
        // Into it and out of it.
        let ways: Vec<_> = parts
            .iter()
            .map(|p| (p.ways / ONCE, p.plan / ONCE))
            .collect();
        assert_eq!(ways, [(0, 2), (2, 0), (2 * TURNS, 0)]);
    }

    #[test]
    fn what_ends_in_a_panic_hardly_ever_runs() {
        const BRK: u32 = 0xd420_0020;
        let code = [cbnz(3), ADD, RET, ADD, BRK];
        assert_eq!(often(&code), [(0, ONCE), (1, ONCE), (3, 1)]);
        assert_eq!(often(&[cbnz(3), ADD, RET, ADD, RET])[2], (3, ONCE / 2));
    }
}
