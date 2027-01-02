//! The loop on a pretend CPU: a few made-up ARM instructions, translated to made-up host code that a
//! few lines here run. A plain interpreter of the same program says what the registers must be, at
//! the end and wherever the host is asked in between.
extern crate std;

mod changes;
mod faults;
mod rooms;
mod slots;

use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::Sender;

use cache::store::{Act, File, Identity, InMemory, Profile, Room, Sink};
use cache::{Area, Asked, BREAKPOINTS, Gates, Level, Lines, Mapping, MarkSet};
use state::{Cpu, Features, Flags, to_arm, wide::Layout};
use unit::notes::Ways;
use unit::{EntryPoint, Exit, Home, Low, MapId, Reloc, Row};

use super::*;

/// Where the program's page is.
const PAGE: u64 = 0x10000;
const FRAME: u64 = 5 << 14;
/// Where the page is once it has moved.
const OTHER_FRAME: u64 = 6 << 14;
/// A page of the program that it doesn't come to.
const ANOTHER: Key = Key {
    frame: 9 << 14,
    va_page: PAGE + (4 << 14),
    ctx: Ctx(0),
};

/// `op`, an operand and a register.
const fn word(op: u32, operand: u32, register: u32) -> u32 {
    op << 24 | operand << 5 | register
}
const ADD: u32 = 1;
/// To a word of the page.
const B: u32 = 2;
const SVC: u32 = 3;
/// From where X0 points. With 1 it is allowed for this one access alone, as LDTR is at EL1. With 2 its code counts on something behind
/// the access that it has made before, and that nobody gives back to a vCPU that was away. With 3 it is from where X1 points. It is a load for
/// [`is_read_again`] too, so a unit of more than a few words doesn't have it.
const LOAD: u32 = 24;
const _: () = assert!(is_read_again(LOAD << 24));
/// `Stub::Op`: X3 += X0, or with an operand the register += X0.
const OP: u32 = 5;
const MRS: u32 = 6;
/// To a word of the page, by its address.
const BR: u32 = 7;
const MSR: u32 = 8;
/// Counts the register down, and goes to a word of the page unless it is 0 now.
const LOOP: u32 = 9;
/// `Stub::Mem`: a load from where X0 points, into a register that is in memory. It is one for [`is_read_again`] as well.
const MEM: u32 = 25;
const _: () = assert!(is_read_again(MEM << 24));
const TLBI: u32 = 11;
/// X3 += X0 again, by an instruction that the CPU does not do.
const FLOAT: u32 = 30;
/// The same, and in one row with the ADD behind it.
const FLOAT_ADD: u32 = 31;
/// What the host does for it is X5 += 1.
const FLOAT_TRAPPED: u32 = 14;
/// Does nothing. Its host code stores the register in the vCPU.
const FILL: u32 = 15;
/// Does nothing. Its host code counts on the vCPU's place of the register, and takes it from there.
const TAKE: u32 = 16;
/// [`OP`], with the register in its place alone while the stub is called.
const EVICT: u32 = 40;
/// As [`BR`], by a pointer that couldn't be read when the unit was made: it asks for one that knows it.
const STUB: u32 = 17;
/// As [`ADD`], but in one row with the [`LOAD`] behind it, whose code comes first. If the host has asked for that, they are done one by one.
const ADD_LOAD: u32 = 18;

/// The instruction after which FPCR is not 0 any more.
const FPCR_AT: u32 = 18;
const FPCR: u32 = SysReg::FPCR.0 as u32;
const FPSR: u32 = SysReg::FPSR.0 as u32;
/// X19 at the start. FPCR keeps the default NaN and the rounding, and FPSR keeps QC.
const X19: u64 = 1 << 27 | 1 << 25 | 1 << 22;

const PROGRAM: [u32; 28] = [
    word(ADD, 8, 0),
    word(ADD, 3, 1),
    word(LOAD, 0, 2),
    word(ADD, 8, 0),
    word(OP, 0, 0),
    word(MRS, 9, 2),
    word(MEM, 0, 4),
    word(TLBI, 0, 0),
    word(LOOP, 2, 1),
    word(SVC, 1, 0),
    word(FLOAT, 0, 0),
    word(FLOAT, 0, 0),
    word(FLOAT_ADD, 0, 0),
    word(ADD, 2, 1),
    word(MSR, 9, 0),
    word(BR, 17, 0),
    word(0, 0, 0),
    word(ADD, 1, 19),
    word(MSR, FPCR, 19),
    word(MRS, FPCR, 2),
    word(MSR, FPCR, 19),
    word(SVC, 1, 0),
    word(MSR, FPSR, 19),
    word(MRS, FPSR, 2),
    word(SVC, 1, 0),
    word(FLOAT_TRAPPED, 0, 0),
    word(LOAD, 1, 2),
    word(SVC, 2, 0),
];

fn memory(va: u64) -> u64 {
    va * 3
}

/// PC and the registers the program uses.
type Seen = (u64, [u64; 20]);

fn seen(cpu: &Cpu) -> Seen {
    let mut x = [0; 20];
    x.copy_from_slice(&cpu.x[..20]);
    (cpu.pc, x)
}

/// Every state that `program` goes through from this one, before each instruction.
fn expected(program: &[u32], (pc, mut x): Seen) -> Vec<Seen> {
    let mut pc = (pc - PAGE) as usize / 4;
    let mut states = Vec::new();
    loop {
        states.push((PAGE + pc as u64 * 4, x));
        let (op, operand) = (program[pc] >> 24, u64::from(program[pc] >> 5 & 0xffff));
        let register = (program[pc] & 31) as usize;
        pc += 1;
        match op {
            ADD | ADD_LOAD => x[register] += operand,
            LOAD if operand == 3 => x[register] = memory(x[1]),
            LOAD | MEM => x[register] = memory(x[0]),
            OP if operand != 0 => x[register] += x[0],
            OP | FLOAT | FLOAT_ADD | EVICT => x[3] += x[0],
            MRS if program[pc - 1] >> 5 & 0xffff == FPCR => x[register] = 1 << 25 | 1 << 22,
            MRS if program[pc - 1] >> 5 & 0xffff == FPSR => x[register] = 1 << 27 | 1,
            MRS => x[register] = 700 + operand,
            LOOP => {
                x[register] -= 1;
                if x[register] != 0 {
                    pc = operand as usize;
                }
            }
            SVC if operand == 2 => return states,
            SVC | FLOAT_TRAPPED => x[5] += 1,
            MSR if operand == 9 => x[0] += 1,
            B | BR | STUB => pc = operand as usize,
            _ => {}
        }
    }
}

/// Every stub has an address behind the code.
pub(crate) struct Stubs(pub(crate) u64);

const STUBS: [Stub; 12] = [
    Stub::Lookup,
    Stub::Walk,
    Stub::Link,
    Stub::Svc,
    Stub::SysRead,
    Stub::SysWrite,
    Stub::Op(7),
    Stub::Mem(8),
    Stub::Tlbi,
    Stub::Undefined,
    Stub::FloatTrapped,
    Stub::Moved,
];

impl Addresses for Stubs {
    fn stub(&self, stub: Stub, _: Ctx) -> Option<u64> {
        STUBS
            .iter()
            .position(|&other| other == stub)
            .map(|at| self.0 + at as u64)
    }
    fn gates(&self, ctx: Ctx) -> Option<Gates> {
        Some(Gates {
            marks: 0,
            walk: self.stub(Stub::Walk, ctx)?,
        })
    }
    fn known(&self, _: u32, _: Ctx) -> Option<u64> {
        None
    }
}

/// Host code: `ADDI r, n`; `LOAD r, [s]`; `MOVE r, s`; `DEC r`, which sets ZF; `JNZ` over some bytes;
/// and x86's own `call`, `jmp`, `nop` and `mov` of a constant.
const ADDI: u8 = 1;
const LOADR: u8 = 2;
const MOVE: u8 = 3;
const DEC: u8 = 4;
const JNZ: u8 = 5;
const CALL: u8 = 0xe8;
const JMP: u8 = unit::JMP;
const NOP: u8 = 0x90;
/// `mov rax`, with 8 bytes behind it.
const MOV_RAX: [u8; 2] = [0x48, 0xb8];
/// What raises a floating-point exception.
const RAISE: u8 = 6;
/// What allows a load that asks for it, and what forbids it again.
const OPEN: u8 = 7;
const LOAD_OPENED: u8 = 8;
const SHUT: u8 = 9;
/// The vCPU's place of an ARM register from a host register, and the other way.
const TO_SLOT: u8 = 10;
const FROM_SLOT: u8 = 11;
/// A host register gets a number.
const SET: u8 = 12;
/// What only the code up to [`WITH_HALF`] needs, as the upper half of a vector register, and that.
const HALF: u8 = 13;
const WITH_HALF: u8 = 14;
/// The last bit of a way into a unit, which no unit has: X1 from its place, and on to [`Machine::lands_at`].
const LAND: u8 = 16;
/// The first instruction of the stub at [`Machine::lands_at`].
const IN_STUB: u8 = 17;
static OUTSIDE: [[u8; 5]; 2] = [[LAND, 0, 0, 0, 0], [IN_STUB, 0, 0, 0, 0]];
const ZF: u64 = 1 << 6;

/// What another vCPU does to a page.
#[derive(Clone, Copy, PartialEq)]
enum Change {
    /// It writes to it.
    Writes,
    /// And is the first to look for code there, and has the units compared.
    Looks,
    /// It gives the address another frame.
    Moves,
    /// It drops [`ANOTHER`] instead, which this vCPU may return to.
    Drops,
}

/// Where in no unit an interrupt finds the vCPU.
#[derive(Clone, Copy, PartialEq)]
enum Outside {
    /// Just before it is where it was to go.
    Way,
    /// In a stub, if the unit was to call one next.
    Stub,
}

/// What a unit has behind the code of a load.
#[derive(Clone, Copy, PartialEq)]
enum Follows {
    /// The next instruction's.
    Next,
    /// That is another load, and was done together with this one, in one row.
    Second,
    /// The code of the instruction behind the next one, which is left out, as at the end of a unit's part.
    Other,
}

/// Makes units of at most this many instructions.
struct Translator {
    limit: usize,
    /// Can do a [`LOAD`] by hand.
    hands: bool,
    plan: Plan,
    made: u32,
    /// The instructions of all it made.
    words: u32,
    /// It says where an instruction is in the middle of a unit, and ends units where others begin.
    middles: bool,
    /// Its rows say that a vCPU may go on there.
    enters: bool,
    /// All rows but a unit's first have a map of their own, as where a unit keeps registers otherwise than the plan does.
    maps: bool,
    /// All rows but a unit's first have NZCV in EFLAGS, as after an instruction that leaves C and V clear.
    logic: bool,
    /// What its units count on at these words: the register, and [`Low::from_64`].
    low: Option<([u32; 2], u8, bool)>,
    /// What lies behind a [`LOAD`]'s code in its unit.
    behind: Follows,
    /// The context of each unit, and the ways that it was told of.
    ways: Vec<(Ctx, Option<[Words; 2]>)>,
}

impl Translator {
    fn home(&self, register: u32) -> u8 {
        match self.plan.map.x[register as usize] {
            Home::Reg(register) => register,
            _ => panic!("X{register} is in memory"),
        }
    }
}

fn call(out: &mut Unit, id: Stub) {
    if id.behind() == Some(5) {
        out.code.extend([CALL, 0, 0, 0, 0, JMP]);
    } else {
        out.code.push(CALL);
    }
    out.relocs.push(Reloc::Stub {
        at: out.code.len() as u32,
        id,
    });
    out.code.extend([0; 4]);
}

fn exit(out: &mut Unit, to: u32) {
    while out.code.len() % 4 != 3 {
        out.code.push(NOP);
    }
    out.exits.push(Exit {
        host: out.code.len() as u32,
        target: i64::from(to) * 4,
    });
    out.code.extend([JMP, 0, 0, 0, 0]);
}

