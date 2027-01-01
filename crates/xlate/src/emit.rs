//! What every emitter works with: the ARM registers' places, the flags, and the rows of the side table.
//!
//! An emitter turns one ARM instruction, or a few fused into one, into host code. It keeps to one
//! order: first all accesses to guest memory, then destinations, then write-back; so a fault finds the
//! state from before the instruction. Everything else about exact state is done here.
//!
//! **Flags** stay in EFLAGS from the instruction that sets them to the ones that read them, and
//! emitters need not care: when one turns out to overwrite flags that are still to be read, its code is
//! taken back, the flags are saved, and it is emitted again. Flags that are overwritten before anything
//! reads them are not kept, so an instruction that faults in between shows old ones.

#[cfg(feature = "better")]
mod alone;
mod search;
mod undo;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::Cell;
use core::mem::{offset_of, take};
use core::ops::Range;
use core::sync::atomic::AtomicU64;

use a64::{Cond, Inst, Reg, Shift, Size, V};
use state::{Cpu, Plan, Vcpu, Work, host, wide};
use unit::{Ctx, EntryPoint, Exit, FlagsAt, Low, MapId, Reloc, Row, Stub, Unit};

use crate::asm::{self, Alu, Asm, Cc, Gpr, Mark, Mem, Moves, Near, RAX, RCX, RDX, Rm, Width, Xmm};
use crate::emptied;
use crate::lone::{self, Lows};
use crate::maker::base;
use crate::maps::{self, Held, Maps, Set, choose, is_border, is_system, members};
use crate::memory::Tested;
use crate::region::{Kind, Pair, Region, Step, is_users};
use crate::system::SWITCHED;
use crate::vector::Zeros;
use crate::vector::rounds::Rounds;
#[cfg(feature = "better")]
pub(crate) use alone::{Alone, Made};
use undo::Undo;

/// [`Row::commit`] of an instruction that may always be started again.
pub(crate) const NEVER: u16 = u16::MAX;

/// [`Row::len`] of so many instructions. It has room for the most that end in a branch, which is what it is asked for.
fn row_length(instructions: u16) -> u8 {
    instructions.min(u8::MAX.into()) as u8
}

/// A vector register's place in a [`Set`].
const fn vector_bit(register: V) -> Set {
    1 << (32 + register.0)
}

/// What EFLAGS says about NZCV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// After a subtraction: CF is the inverse of C.
    Borrow,
    /// After an addition.
    Carry,
    /// After AND: C and V are 0, and so are CF and OF.
    Logic,
    /// After `ucomisd`, with the operands exchanged or not.
    Compare { swapped: bool },
}

/// How to tell from EFLAGS whether an ARM condition holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Test {
    Always,
    Never,
    One(Cc),
    Both(Cc, Cc),
    Either(Cc, Cc),
}

impl Test {
    pub(crate) fn not(self) -> Test {
        match self {
            Test::Always => Test::Never,
            Test::Never => Test::Always,
            Test::One(a) => Test::One(a.not()),
            Test::Both(a, b) => Test::Either(a.not(), b.not()),
            Test::Either(a, b) => Test::Both(a.not(), b.not()),
        }
    }
}

/// This instruction, in this form, is not translated here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Uncovered;

/// What an emitter returns.
pub(crate) type Done = Result<(), Uncovered>;

/// Has one of the emitters do an instruction.
pub(crate) type Emit = fn(&mut Emitter<'_>, &Inst) -> Done;

/// Where flags are at some point.
#[derive(Clone, Copy, Debug)]
struct Flags {
    /// In EFLAGS, like this.
    host: Option<Form>,
    /// In `Cpu.flags`. Neither: nothing reads them any more.
    saved: bool,
}

impl Flags {
    const SAVED: Flags = Flags {
        host: None,
        saved: true,
    };

    /// Whether whoever expects them in memory finds them there, or nobody does.
    fn are_saved(self) -> bool {
        self.saved || self.host.is_none()
    }

    fn at(self) -> FlagsAt {
        match self.host {
            Some(form) if !self.saved => match form {
                Form::Borrow => FlagsAt::Borrow,
                Form::Carry => FlagsAt::Carry,
                Form::Logic => FlagsAt::Logic,
                Form::Compare { swapped } => FlagsAt::FpCompare { swapped },
            },
            _ => FlagsAt::Saved,
        }
    }
}

/// What later rows count on of a register that one has written.
#[derive(Default)]
struct Cleared {
    at: u32,
    last: [Cell<Option<u32>>; 2],
}

/// Everything to take back when an instruction is emitted again, beside [`Emitter::zeros`] and [`Emitter::tested`], which know it themselves.
struct Before {
    asm: Mark,
    flags: Flags,
    now: Held,
    gains: Set,
    relocs: usize,
    exits: usize,
    cold: usize,
    rows: usize,
    /// To compare with what those two know.
    #[cfg(debug_assertions)]
    known: (Zeros, Tested),
}

/// A branch to one of several places in the unit.
#[derive(Debug)]
struct Switch {
    /// Its number in [`Region::switches`].
    number: usize,
    /// Where the registers are there.
    map: Held,
    word: u32,
    /// The ARM register that says where to.
    register: Reg,
    /// The first word in its table.
    first: u32,
    /// The jump for an address that is not in the table.
    other: Near,
    /// Where the distance to the table goes.
    table: Near,
}

/// Code for the end of the unit, off the way that is taken most.
#[derive(Clone, Copy, Debug)]
struct Cold {
    /// The jump or call that goes there.
    from: Near,
    to: Away,
    /// The step it belongs to, or of several done together the one that is not done yet.
    at: usize,
    /// Its instruction.
    word: u32,
    /// Whether that instruction has changed something by then.
    changed: bool,
    /// Where the registers and the flags are by then.
    map: Held,
    /// Where the registers are behind the instruction, if the way comes back there.
    then: Option<Held>,
    flags: Flags,
    /// Whether the pages of programs are open by then.
    open: bool,
    /// The NZCV that this way brings in place of those, to the instruction at a word.
    brings: Option<(u8, u32)>,
}

/// A way out of the unit.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Away {
    /// To an ARM word, counted from the request's first, that is not in the unit.
    Word(i64),
    /// To the step with this number, which wants registers or flags elsewhere.
    Step(usize),
    /// To the ARM address in this register.
    Address(Gpr),
    /// The same with the address in `rax`, from a displacement that is aligned for a [`Reloc::Site`].
    Site,
    /// To a stub that does the instruction, then back into the unit at this position. 0 is for what
    /// follows the instruction.
    Through(Stub, u32),
    /// To a stub that does the instruction, after which the vCPU goes on through a lookup.
    For(Stub),
    /// To the runtime, which does the branch at this word to the address in this register, not where the unit was made for. True: it
    /// was made for none, and the next one is to be made now.
    Moved(u32, Gpr, bool),
    /// To the runtime, which does the access by hand, and then to the next instruction by a way out. But if a unit has
    /// written a register of the page tables since the host last followed them, as [`Away::Tables`].
    ByHand(Option<u32>),
    /// To the runtime, which does the instruction, that accesses nothing, and then to the next one by a way out.
    Operate,
    /// Has the host follow the page tables, and then back into the same instruction at this position, where nothing has been
    /// done yet and no scratch register holds anything.
    Tables(u32),
    /// To these two registers from the vector register that has a pair whole, as they have something else, and back into the same row
    /// at this position.
    Whole(u32, [Gpr; 2]),
    /// An atomic access of this many bytes and one at an address that is no multiple of its size: it faults if it is not inside 16
    /// aligned bytes, and else goes back into the same row at this position. Uses `rdx`.
    Unaligned { at: Gpr, last: i32, back: u32 },
    /// To other code for the instruction, the step with this number, and back to what follows it.
    Again(usize, u32),
    /// Into the middle of the same row at this position, with this NZCV in EFLAGS. See
    /// [`Emitter::land_with_flags`].
    Flags(u8, u32),
}

/// What an [`Emitter`] works with, kept from one unit to the next so that it takes no memory for each.
#[derive(Clone, Debug, Default)]
pub(crate) struct Buffers {
    asm: asm::Buffers,
    maps: maps::Buffers,
    places: Vec<Option<u32>>,
    doors: Vec<(usize, u32)>,
    jumps: Vec<(Near, usize)>,
    cold: Vec<Cold>,
    written: Vec<(V, u32, u32)>,
}

pub(crate) struct Emitter<'a> {
    pub(crate) asm: Asm,
    pub(crate) plan: &'a Plan,
    pub(crate) ctx: Ctx,
    region: &'a Region,
    /// The region's.
    steps: &'a [Step],
    /// The step that is being emitted.
    at: usize,
    /// The step the region is entered at.
    entry: usize,
    /// Whether the steps that stand [aside](Step::aside) are being emitted, and not those before them.
    aside: bool,
    /// Where the branch leads that is being emitted, if that is what comes next. Behind the branch are steps that stand aside or, where
    /// it is among those, that don't: if it is one that goes there at times, a jump leads to them.
    turned: Option<usize>,
    /// How many ARM instructions it has taken in.
    fused: u16,
    /// How many of them are done where the code is now, with the registers and flags they leave.
    done: u8,
    /// How many of them have their code in a row already.
    rowed: u8,
    maps: Maps,
    /// Where the registers are.
    now: Held,
    /// Those that the instruction writes and that have a home for it which is free: they are there once
    /// [`Emitter::write`] has been told of them.
    gains: Set,
    flags: Flags,
    /// Whether the pages of programs are open to EL1, whatever PAN says.
    open: bool,
    /// What is known of the vector registers.
    pub(crate) zeros: Undo<Zeros>,
    /// [`Zeros::is_any`], as it was at the start of the last row that has an instruction.
    knows_zeros: bool,
    /// The word that the unit's rounds of SHA-512 begin with, or one that no instruction has.
    rounds_at: u32,
    /// For each step, or none, what the ways to it say of them.
    lows: Vec<Lows>,
    /// [`Unit::low`].
    low: Cell<Lows>,
    /// For each register the row that wrote it last, and the last row that counts on its zeros from 32 or 64 on because that left them.
    cleared: [Cleared; 32],
    /// Which of [`Cpu::qc`] the next saturating instruction adds to.
    pub(crate) next_qc: usize,
    /// Each write of a vector register, with the row of the one before it and its own.
    written: Vec<(V, u32, u32)>,
    /// The words whose addresses may have a tag, and a bit for each base register that such an address was
    /// made with.
    tagged: &'a [u16],
    tagged_bases: u32,
    /// The branch that the instruction before it has done, unless that was done by hand.
    passed_by: Option<u32>,
    /// What is known of addresses in this stretch, while the pages of programs are open.
    pub(crate) tested: Undo<Tested>,
    /// What the instruction overwrote of the flags before it set its own.
    lost: Option<u32>,
    /// The code being written is an [`Away::Again`].
    again: bool,
    /// The flags are the instruction's own by now.
    made_flags: bool,
    /// It can't go on without the flags in memory.
    wants_saved: bool,
    /// Where the flags were as the row that is being written began, and how much of `cold` was there.
    row_flags: FlagsAt,
    row_cold: usize,
    /// Where the registers were then, and the map that its row names if it is another one.
    row_map: Held,
    row_named: Option<MapId>,
    /// Whether that row is one to [enter](Row::enter), as far as its own code goes. Only what starts an ARM instruction
    /// says so.
    row_enters: bool,
    /// The first of the rows since the last place that whoever comes from elsewhere may be at, if something is known by now
    /// that they don't bring: of the vector registers, or that EFLAGS has the flags as well as memory.
    known_since: Option<usize>,
    /// Where the NOPs in front of a loop begin and end, while its first instruction has no row yet.
    headed: Option<(Mark, u32)>,
    /// The code of the row that is being written counts on that.
    counted_on: Cell<bool>,
    /// What [`Emitter::put_back`] goes back to.
    displaced: Option<Held>,
    /// Where each step's code is, once it is there.
    places: Vec<Option<u32>>,
    /// Steps that are entered in the plan, and where.
    doors: Vec<(usize, u32)>,
    /// Jumps to steps.
    jumps: Vec<(Near, usize)>,
    /// For each branch through a register whose targets are known, the places of their steps.
    targets: &'a [Vec<u32>],
    /// Where the last jump of a unit with a switch ends, in quarters of 16 bytes. The cases of an interpreter's loop all jump back to
    /// its head, and those that end in different ones say which of them ran: see [`Asm::jump_in`].
    quarter: u8,
    switches: Vec<Switch>,
    cold: Vec<Cold>,
    /// What becomes of all this. The code comes last.
    out: &'a mut Unit,
    buffers: &'a mut Buffers,
}

