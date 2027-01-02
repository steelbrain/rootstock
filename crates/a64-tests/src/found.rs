//! Code that is found on the machine, to run on it and on another: whatever compilers made, in the order
//! and at the distances that they made it.
//!
//! A page of a file that looks like code runs at [`CODE_AT`] from some places in it, with registers and a
//! window made from the page's number alone. Its own data is not there, so many accesses fault. A fault, or
//! an instruction that cannot be run here, is stepped over, a call out of the page comes back at once, and a
//! branch back that would make a loop is not taken. What the registers are at each of these stops, and the
//! window at the end, makes a hash, to be compared with another machine's.
//!
//! An address that the code makes up may be the process's own memory, which lies elsewhere in the next
//! process: that is so for one page in ten thousand. So a line that differs counts if it does so twice.
//!
//! Left out of it is what `docs/differences.md`, section 6, lets differ: the flags where an access faults, and FPSR.

use a64::{BarrierOp, Flow, Inst, Reg, Size, SysReg, decode};

use crate::block::on_chip;
use crate::case::{Hash, predictable, untestable};
use crate::chip::{Chip, chill};
use crate::random::Random;
use crate::values::{self, Class};
use crate::{CODE_AT, State, WINDOW_AT, WINDOW_BYTES};

pub const PAGE: usize = 16384;
const WORDS: usize = PAGE / 4;
const BRK: u32 = 0xd420_0000;
/// Runs of a page, each from another word.
const STARTS: usize = 6;
/// Stops of a run.
const STOPS: usize = 40;
/// As far from the window's ends a store may have written a part before it faulted.
const EDGE: usize = 64;

pub struct Pages {
    chip: Chip,
    pages: u64,
    stops: u64,
    endless: u64,
}

/// What stands for a word of the page: itself, or a breakpoint, if it can't run here twice alike.
fn stand_in(word: u32, at: usize) -> u32 {
    let inst = decode(word);
    let at = at as i64 * 4;
    let back = match inst.flow() {
        Flow::Jump(by) | Flow::Cond(by) => by <= 0 && at + by >= 0,
        _ => false,
    };
    // Section 6: a stack pointer that is no multiple of 16 raises nothing.
    let stack = inst.defs().x >> 31 != 0
        && inst.access().is_none()
        && !matches!(inst, Inst::AddSubImm { rn: Reg::SP, imm, .. } if imm % 16 == 0);
    let other = matches!(
        inst,
        Inst::LoadEx { .. }
            | Inst::LoadExPair { .. }
            | Inst::StoreEx { .. }
            | Inst::StoreExPair { .. }
            // macOS ends a process for some of BRK's numbers.
            | Inst::Exc { .. }
            | Inst::Barrier {
                op: BarrierOp::Clrex,
                ..
            }
    ) || matches!(inst, Inst::Msr { reg, .. } | Inst::Mrs { reg, .. } if reg != SysReg::NZCV);
    let runs = untestable(&inst).is_none() && predictable(&inst) && on_chip(inst.need());
    if runs && !back && !stack && !other {
        word
    } else {
        BRK
    }
}

/// An address inside the window, most of its bits known to be 0.
fn pointer(random: &mut Random) -> u64 {
    WINDOW_AT + (WINDOW_BYTES as u64 / 4 + random.below(WINDOW_BYTES as u64 / 2)) / 16 * 16
}

fn value(random: &mut Random) -> u64 {
    match random.below(4) {
        0 | 1 => pointer(random),
        2 => random.below(64),
        _ => match values::integer(random, 64) {
            // The process has memory of its own there, on one system at other places than on another.
            n if (1 << 16..1 << 47).contains(&(n << 8 >> 8)) => n | 1 << 50,
            n => n,
        },
    }
}

fn vector(random: &mut Random) -> u128 {
    let classes = [
        Class::Fp(Size::S),
        Class::Fp(Size::D),
        Class::Int(Size::B),
        Class::Int(Size::S),
    ];
    let class = classes[random.below(4) as usize];
    values::vector(random, class)
}

impl Pages {
    #[must_use]
    pub fn new(chip: Chip) -> Pages {
        Pages {
            chip,
            pages: 0,
            stops: 0,
            endless: 0,
        }
    }