impl Translate for Translator {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        self.made += 1;
        self.ways
            .push((ctx, hints.ways.map(|ways| ways.map(Words::clone))));
        // The offset is from the first word, whatever the entry, and may be before it.
        let mut found = [0; 8];
        assert!(peek.read(-16, &mut found));
        assert_eq!(u64::from_le_bytes(found), memory(PAGE - 16));
        assert_eq!(ctx.has(Ctx::FP_ONE_NAN), entry > FPCR_AT, "at {entry}");
        out.entries.push(EntryPoint {
            word: entry,
            host: 0,
        });
        let mut at = entry;
        let mut open = true;
        let ends = |at| at != entry && (self.middles && hints.ends.has(at) || hints.splits.has(at));
        if self.maps {
            let mut away = self.plan.map.clone();
            away.x[1] = Home::Slot;
            out.maps.extend([self.plan.map.clone(), away]);
        }
        let limit = if ctx.has(Ctx::SINGLE_STEP) {
            1
        } else {
            self.limit
        };
        while open && ((at - entry) as usize) < limit && !ends(at) {
            let word = words[at as usize];
            let (op, operand, register) = (word >> 24, word >> 5 & 0xffff, word & 31);
            let row = |code: &[u8], commit| Row {
                host: code.len() as u32,
                word: at,
                len: 1,
                flags: if self.logic && at != entry {
                    FlagsAt::Logic
                } else {
                    FlagsAt::Saved
                },
                map: MapId((self.maps && at != entry).into()),
                commit,
                enter: self.enters && commit != 0,
            };
            let opens = op == LOAD && operand == 1;
            if opens {
                out.side.push(row(&out.code, u16::MAX));
                out.code.push(OPEN);
            }
            let host = out.code.len() as u32;
            // At the first byte, where the stubs' calls are, everything can be started again.
            let (mut commit, mut len) = (1, 1);
            match op {
                FLOAT => {
                    out.code.push(RAISE);
                }
                FLOAT_ADD if at as usize + 1 < words.len() => {
                    let (next, register) = (words[at as usize + 1], self.home(1));
                    assert_eq!(next >> 24, ADD);
                    out.code.extend([RAISE, ADDI, register, (next >> 5) as u8]);
                    len = 2;
                }
                ADD_LOAD if !hints.tagged.contains(&(at as u16)) => {
                    let next = words[at as usize + 1];
                    assert_eq!(next >> 24, LOAD);
                    let to = self.home(next & 31);
                    out.code.extend([LOADR, 0, self.home(0), ADDI]);
                    out.code
                        .extend([self.home(register), operand as u8, MOVE, to, 0]);
                    len = 2;
                }
                ADD | ADD_LOAD => {
                    out.code.extend([ADDI, self.home(register), operand as u8]);
                    commit = 3;
                }
                LOAD if operand == 1 => {
                    let register = self.home(register);
                    out.code
                        .extend([LOAD_OPENED, 0, self.home(0), MOVE, register, 0]);
                    commit = 3;
                }
                LOAD if operand == 2 => {
                    let register = self.home(register);
                    out.code
                        .extend([HALF, LOADR, 0, self.home(0), WITH_HALF, register, 0]);
                    commit = 2;
                }
                LOAD if operand == 3 => {
                    let register = self.home(register);
                    out.code
                        .extend([NOP, LOADR, 0, self.home(1), MOVE, register, 0]);
                    commit = 1;
                }
                LOAD => {
                    // As if its first byte were a store, so that an interrupt waits while it loads.
                    out.code
                        .extend([NOP, LOADR, 0, self.home(0), MOVE, self.home(register), 0]);
                    commit = 1;
                    let next = words[at as usize + 1];
                    if self.behind == Follows::Second && next >> 24 == LOAD {
                        let register = self.home(next & 31);
                        out.code.extend([LOADR, 0, self.home(0), MOVE, register, 0]);
                        len = 2;
                    }
                }
                FILL | TAKE => {
                    let op = if op == FILL { TO_SLOT } else { FROM_SLOT };
                    out.code.extend([op, register as u8, self.home(register)]);
                }
                OP => call(out, Stub::Op(7)),
                EVICT => {
                    assert!(self.maps && register == 1, "the map that has it so");
                    let (home, away) = (self.home(1), MapId(2));
                    out.side.push(row(&out.code, 4));
                    out.code.extend([TO_SLOT, 1, home, SET, home, 0]);
                    let map = away;
                    out.side.push(Row {
                        map,
                        ..row(&out.code, 1)
                    });
                    call(out, Stub::Op(7));
                    out.side.push(Row {
                        map,
                        ..row(&out.code, 0)
                    });
                    out.code.extend([FROM_SLOT, 1, home]);
                }
                MEM => call(out, Stub::Mem(8)),
                TLBI => call(out, Stub::Tlbi),
                MRS => {
                    call(out, Stub::SysRead);
                    out.code.extend([MOVE, self.home(register), 0]);
                }
                MSR => {
                    out.code.extend([MOVE, 0, self.home(register)]);
                    commit = 4;
                    call(out, Stub::SysWrite);
                }
                LOOP => {
                    out.code.extend([DEC, self.home(register), JNZ, 0]);
                    commit = 2;
                    let from = out.code.len();
                    exit(out, at + 1);
                    out.code[from - 1] = (out.code.len() - from) as u8;
                    exit(out, operand);
                    open = false;
                }
                B => {
                    exit(out, operand);
                    open = false;
                }
                BR | STUB => {
                    out.code.extend(MOV_RAX);
                    out.relocs.push(Reloc::GuestPc {
                        at: out.code.len() as u32,
                        add: i64::from(operand) * 4,
                    });
                    out.code.extend([0; 8]);
                    if op == STUB && !hints.tagged.contains(&(at as u16)) {
                        out.code.extend([SET, 2, entry as u8 + 1]);
                        commit = out.code.len() as u16 - host as u16 + 1;
                        call(out, Stub::Moved);
                    } else {
                        commit = out.code.len() as u16 - host as u16;
                        out.code.push(JMP);
                        out.relocs.push(Reloc::Stub {
                            at: out.code.len() as u32,
                            id: Stub::Lookup,
                        });
                        out.code.extend([0; 4]);
                    }
                    open = false;
                }
                _ => {
                    call(
                        out,
                        match op {
                            SVC => Stub::Svc,
                            FLOAT_TRAPPED => Stub::FloatTrapped,
                            _ => Stub::Undefined,
                        },
                    );
                    open = false;
                }
            }
            if op != EVICT {
                out.side.push(Row {
                    host,
                    len,
                    ..row(&out.code, commit)
                });
            }
            if [ADD, ADD_LOAD].contains(&op) && len == 1 || opens {
                // A row of its own for what comes after the instruction, which must not be done again.
                out.side.push(row(&out.code, 0));
                out.code.push(if opens { SHUT } else { NOP });
            }
            at += u32::from(len);
            if self.behind == Follows::Other && op == LOAD {
                exit(out, at);
                at += 1;
            }
        }
        if open {
            exit(out, at);
        }
        if let Some(([first, last], register, from_64)) = self.low {
            let its = |row: &&Row| (first..=last).contains(&row.word);
            let mut rows = out.side.iter().filter(its).map(|row| row.host);
            if let Some(first) = rows.next() {
                out.low.push(Low {
                    first,
                    last: rows.next_back().unwrap_or(first),
                    register,
                    from_64,
                });
            }
        }
        out.used = core::iter::once(entry..at).collect();
        self.words += at - entry;
        true
    }

    fn goes_on(&self, word: u32, _: Ctx) -> bool {
        let on = [ADD, LOAD, OP, MRS, MSR, MEM, TLBI, FLOAT, FLOAT_ADD];
        self.middles && on.contains(&(word >> 24))
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        assert!([0, 7].contains(&number));
        let is_x3 = word >> 5 & 0xffff == 0;
        cpu.x[if is_x3 { 3 } else { word as usize & 31 }] += cpu.x[0];
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        assert_eq!(
            (number, word >> 24),
            if number == 0 { (0, LOAD) } else { (8, MEM) }
        );
        if number == 0 && !self.hands {
            return Err(Undone::Unknown);
        }
        let mut value = [0; 8];
        let from = usize::from(word >> 5 & 0xffff == 3);
        host.read(vcpu, vcpu.cpu.x[from], &mut value)
            .map_err(|va| Undone::Fault(Access { va, write: false }))?;
        vcpu.cpu.x[(word & 31) as usize] = u64::from_le_bytes(value);
        Ok(())
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        (word >> 24 == LOAD).then_some(Reach {
            va: vcpu.cpu.x[usize::from(word >> 5 & 0xffff == 3)],
            bytes: 8,
            read: true,
            write: false,
            user: false,
        })
    }
}

struct Machine<'a> {
    cache: &'a Cache,
    stubs: Stubs,
    program: &'static [u32],
    expected: Vec<Seen>,
    /// Of a context that steps: whether it is to do an instruction, and each state that it was found in behind one, with the word.
    to_step: bool,
    stepped: Vec<(Seen, Option<u32>)>,
    /// Where the vCPU has breakpoints, but while it goes on from one of them by a step, and how it was found at each.
    breaks: [Option<u64>; BREAKPOINTS],
    goes_on: bool,
    hits: Vec<Seen>,
    /// Set if the program is made to go wrong: whether it was seen in a state that it can't get to.
    wrong: Option<bool>,
    /// Addresses that can be read. Others fault once.
    mapped: BTreeSet<u64>,
    faults: u32,
    /// How often each does.
    tries: u32,
    /// They are ARM's, whose system comes back to the instruction.
    has_handler: bool,
    /// The next unit ends with an `ERET` to this address and level, which the host does.
    eret: Option<(u64, Ctx)>,
    /// And in this space, whose tables the kernel has written before.
    other: Option<SpaceId>,
    /// It has just done that, so EL1's return stack is as good as before.
    went: bool,
    /// The memory is a device's: the CPU never reads it, but [`Memory::read`] does.
    device: bool,
    /// How often the CPU was refused it.
    by_hand: usize,
    /// The access that the host was told of last for its alignment, where that is all that is asked of it.
    unaligned: Option<Access>,
    /// [`Memory::read`] has just failed.
    failed: bool,
    /// How often the runtime was asked for the code of an address.
    lookups: Cell<u32>,
    /// How often it had the ARM tables walked for that, and how often the page copied.
    walks: u32,
    most_walks: u32,
    copies: u32,
    /// So often the page is said to change right behind a copy. With [`EVER`] until the runtime is between two parts of something.
    changes: u32,
    /// Whether the page is gone for the first walk behind each [`STUB`], as if another vCPU took it away and brought it back.
    loses: bool,
    lost: bool,
    /// The address behind the last call.
    called: u64,
    /// Host instructions run, and at how many the interrupt comes.
    steps: u64,
    interrupt_at: u64,
    interrupts: u32,
    /// So many more come right behind the next one.
    more_interrupts: u32,
    outside: Option<Outside>,
    /// Where it goes from there.
    lands_at: u64,
    /// The home of X1.
    x1: u8,
    /// So often the runtime was between two parts of something, and one arrived as it was there for that time.
    breaths: u32,
    breath_with_interrupt: u32,
    breath_to_leave_at: u32,
    /// So often it was asked in the middle of something whether one has arrived, which it says of each.
    asked: u32,
    /// The vCPU's tables have every second one of the pages behind the program's too.
    others: bool,
    /// The page is one that all programs have.
    shared: bool,
    /// Where the vCPU was at the last one.
    interrupted: Option<u64>,
    /// And its NZCV.
    flags: u32,
    /// At an interrupt the vCPU goes on at the same place with the registers of another program.
    switches: bool,
    /// The vCPU is to stop at the next interrupt, as all do for a suspend.
    suspends: bool,
    /// Its V3 behind the next one.
    vector: Option<[u64; 2]>,
    written: Option<u64>,
    space: SpaceId,
    /// What the vCPU has found, where gates ask for it.
    marks: Option<&'static MarkSet>,
    /// A unit was dropped since the last entry, so no return address may be left.
    dropped: bool,
    /// The vCPU has let go of everything since then, so neither level's table and return stack are good.
    let_go: bool,
    /// The page, not the program's, that another vCPU drops as the interrupt comes, and then waits for this one.
    recalls: Option<u64>,
    /// That drop, until this vCPU was seen to have let go of it, and whether it has left the unit since.
    recalled: Option<(Moment, bool)>,
    /// Both were good at some entry.
    both_ready: bool,
    ctx: Ctx,
    /// At this one of the moments of a run another vCPU has this program on the page.
    change: Option<(u32, &'static [u32], Change)>,
    /// At the next fault or [`MEM`] this program is on the page, and nobody has said so.
    rewrites: Option<&'static [u32]>,
    /// Or the kernel has written this to its tables, and nobody has said so either: the vCPU may still run what it has.
    /// The last of these comes first.
    unsaid: Vec<Unsaid>,
    /// The page's entry lets nobody fetch, until the kernel hears of it. And how often it has.
    is_shut: bool,
    fetches: u32,
    /// Whether it says which [word](Host::word) is on the page.
    tells: bool,
    /// The page's frame, and what was there before it had [`OTHER_FRAME`].
    frame: u64,
    before: &'static [u32],
    /// The unit has just asked for a write of a system register, and whether the host was given it.
    writes: Option<bool>,
    /// The unit has what [`HALF`] makes.
    has_half: bool,
    /// Who hears that the others are called.
    calls: Option<Sender<()>>,
}

/// What a kernel does to the entry of the program's page while the program runs.
#[derive(Clone, Copy, Debug)]
enum Unsaid {
    /// It takes the access flag away, as each does that wants to know which pages are used.
    Shut,
    /// It leads to another page, with these words.
    Moved(&'static [u32]),
}

/// The status of a fetch from a page whose access flag is not set.
const NOT_ACCESSED: Fault = Fault(0b00_1011);
const SENTINEL: u64 = 0x7000;
const EVER: u32 = u32::MAX;

impl Machine<'_> {
    fn check(&mut self, vcpu: &Vcpu) {
        let now = seen(&vcpu.cpu);
        let good = self.expected.contains(&now);
        match &mut self.wrong {
            Some(wrong) => *wrong |= !good,
            None => assert!(good, "{now:x?} is no state of the program"),
        }
    }

    /// The word of the program at an ARM address.
    fn at(&self, pc: u64) -> u32 {
        self.program[(pc - PAGE) as usize / 4]
    }

    /// Another vCPU may write to the page between two things that the runtime does.
    fn moment(&mut self) {
        let Some((left, program, change)) = &mut self.change else {
            return;
        };
        *left -= 1;
        if *left == 0 {
            let change = *change;
            if change == Change::Drops {
                self.change = None;
                self.cache.drop_frame(ANOTHER.frame);
                self.dropped = true;
                return;
            }
            self.before = self.program;
            self.program = program;
            self.change = None;
            if change == Change::Moves {
                self.frame = OTHER_FRAME;
                let all = SpaceId::own(0, 0)..=SpaceId::GLOBAL;
                self.cache.forget(None, all, PAGE..=PAGE + 0x3fff);
                return;
            }
            self.cache.drop_frame(FRAME);
            if change == Change::Looks {
                let mut words = vec![0; PAGE_WORDS];
                words[..self.program.len()].copy_from_slice(self.program);
                let key = Key {
                    frame: cache::frame(FRAME, PAGE_WORDS),
                    va_page: PAGE,
                    ctx: self.ctx,
                };
                let cache = self.cache;
                cache.quiet(1);
                cache.go_to(1, self.space);
                let since = cache.now();
                let _ = cache.compare(FRAME, since, &words);
                let _ = cache.find(1, &key, 0, since, |pages| self.look(pages));
                cache.away(1);
            }
        }
    }

    fn leave_unit(&mut self) {
        if let Some((_, left)) = &mut self.recalled {
            *left = true;
        }
    }