/// Has all that `out` notes of its code say where that is now.
fn move_notes(out: &mut Unit, moves: &mut Moves) {
    if !moves.any() {
        return;
    }
    for row in &mut out.side {
        let start = moves.to(row.host);
        if row.commit != NEVER {
            row.commit = (moves.to(row.host + u32::from(row.commit)) - start) as u16;
        }
        row.host = start;
    }
    for low in &mut out.low {
        (low.first, low.last) = (moves.to(low.first), moves.to(low.last));
    }
    for exit in &mut out.exits {
        // It names the last byte of an opcode, and that has a displacement behind it.
        exit.host = moves.to(exit.host + 1) - 1;
    }
    for reloc in &mut out.relocs {
        let (Reloc::GuestPc { at, .. }
        | Reloc::Stub { at, .. }
        | Reloc::Known { at, .. }
        | Reloc::Site { at }) = reloc;
        *at = moves.to(*at);
    }
    for entry in &mut out.entries {
        entry.host = moves.to(entry.host);
    }
}

/// The saved form of NZCV.
pub(crate) fn saved(nzcv: u8) -> u32 {
    state::Flags::from_arm(u32::from(nzcv) << 28).0
}

impl<'a> Emitter<'a> {
    /// `out` is empty, and has the vectors to use.
    pub(crate) fn new(
        plan: &'a Plan,
        ctx: Ctx,
        region: &'a Region,
        out: &'a mut Unit,
        buffers: &'a mut Buffers,
    ) -> Emitter<'a> {
        let steps = &region.steps[..];
        let entry = region.entry;
        let added = plan.wide.then_some(Gpr(host::ADDED));
        let has_users = ctx.has(Ctx::EL1) && steps.iter().any(|step| is_users(&step.inst));
        let for_users = added
            .filter(|_| has_users)
            .map(|_| Gpr(host::ADDED_FOR_USERS));
        let kept = [added, for_users].into_iter().flatten();
        let kept = kept.fold(0, |all, host| all | 1 << host.0);
        let mut maps = choose(region, entry, &plan.map, kept, &mut buffers.maps);
        maps.name_in(take(&mut out.maps));
        let now = maps.plan();
        let mut places = take(&mut buffers.places);
        places.resize(steps.len(), None);
        let code = take(&mut out.code);
        let mut asm = Asm::new(plan.vector_scratch(), code, &mut buffers.asm);
        asm.added = added;
        Emitter {
            asm,
            plan,
            ctx,
            region,
            steps,
            entry,
            at: 0,
            aside: false,
            turned: None,
            fused: 1,
            done: 0,
            rowed: 0,
            maps,
            now,
            gains: 0,
            flags: Flags::SAVED,
            open: false,
            zeros: Undo::default(),
            knows_zeros: false,
            rounds_at: region.rounds.as_ref().map_or(u32::MAX, |all| all.first),
            lows: lone::lows(region),
            low: Cell::new([0; 2]),
            cleared: core::array::from_fn(|_| Cleared::default()),
            next_qc: 0,
            tagged: &[],
            tagged_bases: 0,
            passed_by: None,
            tested: Undo::default(),
            lost: None,
            made_flags: false,
            wants_saved: false,
            again: false,
            row_flags: FlagsAt::Saved,
            row_cold: 0,
            row_map: now,
            row_named: None,
            row_enters: false,
            known_since: None,
            headed: None,
            counted_on: Cell::new(false),
            displaced: None,
            places,
            doors: take(&mut buffers.doors),
            jumps: take(&mut buffers.jumps),
            targets: &region.switches,
            quarter: 0,
            switches: Vec::new(),
            cold: take(&mut buffers.cold),
            written: take(&mut buffers.written),
            out,
            buffers,
        }
    }

    // ------------------------------------------------------------------ tags

    /// Has the unit's jumps take two bytes where they can. That takes a pass over it, some 100 instructions for each word, so
    /// it is for units that are made once and run often.
    pub(crate) fn shorten_jumps(&mut self) {
        self.asm.shorten_jumps();
    }

    /// The words that have met what they are not made for. In a context with TBI the accesses at them take the tag out of
    /// their address, and so do all that have the same base register as one of them: what one field of a structure is read
    /// through, the others mostly are too. In any context, the branches there ask for no other unit with another pointer.
    pub(crate) fn know_tagged(&mut self, words: &'a [u16]) {
        self.tagged = words;
        if words.is_empty() || !self.ctx.has(Ctx::TBI) {
            return;
        }
        for step in self.steps {
            if self.has_met(step.word)
                && let Some(base) = base(&step.inst)
            {
                self.tagged_bases |= 1 << base.0;
            }
        }
    }

    /// Whether this word has met what it did not do by itself: see [`unit::Hints::tagged`].
    pub(crate) fn has_met(&self, word: u32) -> bool {
        u16::try_from(word).is_ok_and(|word| self.tagged.binary_search(&word).is_ok())
    }

    /// Whether this instruction, which has its address from `base`, is to take a tag out of it.
    pub(crate) fn takes_tag_out(&self, base: Reg) -> bool {
        self.ctx.has(Ctx::TBI)
            && (self.tagged_bases >> base.0 & 1 != 0 || self.has_met(self.word()))
    }

    // ------------------------------------------------------------------ the unit

    /// Emits all of the region, and what is off its main way.
    // By reference, as is `finish`: it is large, and each copy would be in the largest frame of the monitor.
    pub(crate) fn run(&mut self, emit: Emit) {
        let entry = self.entry;
        self.stretches(emit);
        if self.steps.iter().any(|step| step.aside) {
            (self.aside, self.at) = (true, 0);
            self.stretches(emit);
        }
        let is_door = self.is_door(entry);
        if !is_door && self.doors.iter().all(|&(step, _)| step != entry) {
            self.now = self.maps.plan();
            self.flags = Flags::SAVED;
            self.open = false;
            self.doors.push((entry, self.asm.position()));
            self.count(self.steps[entry].word, [RDX, RCX]);
            self.go_on_in(entry, self.steps[entry].word);
        }
        self.finish(emit);
    }

    /// Emits those steps that stand aside, or those that don't, in the order of their addresses.
    fn stretches(&mut self, emit: Emit) {
        let (entry, steps) = (self.entry, self.steps);
        let mut comes = false;
        while let Some(step) = steps.get(self.at) {
            if step.aside != self.aside {
                self.at += 1;
                continue;
            }
            if step.leader {
                *self.zeros.for_good() = Zeros::where_ways_meet(self.lows.get(self.at));
                *self.tested.for_good() = Tested::default();
                self.flags = Flags::SAVED;
                if self.at == entry && !comes {
                    self.now = self.maps.plan();
                    self.doors.push((entry, self.asm.position()));
                    self.count(step.word, [RDX, RCX]);
                    self.rearrange(self.leads_to(entry), step.word, NEVER);
                    self.open = false;
                    self.open_users(step.open, step.word, NEVER);
                }
                self.now = self.leads_to(self.at);
            }
            // Where nothing falls through to it, only jumps lead here.
            self.open = step.open;
            if !self.open {
                // Whatever ended the stretch may have been another address space.
                self.tested.for_good().shut();
            }
            self.instruction(step, emit);
            if self.open || self.plan.wide {
                for step in &steps[self.at..][..usize::from(self.fused)] {
                    self.tested.for_good().pass(&step.inst, step.defs.x);
                }
            }
            let last = &steps[self.at + usize::from(self.fused) - 1];
            self.at += usize::from(self.fused);
            comes = (last.next || self.turned.is_some()) && self.fall_through(last);
        }
    }

    /// From the end of `last` to the next word, wherever its code is. False if that is not what comes now.
    fn fall_through(&mut self, last: &Step) -> bool {
        if let Some(to) = self.turned.take() {
            // The branch is taken here, so until its target has everything it may be done again.
            let there = &self.steps[to];
            if there.needs != 0 {
                self.save(last.word, 1);
            }
            self.rearrange(self.leads_to(to), last.word, NEVER);
            self.open_users(there.open, last.word, NEVER);
            self.at = to;
            return true;
        }
        let next = last.word + 1;
        let follows = self.steps.get(self.at).filter(|step| step.word == next);
        let Some(follows) = follows else {
            // `last` is done, so these rows start nothing again.
            self.save(last.word, 0);
            self.rearrange(self.maps.plan(), last.word, 0);
            self.open_users(false, last.word, 0);
            self.push_row(self.asm.position(), last.word, FlagsAt::Saved, 0);
            self.exit(last, next.into());
            return false;
        };
        if follows.leader && follows.needs != 0 {
            self.save(last.word, 0);
        }
        if last.kind == Kind::Call {
            // Here the function comes back to, in the plan.
            debug_assert!(self.now == self.maps.plan(), "a call from another map");
            self.doors.push((self.at, self.asm.position()));
        }
        if follows.aside != self.aside {
            self.go_on_in(self.at, next);
            return false;
        }
        if let Some(there) = self.maps.fixed(self.at) {
            self.rearrange(there, next, NEVER);
        }
        self.open_users(follows.open, next, NEVER);
        true
    }

    /// Whether other units may enter where the code of this step is: it is as every entry expects it.
    fn is_door(&self, step: usize) -> bool {
        self.maps.is_plan(&self.leads_to(step)) && !self.steps[step].open
    }

    /// Where the registers are to be on the way to a step that has several.
    fn leads_to(&self, step: usize) -> Held {
        let there = self.maps.fixed(step);
        debug_assert!(there.is_some(), "a jump to where only one way leads");
        there.unwrap_or(self.maps.plan())
    }

    /// Opens the pages of programs to EL1, or has them as PAN says, in a row of its own. `word` and `commit`
    /// are as for [`Emitter::save`]. Leaves EFLAGS' other flags alone.
    ///
    /// A vCPU that goes on in the unit after a fault or a stub finds them as they were.
    fn open_users(&mut self, open: bool, word: u32, commit: u16) {
        if open == self.open {
            return;
        }
        let start = self.asm.position();
        if open {
            self.asm.user_access(true);
            if self.plan.wide {
                let added = Gpr(host::ADDED_FOR_USERS);
                self.asm.mov_imm(added, wide::EL0);
            }
        } else if self.plan.wide {
            // PAN is none of the CPU's business there.
            self.asm.user_access(false);
        } else {
            let pan = offset_of!(Vcpu, private) + offset_of!(state::Private, pan);
            self.asm.mov(Width::B64, RCX, Mem::state(pan));
            let may = self.asm.skip_if_rcx_zero();
            self.asm.user_access(false);
            self.asm.land(may);
        }
        self.open = open;
        self.push_row(start, word, self.flags.at(), commit);
    }

    /// Whether the pages of programs are open, so that PAN is to be seen to by whoever accesses memory.
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    fn instruction(&mut self, step: &Step, emit: Emit) {
        self.places[self.at] = Some(self.asm.position());
        self.tally(step.word);
        self.count(step.word, [RAX, RCX]);
        if step.comes_between() {
            let start = self.asm.position();
            self.come_between();
            self.push_row(start, step.word, self.flags.at(), NEVER);
        }
        if self.ctx.has(Ctx::EL1) && is_users(&step.inst) {
            self.open_users(true, step.word, NEVER);
        }
        let kept = step.live & !step.defs.nzcv;
        // Whoever comes next expects the flags to be saved, and the registers where it has them.
        match step.kind {
            // Where one way of a branch needs that, it is done on that way. Where both do, it is worth a jump
            // more on one only if it need not be done at all on the other.
            Kind::Cond => {
                let to = step.to().is_none_or(|to| self.steps[to].needs != 0);
                if kept != 0 && to && !self.flags_die(self.at + 1, step.word + 1) {
                    self.save(step.word, 1);
                }
            }
            Kind::Next if step.next => {}
            Kind::Jump => self.prepare(step),
            _ => {
                if kept != 0 {
                    self.save(step.word, 1);
                }
                let leaves = matches!(step.kind, Kind::Call | Kind::JumpReg | Kind::Ret);
                // From these a host may go on in another unit without a look at this one's rows.
                if is_system(&step.inst) || leaves && step.switch.is_none() {
                    self.rearrange(self.maps.plan(), step.word, NEVER);
                }
            }
        }
        if step.needs == 0 {
            // Nobody reads the flags there are, so losing them is no reason not to start again.
            self.flags = Flags::SAVED;
        }
        if self.begins_rounds().is_some() {
            // They ask for the plan's places, as the unit's own are chosen without them.
            self.rearrange(self.maps.plan(), step.word, NEVER);
        }
        let before = self.maps.before(&self.now, self.at, step.uses, step.defs);
        if let Some((there, gains)) = before.filter(|_| !is_border(step)) {
            self.rearrange(there, step.word, NEVER);
            self.gains = gains;
        }
        if step.kind == Kind::Cond {
            self.lean(step);
        }
        // Only if nothing stands in front of it that each turn does.
        let is_first = self.places[self.at] == Some(self.asm.position());
        let mut before = self.start();
        if step.turns != 0 && is_first {
            // The jump back has two bytes more than the others.
            self.asm.head(u32::from(step.turns) * 6 + 2);
            // Whoever goes round comes in behind that.
            self.places[self.at] = Some(self.asm.position());
            self.headed = Some((before.asm, self.asm.position()));
        }
        let mut result = self.emit_or_leave(&step.inst, emit, &before);
        let lost = self.lost.or(self.asm.flags_lost()).is_some();
        let spoiled = kept != 0 && lost && self.row_flags != FlagsAt::Saved;
        if result.is_ok() && (spoiled || self.wants_saved) {
            self.rewind(&before);
            self.save(step.word, 1);
            before = self.start();
            result = self.emit_or_leave(&step.inst, emit, &before);
            debug_assert!(!self.wants_saved, "it has what it asked for: {step:?}");
        }
        if result.is_err() {
            self.rewind(&before);
            self.start();
            // The runtime reads the flags where the row says they are.
            self.stub(Stub::Undefined);
        }
        self.end(step.word);
    }

    /// Emits the instruction. One of a wide machine whose code accesses what it hasn't asked about is done by hand
    /// (docs/interfaces.md, section 8).
    fn emit_or_leave(&mut self, inst: &Inst, emit: Emit, before: &Before) -> Done {
        if !self.plan.wide {
            return emit(self, inst);
        }
        self.asm.has_asked();
        let done = emit(self, inst);
        if done.is_ok() && self.asm.has_unasked() {
            self.rewind(before);
            self.start();
            self.have_saved();
            let jump = self.asm.jump();
            self.leave(jump, Away::ByHand(None), false);
        }
        done
    }

    /// Notes that the store of the last load-exclusive is not to go by what is in memory alone. It leaves EFLAGS alone, and once more
    /// does no harm.
    fn come_between(&mut self) {
        let byte = Mem::state(offset_of!(Cpu, excl_addr) + Cpu::BETWEEN_AT);
        self.asm.store_imm(Width::B8, byte, i32::from(Cpu::BETWEEN));
    }

    /// With the feature `count`: how often what follows runs, up to the next of these, goes into a number
    /// that is never given back. This has a row of its own, whose `len` is 0; its first instruction has the
    /// number's address, for `rax` before an instruction and for `rdx` before anything else.
    fn count(&mut self, word: u32, [address, number]: [Gpr; 2]) {
        if !cfg!(feature = "count") {
            return;
        }
        let start = self.asm.position();
        let counter: &AtomicU64 = Box::leak(Box::default());
        let place = core::ptr::from_ref(counter).expose_provenance() as u64;
        self.asm.mov_imm64(address, place);
        // ADD would change EFLAGS.
        self.asm.with_own_pointers(|asm| {
            asm.mov(Width::B64, number, Mem::at(address, 0));
            asm.lea(Width::B64, number, Mem::at(number, 1));
            asm.store(Width::B64, Mem::at(address, 0), number);
        });
        let fused = core::mem::replace(&mut self.fused, 0);
        self.push_row(start, word, self.flags.at(), NEVER);
        self.fused = fused;
    }

    /// With the feature `work`, where a stretch of ARM instructions begins that run one after the other: adds
    /// them to [`Work`], in a row of its own.
    fn tally(&mut self, word: u32) {
        if !cfg!(feature = "work") || !self.begins(self.at) {
            return;
        }
        let after = self.at + 1..self.steps.len();
        let words = 1 + after.take_while(|&at| !self.begins(at)).count();
        let start = self.asm.position();
        let work = offset_of!(Cpu, work) + usize::from(self.ctx.has(Ctx::EL1)) * size_of::<Work>();
        let numbers = [
            (offset_of!(Work, words), words as i32),
            (offset_of!(Work, stretches), 1),
        ];
        for (number, more) in numbers {
            let number = Mem::state(work + number);
            // ADD would change EFLAGS.
            self.asm.mov(Width::B64, RCX, number);
            self.asm.lea(Width::B64, RCX, Mem::at(RCX, more));
            self.asm.store(Width::B64, number, RCX);
        }
        self.push_row(start, word, self.flags.at(), NEVER);
    }

    /// Whether this step may run without the one before it having run, or the other way round.
    fn begins(&self, at: usize) -> bool {
        let step = &self.steps[at];
        let Some(before) = at.checked_sub(1).map(|at| &self.steps[at]) else {
            return true;
        };
        step.leader
            || step.follows
            || at == self.entry
            || before.word + 1 != step.word
            || before.aside != step.aside
            || before.kind != Kind::Next
            || is_system(&before.inst)
    }

    /// Before a branch: the flags and the registers go where its target expects them.
    fn prepare(&mut self, branch: &Step) {
        let to = branch.to();
        if to.is_none_or(|to| self.steps[to].needs != 0) {
            self.save(branch.word, 1);
        }
        let there = to.map_or(self.maps.plan(), |to| self.leads_to(to));
        self.rearrange(there, branch.word, NEVER);
        self.open_users(to.is_some_and(|to| self.steps[to].open), branch.word, NEVER);
    }

    /// Before a conditional branch: moves the registers so that the jump may lead right to its target, if that is worth it.
    fn lean(&mut self, branch: &Step) {
        let to = branch.to();
        let (open, needs) = to.map_or((false, 0xf), |to| {
            (self.steps[to].open, self.steps[to].needs)
        });
        if open != self.open || needs != 0 && !self.flags.are_saved() {
            // The jump leads to a piece in any case.
            return;
        }
        if let Some(there) = self.maps.lean(&self.now, self.at, to) {
            self.rearrange(there, branch.word, NEVER);
        }
    }

    /// Goes to the code of a step, from another map.
    fn go_on_in(&mut self, step: usize, word: u32) {
        self.rearrange(self.leads_to(step), word, NEVER);
        self.open_users(self.steps[step].open, word, NEVER);
        self.push_row(self.asm.position(), word, self.flags.at(), NEVER);
        let jump = self.asm.jump();
        self.jumps.push((jump, step));
    }

    /// Moves the registers to where `to` has them, in rows of their own. `word` and `commit` are as for
    /// [`Emitter::save`].
    ///
    /// First all stores, which change nothing that the map before them speaks of; then all loads, while a
    /// third map says that none of these registers holds anything.
    fn rearrange(&mut self, to: Held, word: u32, commit: u16) {
        if to == self.now {
            return;
        }
        let from = self.now;
        let way = self.maps.way(&from, &to);
        let flags = self.flags.at();
        if way.stores != 0 {
            let start = self.asm.position();
            self.store_stale(&from, way.stores);
            self.push_row(start, word, flags, commit);
        }
        if way.loads != 0 {
            let start = self.asm.position();
            for at in members(way.loads) {
                if let Some(host) = self.maps.host(&to, at) {
                    match at.checked_sub(32) {
                        None => {
                            let slot = Self::slot(Reg(at as u8));
                            self.asm.mov(Width::B64, Gpr(host), slot);
                        }
                        Some(at) => {
                            let slot = Self::vector_slot(V(at as u8));
                            self.asm.vector_load(Xmm(host), slot);
                        }
                    }
                }
            }
            self.now = way.between;
            self.push_row(start, word, flags, commit);
        }
        self.now = to;
    }

    /// Stores what the vCPU doesn't have yet of these registers, which are in the host's as `held` says.
    fn store_stale(&mut self, held: &Held, stores: Set) {
        for at in members(stores) {
            if let Some(host) = self.maps.host(held, at) {
                match at.checked_sub(32) {
                    None => {
                        let slot = Self::slot(Reg(at as u8));
                        self.asm.store(Width::B64, slot, Gpr(host));
                    }
                    Some(at) => {
                        let slot = Self::vector_slot(V(at as u8));
                        self.asm.vector_store_all(slot, Xmm(host));
                    }
                }
            }
        }
    }

    /// Starts the row of an instruction with all of its code to come, on the main way.
    fn start(&mut self) -> Before {
        let before = self.begin_anew();
        // With the pages of programs open, what is known of addresses counts, and nobody finds them so.
        self.row_enters = !self.open;
        if self.zeros.is_new() {
            self.knows_zeros = self.zeros.is_any();
        }
        self.known_since = if self.knows_zeros || self.flags.saved && self.flags.host.is_some() {
            self.known_since.or(Some(self.out.side.len()))
        } else {
            None
        };
        before
    }

    /// What comes now counts on something known that is more than the ARM CPU's state.
    pub(crate) fn count_on_known(&self) {
        self.counted_on.set(true);
    }

    /// The same for a register that is known to have zeros from 32 or 64 on by all ways to where some meet: then so it has to be
    /// wherever somebody comes in.
    pub(crate) fn count_on_ways(&self, register: V, from: usize) {
        let mut low = self.low.get();
        low[from] |= 1 << register.0;
        self.low.set(low);
    }

    /// The same for one that an instruction before in this straight run has cleared: from that one's row on, somebody who comes in needs it.
    pub(crate) fn count_on_cleared(&self, register: V, from: usize) {
        self.cleared[usize::from(register.0)].last[from].set(Some(self.asm.started()));
    }

    /// The row that has begun writes a register.
    pub(crate) fn writes(&mut self, register: V) {
        self.tell_cleared(register);
        let its = &mut self.cleared[usize::from(register.0)];
        let row = self.asm.started();
        self.written.push((register, its.at, row));
        its.at = row;
    }

    /// Notes what was counted on since it was written.
    fn tell_cleared(&mut self, register: V) {
        let its = &self.cleared[usize::from(register.0)];
        for (from, last) in its.last.iter().enumerate() {
            if let Some(last) = last.take() {
                self.out.low.push(Low {
                    first: its.at,
                    last,
                    register: register.0,
                    from_64: from == 1,
                });
            }
        }
    }

    /// The same for what the instructions behind `word` have left: nobody comes in there, or at this one.
    pub(crate) fn count_on_since(&mut self, word: u32) {
        let rows = self.out.side.iter_mut().rev();
        rows.take_while(|row| row.word > word)
            .for_each(|row| row.enter = false);
        self.row_enters = false;
    }

    /// Starts a row, up to which [`Emitter::rewind`] can take everything back.
    fn begin_anew(&mut self) -> Before {
        self.zeros.mark();
        self.tested.mark();
        Before {
            asm: self.begin(),
            flags: self.flags,
            now: self.now,
            gains: self.gains,
            relocs: self.out.relocs.len(),
            exits: self.out.exits.len(),
            cold: self.cold.len(),
            rows: self.out.side.len(),
            #[cfg(debug_assertions)]
            known: (*self.zeros, *self.tested),
        }
    }

    /// Starts a row.
    fn begin(&mut self) -> Mark {
        (self.fused, self.done, self.rowed) = (1, 0, 0);
        self.row_enters = false;
        self.counted_on.set(false);
        self.lost = None;
        self.made_flags = false;
        self.wants_saved = false;
        self.row_flags = self.flags.at();
        self.row_cold = self.cold.len();
        (self.row_map, self.row_named) = (self.now, None);
        self.asm.begin()
    }

    /// Takes back all since `before`, which is the last [`Emitter::begin_anew`]. A row comes next.
    fn rewind(&mut self, before: &Before) {
        self.asm.rewind(before.asm);
        self.headed = None;
        self.flags = before.flags;
        self.zeros.take_back();
        self.tested.take_back();
        #[cfg(debug_assertions)]
        assert!(
            (*self.zeros, *self.tested) == before.known,
            "a row was begun anew in between"
        );
        (self.now, self.gains) = (before.now, before.gains);
        (self.displaced, self.turned) = (None, None);
        self.out.relocs.truncate(before.relocs);
        self.out.exits.truncate(before.exits);
        self.cold.truncate(before.cold);
        self.out.side.truncate(before.rows);
        self.known_since = self.known_since.map(|since| since.min(before.rows));
        let end = self.asm.position();
        // What stood in front of a loop is gone too.
        let place = &mut self.places[self.at];
        *place = place.map(|place| place.min(end));
        self.jumps.retain(|(jump, _)| jump.end() <= end);
        while let Some((register, before, _)) = self.written.pop_if(|(.., row)| *row >= end) {
            self.cleared[usize::from(register.0)].at = before;
        }
    }

    /// Writes the row of what was emitted since [`Emitter::begin`], if that is anything.
    fn end(&mut self, word: u32) {
        self.gains = 0;
        self.now = self.there();
        self.end_row(word, row_length(self.fused));
    }

    /// The same where only the first `done` of the instructions done together have their code by now. The code
    /// of the others gets a row of its own, for ways that come in there with the state before them.
    fn end_row(&mut self, word: u32, done: u8) {
        if let Some((front, behind)) = self.headed.take()
            && self.asm.position() == behind
        {
            // Nothing is there but the NOPs in front of a loop. They may go later, and no row may be empty then.
            self.asm.rewind(front);
            self.places[self.at] = Some(self.asm.position());
        }
        let start = self.asm.started();
        let lost = self.lost.or(self.asm.flags_lost());
        // With the flags in EFLAGS alone, overwriting them is a change like any other.
        let lost = lost.filter(|_| self.row_flags != FlagsAt::Saved);
        #[cfg(debug_assertions)]
        assert!(
            !self.asm.raises_too_late(lost),
            "{} may trap behind a change, and the runtime then does all of it",
            self.steps[self.at].inst
        );
        let changed = match (self.asm.changed(), lost) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let commit = changed.map_or(NEVER, |at| (at - start).min(u32::from(NEVER)) as u16);
        // From there on it goes one step at a time, and a step keeps neither.
        let kept = |at| commit == NEVER || at < start + u32::from(commit);
        debug_assert!(
            self.asm.unkept().is_none_or(kept),
            "{} reads the upper half of a ymm or k1 behind a change: save the flags first",
            self.steps[self.at].inst
        );
        if self.counted_on.take()
            && let Some(since) = self.known_since
        {
            self.row_enters = false;
            for row in self.out.side.iter_mut().skip(since) {
                row.enter = false;
            }
            self.known_since = Some(self.out.side.len());
        }
        if self.asm.position() != start {
            let named = self.row_named;
            let map = named.unwrap_or_else(|| self.maps.id(&self.row_map));
            self.out.side.push(Row {
                host: start,
                word: word + u32::from(self.rowed),
                len: done - self.rowed,
                flags: self.row_flags,
                map,
                commit,
                enter: self.row_enters && commit != 0,
            });
        }
        let end = self.asm.position();
        for cold in &mut self.cold[self.row_cold..] {
            if let Away::Through(_, back @ 0) | Away::Again(_, back) = &mut cold.to {
                debug_assert!(self.fused == 1, "the runtime does one instruction");
                *back = end;
                cold.then = Some(self.now);
            }
        }
        if self.asm.flags_lost().is_some() {
            // Nobody reads them any more, or they are in memory too.
            self.flags.host = None;
        }
    }

    /// A row with every register where it is now.
    fn push_row(&mut self, host: u32, word: u32, flags: FlagsAt, commit: u16) {
        self.push_mapped(host, word, flags, self.now, commit);
    }

    fn push_mapped(&mut self, host: u32, word: u32, flags: FlagsAt, map: Held, commit: u16) {
        let map = self.maps.id(&map);
        self.out.side.push(Row {
            host,
            word,
            len: row_length(self.fused),
            flags,
            map,
            commit,
            enter: false,
        });
    }

    /// Leaves the unit behind `step`, in the row that has begun.
    fn exit(&mut self, step: &Step, word: i64) {
        if step.pair == Pair::Open {
            // The next unit doesn't know of the load-exclusive, and so not whether something of its own comes between.
            self.come_between();
        }
        let jump = self.asm.exit();
        self.exit_from(jump, word);
    }

    /// Has the cache let a branch, whose displacement is aligned for it, lead to the code of an ARM word.
    pub(crate) fn exit_from(&mut self, from: Near, word: i64) {
        self.exit_to(from, word * 4);
    }

    fn exit_to(&mut self, from: Near, target: i64) {
        debug_assert!(self.is_ready_to_leave(), "{:?}", self.steps[self.at]);
        self.out.exits.push(Exit {
            host: Asm::displacement(from) - 1,
            target,
            stays: false,
        });
    }

    /// Behind the load of a pointer into `rt`: if the next instruction goes there, and it still leads where it did when this
    /// unit was made, goes there too, by a branch out of the unit like any other. After the load was done by hand the next
    /// instruction does it.
    ///
    /// With another pointer the runtime has the unit made again, once: many a pointer leads to a function that replaces it
    /// at the first call, which is when the unit is made. So it does, and at once, where the pointer couldn't be read then: its
    /// page is often brought in by this very load. From then on, the next instruction does it.
    pub(crate) fn go_where_it_leads(&mut self, rt: Reg) {
        // With the feature, each instruction is to be seen by itself.
        let known = self.region.pointer(self.word());
        let Some(pointer) = known.filter(|_| !cfg!(feature = "count")) else {
            return;
        };
        let loaded = self.home(rt).unwrap_or(RAX);
        let here = self.there();
        let way = self.maps.way(&here, &self.maps.plan());
        if way.loads != 0 || !self.flags.are_saved() || self.open {
            return;
        }
        let branch = pointer.load + 1;
        let again = !self.has_met(branch);
        self.passed_by = again.then_some(branch);
        let Some(target) = pointer.target else {
            if again {
                let other = self.asm.jump();
                self.lead_out(other, Away::Moved(branch, loaded, true), false);
            }
            return;
        };
        // Not by its distance from the base register, which the unit's own ADRP has made: whoever goes on at this row may bring
        // another one, and the branch out leads to where the unit's own place says.
        self.guest_address(RCX, target);
        self.asm.alu(Width::B64, Alu::Cmp, RCX, loaded);
        let other = if again {
            let other = self.asm.jump_if(Cc::Ne);
            self.lead_out(other, Away::Moved(branch, loaded, false), false);
            None
        } else {
            Some(self.asm.skip_if(Cc::Ne))
        };
        // The other way still has them where they are.
        self.store_stale(&here, way.stores);
        let exit = self.asm.exit();
        self.out.exits.push(Exit {
            host: Asm::displacement(exit) - 1,
            target,
            stays: false,
        });
        if let Some(other) = other {
            self.asm.land(other);
        }
    }

    /// [`Away::Tables`].
    fn follow_tables(&mut self, back: u32, word: u32, commit: u16) {
        self.stub_aside(Stub::Tables, word, commit);
        let jump = self.asm.jump();
        self.asm.aim(jump, back);
    }

    /// The runtime has done the instruction `word` of the step `at`, and the vCPU goes on with the next one by a way out.
    fn go_on_elsewhere(&mut self, at: usize, word: u32) {
        self.flags = Flags::SAVED;
        self.rearrange(self.maps.plan(), word, 0);
        self.open_users(false, word, 0);
        self.push_row(self.asm.position(), word, FlagsAt::Saved, 0);
        self.exit(&self.steps[at], i64::from(word) + 1);
    }

    /// Calls the runtime off the main way, in a row that begins here.
    fn stub_aside(&mut self, id: Stub, word: u32, commit: u16) {
        self.stub_since(self.asm.position(), id, word, commit);
    }

    /// The same in a row that began at `start`. An interrupt in front of the stub finds a word more on the return stack, which only
    /// the stub takes off: from there on the instruction isn't started again.
    fn stub_since(&mut self, start: u32, id: Stub, word: u32, commit: u16) {
        let behind = self.go_to_stub(id).map_or(NEVER, |at| (at - start) as u16);
        self.push_row(start, word, FlagsAt::Saved, commit.min(behind));
    }

    /// Whether other units can be entered from here as things are.
    fn is_ready_to_leave(&self) -> bool {
        self.is_at(&self.maps.plan()) && self.flags.are_saved() && !self.open
    }

    /// The row for the way back into the unit, once the instruction `word` was done elsewhere. With `then`, which is where the
    /// next instruction has the registers, that is all, and whoever is interrupted here goes on there without a step, if the
    /// unit has that one.
    fn go_back(&mut self, then: Option<Held>, word: u32, flags: FlagsAt) {
        let is_over = then.is_some() && self.region.find(i64::from(word) + 1).is_some();
        if let Some(then) = then {
            self.rearrange(then, word, 0);
        }
        let (word, commit) = if is_over {
            (word + 1, NEVER)
        } else {
            (word, 0)
        };
        self.push_row(self.asm.position(), word, flags, commit);
    }

    fn finish(&mut self, emit: Emit) {
        self.fused = 1;
        self.again = true;
        // The other way of doing an instruction may leave some to the runtime, and adds that here.
        let mut at = 0;
        while let Some(&cold) = self.cold.get(at) {
            at += 1;
            let start = self.asm.position();
            let (mut word, commit) = (cold.word, if cold.changed { 0 } else { NEVER });
            (self.now, self.flags, self.open) = (cold.map, cold.flags, cold.open);
            if let Some((nzcv, next)) = cold.brings {
                let flags = Mem::state(offset_of!(Cpu, flags));
                self.asm.store_imm(Width::B32, flags, saved(nzcv) as i32);
                self.push_row(start, word, cold.flags.at(), 1);
                (self.flags, word) = (Flags::SAVED, next);
            }
            // An address to go to is in `rax` or in no scratch register.
            self.count(word, [RDX, RCX]);
            match cold.to {
                Away::Word(to) => {
                    self.save(word, 1);
                    self.rearrange(self.maps.plan(), word, commit);
                    self.open_users(false, word, commit);
                    self.push_row(self.asm.position(), word, FlagsAt::Saved, commit);
                    self.exit(&self.steps[cold.at], to);
                }
                Away::Step(step) => {
                    if self.steps[step].needs != 0 {
                        self.save(word, 1);
                    }
                    self.go_on_in(step, word);
                }
                Away::Address(register) => {
                    self.push_row(self.asm.position(), word, FlagsAt::Saved, commit);
                    self.look_up(register);
                }
                Away::Site => {
                    self.push_row(self.asm.position(), word, FlagsAt::Saved, commit);
                    self.site(cold.from);
                    self.look_up(RAX);
                }
                Away::Moved(branch, to, unknown) => {
                    let start = self.asm.position();
                    if to != RAX {
                        self.asm.mov(Width::B64, RAX, to);
                    }
                    let entry = u64::from(self.steps[self.entry].word) + 1;
                    self.asm.mov_imm(RDX, if unknown { entry } else { 0 });
                    self.stub_since(start, Stub::Moved, branch, NEVER);
                }
                Away::Through(stub, back) => {
                    self.stub_aside(stub, word, commit);
                    self.go_back(cold.then, word, FlagsAt::Saved);
                    let jump = self.asm.jump();
                    self.asm.aim(jump, back);
                }
                Away::For(stub) => {
                    self.save(word, 1);
                    self.stub_aside(stub, word, commit);
                }
                Away::Tables(back) => self.follow_tables(back, word, commit),
                Away::Whole(back, [first, second]) => {
                    self.push_row(self.asm.position(), word, FlagsAt::Saved, commit);
                    let [both, ..] = self.plan.vector_scratch().map(Xmm);
                    self.asm.low_half(first, both);
                    self.asm.high_half(second, both);
                    let jump = self.asm.jump();
                    self.asm.aim(jump, back);
                }
                Away::Unaligned { at, last, back } => {
                    self.push_row(self.asm.position(), word, FlagsAt::Saved, commit);
                    self.look_across_16(at, last, back);
                }
                Away::ByHand(back) => {
                    if let Some(back) = back {
                        let start = self.asm.position();
                        self.asm.test_imm(Width::B32, SWITCHED, 1);
                        let current = self.asm.skip_if(Cc::E);
                        self.push_row(start, word, FlagsAt::Saved, commit);
                        self.follow_tables(back, word, commit);
                        self.asm.land(current);
                    }
                    self.stub_aside(Stub::Mem(0), word, commit);
                    self.go_on_elsewhere(cold.at, word);
                }
                Away::Operate => {
                    self.stub_aside(Stub::Op(0), word, commit);
                    self.go_on_elsewhere(cold.at, word);
                }
                Away::Flags(nzcv, back) => {
                    // With the feature `count` there is a row before this one.
                    let start = self.asm.position();
                    // This leaves the flags alone, and the addition does not.
                    self.asm.mov_imm(RAX, saved(nzcv).into());
                    let lost = (self.asm.position() - start) as u16;
                    self.asm.ax_to_flags();
                    let jump = self.asm.jump();
                    self.asm.aim(jump, back);
                    let at = cold.flags.at();
                    let commit = if at == FlagsAt::Saved { NEVER } else { lost };
                    self.push_row(start, word, at, commit);
                }
                Away::Again(step, back) => {
                    (self.at, self.flags, *self.zeros) = (step, Flags::SAVED, Zeros::default());
                    let again = self.steps[step];
                    let before = self.maps.before(&self.now, step, again.uses, again.defs);
                    self.gains = before.map_or(0, |(_, gains)| gains);
                    self.begin();
                    let inst = again.inst;
                    let done = emit(self, &inst);
                    debug_assert!(done.is_ok(), "it had code before");
                    self.end(word);
                    // Those that it made may be the CPU's, for the next instruction to use.
                    self.go_back(cold.then, word, self.flags.at());
                    let jump = self.asm.jump();
                    self.asm.aim(jump, back);
                }
            }
            self.asm.aim(cold.from, start);
        }
        for switch in take(&mut self.switches) {
            self.finish_switch(&switch);
        }
        for (jump, step) in self.jumps.drain(..) {
            let place = self.places[step];
            debug_assert!(place.is_some(), "a jump into a fused group");
            self.asm.aim(jump, place.unwrap_or_default());
        }
        self.doors.sort_unstable();
        // A call that stands aside may come back to the step that the unit is entered at.
        self.doors.dedup_by_key(|&mut (step, _)| step);
        let mut doors = self.doors.iter().peekable();
        // What the code counts on there, whoever comes from elsewhere may not have.
        let low = self.low.get();
        let counts = |at: usize| {
            low != [0; 2] && {
                let its = self.lows.get(at).copied().unwrap_or_default();
                its[0] & low[0] | its[1] & low[1] != 0
            }
        };
        for (at, step) in self.steps.iter().enumerate() {
            let door = doors.next_if(|&&(to, _)| to == at).map(|&(_, host)| host);
            let is_place = step.leader && !step.follows && !counts(at) && self.is_door(at);
            let place = self.places[at].filter(|_| is_place);
            debug_assert!(
                door.is_none() || !counts(at),
                "a door to what came another way"
            );
            if let Some(host) = door.or(place) {
                self.out.entries.push(EntryPoint {
                    word: step.word,
                    host,
                });
            }
            match self.out.used.last_mut() {
                Some(range) if range.end == step.word => range.end += 1,
                _ => self.out.used.push(step.word..step.word + 1),
            }
        }
        for register in 0..32 {
            self.tell_cleared(V(register));
        }
        let last = self.asm.position();
        for (from, low) in low.into_iter().enumerate() {
            self.out.low.extend(members(low.into()).map(|at| Low {
                first: 0,
                last,
                register: at as u8,
                from_64: from == 1,
            }));
        }
        self.out.low.sort_by_key(|low| low.first);
        let buffers = &mut *self.buffers;
        self.out.code = self.asm.finish(&mut buffers.asm);
        move_notes(self.out, &mut buffers.asm.moves);
        self.maps.finish(&mut self.out.maps, &mut buffers.maps);
        buffers.places = emptied(take(&mut self.places));
        buffers.doors = emptied(take(&mut self.doors));
        buffers.jumps = emptied(take(&mut self.jumps));
        buffers.cold = emptied(take(&mut self.cold));
        buffers.written = emptied(take(&mut self.written));
    }

    // ------------------------------------------------------------------ fusing

    /// The instruction after those taken in so far, if nothing else leads to it.
    pub(crate) fn next(&self) -> Option<Inst> {
        Some(self.ahead(0)?.0)
    }

    /// The instruction `skipped` after [`Emitter::next`], if nothing else leads to it, and the flags that
    /// are read before they are written behind it. Ask for those before it first.
    pub(crate) fn ahead(&self, skipped: u8) -> Option<(Inst, u8)> {
        let by = self.fused + u16::from(skipped);
        let at = self.at + usize::from(by);
        let step = self.steps.get(at)?;
        let follows = step.word == self.word() + u32::from(by)
            && !step.leader
            && self.maps.fixed(at).is_none()
            && self.maps.same_part(at, self.at)
            // That one's row begins with a note of its own.
            && !step.comes_between();
        follows.then_some((step.inst, step.live))
    }

    /// The rounds of SHA-512 that begin with this instruction, if they are to be done together: [`crate::vector::rounds`].
    pub(crate) fn begins_rounds(&self) -> Option<&'a Rounds> {
        // Asked for each instruction, and hardly any unit has some.
        if self.word() != self.rounds_at {
            return None;
        }
        self.region.rounds.as_deref()
    }

    /// Makes [`Emitter::next`] a part of this instruction.
    pub(crate) fn fuse(&mut self) {
        let step = self.steps[self.at + usize::from(self.fused)];
        self.fused += 1;
        if self.displaced.is_none() {
            self.gains |= self.maps.free_homes(&self.now, self.at, step.defs);
        }
    }

    /// These steps may have written their registers by the time that a way leaves what is emitted now.
    fn may_have_written(&mut self, steps: Range<usize>) {
        for step in &self.steps[steps] {
            self.now.wrote(step.defs);
        }
    }

    /// So many of the instructions taken in are done, and the registers and flags are as they leave them.
    /// A branch from here on belongs to the next one: an interrupt on its way starts that one again.
    pub(crate) fn done(&mut self, instructions: u8) {
        self.done = instructions;
    }

    /// The place of this instruction's step.
    pub(crate) fn here(&self) -> usize {
        self.at
    }

    pub(crate) fn steps(&self) -> &'a [Step] {
        self.steps
    }

    /// Whether this instruction goes elsewhere, and not by an exception.
    pub(crate) fn is_branch(&self) -> bool {
        !matches!(self.steps[self.at].kind, Kind::Next | Kind::Exception)
    }

    /// This instruction's word.
    pub(crate) fn word(&self) -> u32 {
        self.steps[self.at].word
    }

    /// The flags that are read before they are written again after what was taken in so far.
    pub(crate) fn live_flags(&self) -> u8 {
        self.steps[self.at + usize::from(self.fused) - 1].live
    }

    /// The conditions, a bit for each, of the first instruction straight on that has some, if it finds this one's flags.
    pub(crate) fn next_conditions(&self) -> u16 {
        /// What a compiler puts between is a constant or two.
        const FAR: usize = 8;
        let from = self.at + usize::from(self.fused);
        let words = self.word() + u32::from(self.fused)..;
        for (word, step) in words.zip(self.steps[from..].iter().take(FAR)) {
            let conditions = step.inst.conditions();
            if step.word != word || step.leader {
                return 0;
            }
            if conditions != 0 || step.defs.nzcv != 0 {
                return conditions;
            }
        }
        0
    }

    /// Whether flags may be read before they are written from so many instructions after this one on, straight on. Ask before any is taken in.
    pub(crate) fn are_flags_needed_at(&self, later: usize) -> bool {
        let step = self.steps.get(self.at + later);
        let step = step.filter(|step| step.word as usize == self.word() as usize + later);
        step.is_none_or(|step| step.needs != 0)
    }

    /// Whether the flags are overwritten on the way straight on, whose first step is `at` and has this word,
    /// before anything needs them in memory.
    fn flags_die(&self, at: usize, word: u32) -> bool {
        /// Longer ways are rare.
        const FAR: usize = 16;
        for (word, step) in (word..).zip(self.steps[at..].iter().take(FAR)) {
            if step.word != word || step.leader && step.needs != 0 {
                return false;
            }
            if step.needs == 0 || step.live & !step.defs.nzcv == 0 {
                return true;
            }
            let leaves_them = matches!(
                step.inst,
                Inst::Load { .. }
                    | Inst::LoadPair { .. }
                    | Inst::Store { .. }
                    | Inst::StorePair { .. }
                    | Inst::Adr { .. }
                    | Inst::Adrp { .. }
                    | Inst::MovWide { .. }
                    | Inst::AddSubImm { .. }
                    | Inst::AddSubReg { .. }
                    | Inst::CondSel { .. }
                    | Inst::BCond { .. }
            );
            if !leaves_them {
                return false;
            }
        }
        false
    }

    /// Whether flags from before this instruction, which sets none, are still to be read, and are in EFLAGS
    /// alone. Then code that leaves them there is worth an instruction more: it saves saving them, and
    /// mostly getting them back.
    pub(crate) fn flags_wait(&self) -> bool {
        self.live_flags() != 0 && self.flags.host.is_some() && !self.flags.saved
    }

    // ------------------------------------------------------------------ registers

    /// An ARM register's place in the vCPU.
    fn slot(register: Reg) -> Mem {
        const _: () = assert!(offset_of!(Cpu, sp) == offset_of!(Cpu, x) + 31 * 8);
        Mem::state(offset_of!(Cpu, x) + 8 * usize::from(register.0))
    }

    /// The host register that holds an ARM one, if one does.
    pub(crate) fn home(&self, register: Reg) -> Option<Gpr> {
        let register = usize::from(register.0);
        let held = register < 32;
        held.then(|| self.maps.host(&self.now, register))?.map(Gpr)
    }

    /// Frees host registers that hold ARM ones until [`Emitter::put_back`], for instructions that need
    /// more than the scratch ones. What is in them goes to its place in the vCPU, and a row of its own,
    /// which begins here, says so. Comes before anything else that an emitter does.
    pub(crate) fn displace(&mut self, registers: &[Gpr]) {
        self.displace_with(registers, &[]);
    }

    /// The same with the homes of some ARM vector registers.
    pub(crate) fn displace_with(&mut self, registers: &[Gpr], vectors: &[V]) {
        let mut map = self.now;
        for at in 0..32 {
            if let Some(host) = self.maps.host(&self.now, at).map(Gpr)
                && registers.contains(&host)
            {
                self.asm.store(Width::B64, Self::slot(Reg(at as u8)), host);
                map.plan &= !(1 << at);
                map.own &= !(1 << at);
            }
        }
        let mut homes = 0;
        for &v in vectors {
            if let Some(home) = self.vector_home(v) {
                homes |= 1 << home.0;
                self.asm.vector_store_all(Self::vector_slot(v), home);
                map.plan &= !vector_bit(v);
            }
        }
        let word = self.word();
        self.end(word);
        self.displaced = Some(core::mem::replace(&mut self.now, map));
        self.begin();
        self.asm.free(registers);
        self.asm.free_vectors(homes);
    }

    /// This vector register, whose home was displaced, has its value there by now.
    pub(crate) fn vector_came_home(&mut self, register: V) {
        self.now.plan |= vector_bit(register);
        self.vector_is_now(register, Size::Q);
    }

    /// The registers go back to where they were. All that is left of the instruction is to leave them
    /// alone.
    pub(crate) fn put_back(&mut self) {
        let Some(before) = self.displaced.take() else {
            return;
        };
        let way = self.maps.way(&self.now, &before);
        for at in members(way.loads) {
            match (self.maps.host(&before, at), at.checked_sub(32)) {
                (Some(host), None) => {
                    let slot = Self::slot(Reg(at as u8));
                    self.asm.mov(Width::B64, Gpr(host), slot);
                }
                (Some(host), Some(v)) => {
                    let slot = Self::vector_slot(V(v as u8));
                    self.asm.vector_load_all(Xmm(host), slot);
                }
                (None, _) => {}
            }
        }
        self.now = before;
    }

    /// The register's value as an operand: where it is, or in `scratch` for ZR, which is nowhere.
    pub(crate) fn operand(&mut self, register: Reg, scratch: Gpr) -> Rm {
        if register == Reg::ZR {
            self.asm.mov_imm(scratch, 0);
            return scratch.into();
        }
        self.home(register)
            .map_or(Rm::Mem(Self::slot(register)), Rm::Reg)
    }

    /// A host register with the value: its home, not to be written, or `scratch`.
    pub(crate) fn read(&mut self, register: Reg, scratch: Gpr) -> Gpr {
        match self.operand(register, scratch) {
            Rm::Reg(home) => home,
            Rm::Mem(slot) => {
                self.asm.mov(Width::B64, scratch, slot);
                scratch
            }
        }
    }

    /// `to`, which is no ARM register's home, = the value.
    pub(crate) fn copy(&mut self, width: Width, to: Gpr, register: Reg) {
        let from = self.operand(register, to);
        if from != Rm::Reg(to) {
            self.asm.mov(width, to, from);
        }
    }

    /// Where to put a new value: the register's home, or `scratch`. [`Emitter::write`] ends it.
    pub(crate) fn dest(&self, register: Reg, scratch: Gpr) -> Gpr {
        self.new_home(register).unwrap_or(scratch)
    }

    /// Where the register's new value goes: to its home, also if that is still empty.
    fn new_home(&self, register: Reg) -> Option<Gpr> {
        let at = usize::from(register.0);
        if at < 32 && self.gains >> at & 1 != 0 {
            return self.maps.own_host(self.at, at).map(Gpr);
        }
        self.home(register)
    }

    /// The register = all 64 bits of `from`.
    pub(crate) fn write(&mut self, register: Reg, from: Gpr) {
        if register == Reg::ZR {
            return;
        }
        let home = self.new_home(register);
        self.comes_home(usize::from(register.0));
        match home {
            Some(home) => self.asm.mov(Width::B64, home, from),
            None => self.asm.store(Width::B64, Self::slot(register), from),
        }
    }

    /// If this register, by its place in [`Set`], was to come home by being written, that is now.
    pub(crate) fn comes_home(&mut self, at: usize) {
        if self.gains >> at & 1 != 0 {
            self.gains &= !(1 << at);
            self.maps.came_home(&mut self.now, self.at, at);
        }
    }

    /// The place of a vector register in the vCPU.
    pub(crate) fn vector_slot(register: V) -> Mem {
        Mem::state(offset_of!(Cpu, v) + 16 * usize::from(register.0))
    }

    /// The host register that holds a vector register, if one does.
    pub(crate) fn vector_home(&self, register: V) -> Option<Xmm> {
        let at = 32 + usize::from(register.0);
        self.maps.host(&self.now, at).map(Xmm)
    }

    /// Where the register's new value goes: to its home, also if that is still empty.
    pub(crate) fn new_vector_home(&self, register: V) -> Option<Xmm> {
        let at = 32 + usize::from(register.0);
        if self.gains >> at & 1 != 0 {
            return self.maps.own_host(self.at, at).map(Xmm);
        }
        self.vector_home(register)
    }

    // ------------------------------------------------------------------ flags

    /// EFLAGS now holds this instruction's NZCV. Called right after the host instruction that made
    /// them; what follows must leave them alone.
    pub(crate) fn set_flags(&mut self, form: Form) {
        self.lost = self.lost.or(self.asm.flags_lost());
        self.asm.keep_flags();
        self.made_flags = true;
        self.flags = Flags {
            host: Some(form),
            saved: false,
        };
    }

    /// This instruction's NZCV is in `Cpu.flags`, in the saved form.
    pub(crate) fn flags_are_saved(&mut self) {
        self.lost = self.lost.or(self.asm.flags_lost());
        self.made_flags = true;
        self.flags = Flags::SAVED;
    }

    /// Makes sure that NZCV is in `Cpu.flags`, or has the instruction emitted again when it is; then
    /// this is false, and what the emitter does meanwhile doesn't matter.
    pub(crate) fn have_saved(&mut self) -> bool {
        self.wants_saved |= !self.flags.saved;
        self.flags.saved
    }

    /// Whether [`Emitter::test`] of this condition changes the flags in EFLAGS.
    pub(crate) fn inverts_carry(&self, cond: Cond) -> bool {
        self.flags.host == Some(Form::Carry) && matches!(cond, Cond::Hi | Cond::Ls)
    }

    /// The test for a condition. Before any use of `rax`, which it may overwrite, and of EFLAGS.
    pub(crate) fn test(&mut self, cond: Cond) -> Test {
        if matches!(cond, Cond::Al | Cond::Nv) {
            return Test::Always;
        }
        let invert = self.inverts_carry(cond);
        let mut form = self.host_flags();
        if invert {
            self.asm.invert_carry();
            self.set_flags_from(Form::Borrow);
            form = Form::Borrow;
        }
        test(cond, form)
    }

    /// CF = C, or its inverse. The same rules as for [`Emitter::test`].
    pub(crate) fn carry(&mut self, inverse: bool) {
        let has = match self.sum_flags() {
            Some(Form::Borrow) => true,
            Some(_) => false,
            None => return,
        };
        if has != inverse {
            let other = if inverse { Form::Borrow } else { Form::Carry };
            self.asm.invert_carry();
            self.set_flags_from(other);
        }
    }

    /// C becomes its inverse and the others stay, which is another name for what EFLAGS holds.
    pub(crate) fn invert_c(&mut self) {
        let Some(form) = self.sum_flags() else {
            return;
        };
        // AND leaves CF and OF clear, as a subtraction does that sets C and not V.
        self.set_flags(if form == Form::Borrow {
            Form::Carry
        } else {
            Form::Borrow
        });
    }

    /// AXFLAG behind a comparison of numbers whose own flags are still in EFLAGS: these are what it makes of them, in the form a subtraction
    /// leaves, so there is nothing to do. False if they aren't there, or the operands are exchanged.
    pub(crate) fn compared_as_x86(&mut self) -> bool {
        let is_there = self.flags.host == Some(Form::Compare { swapped: false });
        if is_there {
            self.host_flags();
            self.set_flags(Form::Borrow);
        }
        is_there
    }

    /// NZCV in EFLAGS as an instruction of integers leaves them. `None`: the instruction is emitted
    /// again, as with [`Emitter::have_saved`].
    fn sum_flags(&mut self) -> Option<Form> {
        if let Some(Form::Compare { .. }) = self.flags.host {
            if !self.have_saved() {
                return None;
            }
            // EFLAGS still have the comparison's own form, in which CF is something else.
            self.flags.host = None;
        }
        Some(self.host_flags())
    }

    /// The flags this instruction has just set, in the form a subtraction leaves.
    pub(crate) fn borrow_form(&mut self) {
        match self.flags.host {
            Some(Form::Carry) => self.asm.invert_carry(),
            Some(Form::Logic) => self.asm.set_carry(),
            Some(Form::Borrow | Form::Compare { .. }) | None => return,
        }
        self.set_flags(Form::Borrow);
    }

    /// NZCV in EFLAGS, from memory if they aren't there.
    fn host_flags(&mut self) -> Form {
        if let Some(form) = self.flags.host {
            if self.flags.saved {
                // Its row says that they are in memory.
                self.count_on_known();
            }
            return form;
        }
        self.asm
            .mov(Width::B32, RAX, Mem::state(offset_of!(Cpu, flags)));
        self.asm.ax_to_flags();
        self.set_flags_from(Form::Borrow);
        Form::Borrow
    }

    /// The same flags in another form.
    fn set_flags_from(&mut self, form: Form) {
        let (saved, made) = (self.flags.saved, self.made_flags);
        self.set_flags(form);
        (self.flags.saved, self.made_flags) = (saved, made);
    }

    /// Sees to it that the flags are in `Cpu.flags`, in a row of its own if they aren't yet. `word` is
    /// the instruction whose code comes next, with a `commit` of 1, or the one before, with 0.
    fn save(&mut self, word: u32, commit: u16) {
        if self.flags.saved {
            return;
        }
        let at = self.flags.at();
        // Without a form nobody reads them any more, and old ones do.
        let Some(form) = self.flags.host.replace(Form::Borrow) else {
            self.flags = Flags::SAVED;
            return;
        };
        let start = self.asm.position();
        match form {
            Form::Borrow => {}
            Form::Carry => self.asm.invert_carry(),
            Form::Logic => self.asm.set_carry(),
            Form::Compare { swapped } => {
                self.compared_to_ax(swapped);
                self.flags.host = Some(form);
            }
        }
        if !matches!(form, Form::Compare { .. }) {
            self.asm.flags_to_ax();
        }
        self.asm
            .store(Width::B32, Mem::state(offset_of!(Cpu, flags)), RAX);
        self.flags.saved = true;
        self.push_row(start, word, at, commit);
    }

    /// `ax` = the saved form of a comparison of floating-point numbers.
    pub(crate) fn compared_to_ax(&mut self, swapped: bool) {
        const N: u32 = 1 << 31;
        const Z: u32 = 1 << 30;
        const C: u32 = 1 << 29;
        const V: u32 = 1 << 28;
        let saved = |nzcv| u64::from(state::Flags::from_arm(nzcv).0);
        let (below, above) = if swapped { (C, N) } else { (N, C) };
        self.asm.mov_imm(RAX, saved(above));
        // Unordered sets all three, so it comes last.
        for (on, nzcv) in [(Cc::B, below), (Cc::E, Z | C), (Cc::P, C | V)] {
            self.asm.mov_imm(RCX, saved(nzcv));
            self.asm.cmov(Width::B32, on, RAX, RCX);
        }
    }

    // ------------------------------------------------------------------ ways on

    /// Goes to an ARM word if `test` holds, at the end of a branch to there. Flags are where that word expects them.
    pub(crate) fn go_if(&mut self, test: Test, word: i64) {
        let next = self.at + usize::from(self.fused);
        let is_aside =
            |step: &&Step| step.aside != self.aside && step.word == self.steps[next - 1].word + 1;
        if let Some(behind) = self.steps.get(next).filter(is_aside) {
            // Where it leads comes next, if that is the next of those that are being emitted.
            let on = self.steps[next..]
                .iter()
                .position(|step| step.aside == self.aside);
            if let Some(on) = on.map(|on| next + on)
                && self.region.find(word) == Some(on)
            {
                self.go_with(test.not(), behind.word.into(), None);
                self.turned = Some(on);
                return;
            }
        }
        self.go_with(test, word, None);
    }

    /// The same, where the way there brings this NZCV to the instruction at a word, which is a branch.
    pub(crate) fn go_with(&mut self, test: Test, word: i64, brings: Option<(u8, u32)>) {
        // On the way out of a pair of exclusives there is something to do.
        let links = brings.is_none()
            && self.is_ready_to_leave()
            && !self.is_inside(word)
            && self.steps[self.at + usize::from(self.fused) - 1].pair != Pair::Open;
        for jump in self.jumps_if(test, links).into_iter().flatten() {
            if links {
                self.exit_from(jump, word);
            } else {
                self.go(jump, word, brings);
            }
        }
    }

    /// Jumps that are taken if the test holds. `links`: the cache is to link them.
    fn jumps_if(&mut self, test: Test, links: bool) -> [Option<Near>; 2] {
        if matches!(test, Test::Always) && !links && !self.targets.is_empty() {
            self.quarter = self.quarter.wrapping_add(1);
            return [Some(self.asm.jump_in(self.quarter % 4)), None];
        }
        let asm = &mut self.asm;
        let jump_if = if links { Asm::exit_if } else { Asm::jump_if };
        match test {
            Test::Never => [None, None],
            Test::Always if links => [Some(asm.exit()), None],
            Test::Always => [Some(asm.jump()), None],
            Test::One(cc) => [Some(jump_if(asm, cc)), None],
            Test::Either(a, b) => [a, b].map(|cc| Some(jump_if(asm, cc))),
            Test::Both(a, b) => {
                let not = asm.skip_if(a.not());
                let jump = jump_if(asm, b);
                asm.land(not);
                [Some(jump), None]
            }
        }
    }

    /// Goes with this NZCV to where [`Emitter::land_with_flags`] comes next in this instruction, if the test
    /// holds.
    pub(crate) fn skip_with(&mut self, test: Test, nzcv: u8) {
        for jump in self.jumps_if(test, false).into_iter().flatten() {
            self.leave(jump, Away::Flags(nzcv, 0), false);
        }
    }

    /// Where the ways of [`Emitter::skip_with`] come in, if there were any.
    pub(crate) fn land_with_flags(&mut self) {
        let skips = |cold: &Cold| matches!(cold.to, Away::Flags(..));
        if !self.cold[self.row_cold..].iter().any(skips) {
            return;
        }
        // All ways end in one form.
        self.borrow_form();
        // They bring the state before the branch, which is not the one that the row until here began with.
        self.end_row(self.steps[self.at].word, self.done);
        let _: Mark = self.asm.begin();
        (self.rowed, self.lost, self.row_flags) = (self.done, None, self.flags.at());
        self.row_enters = false;
        let here = self.asm.position();
        for cold in &mut self.cold[self.row_cold..] {
            if let Away::Flags(_, back) = &mut cold.to {
                *back = here;
            }
        }
    }

    /// Whether a word begins code of this unit that jumps may lead to.
    pub(crate) fn is_inside(&self, word: i64) -> bool {
        let step = self.region.find(word);
        step.is_some_and(|step| self.steps[step].leader)
    }

    /// Whether nothing is to be done to have the registers where `there` has them.
    fn is_at(&self, there: &Held) -> bool {
        self.maps.way(&self.there(), there).is_none()
    }

    /// Where the registers are, with those that may be new by now after the instructions taken in.
    fn there(&self) -> Held {
        let mut there = self.now;
        if there.own == 0 {
            return there;
        }
        for step in &self.steps[self.at..self.at + usize::from(self.fused)] {
            there.wrote(step.defs);
        }
        there
    }

    /// Lets a jump lead to an ARM word, in this unit or not.
    fn go(&mut self, jump: Near, word: i64, brings: Option<(u8, u32)>) {
        // A step that is a part of a fused one has no code of its own, but then it is no leader.
        match self
            .region
            .find(word)
            .filter(|&step| self.steps[step].leader)
        {
            Some(step)
                if self.is_at(&self.leads_to(step))
                    && self.steps[step].open == self.open
                    && (self.steps[step].needs == 0
                        || self.flags.are_saved() && brings.is_none()) =>
            {
                self.jumps.push((jump, step));
            }
            Some(step) => {
                let reads = self.steps[step].needs != 0;
                self.leave(jump, Away::Step(step), false);
                self.bring(brings.filter(|_| reads));
            }
            None => {
                self.leave(jump, Away::Word(word), false);
                self.bring(brings);
            }
        }
    }

    /// Has the last way out bring this.
    fn bring(&mut self, brings: Option<(u8, u32)>) {
        if let Some(cold) = self.cold.last_mut() {
            cold.brings = brings;
        }
    }

    /// Lets a jump or a call lead out of the unit. `changed`: the instruction has done something by
    /// then that must not be done again.
    pub(crate) fn leave(&mut self, from: Near, to: Away, changed: bool) {
        debug_assert!(
            changed || self.done != 0 || self.asm.changed().is_none() && !self.made_flags,
            "{} would be started again on this way, behind a change: say what is done",
            self.steps[self.at].inst
        );
        self.lead_out(from, to, changed);
    }

    fn lead_out(&mut self, from: Near, to: Away, changed: bool) {
        if let Away::Through(..) | Away::Again(..) | Away::Tables(_) | Away::ByHand(Some(_)) = to {
            self.vector_halves_may_be_written();
        }
        let at = self.at + usize::from(self.done);
        self.cold.push(Cold {
            from,
            to,
            at,
            word: self.steps[at].word,
            changed,
            map: self.there(),
            then: None,
            flags: self.flags,
            open: self.open,
            brings: None,
        });
    }

    /// Has the runtime do the instruction if `cc` holds, which must not have changed anything yet. A
    /// destination gets the same zeros from it as from the code here.
    pub(crate) fn rare_if(&mut self, cc: Cc) {
        let jump = self.asm.jump_if(cc);
        self.leave(jump, Away::Through(Stub::Op(0), 0), false);
    }

    /// The same where this unit counts on what `cc` says from here on: the vCPU goes on with the next instruction through a lookup.
    pub(crate) fn rare_elsewhere_if(&mut self, cc: Cc) {
        let jump = self.asm.jump_if(cc);
        self.leave(jump, Away::Operate, false);
    }

    /// The same behind changes that have all been put back, so that the instruction can be started again.
    pub(crate) fn rare_if_put_back(&mut self, cc: Cc) {
        let jump = self.asm.jump_if(cc);
        self.lead_out(jump, Away::Through(Stub::Op(0), 0), false);
    }

    /// The same for an instruction that accesses memory: all of it is done by hand. The vCPU goes on with the
    /// next one through a lookup, as this unit may count on what `cc` says from here on. `tables`: as [`Away::ByHand`] has it.
    pub(crate) fn by_hand_if(&mut self, cc: Cc, tables: Option<u32>) {
        let jump = self.asm.jump_if(cc);
        self.leave(jump, Away::ByHand(tables), false);
    }

    /// The same on a way on which nothing has changed, though the code before this has done so on another.
    pub(crate) fn by_hand_if_other(&mut self, cc: Cc) {
        let jump = self.asm.jump_if(cc);
        self.lead_out(jump, Away::ByHand(None), false);
    }

    /// Has code for the other way of doing the instruction, off the main way, do it if `cc` holds. Nothing
    /// may have changed yet. That code comes from the same emitter, which gets true from
    /// [`Emitter::is_again`] then.
    pub(crate) fn again_if(&mut self, cc: Cc) {
        self.vector_scratch_is_gone();
        let jump = self.asm.jump_if(cc);
        self.leave(jump, Away::Again(self.at, 0), false);
    }

    pub(crate) fn is_again(&self) -> bool {
        self.again
    }

    /// Has the runtime do the instruction. The flags it sets, if it does, are then in `Cpu.flags`.
    pub(crate) fn operate(&mut self) {
        self.stub(Stub::Op(0));
    }

    /// Goes to the code of the ARM address in `register`, or to the runtime for it: [`Stub::Lookup`], where the host looks
    /// into the lookup table for all units. This is for the ways that few take. EL0's BR has
    /// [`Emitter::look_up_here`].
    pub(crate) fn look_up(&mut self, register: Gpr) {
        self.asm.mov(Width::B64, RAX, register);
        let jump = self.asm.jump();
        self.looks_up(jump);
    }

    /// Has the jump or call lead to [`Stub::Lookup`], with the ARM address in `rax`.
    pub(crate) fn looks_up(&mut self, from: Near) {
        self.out.relocs.push(Reloc::Stub {
            at: Asm::displacement(from),
            id: Stub::Lookup,
        });
    }

    /// The same by code of its own, in place, for EL0. An interpreter goes on to its next operation by BR, and the CPU guesses worse
    /// where all of them do so by one jump: Lua took 1.1 % more cycles on Zen 4. In EL1 the cache's guesses are in front.
    fn look_up_here(&mut self, register: Gpr) {
        let table = offset_of!(Vcpu, shown) + offset_of!(state::Shown, lookup);
        let mask = offset_of!(Vcpu, shown) + offset_of!(state::Shown, lookup_mask);
        let [entry, ..] = self.plan.vector_scratch().map(Xmm);
        self.asm.mov(Width::B64, RAX, register);
        self.asm.lea_scaled(Width::B64, RCX, RAX, 2);
        for (op, field) in [(Alu::And, mask), (Alu::Add, table)] {
            self.asm.alu(Width::B64, op, RCX, Mem::state(field));
        }
        // Both halves in one access, as another vCPU may be writing the entry, and that one says whether to go there. But the
        // address comes to the jump some 6 cycles sooner by a load of its own than out of a vector register.
        self.asm.with_own_pointers(|asm| {
            asm.mov(Width::B64, RDX, Mem::at(RCX, 8));
            asm.vector_load(entry, Mem::at(RCX, 0));
        });
        self.asm.low_half(RCX, entry);
        self.asm.alu(Width::B64, Alu::Cmp, RCX, RAX);
        let other = self.asm.skip_if(Cc::Ne);
        self.asm.high_half(RCX, entry);
        self.asm.alu(Width::B64, Alu::Cmp, RCX, RDX);
        let overtaken = self.asm.skip_if(Cc::Ne);
        self.asm.jump_to(RDX);
        self.asm.land(other);
        self.asm.land(overtaken);
        let miss = self.asm.jump();
        self.looks_up(miss);
    }

    /// Whether the cache may remember where branches to an address in a register go. In ring 3 the CPU does it as well.
    pub(crate) fn has_sites(&self) -> bool {
        self.ctx.has(Ctx::EL1)
    }

    /// Lets the cache put something between this jump or call and the lookup for `rax` that it leads to.
    fn site(&mut self, from: Near) {
        let at = Asm::displacement(from);
        self.out.relocs.push(Reloc::Site { at });
    }

    /// Goes to the address in `register`: to one of the places the region knows for this branch, without
    /// leaving the unit, or else by [`Emitter::look_up`].
    pub(crate) fn branch_to(&mut self, register: Reg) {
        let number = self.steps[self.at].switch.map(usize::from);
        let words = number.and_then(|number| {
            let targets = &self.targets[number];
            // They are sorted.
            let (first, last) = (targets.first()?, targets.last()?);
            let word = |&at: &u32| self.steps[at as usize].word;
            Some((number, word(first), word(last)))
        });
        let Some((number, first, last)) = words else {
            if self.passed_by == Some(self.word()) {
                let to = self.read(register, RAX);
                return self.look_up(to);
            }
            if !self.has_sites() {
                let to = self.read(register, RAX);
                return self.look_up_here(to);
            }
            self.copy(Width::B64, RAX, register);
            let jump = self.asm.exit();
            self.site(jump);
            self.asm.aim(jump, self.asm.position());
            return self.look_up(RAX);
        };
        // How many words behind the first one it goes. An address between two words, or before the first,
        // becomes a large number.
        let mut index = RAX;
        match self.sum_of_place(register) {
            Some((place, entry, 2, since)) if place % 4 == 0 => {
                self.count_on_since(since);
                let entry = self.read(entry, RAX);
                match place / 4 - i64::from(first) {
                    0 => index = entry,
                    words => {
                        self.asm.lea(Width::B64, RAX, Mem::at(entry, words as i32));
                    }
                }
            }
            Some((place, entry, 0, since)) => {
                self.count_on_since(since);
                let entry = self.read(entry, RAX);
                let bytes = place - i64::from(first) * 4;
                self.asm.lea(Width::B64, RAX, Mem::at(entry, bytes as i32));
                self.asm.rorx(Width::B64, RAX, RAX, 2);
            }
            _ => {
                self.copy(Width::B64, RAX, register);
                self.guest_address(RCX, i64::from(first) * 4);
                self.asm.alu(Width::B64, Alu::Sub, RAX, RCX);
                self.asm.rorx(Width::B64, RAX, RAX, 2);
            }
        }
        self.asm
            .alu_imm(Width::B64, Alu::Cmp, index, (last - first) as i32);
        let other = self.asm.jump_if(Cc::A);
        let table = self.asm.lea_here(RCX);
        let place = Mem::indexed(RCX, index, 2, 0);
        self.asm.with_own_pointers(|asm| {
            asm.sign_extend(Width::B64, Width::B32, RAX, place);
        });
        self.asm.alu(Width::B64, Alu::Add, RAX, RCX);
        self.asm.jump_to(RAX);
        self.switches.push(Switch {
            number,
            map: self.there(),
            word: self.word(),
            register,
            first,
            other,
            table,
        });
    }

    /// The place, a register and a shift whose sum the instruction right before put in `register`, if the
    /// other register still has what was added, and the word that made the place. Compilers go to a case so.
    fn sum_of_place(&self, register: Reg) -> Option<(i64, Reg, u8, u32)> {
        // What every way to here goes through, last first.
        let step = self.steps[self.at];
        let before = self.steps[..self.at].iter().rev();
        let mut run = before.scan((step.word, step.leader), |(word, joined), step| {
            let goes_on = !*joined && step.word + 1 == *word;
            (*word, *joined) = (step.word, step.leader);
            goes_on.then_some(step)
        });
        let Inst::AddSubReg {
            sf: true,
            sub: false,
            rd,
            rn,
            rm,
            shift: Shift::Lsl,
            amount,
            ..
        } = run.next()?.inst
        else {
            return None;
        };
        let place = run.find(|step| step.inst.defs().x >> rn.0 & 1 != 0)?;
        match place.inst {
            Inst::Adr { off, .. } if rd == register && rm != rd && rm != Reg::ZR => {
                let to = i64::from(place.word) * 4 + i64::from(off);
                Some((to, rm, amount, place.word))
            }
            _ => None,
        }
    }

    /// The rest of a switch, off the main way: what leaves the unit, the ways to places with another
    /// map, and the table.
    fn finish_switch(&mut self, switch: &Switch) {
        let other = self.asm.position();
        self.asm.aim(switch.other, other);
        // It is no instruction that leaves them open.
        self.open = false;
        (self.now, self.flags) = (switch.map, Flags::SAVED);
        self.rearrange(self.maps.plan(), switch.word, NEVER);
        self.push_row(self.asm.position(), switch.word, FlagsAt::Saved, NEVER);
        let to = self.read(switch.register, RAX);
        self.look_up(to);

        let targets = &self.targets[switch.number];
        let mut places = Vec::new();
        for &at in targets {
            let (at, word) = (at as usize, self.steps[at as usize].word);
            let there = self.leads_to(at);
            let stays = self.maps.way(&switch.map, &there).is_none();
            let place = if stays && !self.steps[at].open {
                self.places[at].unwrap_or(other)
            } else {
                let place = self.asm.position();
                (self.now, self.flags, self.open) = (switch.map, Flags::SAVED, false);
                self.go_on_in(at, switch.word);
                place
            };
            let index = (word - switch.first) as usize;
            places.resize(index, other);
            places.push(place);
        }
        self.asm.table(switch.table, places);
    }

    /// Calls the runtime.
    pub(crate) fn stub(&mut self, id: Stub) {
        self.go_to_stub(id);
    }

    /// The same. Gives where the jump is that comes behind a call of itself, if the stub is not called: from there on a word is on the
    /// return stack for the stub to take off.
    fn go_to_stub(&mut self, id: Stub) -> Option<u32> {
        // It may change any register.
        *self.zeros = Zeros::default();
        let (to, behind) = if id.is_called() {
            (self.asm.call(), None)
        } else {
            // The CPU expects the one that is called to return, and would guess the next return wrong, and each one after it.
            // But it knows a call of what is right behind for what it is: a way to have one's own address.
            let _behind = self.asm.call();
            // An interrupt here finds a word more on the stack.
            self.asm.changed_elsewhere();
            let behind = self.asm.position();
            (self.asm.jump(), Some(behind))
        };
        if id.behind().is_some() {
            // What it did is not to be done twice.
            self.asm.changed_elsewhere();
        }
        self.out.relocs.push(Reloc::Stub {
            at: Asm::displacement(to),
            id,
        });
        behind
    }

    /// `to` = the address of the request's first word, plus `add` bytes.
    pub(crate) fn guest_address(&mut self, to: Gpr, add: i64) {
        let at = self.asm.mov_imm64(to, 0);
        self.out.relocs.push(Reloc::GuestPc { at, add });
    }

    /// Behind a call, where the function comes back to: takes the ARM address off the return stack. What
    /// an emitter does for a call ends with this.
    pub(crate) fn come_back(&mut self) {
        let word = self.word();
        self.end(word);
        let start = self.asm.position();
        // A byte, where an addition takes four. No scratch register holds anything here.
        self.asm.pop(RCX);
        self.push_row(start, word, FlagsAt::Saved, 0);
        self.begin();
    }
}

