//! The search for a zero byte in strlen, memchr, strcmp and the like: UMINV of 16 bytes, FMOV to a general
//! register, and CBZ or CBNZ of that, done together.
//!
//! What the branch asks, a comparison and a mask tell with a third of the instructions that the smallest
//! byte takes, and sooner. In a loop nobody but the branch reads that byte: it is overwritten in the next
//! round. But a load before that may fault, and then a handler sees all registers. So such a loop has a
//! second copy, which leaves the byte out: the rows of its loads say what it follows from, and from the
//! last load on nothing stops it before the next round. The way there is from the first round, so whoever
//! enters the loop finds the registers as always.

use core::ops::Range;

use a64::{Cond, Inst, Reg, Size, V};
use unit::{FlagsAt, Home};

use crate::asm::{Alu, Cc, Mem, Near, RAX, RCX, Width};
use crate::memory::Tested;
use crate::vector::Zeros;
use crate::vop::*;

use super::{Done, Emitter, Flags, Form, Test};

/// The most loads of such a loop, and the most instructions from there to the UMINV.
const LOADS: usize = 2;
const MOST: usize = 5;

/// What the instructions say.
#[derive(Clone, Copy)]
struct Search {
    bytes: V,
    /// UMINV's result, and FMOV's.
    vector: V,
    general: Reg,
    /// Compilers put steps to the next 16 bytes before the branch.
    steps: [Option<Inst>; 2],
    /// It branches if no byte is zero.
    nz: bool,
    to: i64,
    /// How many instructions these are.
    length: u8,
}

/// A loop with a search in it.
struct Loop {
    /// From its start to the UMINV: loads, and what is made of them.
    loads: Range<usize>,
    others: Range<usize>,
    /// What counts the bytes behind the search, and the branch back. Without these the search's own is it.
    count: Option<(usize, Cond)>,
}