    /// Runs host code until it leaves.
    fn execute(&mut self, frame: &mut Frame, cpu: &mut Cpu) -> Left {
        let returns = &mut frame.gpr[usize::from(RETURNS)];
        if core::mem::take(&mut self.dropped) {
            assert_eq!(*returns, SENTINEL, "a return address into a dropped unit");
        }
        // As if this stay had called something.
        *returns -= 16;
        self.has_half = false;
        // The runtime does a write of FPSR by itself.
        if self.writes.take() == Some(false) {
            frame.eflags &= !Frame::OPEN;
        }
        loop {
            if self.steps == self.interrupt_at {
                self.interrupt_at = u64::MAX;
                let drop = |frame| (self.cache.drop_frame(frame), false);
                self.recalled = self.recalls.map(drop);
                match self.outside {
                    Some(Outside::Way) => {
                        self.lands_at = frame.rip;
                        frame.rip = OUTSIDE[0].as_ptr() as u64;
                        let x1 = &mut frame.gpr[usize::from(self.x1)];
                        cpu.x[1] = core::mem::replace(x1, u64::MAX);
                    }
                    Some(Outside::Stub) if bytes(frame.rip) == [CALL] => {
                        (self.called, self.lands_at) = branch(frame.rip);
                        frame.rip = OUTSIDE[1].as_ptr() as u64;
                    }
                    _ => {}
                }
                return Left::Interrupted;
            }
            if let Some((moment, left)) = self.recalled {
                if self.cache.passed(moment) {
                    self.recalled = None;
                } else {
                    assert!(!left, "the next unit runs while another vCPU waits");
                }
            }
            self.steps += 1;
            let [op, a, b] = bytes(frame.rip);
            let gpr = &mut frame.gpr;
            let (a, b) = (usize::from(a), usize::from(b));
            let open = frame.eflags & Frame::OPEN != 0;
            assert!(!open || [LOAD_OPENED, MOVE, SHUT].contains(&op), "{op}");
            match op {
                NOP => frame.rip += 1,
                RAISE => return Left::Float,
                OPEN => {
                    frame.eflags |= Frame::OPEN;
                    frame.rip += 1;
                }
                SHUT => {
                    frame.eflags &= !Frame::OPEN;
                    frame.rip += 1;
                }
                LOAD_OPENED if !open => {
                    return Left::Fault(Some(Access {
                        va: gpr[b],
                        write: false,
                    }));
                }
                ADDI => {
                    gpr[a] += b as u64;
                    frame.rip += 3;
                }
                LOADR | LOAD_OPENED if self.device => {
                    return Left::Fault(Some(Access {
                        va: gpr[b],
                        write: false,
                    }));
                }
                LOADR | LOAD_OPENED if !self.mapped.contains(&gpr[b]) => {
                    let access = Access {
                        va: gpr[b],
                        write: false,
                    };
                    // Every other time as x86 does for an address that is not aligned.
                    return Left::Fault((self.faults % 2 == 0).then_some(access));
                }
                LOADR | LOAD_OPENED => {
                    gpr[a] = memory(gpr[b]);
                    frame.rip += 3;
                }
                HALF => {
                    self.has_half = true;
                    frame.rip += 1;
                }
                MOVE | WITH_HALF => {
                    assert!(op == MOVE || self.has_half, "it was made before the fault");
                    gpr[a] = gpr[b];
                    frame.rip += 3;
                }
                SET => {
                    gpr[a] = b as u64;
                    frame.rip += 3;
                }
                TO_SLOT => {
                    cpu.x[a] = gpr[b];
                    frame.rip += 3;
                }
                FROM_SLOT => {
                    gpr[b] = cpu.x[a];
                    frame.rip += 3;
                }
                LAND => {
                    gpr[usize::from(self.x1)] = cpu.x[1];
                    frame.rip = self.lands_at;
                }
                DEC => {
                    gpr[a] -= 1;
                    frame.eflags = frame.eflags & !ZF | if gpr[a] == 0 { ZF } else { 0 };
                    frame.rip += 2;
                }
                JNZ => frame.rip += 2 + if frame.eflags & ZF == 0 { a as u64 } else { 0 },
                0x48 => {
                    gpr[0] = u64::from_le_bytes(bytes(frame.rip + 2));
                    frame.rip += 10;
                }
                // A gate's `cmp` of a flag with 0, and `je` or `jne`.
                0x80 => {
                    let number = u32::from_le_bytes(bytes(frame.rip + 2));
                    let mark = &self.marks.unwrap()[number as usize];
                    let shut = mark.load(SeqCst) == 0;
                    frame.eflags = frame.eflags & !ZF | if shut { ZF } else { 0 };
                    frame.rip += 7;
                }
                0x0f => {
                    let distance = i32::from_le_bytes(bytes(frame.rip + 2));
                    let of_equal = bytes(frame.rip) == [0x0f, 0x84];
                    let taken = (frame.eflags & ZF != 0) == of_equal;
                    let by = if taken { distance.into() } else { 0 };
                    frame.rip = (frame.rip + 6).wrapping_add_signed(by);
                }
                CALL | JMP | IN_STUB => {
                    let (behind, to) = match op {
                        IN_STUB => (self.called, self.lands_at),
                        _ => branch(frame.rip),
                    };
                    if op == CALL {
                        self.called = behind;
                    }
                    if let Some(stub) = to
                        .checked_sub(self.stubs.0)
                        .filter(|&at| at < STUBS.len() as u64)
                    {
                        let stub = STUBS[stub as usize];
                        self.lost = self.loses && stub == Stub::Moved;
                        // Behind the others the unit goes on.
                        let leaves = matches!(stub, Stub::Link | Stub::Lookup | Stub::Walk);
                        if leaves {
                            self.leave_unit();
                        }
                        self.writes = (stub == Stub::SysWrite).then_some(false);
                        // As EL1's code has the pages of programs open. That is not for the next unit, nor for what follows a
                        // write, which may be one of PAN.
                        if leaves || self.writes.is_some() {
                            frame.eflags |= Frame::OPEN;
                        }
                        frame.rip = self.called;
                        return Left::Stub(stub);
                    }
                    assert!(op == JMP || to == behind);
                    // Not to the exit's own stub.
                    if op == JMP && bytes(to) != [CALL] {
                        self.leave_unit();
                    }
                    frame.rip = to;
                }
                _ => panic!("host code {op:x}"),
            }
            if frame.eflags & Frame::TRAP != 0 {
                return Left::Interrupted;
            }
        }
    }
}

/// What is behind a call or jump, and where it goes.
fn branch(at: u64) -> (u64, u64) {
    let (behind, distance) = (at + 5, i32::from_le_bytes(bytes(at + 1)));
    (behind, behind.wrapping_add_signed(distance.into()))
}

fn bytes<const N: usize>(at: u64) -> [u8; N] {
    // SAFETY: the tests run one thread, and only code the cache placed.
    unsafe { (at as *const [u8; N]).read() }
}

impl Host for Machine<'_> {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        // Nor one to a unit that takes numbers otherwise.
        let ctx = vcpu.cpu.float_ctx();
        self.dropped |= core::mem::replace(&mut self.ctx, ctx) != ctx;
        assert_eq!(
            frame.mxcsr >> 13 & 3,
            u64::from(vcpu.cpu.fpcr >> 22 & 3) * 2
        );
        let map = Plan::new(Features::default()).map;
        for (old, home) in vcpu.cpu.x.iter().zip(&map.x) {
            // Without debug assertions the right values stay there. And where a unit may go on in the middle with a map
            // of its own, it may count on them.
            if cfg!(debug_assertions)
                && self.program == PROGRAM
                && let Home::Reg(home) = *home
            {
                let now = frame.gpr[usize::from(home)];
                assert_ne!(*old, now, "a unit could count on what the runtime stored");
            }
        }
        let ctx = vcpu.private.ctx.with(ctx);
        let table = if ctx.has(Ctx::EL1) {
            vcpu.private.lookup
        } else {
            vcpu.shown.lookup
        };
        // One that had to make room is another one's by now, and there may be no room for this one.
        let good = self.cache.table(ctx);
        assert!(
            good.is_none_or(|good| good.at == table),
            "the table of a context it is not in"
        );
        let [mine, other] = &mut vcpu.private.ready;
        let (mine, other) = if ctx.has(Ctx::EL1) {
            (other, mine)
        } else {
            (mine, other)
        };
        let returns = frame.gpr[usize::from(RETURNS)];
        assert_eq!(*mine, Ready { ctx, returns }, "the level entered");
        assert_ne!(returns, 0, "there is no return stack");
        let let_go = core::mem::take(&mut self.let_go);
        assert!(!let_go || other.returns == 0, "the other level");
        let went = core::mem::take(&mut self.went);
        assert!(!went || other.returns != 0, "EL1's return stack is gone");
        self.both_ready |= other.returns != 0;
        // As if this stay had been at the other level as well.
        *other = Ready { ctx, returns: 8 };
        if let Some((to, level)) = self.eret.take() {
            vcpu.private.ctx = level;
            frame.gpr[0] = to;
            if let Some(space) = self.other.take() {
                (self.space, self.went) = (space, true);
                // As the host does it. There is no return stack then.
                vcpu.private.ready[0] = Ready::NOT;
                frame.gpr[usize::from(RETURNS)] = 0;
            }
            return Left::Back;
        }
        let left = self.execute(frame, &mut vcpu.cpu);
        if let Left::Fault(_) | Left::Stub(Stub::Mem(_)) = left
            && let Some(program) = self.rewrites.take()
        {
            self.program = program;
        }
        if let Left::Fault(_) | Left::Stub(Stub::Mem(_)) = left
            && let Some(unsaid) = self.unsaid.pop()
        {
            self.most_walks = self.walks + 100;
            match unsaid {
                Unsaid::Shut => self.is_shut = true,
                Unsaid::Moved(program) => {
                    self.before = core::mem::replace(&mut self.program, program);
                    self.frame = if self.frame == FRAME {
                        OTHER_FRAME
                    } else {
                        FRAME
                    };
                }
            }
        }
        let its = vcpu.private.ctx.0 & (Ctx::SINGLE_STEP.0 | Ctx::POINTS.0);
        assert_eq!(frame.eflags & Frame::ALONE != 0, its != 0);
        frame.eflags &= !(Frame::TRAP | Frame::ALONE);
        left
    }

    fn empty_returns(&self, _: bool) -> u64 {
        SENTINEL
    }

    fn space(&mut self, _: &Vcpu) -> SpaceId {
        self.lookups.set(self.lookups.get() + 1);
        self.cache.go_to(0, self.space);
        self.moment();
        self.space
    }

    fn code_page(&mut self, _: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        if va & !0x3fff != PAGE {
            return Err(Fault(4));
        }
        self.moment();
        self.walks += 1;
        assert!(self.walks < self.most_walks, "it walks for ever");
        if core::mem::take(&mut self.lost) {
            return Err(Fault(4));
        }
        if self.is_shut {
            return Err(NOT_ACCESSED);
        }
        let page = CodePage {
            words: PAGE_WORDS,
            frame: self.frame,
        };
        self.moment();
        Ok(page)
    }

    fn look(&mut self, pages: &mut [Asked]) {
        for page in pages {
            let is_there = (page.key.frame, page.key.va_page) == (self.frame, PAGE);
            let is_other = page.key.va_page > PAGE && page.key.frame / cache::PAGE % 2 == 0;
            page.found = (is_there || self.others && is_other).then_some(Mapping::PAGE);
        }
    }

    fn copy_code(
        &mut self,
        _: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        self.copies += 1;
        self.moment();
        // Nobody has written to the one before.
        let is_there = page.frame == self.frame;
        assert!(is_there || page.frame == FRAME);
        let program = if is_there { self.program } else { self.before };
        to[..program.len()].copy_from_slice(program);
        if self.changes > 0 {
            self.changes -= u32::from(self.changes != EVER);
            self.cache.drop_frame(FRAME);
            assert!(self.copies < 1000, "it copies the page for ever");
        }
        self.moment();
        Ok(())
    }

    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32> {
        let is_there = frame == cache::frame(self.frame, PAGE_WORDS);
        (self.tells && is_there && !self.is_shut).then(|| self.at(vcpu.cpu.pc))
    }

    fn part<T>(&mut self, _: Part, run: impl FnOnce() -> T) -> T {
        self.moment();
        let done = run();
        self.moment();
        done
    }

    fn peek(&mut self, _: &Vcpu, va: u64, to: &mut [u8]) -> bool {
        self.moment();
        to.copy_from_slice(&memory(va).to_le_bytes()[..to.len()]);
        // What a LOAD reads is there once the host has seen to it.
        va >= PAGE - 16 || self.mapped.contains(&va)
    }

    fn is_shared(&mut self, _: &Vcpu, _: u64) -> bool {
        self.shared
    }

    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next {
        self.check(vcpu);
        match exception {
            Exception::Svc(1) | Exception::FloatTrapped => {
                vcpu.cpu.x[5] += 1;
                Next::Resume
            }
            Exception::Svc(2) => Next::Leave,
            Exception::Breakpoint => {
                let pc = vcpu.cpu.pc;
                assert!(!self.goes_on && self.breaks.contains(&Some(pc)), "{pc:#x}");
                self.hits.push(seen(&vcpu.cpu));
                vcpu.private.ctx = vcpu.private.ctx.with(Ctx::SINGLE_STEP);
                (self.goes_on, self.to_step) = (true, true);
                Next::Resume
            }
            Exception::Stepped(_) if self.goes_on => {
                assert!(!self.to_step);
                vcpu.private.ctx.0 &= !Ctx::SINGLE_STEP.0;
                self.goes_on = false;
                Next::Resume
            }
            Exception::Stepped(word) if !self.to_step => {
                self.stepped.push((seen(&vcpu.cpu), word));
                self.to_step = true;
                Next::Resume
            }
            Exception::Fetch(fault) if self.is_shut => {
                assert_eq!(fault, NOT_ACCESSED);
                self.is_shut = false;
                self.fetches += 1;
                Next::Resume
            }
            Exception::Unaligned(access) if self.unaligned.is_some() => {
                self.unaligned = Some(access);
                Next::Leave
            }
            Exception::Unaligned(Access { va, write }) => {
                assert_eq!(self.faults % 2, 1, "the CPU told the address");
                match self.data_fault(vcpu, self.at(vcpu.cpu.pc), va, write) {
                    AfterFault::Next(next) => next,
                    AfterFault::ByHand => panic!("no device has asked for alignment"),
                }
            }
            Exception::Undefined(word) => {
                assert_eq!(word, self.at(vcpu.cpu.pc));
                assert_eq!(word >> 24, LOAD);
                Next::Leave
            }
            other => panic!("{other:?}"),
        }
    }

    fn to_step(&mut self, vcpu: &mut Vcpu) -> Option<bool> {
        let steps = vcpu.private.ctx.has(Ctx::SINGLE_STEP);
        steps.then_some(self.to_step)
    }

    fn breakpoints(&mut self, _: &Vcpu) -> [Option<u64>; BREAKPOINTS] {
        if self.goes_on {
            [None; BREAKPOINTS]
        } else {
            self.breaks
        }
    }

    fn has_stepped(&mut self, _: &mut Vcpu) {
        self.to_step = false;
    }

    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault {
        self.check(vcpu);
        assert_eq!(word, self.at(vcpu.cpu.pc), "the one at `pc`");
        assert!([LOAD, MEM].contains(&(word >> 24)), "no access of its own");
        let from = usize::from(word >> 5 & 0xffff == 3);
        assert_eq!((va, write), (vcpu.cpu.x[from], false));
        if self.device && !core::mem::take(&mut self.failed) {
            self.by_hand += 1;
            return AfterFault::ByHand;
        }
        self.faults += 1;
        if self.faults.is_multiple_of(self.tries) {
            assert!(self.mapped.insert(va));
        }
        if self.device && self.faults % 2 == 0 {
            AfterFault::ByHand
        } else if self.has_handler {
            Next::Goto(vcpu.cpu.pc).into()
        } else {
            Next::Resume.into()
        }
    }

    fn sys_read(&mut self, vcpu: &mut Vcpu, register: SysReg) -> Option<u64> {
        self.check(vcpu);
        Some(700 + u64::from(register.0))
    }

    fn sys_write(&mut self, vcpu: &mut Vcpu, register: SysReg, value: u64) -> Option<Next> {
        self.check(vcpu);
        self.writes = Some(true);
        assert_eq!((register, self.written.replace(value)), (SysReg(9), None));
        // As a write that chooses another stack pointer changes SP.
        vcpu.cpu.x[0] += 1;
        Some(Next::Resume)
    }

    fn maintain(&mut self, vcpu: &mut Vcpu, _: u32, _: u64) -> Next {
        self.check(vcpu);
        // Drops the unit that asks for it, and waits until nobody is in it.
        let moment = self.cache.drop_frame(FRAME);
        assert!(!self.cache.passed(moment));
        self.cache.quiet(0);
        (self.dropped, self.let_go) = (true, true);
        assert!(self.cache.passed(moment));
        Next::Resume
    }

    fn synchronize(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Leave
    }

    fn wait(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Leave
    }

    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next {
        self.check(vcpu);
        self.interrupts += 1;
        if let Some(more) = self.more_interrupts.checked_sub(1) {
            (self.more_interrupts, self.interrupt_at) = (more, self.steps);
        }
        self.interrupted = Some(vcpu.cpu.pc);
        self.flags = to_arm(FlagsAt::Saved, vcpu.cpu.flags, 0);
        if self.switches {
            vcpu.cpu.x[1] += 400;
            vcpu.cpu.x[2] += 500;
            self.expected = expected(self.program, seen(&vcpu.cpu));
        }
        if let Some(value) = self.vector.take() {
            vcpu.cpu.v[3] = value;
        }
        self.dropped |= self.recalled.is_some();
        if core::mem::replace(&mut self.suspends, false) {
            return Next::Leave;
        }
        Next::Resume
    }

    fn breathe(&mut self, vcpu: &mut Vcpu) -> Option<Next> {
        self.breaths += 1;
        if self.changes == EVER {
            self.changes = 0;
        }
        if self.breaths == self.breath_to_leave_at {
            return Some(Next::Leave);
        }
        (self.breaths == self.breath_with_interrupt).then(|| self.interrupted(vcpu))
    }

    fn is_called(&mut self) -> bool {
        self.asked += 1;
        true
    }

    fn call_others(&mut self) {
        if let Some(calls) = &self.calls {
            calls.send(()).unwrap();
        }
    }
}