/// Which test on EFLAGS in this form says that `cond` holds.
fn test(cond: Cond, form: Form) -> Test {
    use Cc::{A, Ae, B, Be, E, G, Ge, Np, O, P, S};
    use Test::{Both, Either, One};
    const POSITIVE: [Cond; 8] = [
        Cond::Eq,
        Cond::Cs,
        Cond::Mi,
        Cond::Vs,
        Cond::Hi,
        Cond::Ge,
        Cond::Gt,
        Cond::Al,
    ];
    let positive = POSITIVE[cond as usize / 2];
    let test = match (positive, form) {
        (Cond::Eq, Form::Compare { .. }) => Both(E, Np),
        (Cond::Vs, Form::Compare { .. }) => One(P),
        // Less is N, equal Z and C, greater C, unordered C and V.
        (Cond::Cs, Form::Compare { swapped: false }) => Either(Ae, P),
        (Cond::Cs, Form::Compare { swapped: true }) => One(Be),
        (Cond::Mi, Form::Compare { swapped: false }) => Both(B, Np),
        (Cond::Mi, Form::Compare { swapped: true }) => One(A),
        (Cond::Hi, Form::Compare { swapped: false }) => Either(A, P),
        (Cond::Hi, Form::Compare { swapped: true }) => One(B),
        (Cond::Ge, Form::Compare { swapped: false }) => One(Ae),
        (Cond::Ge, Form::Compare { swapped: true }) => Both(Be, Np),
        (Cond::Gt, Form::Compare { swapped: false }) => One(A),
        (Cond::Gt, Form::Compare { swapped: true }) => Both(B, Np),

        (Cond::Eq, _) => One(E),
        (Cond::Mi, _) => One(S),
        (Cond::Vs | Cond::Cs | Cond::Hi, Form::Logic) => Test::Never,
        (Cond::Vs, _) => One(O),
        (Cond::Cs, Form::Borrow) => One(Ae),
        (Cond::Cs, _) => One(B),
        // `Emitter::test` has brought them into this form.
        (Cond::Hi, _) => One(A),
        (Cond::Ge, _) => One(Ge),
        (Cond::Gt, _) => One(G),
        _ => return Test::Always,
    };
    if cond == positive { test } else { test.not() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NZCV of what x86's flags in this form stand for, by `state`'s word.
    fn nzcv(form: Form, eflags: u64) -> u32 {
        let flags = Flags {
            host: Some(form),
            saved: false,
        };
        state::to_arm(flags.at(), state::Flags::CLEAR, eflags) >> 28
    }

    fn arm_holds(cond: Cond, nzcv: u32) -> bool {
        let [n, z, c, v] = [3, 2, 1, 0].map(|bit| nzcv >> bit & 1 != 0);
        let holds = match cond as u32 / 2 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => return true,
        };
        holds != (cond as u32 % 2 == 1)
    }

    fn cpu_holds(cc: Cc, eflags: u64) -> bool {
        let [cf, pf, zf, sf, of] = [0, 2, 6, 7, 11].map(|bit| eflags >> bit & 1 != 0);
        let holds = match cc as u32 / 2 {
            0 => of,
            1 => cf,
            2 => zf,
            3 => cf || zf,
            4 => sf,
            5 => pf,
            6 => sf != of,
            _ => sf != of || zf,
        };
        holds != (cc as u32 % 2 == 1)
    }

    fn test_holds(test: Test, eflags: u64) -> bool {
        match test {
            Test::Always => true,
            Test::Never => false,
            Test::One(a) => cpu_holds(a, eflags),
            Test::Both(a, b) => cpu_holds(a, eflags) && cpu_holds(b, eflags),
            Test::Either(a, b) => cpu_holds(a, eflags) || cpu_holds(b, eflags),
        }
    }

    const CONDITIONS: [Cond; 14] = [
        Cond::Eq,
        Cond::Ne,
        Cond::Cs,
        Cond::Cc,
        Cond::Mi,
        Cond::Pl,
        Cond::Vs,
        Cond::Vc,
        Cond::Hi,
        Cond::Ls,
        Cond::Ge,
        Cond::Lt,
        Cond::Gt,
        Cond::Le,
    ];
    const CF: u64 = 1 << 0;
    const PF: u64 = 1 << 2;
    const ZF: u64 = 1 << 6;
    const SF: u64 = 1 << 7;
    const OF: u64 = 1 << 11;

    fn check(form: Form, values: &[u64], conditions: impl Fn(Cond) -> bool) {
        for &eflags in values {
            for cond in CONDITIONS.into_iter().filter(|&cond| conditions(cond)) {
                let arm = arm_holds(cond, nzcv(form, eflags));
                let test = test(cond, form);
                assert_eq!(
                    test_holds(test, eflags),
                    arm,
                    "{cond:?} {form:?} {eflags:#x}"
                );
                assert_eq!(
                    test_holds(test.not(), eflags),
                    !arm,
                    "not {cond:?} {form:?}"
                );
            }
        }
    }

    #[test]
    fn a_test_on_eflags_says_what_the_condition_says() {
        let all: Vec<u64> = (0..16)
            .map(|n: u32| {
                let bits = [CF, ZF, SF, OF].into_iter().zip(0..);
                bits.filter(|(_, bit)| n >> bit & 1 != 0)
                    .map(|(flag, _)| flag)
                    .sum()
            })
            .collect();
        check(Form::Borrow, &all, |_| true);
        // `Emitter::test` inverts the carry for the other two.
        check(Form::Carry, &all, |c| !matches!(c, Cond::Hi | Cond::Ls));
        // AND leaves CF and OF clear.
        check(Form::Logic, &[0, ZF, SF], |_| true);
        for swapped in [false, true] {
            let form = Form::Compare { swapped };
            check(form, &[0, CF, ZF, ZF | PF | CF], |_| true);
        }
    }
    /// Has an emitter know something of each kind, change it, and take that back.
    #[test]
    fn all_that_an_instruction_changed_is_taken_back() {
        use crate::vector::Spread;
        type Change = fn(&mut Emitter<'_>);
        const KNOWN: [Change; 9] = [
            |e| e.vector_is_now(V(1), Size::S),
            |e| e.vector_is_now(V(2), Size::D),
            |e| *e.zeros = Zeros::where_ways_meet(Some(&[1 << 3, 1 << 4])),
            |e| e.vector_is_copy(V(5), V(6)),
            |e| e.vector_rounds_are([V(7), V(8)]),
            |e| e.vector_spread_is(Spread::Backwards(V(9))),
            |e| e.vector_numbers_are(V(10), 0x3f),
            |e| e.vector_halves_are_clear(),
            |e| e.tested.know(Reg(11)),
        ];
        const CHANGES: [Change; 7] = [
            // Whatever is known of a register.
            |e| (1..=10).for_each(|v| e.vector_is_now(V(v), Size::Q)),
            |e| e.vector_scratch_is_gone(),
            |e| e.vector_halves_may_be_written(),
            |e| e.vector_is_copy(V(12), V(10)),
            |e| e.tested.know(Reg(13)),
            |e| e.tested.shut(),
            |e| e.stub(Stub::Undefined),
        ];
        // NOP
        let words = [0xd503_201f];
        let plan = Plan::new(state::Features::default());
        let from = crate::region::Start::new(&words, 0, Ctx::default(), &|_| false);
        let ends = [&unit::Words::NONE; 2];
        let mut regions = crate::region::Buffers::default();
        let region = crate::region::region_from(from, 1, ends, &mut unit::NoPeek, &mut regions);
        for known in KNOWN {
            for change in CHANGES {
                let (mut out, mut buffers) = (Unit::default(), Buffers::default());
                let mut emitter =
                    Emitter::new(&plan, Ctx::default(), &region, &mut out, &mut buffers);
                known(&mut emitter);
                let was = (*emitter.zeros, *emitter.tested);
                assert_ne!(was, (Zeros::default(), Tested::default()));
                let before = emitter.start();
                change(&mut emitter);
                // Rows in the middle of the instruction, with changes on both sides.
                emitter.end(0);
                emitter.begin();
                CHANGES.iter().for_each(|change| change(&mut emitter));
                emitter.rewind(&before);
                assert_eq!((*emitter.zeros, *emitter.tested), was);
            }
        }
    }
}