    /// Runs a page of [`PAGE`] bytes, and gives the hash, or nothing if it doesn't look like code. `tell` gets
    /// each stop: which run it is of, where, and the hash so far.
    pub fn run(
        &mut self,
        bytes: &[u8],
        seed: u64,
        tell: &mut dyn FnMut(usize, u64, u64),
    ) -> Option<u64> {
        let words = bytes.as_chunks().0.iter().copied();
        let words = words.map(u32::from_le_bytes);
        let words: Vec<u32> = words.collect();
        let odd = words
            .iter()
            .filter(|&&word| matches!(decode(word), Inst::Undefined(_)));
        if odd.count() > WORDS / 8 {
            return None;
        }
        let words = words.iter().enumerate();
        let words: Vec<u32> = words.map(|(at, &word)| stand_in(word, at)).collect();
        self.chip.fill(&words);
        self.pages += 1;
        let mut random = Random(seed);
        let mut all = Hash(seed);
        for start in 0..STARTS {
            let hash = self.start(&words, &mut random, &mut |at, hash| tell(start, at, hash));
            all.add(hash);
        }
        Some(all.0)
    }

    fn start(&mut self, words: &[u32], random: &mut Random, tell: &mut dyn FnMut(u64, u64)) -> u64 {
        let window = self.chip.window();
        for word in window.as_chunks_mut().0 {
            *word = value(random).to_le_bytes();
        }
        let mut state = State {
            x: core::array::from_fn(|_| value(random)),
            sp: pointer(random),
            pc: CODE_AT + 4 * random.below(WORDS as u64 - 1),
            nzcv: random.word() & 0xf000_0000,
            v: core::array::from_fn(|_| vector(random)),
            fpcr: 0,
            fpsr: 0,
        };
        state.x[18] = 0;
        chill();
        let mut hash = Hash(state.pc);
        for _ in 0..STOPS {
            let stop = self.chip.go(&mut state);
            self.stops += 1;
            if stop.signal == libc::SIGALRM {
                self.endless += 1;
                hash.add(1);
                tell(state.pc, hash.0);
                return hash.0;
            }
            let at = state.pc.wrapping_sub(CODE_AT);
            let word = words.get(at as usize / 4).filter(|_| at % 4 == 0);
            if let Some(&word) = word {
                self.step_over(word, &mut state);
            }
            // Whether a branch keeps an address's top byte is the system's choice (TCR_EL1.TBID).
            let pc = state.pc << 8 >> 8;
            for n in state.x.iter().chain([&state.sp, &pc]) {
                hash.add(*n);
            }
            for v in state.v {
                hash.add(v as u64);
                hash.add((v >> 64) as u64);
            }
            if word.is_none() {
                hash.add(state.nzcv.into());
            }
            tell(pc, hash.0);
            if word.is_none() {
                // Out of the page. A call comes back; its next `ret` leaves for good.
                let back = state.x[30];
                if back.wrapping_sub(CODE_AT) >= PAGE as u64 || back % 4 != 0 {
                    break;
                }
                (state.pc, state.x[30]) = (back, pointer(random));
            }
            if state.pc >= CODE_AT + 4 * (WORDS as u64 - 1) {
                break;
            }
        }
        for word in self.chip.window().as_chunks().0 {
            hash.add(u64::from_le_bytes(*word));
        }
        hash.0
    }

    /// Goes on behind an instruction that faulted or can't be run, with what a fault leaves open made equal.
    fn step_over(&mut self, word: u32, state: &mut State) {
        let inst = decode(word);
        if inst.access().is_some() {
            let defs = inst.defs();
            for n in (0..31).filter(|n| defs.x >> n & 1 != 0) {
                state.x[n] = 0;
            }
            for n in (0..32).filter(|n| defs.v >> n & 1 != 0) {
                state.v[n] = 0;
            }
            let window = self.chip.window();
            window[..EDGE].fill(0);
            window[WINDOW_BYTES - EDGE..].fill(0);
        }
        state.pc += 4;
    }

    /// What was done, in numbers.
    #[must_use]
    pub fn told(&self) -> String {
        format!(
            "{} pages, {} stops, {} endless",
            self.pages, self.stops, self.endless
        )
    }
}