impl Memory for Machine<'_> {
    fn read(&mut self, _: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64> {
        self.failed = !self.mapped.contains(&va);
        if self.failed {
            return Err(va);
        }
        to.copy_from_slice(&memory(va).to_le_bytes());
        Ok(())
    }

    fn write(&mut self, _: &Vcpu, va: u64, _: &[u8]) -> Result<(), u64> {
        Err(va)
    }

    fn exchange(&mut self, _: &Vcpu, _: u64, _: usize, _: u128, _: u128) -> Result<u128, Undone> {
        Err(Undone::Unknown)
    }
}

pub(crate) fn area(len: usize) -> Area {
    #[repr(C, align(64))]
    #[derive(Clone)]
    struct Line([u8; 64]);
    let memory = Vec::leak(vec![Line([0; 64]); len / 64]);
    let write = NonNull::from(&mut *memory).cast::<u8>();
    // SAFETY: leaked, so it lives for ever, and nothing else has it.
    unsafe { Area::new(write, write.as_ptr() as u64, len) }.unwrap()
}

/// How the program is run.
#[derive(Clone, Copy)]
struct Setup {
    program: &'static [u32],
    /// Instructions in a unit at most.
    limit: usize,
    /// Bytes for code.
    code: usize,
    interrupt_at: u64,
    device: bool,
    /// The translator can do a load by hand.
    hands: bool,
    /// Other contexts have taken all the room for lookup tables.
    crowded: bool,
    /// The lookup tables of programs have a second part of 128 KiB.
    large: bool,
    /// The cache says who has found what.
    marking: bool,
}

/// Runs the program to its end, and returns how many host instructions that took.
fn run(limit: usize, code: usize, interrupt_at: u64) -> u64 {
    run_all(Setup {
        program: &PROGRAM,
        limit,
        code,
        interrupt_at,
        device: false,
        hands: false,
        crowded: false,
        large: false,
        marking: false,
    })
    .0
}

/// Runs the program to its end, and returns how many host instructions that took, and how many
/// lookups of code.
fn run_all(setup: Setup) -> (u64, u32) {
    let (steps, lookups, ..) = run_keeping(setup, None);
    (steps, lookups)
}

/// The same with a translation file, and with how many units were made, and copies of the page.
fn run_keeping(setup: Setup, kept: Option<&Kept<'_>>) -> (u64, u32, u32, u32) {
    start(setup, kept, |machine, vcpu, float_traps, made| {
        let expected = &machine.expected;
        assert_eq!(Some(&seen(&vcpu.cpu)), expected.last());
        assert!(machine.both_ready);
        assert_eq!(machine.written, Some(vcpu.cpu.x[0] - 1));
        assert_eq!(machine.faults, 5, "each address once");
        assert_eq!(float_traps, 3);
        let loads = expected
            .iter()
            .filter(|(pc, _)| PROGRAM[(pc - PAGE) as usize / 4] >> 24 == LOAD);
        let by_hand = if setup.device { loads.count() } else { 0 };
        assert_eq!(machine.by_hand, by_hand, "each load once");
        if setup.interrupt_at < machine.steps {
            assert_eq!(
                machine.interrupts, 1,
                "interrupted at {}",
                setup.interrupt_at
            );
        }
        (machine.steps, machine.lookups.get(), made, machine.copies)
    })
}

/// Runs the program until the host says it is enough, and has `then` look at what came of it.
fn start<T>(
    setup: Setup,
    kept: Option<&Kept<'_>>,
    then: impl FnOnce(&Machine<'_>, &Vcpu, u64, u32) -> T,
) -> T {
    ready(setup, kept, |machine, vcpu, runtime, translator| {
        let stopped = runtime.run(vcpu, machine, translator);
        assert_eq!(stopped, Stopped::Left);
        then(machine, vcpu, runtime.float_traps(), translator.made)
    })
}

#[test]
fn a_page_is_copied_only_to_make_a_unit_of_it_or_to_compare_it() {
    for limit in 1..=PROGRAM.len() {
        let setup = Setup {
            limit,
            device: false,
            ..DEVICE
        };
        start(setup, None, |machine, _, _, made| {
            // The program has its page dropped twice.
            assert_eq!(machine.copies, made + 2, "{limit} in a unit");
        });
    }
}

#[test]
fn an_interrupt_is_seen_to_while_a_large_lookup_table_is_made() {
    let setup = Setup {
        large: true,
        ..DEVICE
    };
    // The table takes five parts.
    for breath in 1..=5 {
        ready(setup, None, |machine, vcpu, runtime, translator| {
            machine.breath_with_interrupt = breath;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            assert_eq!(machine.breaths, 4);
            // It came before the first instruction, or not at all.
            let at = (breath <= 4).then_some(PAGE);
            assert_eq!(machine.interrupted, at, "{breath}");
        });
    }
    // What is to be done then comes before the rest of the table.
    ready(setup, None, |machine, vcpu, runtime, translator| {
        machine.breath_to_leave_at = 2;
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert_eq!((machine.breaths, vcpu.cpu.pc), (2, PAGE));
    });
}

/// Other pages came to the program's, and the vCPU has only half of them: the others leave before it goes on.
#[test]
fn an_interrupt_is_seen_to_while_pages_part() {
    const OTHERS: u64 = 128;
    let setup = Setup {
        device: false,
        marking: true,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let of = (Ctx(0), SpaceId(1));
        run_last((machine, vcpu), (runtime, translator), of, 0);
        let (cache, at) = (machine.cache, &machine.stubs);
        cache.quiet(1);
        cache.go_to(1, SpaceId(1));
        let find = |key: &Key| {
            let look = |pages: &mut [Asked]| {
                for page in pages {
                    page.found = Some(Mapping::PAGE);
                }
            };
            cache.find(1, key, 0, cache.now(), look)
        };
        let of_program = Key {
            frame: FRAME,
            va_page: PAGE,
            ctx: Ctx(0),
        };
        // Whether it has a unit there or not, it has the page's run.
        let _: Option<Found> = find(&of_program);
        let unit = Unit {
            code: vec![NOP],
            entries: vec![EntryPoint { word: 0, host: 0 }],
            used: core::iter::once(0..1).collect(),
            ..Unit::default()
        };
        let unit = Image::new(&unit, &[0]).unwrap();
        for n in 1..=OTHERS {
            let key = Key {
                frame: FRAME + n * cache::PAGE,
                va_page: PAGE + n * cache::PAGE,
                ctx: Ctx(0),
            };
            cache.place(key, cache.now(), None, &unit, at).unwrap();
            assert!(find(&key).is_some());
        }
        assert_eq!(cache.tally().split, [0; 2], "all are one run");
        machine.others = true;
        // What is to be done then comes before the rest of the pages.
        machine.breath_to_leave_at = 1;
        *vcpu = Vcpu::RESET;
        vcpu.cpu.pc = PAGE + 9 * 4;
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert_eq!((machine.asked, vcpu.cpu.pc), (4, PAGE + 9 * 4));
        assert_eq!(
            cache.tally().split[1],
            4,
            "it asks after each, and goes after four"
        );
        (machine.asked, machine.breaths) = (0, 0);
        machine.breath_to_leave_at = u32::MAX;
        machine.breath_with_interrupt = 2;
        run_last((machine, vcpu), (runtime, translator), of, 0);
        assert_eq!(cache.tally().split[1], OTHERS / 2);
        // The first time it was over by the time that the vCPU saw to it. After the last four it has what it looked for.
        assert_eq!((machine.interrupts, machine.breaths), (1, 14));
        assert_eq!(machine.interrupted, Some(PAGE + 9 * 4));
        assert_eq!(machine.asked, 60, "after each that was left");
    });
}

/// Has `run` do something with all that it takes to run the program.
fn ready<T>(
    setup: Setup,
    kept: Option<&Kept<'_>>,
    run: impl FnOnce(&mut Machine<'_>, &mut Vcpu, &mut Runtime<'_>, &mut Translator) -> T,
) -> T {
    let Setup {
        program,
        limit,
        code,
        interrupt_at,
        device,
        hands,
        crowded,
        large,
        marking,
    } = setup;
    let level = || Level {
        code: area(code),
        tables: area(if large { 256 << 10 } else { 4096 }),
    };
    let (user, kernel) = (level(), level());
    // Before the code area's first byte: nothing runs there.
    let at = user.code.start() - 64;
    let (addresses, stubs) = (Stubs(at), Stubs(at));
    // The second one is ours, to see which tables there are.
    let mut cache = Cache::new(user, kernel, 2, 16);
    let mut marks = None;
    if marking {
        let sets = [(); 2].map(|()| {
            let set = Vec::leak((0..cache::MARKS).map(|_| AtomicU8::new(0)).collect());
            <&MarkSet>::try_from(&*set).unwrap()
        });
        marks = Some(sets[0]);
        cache = cache.marking(sets.into());
    }
    if large {
        cache = cache.backed(8192);
    }
    if crowded {
        let mut others = (1..).map(|n| cache.table(Ctx(n << 8)));
        while let Some(Some(_)) = others.next() {}
    }
    let plan = Plan::new(Features::default());
    let mut machine = Machine {
        cache: &cache,
        stubs,
        program,
        expected: Vec::new(),
        to_step: true,
        stepped: Vec::new(),
        breaks: [None; BREAKPOINTS],
        goes_on: false,
        hits: Vec::new(),
        wrong: None,
        mapped: BTreeSet::new(),
        faults: 0,
        tries: 1,
        has_handler: false,
        eret: None,
        other: None,
        went: false,
        device,
        by_hand: 0,
        unaligned: None,
        failed: false,
        lookups: Cell::new(0),
        walks: 0,
        most_walks: u32::MAX,
        copies: 0,
        changes: 0,
        loses: false,
        lost: false,
        steps: 0,
        called: 0,
        interrupt_at,
        interrupts: 0,
        more_interrupts: 0,
        outside: None,
        lands_at: 0,
        x1: 0,
        breaths: 0,
        breath_with_interrupt: u32::MAX,
        breath_to_leave_at: u32::MAX,
        asked: 0,
        others: false,
        shared: false,
        interrupted: None,
        flags: 0,
        switches: false,
        suspends: false,
        vector: None,
        written: None,
        space: SpaceId(1),
        marks,
        dropped: false,
        let_go: true,
        recalls: None,
        recalled: None,
        both_ready: false,
        ctx: Ctx(0),
        change: None,
        rewrites: None,
        unsaid: Vec::new(),
        is_shut: false,
        fetches: 0,
        tells: true,
        frame: FRAME,
        before: &[],
        writes: None,
        has_half: false,
        calls: None,
    };
    let mut vcpu = Vcpu::RESET;
    vcpu.cpu.x[19] = X19;
    vcpu.cpu.pc = PAGE;
    machine.expected = expected(program, seen(&vcpu.cpu));
    let mut translator = Translator {
        limit,
        hands,
        plan: plan.clone(),
        made: 0,
        middles: false,
        enters: false,
        maps: false,
        logic: false,
        low: None,
        behind: Follows::Next,
        words: 0,
        ways: Vec::new(),
    };
    machine.x1 = translator.home(1);
    let mut runtime = Runtime::new(&cache, &addresses, &plan, 0);
    if let Some(kept) = kept {
        runtime = runtime.keeping(kept);
    }
    run(&mut machine, &mut vcpu, &mut runtime, &mut translator)
}