impl Emitter<'_> {
    /// Does UMINV and what is behind it together. False, and nothing is done, if that is something else.
    pub(crate) fn search(&mut self, vector: V, bytes: V) -> bool {
        let Some(search) = self.search_ahead(vector, bytes) else {
            return false;
        };
        if let Some(round) = self.loop_of(&search) {
            if !self.flags.are_saved() {
                // The search overwrites them, in rows that cannot say where they are.
                self.wants_saved = true;
                return true;
            }
            let at = self.at;
            // Nothing is known here that wasn't at the start of the instruction, which may be taken back later.
            let before = self.begin_anew();
            let done = self.search_in_loop(&search, &round);
            self.at = at;
            if done {
                return true;
            }
            self.rewind(&before);
            self.begin();
        }
        for _ in 1..search.length {
            self.fuse();
        }
        self.find_zero(&search);
        self.smallest_of(&search);
        self.steps_of(&search);
        self.asm.test(Width::B32, RCX, RCX);
        self.done(search.length - 1);
        let test = Test::One(if search.nz { Cc::E } else { Cc::Ne });
        self.go_with(test, search.to, None);
        true
    }

    fn search_ahead(&self, vector: V, bytes: V) -> Option<Search> {
        let Inst::FmovToGp {
            size: Size::S,
            top: false,
            rd: general,
            vn,
            ..
        } = self.next()?
        else {
            return None;
        };
        let mut before = 1;
        let steps = [(); 2].map(|()| {
            let inst = self.ahead(before)?.0;
            let step = matches!(
                inst,
                Inst::AddSubImm { s: false, rd, rn, .. } if rd != general && rn != general
            );
            before += u8::from(step);
            step.then_some(inst)
        });
        let Inst::Cbz {
            sf: false,
            nz,
            rt,
            off,
        } = self.ahead(before)?.0
        else {
            return None;
        };
        let to = i64::from(self.word()) + i64::from(before) + 1 + i64::from(off / 4);
        (vn == vector && rt == general && general != Reg::ZR).then_some(Search {
            bytes,
            vector,
            general,
            steps,
            nz,
            to,
            length: before + 2,
        })
    }

    /// `rcx` is not zero if one of the bytes is.
    fn find_zero(&mut self, search: &Search) {
        let [t, u, _] = self.vector_scratch();
        let mut from = self.vector_read(search.bytes, t);
        if from.0 >= 16 {
            self.asm.vector_copy(t, from);
            from = t;
        }
        let zero = self.asm.constant(0);
        self.asm.vector(VPCMPEQB, u, from, zero);
        self.asm.general_from(VPMOVMSKB, Width::B32, RCX, u);
    }

    /// The registers as UMINV and FMOV leave them. `rcx` and EFLAGS stay.
    fn smallest_of(&mut self, search: &Search) {
        self.smallest(0, Size::B, true, search.vector, search.bytes);
        self.float_to_general(Size::S, false, search.general, search.vector);
    }

    /// `rcx` stays here too.
    fn steps_of(&mut self, search: &Search) {
        for step in search.steps.into_iter().flatten() {
            if let Inst::AddSubImm {
                sf,
                sub,
                rd,
                rn,
                imm,
                ..
            } = step
            {
                let width = if sf { Width::B64 } else { Width::B32 };
                self.add_constant(width, sub, false, rd, rn, imm as i32);
            }
        }
    }

    /// The loop, if this can do it.
    fn loop_of(&self, search: &Search) -> Option<Loop> {
        let (count, to) = if search.nz {
            (None, search.to)
        } else {
            let Inst::AddSubImm {
                s: true,
                sub: true,
                rd,
                rn,
                ..
            } = self.ahead(search.length - 1)?.0
            else {
                return None;
            };
            let Inst::BCond { cond, off, .. } = self.ahead(search.length)?.0 else {
                return None;
            };
            let at = self.at + usize::from(search.length);
            let to = i64::from(self.steps[at + 1].word) + i64::from(off / 4);
            let apart = rd == rn && rd != search.general;
            (apart.then_some((at, cond)), to)
        };
        // Its second copy isn't counted.
        if !search.nz && count.is_none() || cfg!(feature = "count") {
            return None;
        }
        let start = self.region.find(to)?;
        let body = self.steps.get(start..self.at)?;
        let first = body.first()?;
        let whole = first.word + body.len() as u32 == self.word() && body.len() <= MOST;
        let is_load = |inst: &Inst| matches!(inst, Inst::VLoad { size: Size::Q, .. });
        let loads = body.iter().take_while(|step| is_load(&step.inst)).count();
        let general = 1 << search.general.0;
        // UMINV's result is not there before something overwrites it.
        let mut without = 1 << search.vector.0;
        let apart = body.iter().enumerate().all(|(at, step)| {
            let (uses, defs) = (step.uses, step.defs);
            let reads = uses.v & without != 0;
            without &= !defs.v;
            !reads
                && (uses.x | defs.x) & general == 0
                && uses.nzcv | defs.nzcv == 0
                && (at < loads || defs.x == 0 && step.inst.access().is_none())
        });
        let plain = !self.open && !first.open;
        let homes = self.vector_home(search.bytes).is_some();
        (whole && (1..=LOADS).contains(&loads) && apart && plain && homes).then(|| Loop {
            loads: start..start + loads,
            others: start + loads..self.at,
            count,
        })
    }

    /// Emits another step's code as a part of what is being emitted. False if it takes in others or needs more
    /// than code.
    fn emit_step(&mut self, at: usize, emit: impl FnOnce(&mut Self, &Inst) -> Done) -> bool {
        let before = (self.cold.len(), self.out.relocs.len());
        (self.at, self.fused) = (at, 1);
        let inst = self.steps[at].inst;
        emit(self, &inst).is_ok()
            && self.fused == 1
            && before == (self.cold.len(), self.out.relocs.len())
    }

    /// The search of the first bytes, and behind it the loop for all others. False if that can't be: then all
    /// has to be taken back.
    fn search_in_loop(&mut self, search: &Search, round: &Loop) -> bool {
        let at = self.at;
        let word = self.word();
        let mut good = true;
        // Every way out is behind all of these, and a round brings what the one before it wrote.
        let count = round.count.map_or(at..at, |(count, _)| count..count + 1);
        let whole = at..at + usize::from(search.length);
        for steps in [round.loads.clone(), round.others.clone(), whole, count] {
            self.may_have_written(steps);
        }
        self.find_zero(search);
        self.steps_of(search);
        self.asm.test(Width::B32, RCX, RCX);
        let found_first = self.asm.jump_if(Cc::Ne);
        let mut last = None;
        if let Some((count, cond)) = round.count {
            good &= self.emit_step(count, Self::integer);
            (self.at, self.fused) = (count + 1, 1);
            let Test::One(back) = self.test(cond) else {
                return false;
            };
            last = Some(self.asm.jump_if(back.not()));
        }
        let length = u16::from(search.length);
        (self.at, self.fused) = (at, length + if round.count.is_some() { 2 } else { 0 });
        self.end(word);
        // In the loop they are where the first round leaves them, up to the search of each round.
        let flags = self.flags;
        good &= round.count.is_none() || flags.at() == FlagsAt::Borrow;

        // What was known on the way here need not hold the next time.
        (*self.zeros, *self.tested) = (Zeros::default(), Tested::default());
        let start = self.asm.position();
        good &= self.loads_without(search, round);

        self.begin();
        let rest = self.asm.position();
        for step in round.others.clone() {
            good &= self.emit_step(step, Self::vector_arithmetic);
        }
        self.at = at;
        self.find_zero(search);
        self.steps_of(search);
        self.asm.test(Width::B32, RCX, RCX);
        // Behind the loop: where a zero was found, and where the count came to its end.
        let mut over = None;
        if let Some((count, cond)) = round.count {
            let found = self.asm.jump_if(Cc::Ne);
            good &= self.emit_step(count, Self::integer);
            let Test::One(back) = self.test(cond) else {
                return false;
            };
            let again = self.asm.jump_if(back);
            self.asm.aim(again, start);
            self.at = at;
            self.land(last);
            self.smallest_of(search);
            good &= self.flags.at() == flags.at() && self.asm.flags_lost().is_none();
            over = Some(self.asm.jump());
            self.done(search.length - 1);
            self.land(Some(found));
            self.zero_of(search);
            self.count_again(count);
            self.go_with(Test::Always, search.to, None);
            self.land(Some(found_first));
            self.flags = Flags::SAVED;
            self.zero_of(search);
            self.go_with(Test::Always, search.to, None);
            self.fused = length + 2;
        } else {
            let again = self.asm.jump_if(Cc::E);
            self.asm.aim(again, start);
            self.land(Some(found_first));
            self.zero_of(search);
            self.fused = length;
        }
        good &= self.asm.unkept().is_none();
        let length = self.fused;
        self.fused += round.others.len() as u16;
        let first = word - round.others.len() as u32;
        self.push_mapped(rest, first, FlagsAt::Saved, self.now, 0);
        self.land(over);
        self.begin();
        (self.fused, self.flags) = (length, flags);
        (*self.zeros, *self.tested) = (Zeros::default(), Tested::default());
        good
    }

    /// Lets a jump lead to what comes next.
    fn land(&mut self, jump: Option<Near>) {
        if let Some(jump) = jump {
            let here = self.asm.position();
            self.asm.aim(jump, here);
        }
    }

    /// The loads of a round, while the registers that the last search was to write are not there. False if
    /// that can't be.
    fn loads_without(&mut self, search: &Search, round: &Loop) -> bool {
        let [_, _, spare] = self.vector_scratch();
        let Some(home) = self.vector_home(search.bytes) else {
            return false;
        };
        let written = |step: usize| self.steps[step].defs.v >> search.bytes.0 & 1 != 0;
        let last = round.loads.end - 1;
        // The bytes have to last until the last load.
        let copied = (round.loads.start..last).any(written);
        let (mut from, mut vector) = (home, true);
        let mut good = true;
        let mut writes = None;
        for step in round.loads.clone() {
            let mut map = self.maps.map(&self.now);
            map.x[usize::from(search.general.0)] = Home::Smallest(from.0);
            if vector {
                map.v[usize::from(search.vector.0)] = Home::Smallest(from.0);
            }
            let map = self.maps.name(map);
            self.begin();
            if copied && step == round.loads.start {
                self.asm.vector_copy(spare, home);
                from = spare;
                writes = Some(self.asm.scratch_writes()[1]);
            }
            good &= self.emit_step(step, Self::vector_memory);
            self.row_named = Some(map);
            self.end(self.steps[step].word);
            vector &= self.steps[step].defs.v >> search.vector.0 & 1 == 0;
        }
        good && self.asm.flags_lost().is_none()
            && writes.is_none_or(|writes| writes == self.asm.scratch_writes()[1])
    }

    /// The flags of the SUBS in the round before, which the search has overwritten.
    fn count_again(&mut self, count: usize) {
        if let Inst::AddSubImm { sf, rd, imm, .. } = self.steps[count].inst {
            let width = if sf { Width::B64 } else { Width::B32 };
            let now = self.read(rd, RAX);
            self.asm.lea(width, RAX, Mem::at(now, imm as i32));
            self.asm.alu_imm(width, Alu::Cmp, RAX, imm as i32);
            self.set_flags(Form::Borrow);
        }
    }

    /// The registers of a search that found a zero: that is the smallest byte.
    fn zero_of(&mut self, search: &Search) {
        let to = self.vector_dest(search.vector, self.vector_scratch()[0]);
        self.asm.vector(VPXOR, to, to, to);
        self.vector_write(search.vector, to);
        self.write_constant(search.general, 0);
    }
}