#[test]
fn no_table_is_walked_where_translated_code_would_not_ask_either() {
    // The last part of the program: system calls, system registers and other contexts, and no TLBI.
    let part = PAGE + 9 * 4;
    for limit in 1..=PROGRAM.len() {
        let setup = Setup {
            limit,
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            let mut run = |machine: &mut Machine<'_>, from: &Seen| {
                *vcpu = Vcpu::RESET;
                vcpu.cpu.pc = from.0;
                vcpu.cpu.x[..20].copy_from_slice(&from.1);
                (machine.written, machine.walks) = (None, 0);
                let stopped = runtime.run(vcpu, machine, translator);
                assert_eq!(stopped, Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                machine.walks
            };
            let whole = machine.expected[0];
            let last = *machine
                .expected
                .iter()
                .find(|&&(pc, _)| pc == part)
                .unwrap();
            assert!(run(machine, &whole) > 0);
            // The first time it enters here, and links what is left.
            run(machine, &last);
            assert_eq!(run(machine, &last), 0, "{limit} in a unit");
            // Units are there that no table leads to: the vCPU has found their pages before.
            for ctx in [Ctx(0), Ctx::EL1].repeat(16) {
                machine.cache.drop_table(ctx);
            }
            machine.copies = 0;
            assert_eq!(run(machine, &last), 0, "{limit} in a unit, no table");
            assert_eq!(machine.copies, 0, "{limit} in a unit, no table");
            machine.cache.drop_frame(FRAME);
            assert!(run(machine, &last) > 0, "{limit} in a unit, dropped");
        });
    }
}

#[test]
fn a_page_said_to_change_costs_one_copy_if_its_bytes_are_the_same() {
    let start = |machine: &Machine<'_>| {
        let mut expected = machine.expected.iter();
        *expected.find(|&&(pc, _)| pc == PAGE + 9 * 4).unwrap()
    };
    for (limit, same) in (1..=PROGRAM.len()).flat_map(|limit| [(limit, true), (limit, false)]) {
        let setup = Setup {
            limit,
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            let mut run = |machine: &mut Machine<'_>| {
                *vcpu = Vcpu::RESET;
                (vcpu.cpu.pc, machine.written, machine.copies) = (start(machine).0, None, 0);
                vcpu.cpu.x[..20].copy_from_slice(&start(machine).1);
                let before = translator.made;
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                (translator.made - before, machine.copies)
            };
            let made = run(machine);
            // Of every line of the page, as kernels do it.
            for _ in 0..PAGE / 64 {
                machine.cache.drop_frame(FRAME);
            }
            if !same {
                machine.cache.compare(FRAME, machine.cache.now(), &[]);
            }
            // The program runs in two contexts, and each has a page of its own.
            assert_eq!(run(machine), if same { (0, 1) } else { made }, "{limit}");
        });
    }
}

/// Another vCPU writes code to the same page all the time.
#[test]
fn a_unit_that_came_too_late_is_not_translated_again_if_its_words_are_the_same() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    let made = [0, 1, 3, EVER].map(|changes| {
        ready(setup, None, |machine, vcpu, runtime, translator| {
            machine.changes = changes;
            let of = (Ctx(0), SpaceId(1));
            run_last((machine, vcpu), (runtime, translator), of, 0);
            assert_eq!(machine.changes, 0);
            // If they don't end it takes its interrupts first, and then begins again.
            assert_eq!(machine.breaths > 0, changes == EVER, "{changes}");
            translator.made
        })
    });
    let [once, ..] = made;
    assert_eq!(made, [once, once, once, once + 1]);
}

/// Runs the last part of the program, which drops nothing, from its instruction `first` on.
fn run_last(
    (machine, vcpu): (&mut Machine<'_>, &mut Vcpu),
    (runtime, translator): (&mut Runtime<'_>, &mut Translator),
    (level, space): (Ctx, SpaceId),
    first: usize,
) {
    let mut starts = machine.expected.iter();
    let start = starts.position(|&(pc, _)| pc == PAGE + 9 * 4).unwrap();
    let start = machine.expected[start + first];
    *vcpu = Vcpu::RESET;
    vcpu.private.ctx = level;
    vcpu.cpu.pc = start.0;
    vcpu.cpu.x[..20].copy_from_slice(&start.1);
    machine.space = space;
    (machine.written, machine.walks, machine.copies) = (None, 0, 0);
    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
    assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
}

#[test]
fn what_one_space_found_of_the_kernel_every_other_has() {
    for (limit, marking) in (1..=PROGRAM.len()).flat_map(|limit| [(limit, false), (limit, true)]) {
        let setup = Setup {
            limit,
            device: false,
            marking,
            ..DEVICE
        };
        for (level, walks) in [(Ctx::EL1, false), (Ctx(0), true)] {
            ready(setup, None, |machine, vcpu, runtime, translator| {
                let mut run = |space| {
                    let of = (level, SpaceId(space));
                    run_last((machine, vcpu), (runtime, translator), of, 0);
                    machine.walks
                };
                assert!(run(1) > 0);
                // Some are linked only now.
                run(1);
                // All have one table. Without marks nobody asks at a unit that it leads to.
                assert_eq!(run(2) > 0, walks && marking, "{level:?}, {limit} in a unit");
            });
        }
    }
}

#[test]
fn a_program_goes_to_what_others_have_found_only_after_a_walk_of_its_own() {
    for limit in 1..=PROGRAM.len() {
        let setup = Setup {
            limit,
            device: false,
            marking: true,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            let cache = machine.cache;
            let mut run = |space, first, limit| {
                translator.limit = limit;
                let of = (Ctx(0), SpaceId(space));
                run_last((machine, vcpu), (runtime, translator), of, first);
                (machine.walks > 0, machine.copies)
            };
            assert!(run(1, 0, limit).0);
            run(1, 0, limit);
            assert_eq!(run(1, 0, limit), (false, 0), "{limit} in a unit");
            assert_eq!(run(2, 0, limit), (true, 0), "{limit} in a unit");
            // Each has what it has found when it comes back.
            assert_eq!(run(2, 0, limit), (false, 0), "{limit} in a unit");
            assert_eq!(run(1, 0, limit), (false, 0), "{limit} in a unit");
            // Whatever leads there still, its own table say, asks.
            let one = SpaceId(1)..=SpaceId(1);
            let _: Moment = cache.forget(None, one, 0..=u64::MAX);
            assert_eq!(run(2, 0, limit), (false, 0), "{limit} in a unit");
            assert_eq!(run(1, 0, limit), (true, 0), "{limit} in a unit");
            // Nor does an exit that nobody has taken yet lead there: those of short units in the middle of others.
            for first in 1..6 {
                run(3, first, 1);
            }
        });
    }
}

#[test]
fn after_a_wait_for_other_vcpus_each_level_is_entered_only_by_the_runtime() {
    let setup = Setup {
        limit: 1,
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let mut go = |machine: &mut Machine<'_>, vcpu: &mut Vcpu, runtime: &mut Runtime<'_>| {
            let Way::To(pc, _) = runtime.go(vcpu, machine, translator, None) else {
                panic!("the program goes on");
            };
            vcpu.cpu.pc = pc;
        };
        vcpu.private.ctx = Ctx::EL1;
        go(machine, vcpu, runtime);
        for waits in [false, true] {
            vcpu.private.ready[0] = Ready {
                ctx: Ctx(0),
                returns: 8,
            };
            if waits {
                // It may let go of more than the runtime knew of as it began.
                runtime.wait_for(machine.cache.now(), vcpu, machine);
            }
            // Has the machine see to it that EL0 is not ready.
            machine.let_go = waits;
            go(machine, vcpu, runtime);
        }
    });
}

/// Sets the vCPU to the program's last part, at this level of this space, and has the runtime go there once.
fn go_once(
    (machine, vcpu): (&mut Machine<'_>, &mut Vcpu),
    (runtime, translator): (&mut Runtime<'_>, &mut Translator),
    (level, space): (Ctx, SpaceId),
) {
    let mut starts = machine.expected.iter();
    let &(pc, x) = starts.find(|&&(pc, _)| pc == PAGE + 9 * 4).unwrap();
    (vcpu.private.ctx, vcpu.cpu.pc) = (level, pc);
    vcpu.cpu.x[..20].copy_from_slice(&x);
    machine.space = space;
    let way = runtime.go(vcpu, machine, translator, None);
    assert!(matches!(way, Way::To(..)), "the program goes on");
}

/// The host has gone to another program by itself, whose code the vCPU has found before. A jump gets there without the way that
/// sees to the return stack elsewhere.
#[test]
fn a_jump_right_behind_a_change_of_program_finds_an_empty_return_stack() {
    let setup = Setup {
        limit: 1,
        device: false,
        marking: true,
        ..DEVICE
    };
    // Context 0 is also what a level says that is not ready.
    for level in [Ctx(0), Ctx(1 << 8)] {
        // The second one is of a host that forgot to say it.
        for left in [
            Ready::NOT,
            Ready {
                ctx: level,
                returns: 8,
            },
        ] {
            ready(setup, None, |machine, vcpu, runtime, translator| {
                for space in [2, 1] {
                    let of = (level, SpaceId(space));
                    go_once((machine, vcpu), (runtime, translator), of);
                }
                machine.space = SpaceId(2);
                vcpu.private.ready[0] = left;
                runtime.frame.gpr[usize::from(RETURNS)] = left.returns;
                let found = runtime.jump(vcpu, machine, PAGE + 9 * 4);
                assert!(found.is_some(), "its code is there, {level:?}");
                let empty = Ready {
                    ctx: level,
                    returns: SENTINEL,
                };
                assert_eq!(vcpu.private.ready[0], empty, "{level:?} {left:?}");
                let returns = runtime.frame.gpr[usize::from(RETURNS)];
                assert_eq!(returns, SENTINEL, "{level:?} {left:?}");
            });
        }
    }
}

/// Another vCPU drops a unit at any moment while this one looks for code. The mark that this one gets then says nothing of where that unit
/// leads, so it must not return there.
#[test]
fn what_goes_as_a_vcpu_looks_for_code_is_on_no_return_stack() {
    let setup = Setup {
        limit: 1,
        device: false,
        marking: true,
        ..DEVICE
    };
    let unit = Unit {
        code: vec![NOP],
        entries: vec![EntryPoint { word: 0, host: 0 }],
        used: core::iter::once(0..1).collect(),
        ..Unit::default()
    };
    let unit = Image::new(&unit, &[0]).unwrap();
    let mut looks = 0;
    for moment in 1.. {
        let is_through = ready(setup, None, |machine, vcpu, runtime, translator| {
            let mut go = |machine: &mut Machine<'_>, at: usize| {
                let (pc, x) = machine.expected[at];
                vcpu.cpu.pc = pc;
                vcpu.cpu.x[..20].copy_from_slice(&x);
                let way = runtime.go(vcpu, machine, translator, None);
                assert!(matches!(way, Way::To(..)), "the program goes on");
            };
            let start = machine.expected.iter();
            let start = { start }.position(|&(pc, _)| pc == PAGE + 9 * 4).unwrap();
            let cache = machine.cache;
            let placed = cache.place(ANOTHER, cache.now(), None, &unit, &machine.stubs);
            assert!(placed.is_ok());
            go(machine, start);
            // That had a return stack, and here is no unit yet.
            machine.change = Some((moment, machine.program, Change::Drops));
            go(machine, start + 1);
            machine.change.is_some()
        });
        if is_through {
            break;
        }
        looks += 1;
    }
    assert!(looks > 2, "{looks}");
}

/// The host has set another context, as a program that turns its floating point on. The table and the return stack are for units of the
/// one before.
#[test]
fn a_jump_takes_nothing_from_another_context_of_its_level() {
    let setup = Setup {
        limit: 1,
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let (one, other) = (Ctx(1 << 8), Ctx(2 << 8));
        let pc = PAGE + 9 * 4;
        go_once((machine, vcpu), (runtime, translator), (one, SpaceId(1)));
        vcpu.private.ctx = other;
        assert_eq!(runtime.jump(vcpu, machine, pc), None, "its table");
        vcpu.private.ctx = one;
        vcpu.private.ready[0] = Ready {
            ctx: other,
            returns: 8,
        };
        assert!(runtime.jump(vcpu, machine, pc).is_some());
        assert_eq!(vcpu.private.ready[0].returns, SENTINEL, "its return stack");
    });
}

/// A kernel's handler has gone back to a program that is stepped, by an `ERET` that the host did itself: in EL1 nothing was.
#[test]
fn a_jump_finds_nothing_where_the_vcpu_does_one_instruction() {
    let setup = Setup {
        limit: 1,
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let of = (Ctx::SINGLE_STEP, SpaceId(1));
        go_once((machine, vcpu), (runtime, translator), of);
        runtime.steps = false;
        assert_eq!(runtime.jump(vcpu, machine, PAGE + 9 * 4), None);
    });
}

/// Another vCPU found no room for one of its own, and has it now.
#[test]
fn a_vcpu_leaves_a_lookup_table_that_was_given_to_another_context() {
    let setup = Setup {
        limit: 1,
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let of = (Ctx(0), SpaceId(1));
        go_once((machine, vcpu), (runtime, translator), of);
        let before = machine.cache.table(Ctx(0)).unwrap();
        let _: Moment = machine.cache.drop_table(Ctx(1 << 8));
        machine.cache.quiet(0);
        let mut others = (1..).map_while(|n| machine.cache.table(Ctx(n << 8)));
        assert!(others.any(|table| table.at == before.at));
        // The machine sees to it that it is this context's.
        go_once((machine, vcpu), (runtime, translator), of);
        assert_ne!(vcpu.shown.lookup, before.at);
    });
}

/// EL1 can run what EL0 does at the same address, by other code.
#[test]
fn where_a_vcpu_was_stopped_is_known_for_its_context_alone() {
    let setup = Setup {
        device: false,
        interrupt_at: 1,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        translator.enters = true;
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        let pc = machine.interrupted.unwrap();
        let mut is_known = |ctx| came(&mut runtime.places, pc, ctx).is_some();
        assert_eq!([Ctx(0), Ctx::EL1].map(&mut is_known), [true, false]);
    });
}

#[test]
fn a_change_of_program_that_is_noticed_at_el1_leaves_el0_not_ready() {
    let setup = Setup {
        limit: 1,
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        for (level, space) in [(Ctx::EL1, 1), (Ctx(0), 1), (Ctx::EL1, 2)] {
            // It asks the runtime for that.
            machine.let_go |= space == 2;
            let of = (level, SpaceId(space));
            go_once((machine, vcpu), (runtime, translator), of);
        }
    });
}

#[test]
fn a_program_runs_as_its_instructions_say_however_it_is_cut() {
    for limit in 1..=PROGRAM.len() {
        run(limit, 1 << 16, u64::MAX);
    }
}

/// Has the program do one instruction at a time, and returns how many host instructions that took.
fn step(program: &'static [u32], interrupt_at: u64) -> u64 {
    let setup = Setup {
        program,
        limit: 1,
        code: 1 << 16,
        interrupt_at,
        device: false,
        hands: false,
        crowded: false,
        large: false,
        marking: true,
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        vcpu.private.ctx = Ctx::SINGLE_STEP;
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        let words = |&(pc, _): &Seen| Some(program[(pc - PAGE) as usize / 4]);
        let expected = machine.expected.iter().skip(1).copied();
        let expected: Vec<_> = expected.zip(machine.expected.iter().map(words)).collect();
        assert_eq!(machine.stepped, expected, "interrupted at {interrupt_at}");
        machine.steps
    })
}

#[test]
fn a_debugger_hears_of_each_instruction_once_and_before_the_next() {
    for at in 0..step(&PROGRAM, u64::MAX) {
        step(&PROGRAM, at);
    }
    // Round a loop, whose units are all there from the second time on, and to a branch that comes back to itself.
    const ROUNDS: [u32; 5] = [
        word(ADD, 5, 2),
        word(ADD, 1, 1),
        word(LOOP, 1, 2),
        word(LOOP, 3, 1),
        word(SVC, 2, 0),
    ];
    step(&ROUNDS, u64::MAX);
}

/// Between an instruction and the exception that ends its step the vCPU has nothing that says which one it was, so the exception says that it doesn't know.
#[test]
fn a_vcpu_that_was_suspended_in_a_step_has_its_exception_all_the_same() {
    let mut unknown = 0;
    for interrupt_at in 0..step(&PROGRAM, u64::MAX) {
        let setup = Setup {
            limit: 1,
            interrupt_at,
            device: false,
            hands: false,
            marking: true,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            vcpu.private.ctx = Ctx::SINGLE_STEP;
            machine.suspends = true;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert!(!machine.suspends);
            // The next monitor has the vCPU and the machine, and a runtime that knows nothing of them.
            let (addresses, plan) = (Stubs(machine.stubs.0), translator.plan.clone());
            let mut next = Runtime::new(machine.cache, &addresses, &plan, 0);
            assert_eq!(next.run(vcpu, machine, translator), Stopped::Left);
            let word = |&(pc, _): &Seen| PROGRAM[(pc - PAGE) as usize / 4];
            let (mut lost, expected) = (0, &machine.expected);
            assert_eq!(machine.stepped.len() + 1, expected.len());
            for ((step, to), from) in machine.stepped.iter().zip(&expected[1..]).zip(expected) {
                assert_eq!(step.0, *to, "suspended at {interrupt_at}");
                assert!(step.1.is_none_or(|stepped| stepped == word(from)));
                lost += u32::from(step.1.is_none());
            }
            assert!(lost <= 1, "suspended at {interrupt_at}");
            unknown += lost;
        });
    }
    assert!(unknown > 0);
}

#[test]
fn a_vcpu_stops_at_its_breakpoints_and_at_nobody_elses() {
    // A loop, entered from in front of it, with units that begin at each of its instructions once they were breakpoints.
    const ROUNDS: [u32; 6] = [
        word(ADD, 5, 2),
        word(ADD, 1, 1),
        word(ADD, 3, 1),
        word(LOOP, 1, 2),
        word(ADD, 1, 1),
        word(SVC, 2, 0),
    ];
    let at = |n: u64| Some(PAGE + n * 4);
    for limit in [1, 2, 15] {
        let setup = |interrupt_at| Setup {
            program: &ROUNDS,
            limit,
            code: 1 << 16,
            interrupt_at,
            device: false,
            hands: false,
            crowded: false,
            large: false,
            marking: true,
        };
        let debug = |interrupt_at: u64| {
            ready(
                setup(interrupt_at),
                None,
                |machine, vcpu, runtime, translator| {
                    let all = [
                        [None, None],
                        [at(3), None],
                        [at(1), at(4)],
                        [None, None],
                        [at(3), at(1)],
                        [None, at(0)],
                    ]
                    // The first register and the last.
                    .map(|[first, last]| [first, None, None, None, None, last]);
                    let from = seen(&vcpu.cpu);
                    let mut hits = Vec::new();
                    for (n, breaks) in all.into_iter().enumerate() {
                        *vcpu = Vcpu::RESET;
                        vcpu.cpu.pc = from.0;
                        vcpu.cpu.x[..20].copy_from_slice(&from.1);
                        vcpu.private.ctx = Ctx::POINTS;
                        machine.breaks = breaks;
                        // What another one has had since, or lets go of.
                        machine
                            .cache
                            .break_at(1, [at(2).filter(|_| n % 3 == 1); BREAKPOINTS]);
                        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                        let expected = machine.expected.iter();
                        let expected = expected.filter(|(pc, _)| breaks.contains(&Some(*pc)));
                        hits.extend(expected.copied());
                        assert_eq!(
                            machine.hits, hits,
                            "{limit}, {n}, interrupted at {interrupt_at}"
                        );
                    }
                    machine.steps
                },
            )
        };
        let steps = debug(u64::MAX);
        for interrupt_at in 0..steps {
            debug(interrupt_at);
        }
    }
}

#[test]
fn an_interrupt_at_any_host_instruction_finds_an_exact_state() {
    for limit in [1, 3, 15] {
        for at in 0..run(limit, 1 << 16, u64::MAX) {
            run(limit, 1 << 16, at);
        }
    }
}

#[test]
fn a_vcpu_that_is_asked_between_two_units_lets_go_before_it_runs_the_next() {
    // The last part of the program, of which all is there then, or the whole, which nobody has linked yet.
    for (limit, first) in [1, 3, 15].map(|limit| [(limit, 9), (limit, 0)]).concat() {
        let setup = Setup {
            limit,
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            let mut from = machine.expected.iter();
            let from = *from.find(|&&(pc, _)| pc == PAGE + first * 4).unwrap();
            for n in 1.. {
                let frame = FRAME + n * cache::PAGE;
                if first == 0 {
                    machine.cache.drop_frame(FRAME);
                    machine.cache.compare(FRAME, machine.cache.now(), &[]);
                }
                let key = Key {
                    frame,
                    va_page: PAGE * 2,
                    ctx: Ctx(0),
                };
                let unit = Unit {
                    code: vec![NOP],
                    entries: vec![EntryPoint { word: 0, host: 0 }],
                    used: core::iter::once(0..1).collect(),
                    ..Unit::default()
                };
                let (cache, at) = (machine.cache, &machine.stubs);
                let unit = Image::new(&unit, &[0]).unwrap();
                let placed = cache.place(key, cache.now(), None, &unit, at);
                placed.unwrap();
                *vcpu = Vcpu::RESET;
                vcpu.cpu.pc = from.0;
                vcpu.cpu.x[..20].copy_from_slice(&from.1);
                machine.recalls = Some(frame);
                machine.interrupt_at = machine.steps + n - 1;
                (machine.interrupts, machine.written) = (0, None);
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                if machine.interrupts == 0 {
                    break;
                }
            }
        });
    }
}

/// With loads that only the host can do.
const DEVICE: Setup = Setup {
    program: &PROGRAM,
    limit: PROGRAM.len(),
    code: 1 << 16,
    interrupt_at: u64::MAX,
    device: true,
    hands: true,
    crowded: false,
    large: false,
    marking: false,
};

#[test]
fn a_load_done_by_hand_is_like_any_other_wherever_its_unit_ends() {
    for limit in 1..=PROGRAM.len() {
        let (_, by_hand) = run_all(Setup { limit, ..DEVICE });
        let device = false;
        let (_, by_cpu) = run_all(Setup {
            limit,
            device,
            ..DEVICE
        });
        // Alone in its unit it has no row behind it, so the way on is looked up in each of the two rounds,
        // where the CPU's own goes by a link.
        let more = if limit == 1 { 2 } else { 0 };
        assert_eq!(by_hand, by_cpu + more, "the vCPU stays in its unit");
    }
}

const LOADS: [u32; 4] = [
    word(LOAD, 0, 2),
    word(LOAD, 0, 1),
    word(ADD, 1, 1),
    word(SVC, 2, 0),
];

/// The unit's next row is not always the next instruction's.
#[test]
fn what_follows_a_load_done_by_hand_is_done_whatever_its_unit_has_there() {
    let program = &LOADS;
    for behind in [Follows::Next, Follows::Second, Follows::Other] {
        for device in [true, false] {
            let setup = Setup {
                program,
                device,
                ..DEVICE
            };
            ready(setup, None, |machine, vcpu, runtime, translator| {
                translator.behind = behind;
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                assert_eq!(machine.by_hand, if device { 2 } else { 0 });
            });
        }
    }
}

#[test]
fn an_interrupt_beside_a_load_by_hand_finds_an_exact_state() {
    for limit in [1, 3, 15] {
        let setup = Setup { limit, ..DEVICE };
        for interrupt_at in 0..run_all(setup).0 {
            run_all(Setup {
                interrupt_at,
                ..setup
            });
        }
    }
}

#[test]
fn a_load_that_nobody_can_do_by_hand_is_undefined() {
    let hands = false;
    start(Setup { hands, ..DEVICE }, None, |machine, vcpu, _, _| {
        assert_eq!((vcpu.cpu.pc, machine.by_hand), (PAGE + 8, 1));
        assert!(machine.mapped.is_empty(), "nothing was read");
    });
}

/// A translation file in memory.
struct Disk {
    file: InMemory,
    /// Bytes in batches.
    added: AtomicU32,
    reads: AtomicU32,
    /// It says that there is no memory.
    short: bool,
}

impl Default for Disk {
    fn default() -> Disk {
        Disk {
            file: InMemory::new(8 << 20),
            added: AtomicU32::new(0),
            reads: AtomicU32::new(0),
            short: false,
        }
    }
}

impl File for Disk {
    fn size(&self) -> usize {
        self.file.size()
    }
    fn read(&self, at: usize, to: &mut [u8]) -> bool {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.file.read(at, to)
    }
}

impl Sink for Disk {
    fn ready(&self) -> bool {
        true
    }
    fn hand(&self, acts: Vec<Act>) {
        for act in &acts {
            if let Act::Write { to, bytes } = act
                && *to >= 2 * cache::store::ALIGN
            {
                self.added.fetch_add(bytes.len() as u32, Ordering::Relaxed);
            }
        }
        self.file.hand(acts);
    }
    fn room(&self) -> bool {
        !self.short
    }
}

/// What one of several runs with one translation file did.
struct Did {
    /// Units translated.
    made: u32,
    /// Bytes the file grew by.
    added: usize,
    /// Reads of the file after its indexes.
    reads: u32,
    /// How often the page was copied to find or make a unit.
    copies: u32,
}

const IDENTITY: Identity = Identity {
    units: 0,
    settings: 0,
    cpu: 0,
    guest: 0,
};

fn runs_in_a_row(limit: usize, code: usize, short: bool) -> [Did; 3] {
    let disk = Disk {
        short,
        ..Disk::default()
    };
    [(); 3].map(|()| {
        let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
        disk.reads.store(0, Ordering::Relaxed);
        let setup = Setup {
            limit,
            code,
            device: false,
            ..DEVICE
        };
        let (_, _, made, copies) = run_keeping(setup, Some(&kept));
        assert!(kept.save());
        let reads = disk.reads.load(Ordering::Relaxed);
        let added = disk.added.swap(0, Ordering::Relaxed) as usize;
        Did {
            made,
            added,
            reads,
            copies,
        }
    })
}

#[test]
fn units_of_another_translator_are_made_with_what_is_known_of_the_page_at_once() {
    // A conditional branch, which nobody comes to.
    static WITH_BRANCH: [u32; PROGRAM.len() + 1] = {
        let mut words = [0x5400_0040; PROGRAM.len() + 1];
        words
            .split_at_mut(PROGRAM.len())
            .0
            .copy_from_slice(&PROGRAM);
        words
    };
    let mut page = vec![0; PAGE_WORDS];
    page[..WITH_BRANCH.len()].copy_from_slice(&WITH_BRANCH);
    let disk = Disk::default();
    let run = |settings| {
        let identity = Identity {
            settings,
            ..IDENTITY
        };
        let kept = Kept::open(&disk, identity, Room::of(8 << 20));
        let setup = Setup {
            program: &WITH_BRANCH,
            device: false,
            ..DEVICE
        };
        let ways = ready(setup, Some(&kept), |machine, vcpu, runtime, translator| {
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            core::mem::take(&mut translator.ways)
        });
        (kept, ways)
    };
    let (kept, ways) = run(0);
    assert!(ways.iter().all(|(_, ways)| ways.is_none()));
    let ctx = ways[0].0;
    let mut notes = Notes::new(&page);
    let on = Ways {
        on: true,
        jumped: false,
    };
    assert!(notes.went(0, on));
    let profile = Profile::new(&notes.encode()).unwrap();
    kept.profiled(PageDigest::of(&page), ctx, &profile);
    assert!(kept.save() && kept.save());
    assert!(run(0).1.is_empty(), "all is in the file");
    let known = notes.all_ways(&page);
    assert!(known[0].has(PROGRAM.len() as u32));
    let (_, ways) = run(1);
    assert_eq!(ways[0].0, ctx);
    for (its, ways) in ways {
        assert_eq!(ways, (its == ctx).then(|| known.clone()));
    }
}

/// What a program writes has other addresses and constants in each start.
#[test]
fn code_that_a_program_has_written_is_neither_kept_nor_looked_for() {
    const PROGRAM: [u32; 4] = [
        word(ADD, 8, 0),
        word(SVC, 1, 0),
        word(ADD, 3, 1),
        word(SVC, 2, 0),
    ];
    let setup = Setup {
        program: &PROGRAM,
        limit: 1,
        device: false,
        ..DEVICE
    };
    // Of two starts, the units that each made and that it kept.
    let starts = |is_written: bool| {
        let disk = Disk::default();
        [(); 2].map(|()| {
            let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
            disk.reads.store(0, Ordering::Relaxed);
            let made = ready(setup, Some(&kept), |machine, vcpu, runtime, translator| {
                if is_written {
                    let _: Moment = (machine.cache).drop_lines(&Lines::of(FRAME), |_, _| false);
                }
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                translator.made
            });
            assert!(kept.save());
            (made, kept.tally().made)
        })
    };
    assert_eq!(starts(false), [(4, 4), (0, 0)]);
    assert_eq!(starts(true), [(4, 0); 2]);
}

#[test]
fn the_way_back_from_an_interrupt_goes_to_the_next_unit_and_is_not_kept() {
    // Units that are kept, and host instructions.
    let run = |interrupt_at, middles| {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
        let setup = Setup {
            limit: PROGRAM.len(),
            interrupt_at,
            device: false,
            ..DEVICE
        };
        let steps = ready(setup, Some(&kept), |machine, vcpu, runtime, translator| {
            translator.middles = middles;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            machine.steps
        });
        (kept.tally().made, steps)
    };
    let (none, steps) = run(u64::MAX, true);
    let mut more = 0;
    for at in 1..steps {
        let [with, without] = [true, false].map(|middles| run(at, middles));
        assert!(with.0 <= none, "interrupted at {at}");
        more += usize::from(without.0 > none);
    }
    assert!(more > 5, "{more}");
}

#[test]
fn a_vcpu_goes_on_in_the_middle_of_the_unit_that_it_was_interrupted_in() {
    let run = |limit, interrupt_at| {
        let setup = Setup {
            limit,
            interrupt_at,
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            translator.enters = true;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            let [searched, known, ..] = machine.cache.tally().returns;
            (machine.steps, translator.made, [searched, known])
        })
    };
    for limit in [3, PROGRAM.len()] {
        let (steps, made, before) = run(limit, u64::MAX);
        let mut more = [0; 2];
        for at in 1..steps {
            let (_, its, returns) = run(limit, at);
            assert_eq!(its, made, "{limit} in a unit, at {at}");
            for (more, (now, before)) in more.iter_mut().zip(returns.into_iter().zip(before)) {
                *more += now - before;
            }
        }
        // It knows where it was, and looks for that only behind the TLBI, which takes the page from it.
        let [searched, known] = more;
        assert!(known > 5 && searched * 2 < known, "{more:?}");
    }
}

/// Another one may have come to the same place with flags that no instruction in front of it makes.
#[test]
fn a_vcpu_that_goes_on_in_the_middle_of_a_unit_has_the_flags_it_came_with() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    let steps = start(setup, None, |machine, _, _, _| machine.steps);
    let mut returns = 0;
    for interrupt_at in 1..steps {
        let setup = Setup {
            interrupt_at,
            ..setup
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            (translator.enters, translator.logic) = (true, true);
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            let mut states = machine.expected.iter().copied();
            let its = |(pc, _): &Seen| Some(*pc) == machine.interrupted;
            // Behind that FPCR is another one.
            let Some((pc, x)) = states
                .find(its)
                .filter(|(pc, _)| *pc <= PAGE + 4 * u64::from(FPCR_AT))
            else {
                return;
            };
            let before = machine.cache.tally().returns;
            for nzcv in (0..16).map(|flags| flags << 28) {
                *vcpu = Vcpu::RESET;
                (vcpu.cpu.pc, vcpu.cpu.flags) = (pc, Flags::from_arm(nzcv));
                vcpu.cpu.x[..20].copy_from_slice(&x);
                // As soon as it is there.
                (machine.written, machine.interrupt_at) = (None, machine.steps);
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                let now = (machine.interrupted, machine.flags);
                assert_eq!(now, (Some(pc), nzcv), "interrupted at {interrupt_at}");
            }
            returns += u32::from(machine.cache.tally().returns != before);
        });
    }
    assert!(returns > 5, "{returns}");
}

/// A state of [`PROGRAM`] at a word that no unit begins at.
const IN_THE_MIDDLE: usize = 3;

/// A unit may count on zeros in a vector register that a vCPU has only if it came by the unit's own ways.
#[test]
fn a_vcpu_goes_on_in_the_middle_of_a_unit_only_with_the_zeros_that_the_unit_counts_on() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    // Which words count on them, by the one that it comes back to, and whether that is one.
    let words = [
        ([0, 0], true),
        ([-1, 1], true),
        ([-1, -1], false),
        ([1, 1], false),
    ];
    let steps = start(setup, None, |machine, _, _, _| machine.steps);
    for (from_64, full, zeros) in [
        (true, [0, 1], [u64::MAX, 0]),
        (false, [1 << 32, 0], [u32::MAX.into(), 0]),
    ] {
        for (words, asks) in words {
            let low = |pc| {
                let word = (pc - PAGE) as i32 / 4;
                Some((words.map(|at| (word + at) as u32), 3, from_64))
            };
            // It comes there with one value, and is interrupted at once and goes on with another. How many units that takes, and how often
            // it went on at a place that it knew.
            let comes = |value, later| {
                ready(setup, None, |machine, vcpu, runtime, translator| {
                    let (pc, x) = machine.expected[IN_THE_MIDDLE];
                    (translator.enters, translator.low) = (true, low(pc));
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    *vcpu = Vcpu::RESET;
                    (vcpu.cpu.pc, machine.written) = (pc, None);
                    vcpu.cpu.x[..20].copy_from_slice(&x);
                    vcpu.cpu.v = [[u64::MAX; 2]; 32];
                    vcpu.cpu.v[3] = value;
                    (machine.interrupt_at, machine.vector) = (machine.steps, Some(later));
                    let before = (translator.made, machine.cache.tally().returns[1]);
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                    let known = machine.cache.tally().returns[1];
                    (translator.made - before.0, known - before.1)
                })
            };
            let (made, known) = comes(zeros, zeros);
            assert!(made == 0 && known > 0, "nothing is in the way");
            // Where it looks for the place, and where it knows it by that.
            assert_eq!(
                comes(full, zeros).0 > 0,
                asks,
                "words {words:?} count on it"
            );
            assert_eq!(
                comes(zeros, full).0 > 0,
                asks,
                "words {words:?} count on it"
            );
            // Where it knows it by the interrupt alone.
            let first = |interrupt_at, value| {
                let setup = Setup {
                    interrupt_at,
                    ..setup
                };
                ready(setup, None, |machine, vcpu, runtime, translator| {
                    let (pc, _) = machine.expected[IN_THE_MIDDLE];
                    (translator.enters, translator.low) = (true, low(pc));
                    machine.vector = Some(value);
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    (machine.interrupted == Some(pc)).then_some(translator.made)
                })
            };
            let at = (1..steps).find(|&at| first(at, zeros).is_some()).unwrap();
            assert_eq!(
                first(at, full) > first(at, zeros),
                asks,
                "words {words:?} count on it"
            );
        }
    }
}

/// A loop is interrupted at the same few places again and again.
#[test]
fn a_place_that_a_vcpu_is_interrupted_at_gets_no_unit_however_often() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        translator.enters = true;
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        let (pc, x) = machine.expected[IN_THE_MIDDLE];
        *vcpu = Vcpu::RESET;
        (vcpu.cpu.pc, machine.written) = (pc, None);
        vcpu.cpu.x[..20].copy_from_slice(&x);
        vcpu.private.ctx = Ctx(0);
        let made = translator.made;
        (machine.interrupt_at, machine.more_interrupts) = (machine.steps, 299);
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
        assert_eq!((machine.interrupts, machine.interrupted), (300, Some(pc)));
        assert_eq!(translator.made, made);
        let mut places = runtime.places.iter().flatten();
        assert!(places.any(|came| came.pc == pc), "it is in the middle");
    });
}

/// However often it is interrupted, and wherever: a page has one such unit for a word at most.
#[test]
fn a_vcpu_that_comes_back_to_a_word_again_finds_the_unit_it_had_there() {
    let disk = Disk::default();
    let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
    for kept in [None, Some(&kept)] {
        ready(DEVICE, kept, |machine, vcpu, runtime, translator| {
            translator.middles = true;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            // There nothing is dropped, and what FPCR says is still the same.
            let part = PAGE + 9 * 4..=PAGE + u64::from(FPCR_AT) * 4;
            let states = machine.expected.iter().filter(|(pc, _)| part.contains(pc));
            let states: Vec<Seen> = states.copied().collect();
            let mut made = [0; 3];
            for made in &mut made {
                let before = translator.made;
                for (pc, x) in &states {
                    *vcpu = Vcpu::RESET;
                    (vcpu.cpu.pc, machine.written) = (*pc, None);
                    vcpu.cpu.x[..20].copy_from_slice(x);
                    vcpu.private.ctx = Ctx(0);
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                }
                *made = translator.made - before;
            }
            assert!(made[0] > 2 && made[0] <= states.len() as u32, "{made:?}");
            assert_eq!(made[1..], [0, 0]);
        });
    }
}

#[test]
fn a_unit_ends_where_another_begins() {
    for is_kept in [false, true] {
        let words = |middles| {
            let disk = Disk::default();
            let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
            let kept = is_kept.then_some(&kept);
            ready(DEVICE, kept, |machine, vcpu, runtime, translator| {
                translator.middles = middles;
                let mut states = machine.expected.iter().copied();
                let later = states.find(|(pc, _)| *pc == PAGE + 4 * 4).unwrap();
                for (pc, x) in [later, machine.expected[0]] {
                    *vcpu = Vcpu::RESET;
                    (vcpu.cpu.pc, machine.written) = (pc, None);
                    vcpu.cpu.x[..20].copy_from_slice(&x);
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                }
                translator.words
            })
        };
        assert!(words(true) < words(false));
    }
}

/// The host may do the `ERET` by itself, and finds no unit there. A kernel goes back into itself as well.
#[test]
fn what_an_eret_of_the_host_goes_on_in_the_middle_of_is_not_kept() {
    for level in [Ctx(0), Ctx::EL1] {
        let disk = Disk::default();
        let kept = Kept::open(&disk, IDENTITY, Room::of(8 << 20));
        ready(DEVICE, Some(&kept), |machine, vcpu, runtime, translator| {
            translator.middles = true;
            vcpu.private.ctx = level;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            let mut states = machine.expected.iter().copied();
            let (pc, x) = states.find(|(pc, _)| *pc == PAGE + 4 * 4).unwrap();
            let before = (translator.made, kept.tally().made);
            *vcpu = Vcpu::RESET;
            (vcpu.cpu.pc, vcpu.private.ctx) = (PAGE, Ctx::EL1);
            vcpu.cpu.x[..20].copy_from_slice(&x);
            (machine.eret, machine.written) = (Some((pc, level)), None);
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            // What the TLBI drops is in the file, and so is EL1's first one, if all ran there before.
            let first = u32::from(level != Ctx::EL1);
            assert!(translator.made > before.0 + first);
            assert_eq!(kept.tally().made, before.1 + u64::from(first));
        });
    }
}

/// A kernel is interrupted as well, and goes back into itself.
#[test]
fn what_an_eret_within_el1_goes_on_in_the_middle_of_gets_no_unit() {
    ready(DEVICE, None, |machine, vcpu, runtime, translator| {
        translator.enters = true;
        let mut made = 0;
        for eret in [false, true] {
            *vcpu = Vcpu::RESET;
            (vcpu.cpu.pc, vcpu.private.ctx) = (PAGE, Ctx::EL1);
            vcpu.cpu.x[19] = X19;
            if eret {
                // Behind a FLOAT, which the runtime does, so a unit begins at the word before.
                let mut states = machine.expected.iter().copied();
                let (pc, x) = states.find(|(pc, _)| *pc == PAGE + 14 * 4).unwrap();
                vcpu.cpu.x[..20].copy_from_slice(&x);
                machine.eret = Some((pc, Ctx::EL1));
            }
            machine.written = None;
            let before = machine.cache.tally().returns;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            if eret {
                assert!(machine.cache.tally().returns != before);
                assert_eq!(translator.made, made);
            }
            made = translator.made;
        }
    });
}

#[test]
fn a_change_of_program_costs_no_walk_and_leaves_the_kernels_return_stack() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    for table_is_there in [true, false] {
        ready(setup, None, |machine, vcpu, runtime, translator| {
            let mut states = machine.expected.iter().copied();
            let (pc, x) = states.find(|(pc, _)| *pc == PAGE + 9 * 4).unwrap();
            let programs = [1, 2, 1, 2, 1, 2].map(SpaceId);
            for (turn, space) in programs.into_iter().enumerate() {
                *vcpu = Vcpu::RESET;
                (vcpu.cpu.pc, vcpu.private.ctx) = (pc, Ctx::EL1);
                vcpu.cpu.x[..20].copy_from_slice(&x);
                (machine.eret, machine.other) = (Some((pc, Ctx(0))), Some(space));
                (machine.written, machine.walks) = (None, 0);
                if !table_is_there {
                    machine.cache.drop_table(Ctx(0));
                }
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                // Each has found all by then.
                assert!(turn < 4 || machine.walks == 0, "{} walks", machine.walks);
            }
        });
    }
}

#[test]
fn an_instruction_that_faults_again_and_again_is_translated_once() {
    let made = |tries| {
        let setup = Setup {
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            (machine.tries, translator.middles) = (tries, true);
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(machine.faults, 5 * tries);
            translator.made
        })
    };
    assert_eq!(made(1), made(100));
}

/// A load in a copy that the kernel does for programs is one, and what is behind a call of the firmware. By then the runtime need not be asked for the way back.
#[test]
fn a_place_that_a_vcpu_often_comes_back_to_from_no_interrupt_gets_a_unit_of_its_own() {
    const PROGRAM: [u32; 5] = [
        word(ADD, 8, 0),
        word(ADD, 3, 1),
        word(LOAD, 0, 2),
        word(ADD, 8, 0),
        word(SVC, 2, 0),
    ];
    let went = |tries| {
        let setup = Setup {
            program: &PROGRAM,
            device: false,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            translator.enters = true;
            (machine.tries, machine.has_handler) = (tries, true);
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            assert_eq!(machine.faults, tries);
            let [first, again, none, _] = machine.cache.tally().returns;
            assert_eq!((first, none), (0, 0));
            (translator.made, again)
        })
    };
    let often = u32::from(Came::OFTEN);
    let known = u64::from(often);
    assert_eq!(went(often), (1, known));
    assert_eq!([often + 1, 300].map(went), [(2, known); 2]);
}

#[test]
fn a_second_run_translates_nothing_again() {
    for limit in [1, 3, 15] {
        let [first, rest @ ..] = runs_in_a_row(limit, 1 << 16, false);
        assert!(first.made > 0 && first.added > 0);
        for run in rest {
            assert_eq!((run.made, run.added), (0, 0), "{limit} in a unit");
            // For the first unit, and then for each time that the page has changed or got another address.
            assert!(run.copies < first.copies, "{limit} in a unit");
        }
    }
}

/// Where memory is short all the time, each unit is made in what the ones before it leave.
#[test]
fn a_program_ends_though_there_is_never_memory_to_keep_anything() {
    let [once, ..] = runs_in_a_row(1, 1 << 16, false);
    for run in runs_in_a_row(1, 1 << 16, true) {
        assert!(run.made > once.made, "nothing was given back");
        assert_eq!(run.added, 0);
    }
}

#[test]
fn a_page_that_made_room_is_neither_translated_nor_read_again() {
    let [once, with_room, _] = runs_in_a_row(1, 1 << 16, false);
    let [first, rest @ ..] = runs_in_a_row(1, 64 * 4, false);
    assert!(first.copies > once.copies, "there was room for all");
    assert_eq!((first.made, first.added), (once.made, once.added));
    for run in rest {
        // There is no room for its units as one, which the file has, so they are made again.
        assert!(run.made > 0 && run.added == 0);
        assert_eq!(run.reads, with_room.reads);
    }
}

#[test]
fn a_fault_is_told_as_the_arm_instruction_has_it() {
    let fault = |va, write| Access { va, write };
    let reach = |va, bytes, read, write| {
        Some(Reach {
            va,
            bytes,
            read,
            write,
            user: false,
        })
    };
    // A load across a page's end, an atomic that reads first, and a block that is cleared.
    let load = as_arm_has_it(fault(0x1000, false), reach(0xffc, 8, true, false));
    assert_eq!(load, fault(0x1000, false));
    let atomic = as_arm_has_it(fault(0x1000, false), reach(0x1000, 8, true, true));
    assert_eq!(atomic, fault(0x1000, true));
    let block = as_arm_has_it(fault(0x1000, true), reach(0x100d, 64, false, true));
    assert_eq!(block, fault(0x100d, true));
    assert_eq!(
        as_arm_has_it(fault(0x1000, false), None),
        fault(0x1000, false)
    );
    // Without the tag, which the unit has taken out. One of the high half has none that a unit would take.
    let tag = 0xa5 << 56;
    let tagged = as_arm_has_it(fault(0x1000, false), reach(tag | 0xffc, 8, true, false));
    assert_eq!(tagged, fault(tag | 0x1000, false));
    let high = as_arm_has_it(fault(!0xfff, false), reach(!0xfff, 8, true, false));
    assert_eq!(high, fault(!0xfff, false));
}

/// An atomic reads first, and that is what fails.
#[test]
fn a_misaligned_access_is_told_as_a_write_if_it_reads_nothing() {
    ready(DEVICE, None, |machine, vcpu, _, _| {
        for (read, write) in [(true, false), (true, true), (false, true)] {
            let va = 0x1001;
            let reach = Reach {
                va,
                bytes: 8,
                read,
                write,
                user: false,
            };
            machine.unaligned = Some(Access { va: 0, write: read });
            let answer = without_address(vcpu, machine, (0, reach), None);
            assert!(answer == AfterFault::Next(Next::Leave));
            assert_eq!(machine.unaligned, Some(Access { va, write: !read }));
        }
    });
}

#[test]
fn an_access_that_is_not_canonical_faults_at_the_first_such_address() {
    let first = |va, bytes| {
        not_canonical(Reach {
            va,
            bytes,
            read: true,
            write: false,
            user: false,
        })
    };
    let (end, start) = (1 << 47, !0 << 47);
    assert_eq!(first(end - 8, 8), None);
    assert_eq!(first(end - 8, 16), Some(end));
    assert_eq!(first(end - 1, 2), Some(end));
    assert_eq!(first(end, 1), Some(end));
    assert_eq!(first(start - 1, 8), Some(start - 1));
    assert_eq!((first(start, 16), first(u64::MAX, 16)), (None, None));
}

#[test]
fn an_access_that_has_no_place_in_a_wide_machine_faults_at_the_first_such_address() {
    let first = |va, bytes, added| {
        let reach = Reach {
            va,
            bytes,
            read: true,
            write: false,
            user: false,
        };
        without_place(reach, added)
    };
    let (end, start) = (1 << 48, !0 << 48);
    let users = wide::EL0;
    // All of the low half has one, where x86's addresses go round to 0 too.
    assert_eq!(first((1 << 47) - 8, 16, users), None);
    assert_eq!(first(end - 8, 8, users), None);
    assert_eq!(first(end - 8, 16, users), Some(end));
    assert_eq!(first(start, 8, users), Some(start));
    // The kernel's have none in the low half, and none at the end of their own.
    for (layout, last) in [(Layout::FIRST, !0 << 40), (Layout::SECOND, !0 << 39)] {
        let kernels = layout.added(false);
        assert_eq!(first(0x1000, 8, kernels), Some(0x1000));
        assert_eq!(first(start, 8, kernels), None);
        assert_eq!(first(last - 8, 8, kernels), None);
        assert_eq!(first(last - 8, 16, kernels), Some(last));
    }
}

#[test]
fn a_program_larger_than_its_room_still_runs() {
    // Each unit takes 64 bytes at least, and there are up to 26 of them.
    for lines in 2..26 {
        run(1, 64 * lines, u64::MAX);
    }
}

/// Pages that sleep have all the room, and there is much to go through before anybody knows that none of it is free.
#[test]
fn a_vcpu_that_finds_much_to_free_takes_its_interrupts_in_between() {
    const PAGES: u64 = 200;
    let setup = Setup {
        code: 64 * 2 * PAGES as usize,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, runtime, translator| {
        let place = |n: u64, word: u32| {
            let unit = Unit {
                code: vec![NOP; 8],
                used: core::iter::once(word..word + 1).collect(),
                entries: vec![EntryPoint { word, host: 0 }],
                side: vec![Row {
                    host: 0,
                    word,
                    len: 1,
                    flags: FlagsAt::Saved,
                    map: MapId::PLAN,
                    commit: 0,
                    enter: false,
                }],
                ..Unit::default()
            };
            let image = Image::new(&unit, &[0; PAGE_WORDS]).unwrap();
            let key = Key {
                frame: n << 14,
                va_page: n << 14,
                ctx: Ctx(0),
            };
            let cache = machine.cache;
            cache.place(key, cache.now(), None, &image, &machine.stubs)
        };
        for page in 100..100 + PAGES {
            assert!(place(page, 0).is_ok());
        }
        let last = (1..).find_map(|word| place(100, word).err());
        assert!(matches!(last, Some(PlaceError::Full(_))));
        // The other vCPU keeps them from being freed one by one.
        machine.cache.quiet(1);
        let frames = 100 << 14..=(100 + PAGES) << 14;
        machine.cache.drop_frames(frames);
        machine.cache.away(1);
        // Nor is it asked in between as it makes this.
        while machine.cache.begin_table(ctx(vcpu)) == Lookups::Unfinished {}
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert!(machine.breaths > 0);
        assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
    });
}

#[test]
fn a_context_that_finds_no_room_for_its_table_makes_some() {
    let crowded = true;
    run_all(Setup { crowded, ..DEVICE });
}

#[test]
fn a_program_runs_as_its_instructions_say_where_each_page_has_to_be_found() {
    let marking = true;
    run_all(Setup { marking, ..DEVICE });
    // Each drop has them found again, and there is hardly any room.
    for lines in 3..26 {
        run_all(Setup {
            code: 64 * lines,
            limit: 1,
            marking,
            ..DEVICE
        });
    }
}

/// What the runtime does for the translation file's sake is no fetch of the vCPU's: where the page is gone by then, that raises nothing
/// ([`Machine`] knows no abort), and the unit is made when somebody comes there next.
#[test]
fn a_stub_that_can_not_be_made_again_at_once_costs_the_program_nothing() {
    const PROGRAM: [u32; 7] = [
        word(ADD, 3, 1),
        word(B, 2, 0),
        word(ADD, 5, 2),
        word(STUB, 5, 0),
        word(0, 0, 0),
        word(LOOP, 2, 1),
        word(SVC, 2, 0),
    ];
    let went = |loses, interrupt_at| {
        let setup = Setup {
            program: &PROGRAM,
            limit: 8,
            device: false,
            interrupt_at,
            ..DEVICE
        };
        ready(setup, None, |machine, vcpu, runtime, translator| {
            machine.loses = loses;
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
            assert!(!machine.lost, "the runtime has walked, and none but it");
            (translator.made, machine.steps)
        })
    };
    let (made, steps) = went(false, u64::MAX);
    // The stub's unit twice, and the one before, that behind it and that behind the loop.
    assert_eq!((made, went(true, u64::MAX).0), (5, 5));
    for interrupt_at in 0..steps {
        went(false, interrupt_at);
        went(true, interrupt_at);
    }
}

/// The next start has the program and its libraries further apart or nearer, and the file's unit would be wrong there.
#[test]
fn how_far_a_pointer_leads_over_2_gib_is_known_only_for_code_that_all_programs_have() {
    let setup = Setup {
        device: false,
        ..DEVICE
    };
    ready(setup, None, |machine, vcpu, _, _| {
        // Each pointer is three times its address.
        for (va_page, shared, known) in [
            (1 << 29, false, true),
            (1 << 29, true, true),
            (1 << 31, false, false),
            (1 << 31, true, true),
        ] {
            machine.shared = shared;
            let mut peeks = Peeks {
                host: machine,
                vcpu,
                va_page,
            };
            let by = if known { 2 * va_page as i64 } else { AWAY };
            assert_eq!(peeks.pointer(0), Some(by), "{va_page:#x}, {shared}");
        }
    });
}

/// Or it would be made again each time, and never do it.
#[test]
fn no_unit_is_made_again_for_a_tag_that_it_does_not_leave_for() {
    let mut vcpu = Vcpu::RESET;
    vcpu.private.ctx = Ctx(Ctx::EL1.0 | Ctx::TBI.0);
    vcpu.private.low_end = 1 << 47;
    let reach = |va, user| Reach {
        va,
        bytes: 8,
        read: true,
        write: false,
        user,
    };
    let here = |vcpu: &Vcpu, va, user| is_here_for_tag(vcpu, reach(va, user));
    let (tagged, plain) = (0x25 << 56 | 0x1000, 0x1000);
    assert!(here(&vcpu, tagged, true));
    // Between two of those it may be another access that PAN is asked about.
    assert!(!here(&vcpu, tagged, false));
    assert!(!here(&vcpu, plain, true));
    // Beyond the end it is done by hand without a tag as well.
    assert!(!here(&vcpu, tagged | 1 << 47, true));
    vcpu.private.low_end = 0;
    assert!(!here(&vcpu, tagged, true));
}
