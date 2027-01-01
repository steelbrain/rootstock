//! A small x86-64 assembler: the instructions the translator emits, and no others.
//!
//! Beside the bytes it keeps two facts about the ARM instruction being translated, so that no emitter
//! has to: whether EFLAGS was overwritten, and where the ARM state first changed, which is the row's
//! `commit`. Every method that writes a register or memory reports it, so an emitter that goes
//! through the methods can't forget.
//!
//! Hot path: a byte vector and arithmetic, nothing else.

use alloc::vec::Vec;
use core::mem::{offset_of, take};

use state::{BIAS, Cpu, host};

use crate::emptied;

mod shorten;

pub(crate) use shorten::Moves;
use shorten::{
    Kind, Loose, MOST, MOST_BEFORE_A_LOOP, MOST_BEFORE_A_QUARTER, before_loop, before_quarter,
    nops, prefixes,
};

/// A general register, by its number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gpr(pub(crate) u8);

pub(crate) const RAX: Gpr = Gpr(0);
pub(crate) const RCX: Gpr = Gpr(1);
pub(crate) const RDX: Gpr = Gpr(2);
pub(crate) const RSP: Gpr = Gpr(host::RETURNS);
pub(crate) const RBP: Gpr = Gpr(host::STATE);

/// A vector register, by its number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Xmm(pub(crate) u8);

/// How much of a register or of memory an instruction works on. Writing 32 bits of a register clears
/// its upper half; writing 8 or 16 leaves the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Width {
    B8,
    B16,
    B32,
    B64,
}

/// `base + index * 2^scale + disp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mem {
    pub(crate) base: Gpr,
    pub(crate) index: Option<(Gpr, u8)>,
    pub(crate) disp: i32,
}

impl Mem {
    pub(crate) const fn at(base: Gpr, disp: i32) -> Mem {
        Mem {
            base,
            index: None,
            disp,
        }
    }

    pub(crate) const fn indexed(base: Gpr, index: Gpr, scale: u8, disp: i32) -> Mem {
        Mem {
            base,
            index: Some((index, scale)),
            disp,
        }
    }

    /// `offset` bytes into the vCPU.
    pub(crate) const fn state(offset: usize) -> Mem {
        Mem::at(RBP, offset as i32 - BIAS as i32)
    }

    /// Which word of [`Cpu::scratch`] is there, if one is.
    fn scratch_word(self) -> Option<u32> {
        let first = Mem::state(offset_of!(Cpu, scratch)).disp;
        let word = u32::try_from(self.disp.checked_sub(first)?).ok()? / 8;
        let is_one = self.base == RBP && self.index.is_none();
        (is_one && (word as usize) < Cpu::RESET.scratch.len()).then_some(word)
    }

    /// Whether a store there changes nothing the ARM side can see: the return stack, whose pairs only
    /// say what a register says too, and the scratch words.
    fn is_private(self) -> bool {
        let is_in = |at: usize, words: usize| {
            let start = Mem::state(at).disp;
            (start..start + 8 * words as i32).contains(&self.disp)
        };
        self.base == RSP
            || self.base == RBP
                && self.index.is_none()
                && (is_in(offset_of!(Cpu, scratch), Cpu::RESET.scratch.len())
                    || is_in(offset_of!(Cpu, rounds), Cpu::RESET.rounds.len()))
    }
}

/// The operand of an instruction that takes a register or memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rm {
    Reg(Gpr),
    Mem(Mem),
}

impl From<Gpr> for Rm {
    fn from(register: Gpr) -> Rm {
        Rm::Reg(register)
    }
}

impl From<Mem> for Rm {
    fn from(memory: Mem) -> Rm {
        Rm::Mem(memory)
    }
}

/// The same for vector instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vm {
    Reg(Xmm),
    Mem(Mem),
    /// A constant of 16 bytes, from [`Asm::constant`], behind the unit's code.
    Constant(u16),
}

impl Vm {
    fn register(self) -> Option<Xmm> {
        match self {
            Vm::Reg(register) => Some(register),
            Vm::Mem(_) | Vm::Constant(_) => None,
        }
    }
}

impl From<Xmm> for Vm {
    fn from(register: Xmm) -> Vm {
        Vm::Reg(register)
    }
}

impl From<Mem> for Vm {
    fn from(memory: Mem) -> Vm {
        Vm::Mem(memory)
    }
}

/// A condition on EFLAGS, by its number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Cc {
    O,
    No,
    B,
    Ae,
    E,
    Ne,
    Be,
    A,
    S,
    Ns,
    P,
    Np,
    L,
    Ge,
    Le,
    G,
}

impl Cc {
    pub(crate) fn not(self) -> Cc {
        use Cc::{A, Ae, B, Be, E, G, Ge, L, Le, Ne, No, Np, Ns, O, P, S};
        match self {
            O => No,
            No => O,
            B => Ae,
            Ae => B,
            E => Ne,
            Ne => E,
            Be => A,
            A => Be,
            S => Ns,
            Ns => S,
            P => Np,
            Np => P,
            L => Ge,
            Ge => L,
            Le => G,
            G => Le,
        }
    }
}

/// The arithmetic with two operands, by its number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Alu {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
}

/// Where a line is asked for that an access soon needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ahead {
    First,
    Second,
    Third,
    /// In the first cache, as this CPU's alone. A CPU without PREFETCHW, one from before Broadwell, does nothing by it.
    ToWrite,
}

impl Ahead {
    /// What PRFM asks for by this number. None: a hint for instructions, or of a kind that this CPU doesn't know.
    ///
    /// A line that is read only once is asked for as any other: PREFETCHNTA would keep it out of the second cache.
    pub(crate) fn of(op: u8) -> Option<Ahead> {
        match (op >> 3, op >> 1 & 3) {
            (0, 0) => Some(Ahead::First),
            (0, 1) => Some(Ahead::Second),
            (0, 2) => Some(Ahead::Third),
            (2, 0..=2) => Some(Ahead::ToWrite),
            _ => None,
        }
    }
}

/// The shifts, by their number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Shift {
    Rol = 0,
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

/// The arithmetic on `rdx:rax`, by its number in the encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Wide {
    Mul = 4,
    Imul = 5,
    Div = 6,
    Idiv = 7,
}

/// Counts of bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Count {
    Ones = 0xb8,
    TrailingZeros = 0xbc,
    LeadingZeros = 0xbd,
}

/// A vector instruction: its place in the VEX and EVEX opcode maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Vop {
    /// 0: none, 1: 66, 2: F3, 3: F2.
    pub(crate) prefix: u8,
    /// 1: 0F, 2: 0F 38, 3: 0F 3A.
    pub(crate) map: u8,
    pub(crate) opcode: u8,
    /// VEX.W.
    pub(crate) w: bool,
    /// EVEX.W, where there is an EVEX form for registers 16 to 31.
    pub(crate) evex: Option<bool>,
    /// There is a VEX form.
    vex: bool,
    /// 256 bits instead of 128.
    wide: bool,
    /// 512 bits, and `wide` too.
    widest: bool,
    /// Under the mask register `k1`: what its lanes do that are off.
    masked: Option<Off>,
}

/// What [`Asm::raises_too_late`] goes by, since [`Asm::begin`].
#[cfg(debug_assertions)]
#[derive(Debug, Default)]
struct Raises {
    /// Where the last instruction begins that may raise a floating-point exception.
    last: Option<u32>,
    /// None does now: [`Asm::raises_none`].
    none: bool,
    /// The end of the first instruction that changed the ARM state, but for FPSR: what an exception tells there is told once more.
    changed: Option<u32>,
}

#[cfg(debug_assertions)]
impl Vop {
    /// Whether it may raise a floating-point exception that is ever unmasked: any but that for an inexact result.
    fn may_raise(self) -> bool {
        match (self.map, self.opcode) {
            // Conversions to integers and comparisons, arithmetic, and conversions of numbers.
            (1, 0x2c..=0x2f | 0x51 | 0x58..=0x5a | 0x5c..=0x5f | 0xc2) => true,
            // With these other prefixes they are conversions of integers.
            (1, 0x5b) => self.prefix != 0,
            (1, 0x7a) => self.prefix == 1,
            (1, 0xe6) => self.prefix != 2,
            (2, 0x13 | 0x96..=0x9f | 0xa6..=0xaf | 0xb6..=0xbf) => true,
            (3, 0x08..=0x0b | 0x1d) => true,
            _ => false,
        }
    }
}

/// What happens to a lane whose bit in the mask is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Off {
    /// It stays; of a blend, it comes from the first source.
    Stays,
    Zero,
}

/// A jump whose target is not known yet: the end of its displacement.
#[derive(Debug)]
#[must_use]
pub(crate) struct Short(usize);

/// The same, with a displacement of 32 bits.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub(crate) struct Near(usize);

impl Near {
    /// The end of the jump.
    pub(crate) fn end(self) -> u32 {
        self.0 as u32
    }
}

#[derive(Debug)]
pub(crate) struct Asm {
    code: Vec<u8>,
    constants: Vec<u128>,
    /// Those that are the lower half of 256 bits.
    pairs: Vec<u16>,
    /// Tables of places in the code, with the displacement that leads to each: see [`Asm::table`].
    tables: Vec<(Near, Vec<u32>)>,
    /// Displacements to constants: where they are, which constant, and the bytes between the
    /// displacement and the instruction's end.
    to_constants: Vec<(u32, u16, u8)>,
    /// What [`Asm::finish`] looks at to make jumps short, in the order of the code. Empty if it isn't to.
    loose: Vec<Loose>,
    shortens: bool,
    /// The registers that hold no ARM register.
    scratch: u32,
    vector_scratch: u32,
    /// The vector registers that hold none for this instruction: [`Asm::free_vectors`].
    vector_free: u32,
    /// The second and the third of them, and how often they were written.
    kept: [Xmm; 2],
    scratch_writes: [u32; 2],
    /// The end of the first instruction that overwrote EFLAGS, and of the first that changed the ARM
    /// state.
    flags_lost: Option<u32>,
    changed: Option<u32>,
    #[cfg(debug_assertions)]
    raises: Raises,
    /// The vector registers whose upper half was written since [`Asm::begin`], and where the last
    /// instruction begins that reads one of those halves or the mask register.
    halves: u32,
    unkept: Option<u32>,
    /// How many instructions wrote one.
    halves_writes: u32,
    /// Where [`Asm::begin`] was last called.
    started: u32,
    /// The general registers that were written since.
    written: u32,
    /// [`Asm::scratch_words`].
    scratch_words: u8,
    /// What an address of the ARM system's has as its index: [`host::ADDED`], or in most machines nothing.
    pub(crate) added: Option<Gpr>,
    /// The general registers with an address that was asked about since [`Asm::begin`], and whether something was added to another
    /// since [`Asm::has_asked`].
    asked: u16,
    unasked: bool,
}

/// What an [`Asm`] works with, kept from one unit to the next.
#[derive(Clone, Debug, Default)]
pub(crate) struct Buffers {
    constants: Vec<u128>,
    to_constants: Vec<(u32, u16, u8)>,
    loose: Vec<Loose>,
    /// Where the last [`Asm::finish`] has moved the places in the code to.
    pub(crate) moves: Moves,
}

/// A place to go back to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mark {
    code: usize,
    to_constants: usize,
    loose: usize,
}

/// `vmovdqa`, `vmovdqu` and back, `vmovq` to a vector register and from one, `vpextrq` and `vpinsrq`.
const LOAD: Vop = Vop::new(1, 1, 0x6f, false, Some(true));
const LOAD_ANY: Vop = Vop::new(2, 1, 0x6f, false, Some(true));
const STORE: Vop = Vop::new(2, 1, 0x7f, false, Some(true));
const TO_VECTOR: Vop = Vop::new(1, 1, 0x6e, true, Some(true));
const MOVE_GENERAL: Vop = Vop::new(1, 1, 0x7e, true, Some(true));
const EXTRACT: Vop = Vop::new(1, 3, 0x16, true, Some(true));
const INSERT: Vop = Vop::new(1, 3, 0x22, true, Some(true));

impl Vop {
    pub(crate) const fn new(prefix: u8, map: u8, opcode: u8, w: bool, evex: Option<bool>) -> Vop {
        Vop {
            prefix,
            map,
            opcode,
            w,
            evex,
            vex: true,
            wide: false,
            widest: false,
            masked: None,
        }
    }

    /// An instruction that only AVX-512 has.
    pub(crate) const fn new_evex(prefix: u8, map: u8, opcode: u8, w: bool) -> Vop {
        Vop {
            vex: false,
            ..Vop::new(prefix, map, opcode, w, Some(w))
        }
    }

    /// The same on 256 bits. Constants for it come from [`Asm::constant_twice`].
    pub(crate) const fn wide(self) -> Vop {
        self.wide_if(true)
    }

    pub(crate) const fn wide_if(self, wide: bool) -> Vop {
        Vop { wide, ..self }
    }

    /// The same on 512 bits, which AVX-512 has. Constants for it come from [`Asm::constant_four`].
    pub(crate) const fn widest(self) -> Vop {
        Vop {
            wide: true,
            widest: true,
            ..self
        }
    }

    /// A comparison in the form that writes the mask register.
    pub(crate) const fn into_mask(self, w: bool) -> Vop {
        Vop {
            evex: Some(w),
            ..self
        }
    }

    /// The same under the mask register, in EVEX.
    pub(crate) const fn masked(self, off: Off) -> Vop {
        Vop {
            masked: Some(off),
            ..self
        }
    }
}

/// The mask register that is free inside one ARM instruction: `k1`.
const MASK: u8 = 1;

// Opcode bytes of the legacy instructions, in the form for 16 to 64 bits. The form for 8 is one less.
const ESCAPE: u8 = 0x0f;
const LOCK: u8 = 0xf0;
/// In front of an instruction that reads no memory it does nothing.
const CS: u8 = 0x2e;

/// The general registers that never hold an ARM one.
const SCRATCH: u32 = {
    let [a, b, c] = host::SCRATCH;
    1 << a | 1 << b | 1 << c | 1 << RSP.0
};

/// What an encoding needs beside its opcode and operands.
#[derive(Clone, Copy, Default)]
struct Form {
    prefix: Option<u8>,
    w: bool,
    /// The operand in the `reg` field, or the one in `rm`, is a byte register.
    byte_reg: bool,
    byte_rm: bool,
}

/// Up to eight bytes of code, the first one lowest.
#[derive(Clone, Copy, Debug, Default)]
struct Bytes {
    bits: u64,
    len: u32,
}

impl Bytes {
    fn add(&mut self, byte: u8) {
        self.append(Bytes {
            bits: byte.into(),
            len: 1,
        });
    }

    fn append(&mut self, more: Bytes) {
        debug_assert!(self.len + more.len <= 8, "{self:x?} and {more:x?}");
        self.bits |= more.bits << (8 * self.len);
        self.len += more.len;
    }
}

impl<const N: usize> From<&[u8; N]> for Bytes {
    fn from(bytes: &[u8; N]) -> Bytes {
        let bits = bytes
            .iter()
            .rev()
            .fold(0, |all, &byte| all << 8 | u64::from(byte));
        Bytes {
            bits,
            len: N as u32,
        }
    }
}

impl Asm {
    /// `code` is empty, and where the code goes.
    pub(crate) fn new(vector_scratch: [u8; 3], code: Vec<u8>, buffers: &mut Buffers) -> Asm {
        Asm {
            code,
            constants: take(&mut buffers.constants),
            pairs: Vec::new(),
            tables: Vec::new(),
            to_constants: take(&mut buffers.to_constants),
            loose: take(&mut buffers.loose),
            shortens: false,
            scratch: SCRATCH,
            vector_scratch: vector_scratch.iter().fold(0, |set, v| set | 1 << v),
            vector_free: 0,
            kept: [Xmm(vector_scratch[1]), Xmm(vector_scratch[2])],
            scratch_writes: [0; 2],
            flags_lost: None,
            changed: None,
            #[cfg(debug_assertions)]
            raises: Raises::default(),
            halves: 0,
            unkept: None,
            halves_writes: 0,
            started: 0,
            written: 0,
            scratch_words: 0,
            added: None,
            asked: 0,
            unasked: false,
        }
    }

    // ------------------------------------------------------------------ what emitters are told

    /// Where the next byte goes.
    pub(crate) fn position(&self) -> u32 {
        self.code.len() as u32
    }

    /// Starts an ARM instruction.
    pub(crate) fn begin(&mut self) -> Mark {
        self.flags_lost = None;
        self.changed = None;
        #[cfg(debug_assertions)]
        {
            self.raises = Raises::default();
        }
        (self.halves, self.unkept) = (0, None);
        (self.scratch, self.vector_free) = (SCRATCH, 0);
        self.started = self.position();
        (self.written, self.scratch_words) = (0, 0);
        self.asked = 0;
        Mark {
            code: self.code.len(),
            to_constants: self.to_constants.len(),
            loose: self.loose.len(),
        }
    }

    /// Takes back everything since `mark`.
    pub(crate) fn rewind(&mut self, mark: Mark) {
        self.code.truncate(mark.code);
        self.to_constants.truncate(mark.to_constants);
        self.loose.truncate(mark.loose);
        (self.asked, self.unasked) = (0, false);
        self.flags_lost = None;
        self.changed = None;
        #[cfg(debug_assertions)]
        {
            self.raises = Raises::default();
        }
        (self.halves, self.unkept) = (0, None);
    }

    /// The end of the first instruction since [`Asm::begin`] that overwrote EFLAGS.
    pub(crate) fn flags_lost(&self) -> Option<u32> {
        self.flags_lost
    }

    /// EFLAGS holds what is wanted: only what comes now can lose it.
    pub(crate) fn keep_flags(&mut self) {
        self.flags_lost = None;
    }

    pub(crate) fn started(&self) -> u32 {
        self.started
    }

    /// Notes that EFLAGS is overwritten by what was just emitted.
    fn lose_flags(&mut self) {
        if self.flags_lost.is_none() {
            self.flags_lost = Some(self.position());
        }
    }

    /// The end of the first instruction since [`Asm::begin`] that changed what the ARM side sees.
    pub(crate) fn changed(&self) -> Option<u32> {
        self.changed
    }

    /// Where the last instruction since [`Asm::begin`] begins that reads what an interrupt does not keep:
    /// the upper half of a vector register, or the mask register.
    pub(crate) fn unkept(&self) -> Option<u32> {
        self.unkept
    }

    /// Notes what an instruction of vectors reads and writes beyond 128 bits, before it is emitted.
    /// `to` is the register it writes, if it writes one, and `from` those it may read.
    fn beyond(&mut self, op: Vop, to: Option<Xmm>, from: [Option<Xmm>; 2]) {
        let set = |register: Option<Xmm>| register.map_or(0u32, |register| 1 << register.0);
        // One that puts two halves together, or takes one out, has only one register of 256 bits.
        let [first, second] = from.map(set);
        let read = first | if is_half(op) { 0 } else { second };
        if op.masked.is_some() || op.wide && read & self.halves != 0 {
            self.unkept = Some(self.position());
        }
        let takes_half = is_half(op) && op.opcode == 0x39 && op.map == 3;
        if op.wide && !takes_half {
            self.halves |= set(to);
            self.halves_writes += 1;
        } else {
            self.halves &= !set(to);
        }
    }

    /// How often the upper half of a vector register was written.
    pub(crate) fn halves_writes(&self) -> u32 {
        self.halves_writes
    }

    /// Clears the upper halves of all vector registers but 16 to 31. None is in use.
    pub(crate) fn clear_halves(&mut self) {
        debug_assert!(self.halves == 0, "an upper half is in use");
        self.bytes(&[0xc5, 0xf8, 0x77]); // vzeroupper
    }

    /// Whether an instruction may raise a floating-point exception behind the first that changed the ARM state, or behind `flags_lost`. The
    /// runtime then does the whole ARM instruction, and has to find what that reads.
    #[cfg(debug_assertions)]
    pub(crate) fn raises_too_late(&self, flags_lost: Option<u32>) -> bool {
        let is_behind =
            |change: Option<u32>| change.is_some_and(|change| self.raises.last >= Some(change));
        is_behind(self.raises.changed) || is_behind(flags_lost)
    }

    /// Says that what comes raises no floating-point exception, whatever it looks like, or, with false, that it may again.
    pub(crate) fn raises_none(&mut self, none: bool) {
        #[cfg(debug_assertions)]
        {
            self.raises.none = none;
        }
        #[cfg(not(debug_assertions))]
        let _ = none;
    }

    #[cfg(debug_assertions)]
    fn may_raise(&mut self, op: Vop) {
        if op.may_raise() && !self.raises.none {
            self.raises.last = Some(self.position());
        }
    }

    fn change(&mut self) {
        #[cfg(debug_assertions)]
        {
            let here = self.position();
            self.raises.changed.get_or_insert(here);
        }
        if self.changed.is_none() {
            self.changed = Some(self.position());
        }
    }

    /// These hold no ARM register until the next [`Asm::begin`].
    pub(crate) fn free(&mut self, registers: &[Gpr]) {
        for register in registers {
            self.scratch |= 1 << register.0;
        }
    }

    /// The same for vector registers, a bit for each.
    pub(crate) fn free_vectors(&mut self, registers: u32) {
        self.vector_free |= registers;
    }

    /// What was just called has changed the ARM state.
    pub(crate) fn changed_elsewhere(&mut self) {
        self.change();
    }

    /// Whether a general register was written since [`Asm::begin`].
    pub(crate) fn has_written(&self, register: Gpr) -> bool {
        self.written >> register.0 & 1 != 0
    }

    /// The words of [`Cpu::scratch`] that were written since then, a bit for each: those of 16 bytes for any store that is no longer.
    pub(crate) fn scratch_words(&self) -> u8 {
        self.scratch_words
    }

    /// The address in this register is none of the monitor's part, and none that a displacement leads there from.
    pub(crate) fn is_asked(&mut self, register: Gpr) {
        self.asked |= 1 << register.0;
    }

    /// All accesses so far are known not to be to the monitor's part, or are done by hand if they are.
    pub(crate) fn has_asked(&mut self) {
        self.unasked = false;
    }

    /// Whether one of the ARM system's since [`Asm::has_asked`] may be, for all that is known.
    pub(crate) fn has_unasked(&self) -> bool {
        self.unasked
    }

    fn wrote(&mut self, register: Gpr) {
        self.written |= 1 << register.0;
        self.asked &= !(1 << register.0);
        if self.scratch & 1 << register.0 == 0 {
            self.change();
        }
    }

    fn wrote_vector(&mut self, register: Xmm) {
        for (kept, writes) in self.kept.iter().zip(&mut self.scratch_writes) {
            *writes += u32::from(*kept == register);
        }
        if (self.vector_scratch | self.vector_free) & 1 << register.0 == 0 {
            self.change();
        }
    }

    /// For the second and the third vector scratch register, what grows with every write to it by what is
    /// emitted. While it stays, and nothing else runs in between, the register holds what it held.
    pub(crate) fn scratch_writes(&self) -> [u32; 2] {
        self.scratch_writes
    }

    fn wrote_memory(&mut self, memory: Mem) {
        self.wrote_words(memory, 0b11);
    }

    /// As many words of 8 bytes as these bits, the lowest of them there.
    fn wrote_words(&mut self, memory: Mem, bits: u8) {
        if let Some(word) = memory.scratch_word() {
            self.scratch_words |= bits << word;
        }
        if !memory.is_private() {
            #[cfg(debug_assertions)]
            let before = self.raises.changed;
            self.change();
            #[cfg(debug_assertions)]
            if memory == Mem::state(offset_of!(Cpu, fpsr)) {
                self.raises.changed = before;
            }
        }
    }

    fn wrote_rm(&mut self, operand: Rm) {
        match operand {
            Rm::Reg(register) => self.wrote(register),
            Rm::Mem(memory) => self.wrote_memory(memory),
        }
    }

    // ------------------------------------------------------------------ encoding

    fn byte(&mut self, byte: u8) {
        self.code.push(byte);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// The first of these bytes, as many as they are said to be. Their number differs from one instruction to the
    /// next, and to copy all and take some back is quicker than to copy so many.
    fn put(&mut self, bytes: Bytes) {
        let end = self.code.len() + bytes.len as usize;
        self.code.extend_from_slice(&bytes.bits.to_le_bytes());
        self.code.truncate(end);
    }

    /// ModRM, SIB and displacement. `short`: whether a displacement may take one byte.
    fn operand(reg: u8, memory: Mem, short: bool) -> Bytes {
        let reg = (reg & 7) << 3;
        let base = memory.base.0 & 7;
        let small = i8::try_from(memory.disp).ok().filter(|_| short);
        // Base 5 without a displacement would mean something else.
        let form = match small {
            _ if memory.disp == 0 && base != 5 => 0x00,
            Some(_) => 0x40,
            None => 0x80,
        };
        let mut bytes = Bytes::default();
        match memory.index {
            Some((index, scale)) => {
                debug_assert!(index != RSP && scale < 4, "no such index: {memory:?}");
                bytes.add(form | reg | 4);
                bytes.add(scale << 6 | (index.0 & 7) << 3 | base);
            }
            None => {
                bytes.add(form | reg | base);
                if base == 4 {
                    bytes.add(0x24);
                }
            }
        }
        // `form` says how many of its bytes are there.
        bytes.bits |= u64::from(memory.disp as u32) << (8 * bytes.len);
        bytes.len += [0, 1, 4][usize::from(form >> 6)];
        bytes
    }

    /// An instruction in the encoding from before VEX.
    fn legacy(&mut self, form: Form, opcode: impl Into<Bytes>, reg: u8, rm: Rm) {
        self.legacy_of(form, opcode.into(), reg, rm);
    }

    /// The place as the CPU is to have it: if something is added to the ARM system's addresses, with that. The state, the
    /// return stack and constants are the monitor's.
    ///
    /// Few machines are wide, so whoever may have a place asks first whether anything is added at all.
    #[cold]
    fn added(&mut self, memory: Mem) -> Mem {
        let Some(added) = self
            .added
            .filter(|_| memory.base != RSP && memory.base != RBP)
        else {
            return memory;
        };
        assert!(
            memory.index.is_none(),
            "no room for what is added: {memory:?}"
        );
        self.unasked |= self.asked >> memory.base.0 & 1 == 0;
        Mem {
            index: Some((added, 0)),
            ..memory
        }
    }

    /// Code with pointers of the monitor's, in registers.
    pub(crate) fn with_own_pointers(&mut self, make: impl FnOnce(&mut Asm)) {
        let added = self.added.take();
        make(self);
        self.added = added;
    }

    fn legacy_of(&mut self, form: Form, opcode: Bytes, reg: u8, rm: Rm) {
        const LEA: (u64, u32) = (0x8d, 1);
        let rm = match rm {
            Rm::Mem(memory) if self.added.is_some() && (opcode.bits, opcode.len) != LEA => {
                Rm::Mem(self.added(memory))
            }
            _ => rm,
        };
        let mut bytes = Bytes::default();
        if let Some(prefix) = form.prefix {
            bytes.add(prefix);
        }
        let (x, b) = match rm {
            Rm::Reg(register) => (0, register.0 >> 3),
            Rm::Mem(memory) => (
                memory.index.map_or(0, |(index, _)| index.0 >> 3),
                memory.base.0 >> 3,
            ),
        };
        let rex = u8::from(form.w) << 3 | (reg >> 3) << 2 | x << 1 | b;
        // Without a REX prefix, byte registers 4 to 7 are ah to bh.
        let named = |byte: bool, register: u8| byte && (4..8).contains(&register);
        let needed = named(form.byte_reg, reg)
            || matches!(rm, Rm::Reg(register) if named(form.byte_rm, register.0));
        if rex != 0 || needed {
            bytes.add(0x40 | rex);
        }
        bytes.append(opcode);
        match rm {
            Rm::Reg(register) => {
                bytes.add(0xc0 | (reg & 7) << 3 | register.0 & 7);
                self.put(bytes);
            }
            Rm::Mem(memory) => {
                self.put(bytes);
                self.put(Self::operand(reg, memory, true));
            }
        }
    }

    /// An instruction that exists in all four widths, its byte form one opcode lower. `reg` is a
    /// register, or an opcode's extension.
    fn sized(
        &mut self,
        width: Width,
        opcode: impl Into<Bytes>,
        reg: Result<Gpr, u8>,
        rm: Rm,
        lock: bool,
    ) {
        if lock {
            self.byte(LOCK);
        }
        let mut opcode = opcode.into();
        let byte = width == Width::B8;
        let form = Form {
            prefix: (width == Width::B16).then_some(0x66),
            w: width == Width::B64,
            byte_reg: byte && reg.is_ok(),
            byte_rm: byte,
        };
        if byte {
            opcode.bits &= !(1 << (8 * (opcode.len - 1)));
        }
        let reg = reg.map_or_else(|extension| extension, |r| r.0);
        self.legacy_of(form, opcode, reg, rm);
    }

    /// An instruction of 32 or 64 bits.
    fn plain(&mut self, width: Width, opcode: impl Into<Bytes>, reg: u8, rm: Rm) {
        debug_assert!(matches!(width, Width::B32 | Width::B64), "{width:?}");
        let form = Form {
            w: width == Width::B64,
            ..Form::default()
        };
        self.legacy_of(form, opcode.into(), reg, rm);
    }

    /// An immediate as wide as the operand, but for 64 bits, which take 32 and extend the sign.
    fn immediate(&mut self, width: Width, value: i32) {
        let bits = u64::from(value as u32);
        let len = match width {
            Width::B8 => 1,
            Width::B16 => 2,
            Width::B32 | Width::B64 => 4,
        };
        self.put(Bytes { bits, len });
    }

    // ------------------------------------------------------------------ moves

    /// Loads, or copies a register. A copy of 32 bits clears the upper half; one of 64 to itself is
    /// nothing.
    pub(crate) fn mov(&mut self, width: Width, to: Gpr, from: impl Into<Rm>) {
        let from = from.into();
        if width == Width::B64 && from == Rm::Reg(to) {
            return;
        }
        self.plain(width, &[0x8b], to.0, from);
        self.wrote(to);
    }

    pub(crate) fn store(&mut self, width: Width, to: Mem, from: Gpr) {
        self.sized(width, &[0x89], Ok(from), to.into(), false);
        self.wrote_memory(to);
    }

    /// Stores a constant; one of 64 bits has its sign extended from 32.
    pub(crate) fn store_imm(&mut self, width: Width, to: Mem, value: i32) {
        self.sized(width, &[0xc7], Err(0), to.into(), false);
        self.immediate(width, value);
        self.wrote_memory(to);
    }

    /// Sets all 64 bits, in the shortest form, and leaves EFLAGS alone.
    pub(crate) fn mov_imm(&mut self, to: Gpr, value: u64) {
        if let Ok(value) = u32::try_from(value) {
            if to.0 >= 8 {
                self.byte(0x41);
            }
            self.byte(0xb8 | to.0 & 7);
            self.bytes(&value.to_le_bytes());
        } else if let Ok(value) = i32::try_from(value as i64) {
            self.plain(Width::B64, &[0xc7], 0, to.into());
            self.bytes(&value.to_le_bytes());
        } else {
            self.mov_imm64(to, value);
        }
        self.wrote(to);
    }

    /// Sets all 64 bits, always in ten bytes, and gives the place of the last eight.
    pub(crate) fn mov_imm64(&mut self, to: Gpr, value: u64) -> u32 {
        self.bytes(&[0x48 | to.0 >> 3, 0xb8 | to.0 & 7]);
        let at = self.position();
        self.bytes(&value.to_le_bytes());
        self.wrote(to);
        at
    }

    /// Puts 16 bits into the lowest of a register and leaves the others.
    pub(crate) fn insert16(&mut self, to: Gpr, value: u16) {
        self.sized(Width::B16, &[0xc7], Err(0), to.into(), false);
        self.bytes(&value.to_le_bytes());
        self.wrote(to);
    }

    /// Fills up to 64 bits with zeros.
    pub(crate) fn zero_extend(&mut self, from_width: Width, to: Gpr, from: impl Into<Rm>) {
        let opcode = match from_width {
            Width::B8 => 0xb6,
            Width::B16 => 0xb7,
            Width::B32 | Width::B64 => return self.mov(from_width, to, from),
        };
        let form = Form {
            byte_rm: from_width == Width::B8,
            ..Form::default()
        };
        self.legacy(form, &[ESCAPE, opcode], to.0, from.into());
        self.wrote(to);
    }

    /// Fills up to `width` with the sign, and above 32 bits with zeros.
    pub(crate) fn sign_extend(
        &mut self,
        width: Width,
        from_width: Width,
        to: Gpr,
        from: impl Into<Rm>,
    ) {
        let opcode = match (from_width, width) {
            (Width::B8, _) => Bytes::from(&[ESCAPE, 0xbe]),
            (Width::B16, _) => Bytes::from(&[ESCAPE, 0xbf]),
            (Width::B32, Width::B64) => Bytes::from(&[0x63]),
            _ => return self.mov(width, to, from),
        };
        let form = Form {
            w: width == Width::B64,
            byte_rm: from_width == Width::B8,
            ..Form::default()
        };
        self.legacy(form, opcode, to.0, from.into());
        self.wrote(to);
    }

    pub(crate) fn lea(&mut self, width: Width, to: Gpr, address: Mem) {
        self.plain(width, &[0x8d], to.0, address.into());
        self.wrote(to);
    }

    /// Asks for a line. It never faults, and leaves EFLAGS alone.
    pub(crate) fn prefetch(&mut self, ahead: Ahead, address: Mem) {
        let (opcode, reg) = match ahead {
            Ahead::First => (0x18, 1),
            Ahead::Second => (0x18, 2),
            Ahead::Third => (0x18, 3),
            Ahead::ToWrite => (0x0d, 1),
        };
        self.plain(Width::B32, &[ESCAPE, opcode], reg, address.into());
    }

    /// `to = index << scale`, which leaves EFLAGS alone.
    pub(crate) fn lea_scaled(&mut self, width: Width, to: Gpr, index: Gpr, scale: u8) {
        debug_assert!(index != RSP && scale < 4, "no such index");
        let rex = u8::from(width == Width::B64) << 3 | (to.0 >> 3) << 2 | (index.0 >> 3) << 1;
        if rex != 0 {
            self.byte(0x40 | rex);
        }
        // Base 5 without a displacement byte: none, and 32 bits follow.
        self.bytes(&[
            0x8d,
            (to.0 & 7) << 3 | 4,
            scale << 6 | (index.0 & 7) << 3 | 5,
        ]);
        self.bytes(&[0; 4]);
        self.wrote(to);
    }

    pub(crate) fn cmov(&mut self, width: Width, on: Cc, to: Gpr, from: impl Into<Rm>) {
        self.plain(width, &[ESCAPE, 0x40 | on as u8], to.0, from.into());
        self.wrote(to);
    }

    /// Sets the lowest byte to 0 or 1 and leaves the others.
    pub(crate) fn set(&mut self, on: Cc, to: Gpr) {
        let form = Form {
            byte_rm: true,
            ..Form::default()
        };
        self.legacy(form, &[ESCAPE, 0x90 | on as u8], 0, to.into());
        self.wrote(to);
    }

    pub(crate) fn bswap(&mut self, width: Width, register: Gpr) {
        let rex = u8::from(width == Width::B64) << 3 | register.0 >> 3;
        if rex != 0 {
            self.byte(0x40 | rex);
        }
        self.bytes(&[ESCAPE, 0xc8 | register.0 & 7]);
        self.wrote(register);
    }

    // ------------------------------------------------------------------ arithmetic

    /// `to = to op from`, or a comparison.
    pub(crate) fn alu(&mut self, width: Width, op: Alu, to: Gpr, from: impl Into<Rm>) {
        self.sized(width, &[(op as u8) << 3 | 3], Ok(to), from.into(), false);
        self.lose_flags();
        if op != Alu::Cmp {
            self.wrote(to);
        }
    }

    /// `to = to op from` on memory.
    pub(crate) fn alu_to(&mut self, width: Width, op: Alu, to: Mem, from: Gpr) {
        self.sized(width, &[(op as u8) << 3 | 1], Ok(from), to.into(), false);
        self.lose_flags();
        if op != Alu::Cmp {
            self.wrote_memory(to);
        }
    }

    /// `to = to op value`; 64 bits take the value's sign extended.
    pub(crate) fn alu_imm(&mut self, width: Width, op: Alu, to: impl Into<Rm>, value: i32) {
        let to = to.into();
        if width != Width::B8
            && let Ok(short) = i8::try_from(value)
        {
            self.sized(width, &[0x83], Err(op as u8), to, false);
            self.byte(short as u8);
        } else {
            self.sized(width, &[0x81], Err(op as u8), to, false);
            self.immediate(width, value);
        }
        self.lose_flags();
        if op != Alu::Cmp {
            self.wrote_rm(to);
        }
    }

    /// Flags of `a & b`.
    pub(crate) fn test(&mut self, width: Width, a: impl Into<Rm>, b: Gpr) {
        self.sized(width, &[0x85], Ok(b), a.into(), false);
        self.lose_flags();
    }

    pub(crate) fn test_imm(&mut self, width: Width, a: impl Into<Rm>, value: i32) {
        self.sized(width, &[0xf7], Err(0), a.into(), false);
        self.immediate(width, value);
        self.lose_flags();
    }

    /// CF = that bit.
    pub(crate) fn bit(&mut self, width: Width, a: impl Into<Rm>, number: u8) {
        self.plain(width, &[ESCAPE, 0xba], 4, a.into());
        self.byte(number);
        self.lose_flags();
    }

    pub(crate) fn shift(&mut self, width: Width, op: Shift, register: Gpr, by: u8) {
        self.sized(width, &[0xc1], Err(op as u8), register.into(), false);
        self.byte(by);
        self.lose_flags();
        self.wrote(register);
    }

    /// By `cl`, taken modulo 32 or 64.
    pub(crate) fn shift_cl(&mut self, width: Width, op: Shift, register: Gpr) {
        self.sized(width, &[0xd3], Err(op as u8), register.into(), false);
        self.lose_flags();
        self.wrote(register);
    }

    /// Leaves EFLAGS alone.
    pub(crate) fn not(&mut self, width: Width, to: impl Into<Rm>) {
        let to = to.into();
        self.sized(width, &[0xf7], Err(2), to, false);
        self.wrote_rm(to);
    }

    pub(crate) fn neg(&mut self, width: Width, register: Gpr) {
        self.sized(width, &[0xf7], Err(3), register.into(), false);
        self.lose_flags();
        self.wrote(register);
    }

    pub(crate) fn imul(&mut self, width: Width, to: Gpr, by: impl Into<Rm>) {
        self.plain(width, &[ESCAPE, 0xaf], to.0, by.into());
        self.lose_flags();
        self.wrote(to);
    }

    /// `rdx:rax = rax * by`, or `rax` and `rdx` the quotient and the rest of `rdx:rax / by`.
    pub(crate) fn wide(&mut self, width: Width, op: Wide, by: impl Into<Rm>) {
        self.plain(width, &[0xf7], op as u8, by.into());
        self.lose_flags();
        self.wrote(RAX);
        self.wrote(RDX);
    }

    /// Fills `rdx` with the sign of `rax`.
    pub(crate) fn sign_to_rdx(&mut self, width: Width) {
        if width == Width::B64 {
            self.byte(0x48);
        }
        self.byte(0x99);
        self.wrote(RDX);
    }

    pub(crate) fn count(&mut self, width: Width, op: Count, to: Gpr, from: impl Into<Rm>) {
        let form = Form {
            prefix: Some(0xf3),
            w: width == Width::B64,
            ..Form::default()
        };
        self.legacy(form, &[ESCAPE, op as u8], to.0, from.into());
        self.lose_flags();
        self.wrote(to);
    }

    /// One step of CRC-32C over `from`'s bytes.
    pub(crate) fn crc32c(&mut self, width: Width, to: Gpr, from: impl Into<Rm>) {
        // The byte form ends in F0, the others in F1; the 16-bit form has a second prefix.
        if width == Width::B16 {
            self.byte(0x66);
        }
        let byte = width == Width::B8;
        let form = Form {
            prefix: Some(0xf2),
            w: width == Width::B64,
            byte_rm: byte,
            ..Form::default()
        };
        let opcode = [ESCAPE, 0x38, if byte { 0xf0 } else { 0xf1 }];
        self.legacy(form, &opcode, to.0, from.into());
        self.wrote(to);
    }

    /// Rotates right and leaves EFLAGS alone.
    pub(crate) fn rorx(&mut self, width: Width, to: Gpr, from: impl Into<Rm>, by: u8) {
        self.vex_general(3, 3, 0xf0, width, to.0, 0, from.into(), 1);
        self.byte(by);
        self.wrote(to);
    }

    /// Shifts by a register, taken modulo 32 or 64, and leaves EFLAGS alone. Not for rotations.
    pub(crate) fn shift_by(
        &mut self,
        width: Width,
        op: Shift,
        to: Gpr,
        from: impl Into<Rm>,
        by: Gpr,
    ) {
        let prefix = match op {
            Shift::Shl => 1,
            Shift::Sar => 2,
            _ => 3,
        };
        debug_assert!(!matches!(op, Shift::Rol | Shift::Ror), "no such form");
        self.vex_general(prefix, 2, 0xf7, width, to.0, by.0, from.into(), 0);
        self.wrote(to);
    }

    /// `to = !inverted & from`.
    pub(crate) fn andn(&mut self, width: Width, to: Gpr, inverted: Gpr, from: impl Into<Rm>) {
        self.vex_general(0, 2, 0xf2, width, to.0, inverted.0, from.into(), 0);
        self.lose_flags();
        self.wrote(to);
    }

    /// `high:low = rdx * by`, unsigned, 64 bits each. Leaves EFLAGS alone.
    pub(crate) fn mulx(&mut self, high: Gpr, low: Gpr, by: impl Into<Rm>) {
        self.vex_general(3, 2, 0xf6, Width::B64, high.0, low.0, by.into(), 0);
        self.wrote(high);
        self.wrote(low);
    }

    // ------------------------------------------------------------------ flags

    /// `ax` = the saved form of the flags a subtraction left. EFLAGS stays.
    pub(crate) fn flags_to_ax(&mut self) {
        self.byte(0x9f);
        self.set(Cc::O, RAX);
    }

    /// The other way.
    pub(crate) fn ax_to_flags(&mut self) {
        // An addition, which already overwrites EFLAGS, and `sahf`.
        self.bytes(&[0x04, 0x7f]);
        self.lose_flags();
        self.byte(0x9e);
    }

    /// CF, PF, AF, ZF and SF are those of `ah`, and OF stays.
    pub(crate) fn ah_to_flags(&mut self) {
        self.lose_flags();
        self.byte(0x9e);
    }

    /// Inverts CF: between the forms after an addition and after a subtraction.
    pub(crate) fn invert_carry(&mut self) {
        self.byte(0xf5);
        self.lose_flags();
    }

    /// CF = 1, and all other flags stay.
    pub(crate) fn set_carry(&mut self) {
        self.byte(0xf9);
        self.lose_flags();
    }

    // ------------------------------------------------------------------ atomics and barriers

    /// Exchanges, as one step that no other access passes.
    pub(crate) fn xchg(&mut self, width: Width, memory: Mem, register: Gpr) {
        self.sized(width, &[0x87], Ok(register), memory.into(), false);
        self.wrote_memory(memory);
        self.wrote(register);
    }

    /// `memory += register`, and `register` = what was there.
    pub(crate) fn lock_xadd(&mut self, width: Width, memory: Mem, register: Gpr) {
        self.sized(width, &[ESCAPE, 0xc1], Ok(register), memory.into(), true);
        self.lose_flags();
        self.wrote_memory(memory);
        self.wrote(register);
    }

    pub(crate) fn lock_alu(&mut self, width: Width, op: Alu, memory: Mem, from: Gpr) {
        debug_assert!(op != Alu::Cmp, "a comparison can't be locked");
        self.sized(width, &[(op as u8) << 3 | 1], Ok(from), memory.into(), true);
        self.lose_flags();
        self.wrote_memory(memory);
    }

    /// If memory equals `rax`, it becomes `new` and ZF is set; else `rax` becomes memory.
    pub(crate) fn lock_cmpxchg(&mut self, width: Width, memory: Mem, new: Gpr) {
        self.sized(width, &[ESCAPE, 0xb1], Ok(new), memory.into(), true);
        self.asked &= !(1 << RAX.0);
        self.lose_flags();
        self.wrote_memory(memory);
    }

    /// The same with `rdx:rax` and `rcx:rbx`, on 16 aligned bytes.
    pub(crate) fn lock_cmpxchg16b(&mut self, memory: Mem) {
        self.byte(LOCK);
        self.plain(Width::B64, &[ESCAPE, 0xc7], 1, memory.into());
        self.lose_flags();
        self.wrote(RAX);
        self.wrote(RDX);
        self.wrote_memory(memory);
    }

    /// A full barrier that leaves EFLAGS alone.
    pub(crate) fn barrier(&mut self) {
        let scratch = Mem::state(offset_of!(Cpu, scratch));
        self.sized(Width::B32, &[0xf7], Err(2), scratch.into(), true);
    }

    pub(crate) fn pause(&mut self) {
        self.bytes(&[0xf3, 0x90]);
    }

    /// What comes next waits until all before it is done.
    pub(crate) fn wait_for_all(&mut self) {
        self.bytes(&[ESCAPE, 0xae, 0xe8]);
    }

    /// `edx:eax` = the time stamp counter.
    pub(crate) fn rdtsc(&mut self) {
        self.bytes(&[ESCAPE, 0x31]);
        self.wrote(RAX);
        self.wrote(RDX);
    }

    /// EFLAGS.AC in ring 0: whether the kernel may reach the pages of programs.
    pub(crate) fn user_access(&mut self, open: bool) {
        self.bytes(&[ESCAPE, 0x01, if open { 0xcb } else { 0xca }]);
    }

    // ------------------------------------------------------------------ control

    pub(crate) fn pop(&mut self, to: Gpr) {
        if to.0 >= 8 {
            self.byte(0x41);
        }
        self.byte(0x58 | to.0 & 7);
    }

    pub(crate) fn push(&mut self, from: impl Into<Rm>) {
        match from.into() {
            Rm::Reg(register) => {
                if register.0 >= 8 {
                    self.byte(0x41);
                }
                self.byte(0x50 | register.0 & 7);
            }
            memory => self.legacy(Form::default(), &[0xff], 6, memory),
        }
    }

    pub(crate) fn ret(&mut self) {
        self.byte(0xc3);
    }

    pub(crate) fn jump_to(&mut self, target: impl Into<Rm>) {
        self.legacy(Form::default(), &[0xff], 4, target.into());
    }

    pub(crate) fn call_to(&mut self, target: impl Into<Rm>) {
        self.legacy(Form::default(), &[0xff], 2, target.into());
    }

    /// A jump over a few instructions, closed by [`Asm::land`].
    pub(crate) fn skip_if(&mut self, on: Cc) -> Short {
        self.bytes(&[0x70 | on as u8, 0]);
        self.loosen(Kind::Skip);
        Short(self.code.len())
    }

    pub(crate) fn skip(&mut self) -> Short {
        self.bytes(&[0xeb, 0]);
        self.loosen(Kind::Skip);
        Short(self.code.len())
    }

    /// Notes what ends here, up to [`MOST`].
    fn loosen(&mut self, kind: Kind) {
        if self.shortens && self.loose.len() < MOST {
            self.loose.push(Loose {
                end: self.position(),
                kind,
            });
        }
    }

    /// Jumps if `rcx` is 0, and leaves EFLAGS alone.
    pub(crate) fn skip_if_rcx_zero(&mut self) -> Short {
        self.bytes(&[0xe3, 0]);
        self.loosen(Kind::Skip);
        Short(self.code.len())
    }

    /// Lets a [`Short`] jump end here.
    pub(crate) fn land(&mut self, Short(from): Short) {
        let distance = self.code.len() - from;
        assert!(distance < 128, "a short jump over {distance} bytes");
        self.code[from - 1] = distance as u8;
    }

    /// Has [`Asm::finish`] make jumps short that don't go far. Nothing has been emitted yet.
    ///
    /// Whoever noted places in the code moves them by [`Buffers::moves`] then.
    pub(crate) fn shorten_jumps(&mut self) {
        self.shortens = true;
    }

    /// A jump to a place in the unit, which [`Asm::aim`] says, or by a relocation.
    pub(crate) fn jump_if(&mut self, on: Cc) -> Near {
        self.near(&[ESCAPE, 0x80 | on as u8, 0, 0, 0, 0], Kind::Jump)
    }

    /// Turns the condition of a jump round.
    pub(crate) fn turn(&mut self, jump: Near) {
        self.code[jump.0 - 5] ^= 1;
    }

    pub(crate) fn jump(&mut self) -> Near {
        self.near(&[0xe9, 0, 0, 0, 0], Kind::Jump)
    }

    /// The same, with NOPs in front so that its last byte lies in the `quarter`th four bytes of 16.
    ///
    /// A Zen 4 guesses where a jump through a register goes by the last taken jumps, and all that it sees of each is in which
    /// quarter it ends: not its other bits, and not where it went. A Core sees nearly all of them.
    pub(crate) fn jump_in(&mut self, quarter: u8) -> Near {
        let count = if self.shortens && self.loose.len() < MOST {
            MOST_BEFORE_A_QUARTER
        } else {
            before_quarter(self.position() + 4, quarter)
        };
        self.pad(count.into());
        self.loosen(Kind::Quarter { count, quarter });
        self.jump()
    }

    /// A loop of some `about` bytes begins next, which has a few instructions: NOPs, so that it lies in one cache line.
    pub(crate) fn head(&mut self, about: u32) {
        let count = if self.shortens && self.loose.len() < MOST {
            MOST_BEFORE_A_LOOP
        } else {
            before_loop(self.position(), about)
        };
        self.pad(count.into());
        self.loosen(Kind::Head { count });
    }

    pub(crate) fn call(&mut self) -> Near {
        self.near(&[0xe8, 0, 0, 0, 0], Kind::Long)
    }

    fn near(&mut self, bytes: &[u8], kind: Kind) -> Near {
        self.bytes(bytes);
        self.loosen(kind);
        Near(self.code.len())
    }

    /// Has what comes `behind` bytes from here 4-aligned, as the displacement of an exit must be. An instruction
    /// begins here, which has no operand in memory: in front of it these prefixes do nothing. NOPs would be operations of
    /// their own, and one between a comparison and its jump would make two of them.
    fn align_displacement(&mut self, behind: u8) {
        let count = prefixes(self.position(), behind);
        for _ in 0..count {
            self.byte(CS);
        }
        self.loosen(Kind::Prefixes { count, behind });
    }

    /// A jump whose displacement the cache writes.
    pub(crate) fn exit(&mut self) -> Near {
        self.align_displacement(1);
        self.near(&[0xe9, 0, 0, 0, 0], Kind::Long)
    }

    /// The same with a condition.
    pub(crate) fn exit_if(&mut self, on: Cc) -> Near {
        self.align_displacement(2);
        self.near(&[ESCAPE, 0x80 | on as u8, 0, 0, 0, 0], Kind::Long)
    }

    /// A call whose displacement the cache writes.
    pub(crate) fn exit_call(&mut self) -> Near {
        self.align_displacement(1);
        self.call()
    }

    /// Where the displacement of a jump or a call is, for a relocation.
    pub(crate) fn displacement(jump: Near) -> u32 {
        jump.0 as u32 - 4
    }

    /// Lets a jump or a call go to `target`.
    pub(crate) fn aim(&mut self, jump: Near, target: u32) {
        let distance = (i64::from(target) - jump.0 as i64) as i32;
        self.code[jump.0 - 4..jump.0].copy_from_slice(&distance.to_le_bytes());
    }

    /// Bytes that do nothing.
    pub(crate) fn pad(&mut self, count: usize) {
        for nop in nops(count) {
            self.bytes(nop);
        }
    }

    // ------------------------------------------------------------------ vectors

    /// `to = op(a, b)` on 128 bits, the rest of the host register cleared. An instruction with one
    /// source has it in `b`, and register 0 for `a`.
    pub(crate) fn vector(&mut self, op: Vop, to: Xmm, a: Xmm, b: impl Into<Vm>) {
        let b = b.into();
        self.beyond(op, Some(to), [Some(a), b.register()]);
        self.vex(op, to.0, a.0, b, 0);
        self.wrote_vector(to);
    }

    /// The same with an immediate.
    pub(crate) fn vector_imm(&mut self, op: Vop, to: Xmm, a: Xmm, b: impl Into<Vm>, value: u8) {
        let b = b.into();
        self.beyond(op, Some(to), [Some(a), b.register()]);
        self.vex(op, to.0, a.0, b, 1);
        self.byte(value);
        self.wrote_vector(to);
    }

    /// A shift by an immediate, whose opcode is told apart by `extension` in the `reg` field.
    pub(crate) fn vector_shift(&mut self, op: Vop, extension: u8, to: Xmm, from: Xmm, by: u8) {
        self.beyond(op, Some(to), [Some(from), None]);
        self.vex(op, extension, to.0, from.into(), 1);
        self.byte(by);
        self.wrote_vector(to);
    }

    /// Stores all or a part of a vector register.
    pub(crate) fn vector_store(&mut self, op: Vop, to: Mem, from: Xmm) {
        self.beyond(op, None, [Some(from), None]);
        self.vex(op, from.0, 0, to.into(), 0);
        self.wrote_words(to, if op.wide { 0b1111 } else { 0b11 });
    }

    /// The same for a store that says in an immediate which part.
    pub(crate) fn vector_store_imm(&mut self, op: Vop, to: Mem, from: Xmm, value: u8) {
        self.beyond(op, None, [Some(from), None]);
        self.vex(op, from.0, 0, to.into(), 1);
        self.byte(value);
        self.wrote_words(to, if op.wide { 0b1111 } else { 0b11 });
    }

    /// The same between registers, for an instruction whose destination is where others have a source.
    pub(crate) fn vector_into(&mut self, op: Vop, to: Xmm, from: Xmm, value: Option<u8>) {
        self.beyond(op, Some(to), [Some(from), None]);
        self.vex(op, from.0, 0, to.into(), value.is_some().into());
        if let Some(value) = value {
            self.byte(value);
        }
        self.wrote_vector(to);
    }

    /// All 16 bytes at an aligned address, in one access.
    pub(crate) fn vector_load(&mut self, to: Xmm, from: Mem) {
        self.vector(LOAD, to, Xmm(0), from);
    }

    /// All 128 bits; to itself is nothing.
    pub(crate) fn vector_copy(&mut self, to: Xmm, from: Xmm) {
        if to != from {
            self.vector(LOAD, to, Xmm(0), from);
        }
    }

    /// `to` = bits 0 to 63.
    pub(crate) fn low_half(&mut self, to: Gpr, from: Xmm) {
        self.general_from_reg(MOVE_GENERAL, Width::B64, to, from);
    }

    /// `to` = bits 64 to 127.
    pub(crate) fn high_half(&mut self, to: Gpr, from: Xmm) {
        self.vex(EXTRACT, from.0, 0, Vm::Reg(Xmm(to.0)), 1);
        self.byte(1);
        self.wrote(to);
    }

    /// Bits 0 to 63 of `to` = `from`, and the others 0.
    pub(crate) fn low_from(&mut self, to: Xmm, from: impl Into<Rm>) {
        self.vector_from(TO_VECTOR, Width::B64, to, Xmm(0), from);
    }

    /// Bits 64 to 127 of `to` = `from`; the others stay.
    pub(crate) fn insert_high(&mut self, to: Xmm, from: impl Into<Rm>) {
        let from = match from.into() {
            Rm::Reg(register) => Vm::Reg(Xmm(register.0)),
            Rm::Mem(memory) => Vm::Mem(memory),
        };
        self.vex(INSERT, to.0, to.0, from, 1);
        self.byte(1);
        self.wrote_vector(to);
    }

    /// Stores all 16 bytes, in one access where the address is aligned.
    pub(crate) fn vector_store_all(&mut self, to: Mem, from: Xmm) {
        self.vector_store(STORE, to, from);
    }

    /// Any address.
    pub(crate) fn vector_load_all(&mut self, to: Xmm, from: Mem) {
        self.vector(LOAD_ANY, to, Xmm(0), from);
    }

    /// A comparison that writes EFLAGS alone.
    pub(crate) fn vector_flags(&mut self, op: Vop, a: Xmm, b: impl Into<Vm>) {
        let b = b.into();
        self.beyond(op, None, [Some(a), b.register()]);
        self.vex(op, a.0, 0, b, 0);
        self.lose_flags();
    }

    /// From a general register or a few bytes of memory to a vector register. `width` is the general
    /// register's.
    pub(crate) fn vector_from(
        &mut self,
        op: Vop,
        width: Width,
        to: Xmm,
        a: Xmm,
        from: impl Into<Rm>,
    ) {
        let from = match from.into() {
            Rm::Reg(register) => Vm::Reg(Xmm(register.0)),
            Rm::Mem(memory) => Vm::Mem(memory),
        };
        self.vex(widened(op, width), to.0, a.0, from, 0);
        self.wrote_vector(to);
    }

    /// From a vector register or memory to a general register, the vector operand in `rm`.
    pub(crate) fn general_from(&mut self, op: Vop, width: Width, to: Gpr, from: impl Into<Vm>) {
        let from = from.into();
        self.beyond(op, None, [from.register(), None]);
        self.vex(widened(op, width), to.0, 0, from, 0);
        self.wrote(to);
    }

    /// The same for the moves that have the vector register in the `reg` field.
    pub(crate) fn general_from_reg(&mut self, op: Vop, width: Width, to: Gpr, from: Xmm) {
        self.vex(widened(op, width), from.0, 0, Vm::Reg(Xmm(to.0)), 0);
        self.wrote(to);
    }

    /// A lane into a general register, with zeros above it.
    pub(crate) fn general_from_lane(&mut self, op: Vop, to: Gpr, from: Xmm, lane: u8) {
        self.vex(op, from.0, 0, Vm::Reg(Xmm(to.0)), 1);
        self.byte(lane);
        self.wrote(to);
    }

    /// A comparison, test or move whose result is a bit for each lane, in the mask register.
    pub(crate) fn vector_mask(&mut self, op: Vop, a: Xmm, b: impl Into<Vm>) {
        let b = b.into();
        self.beyond(op, None, [Some(a), b.register()]);
        self.evex(op, MASK, a.0, b, 0);
    }

    /// The same with an immediate.
    pub(crate) fn vector_mask_imm(&mut self, op: Vop, a: Xmm, b: impl Into<Vm>, value: u8) {
        let b = b.into();
        self.beyond(op, None, [Some(a), b.register()]);
        self.evex(op, MASK, a.0, b, 1);
        self.byte(value);
    }

    /// From the mask register: all ones or zeros in each lane.
    pub(crate) fn vector_from_mask(&mut self, op: Vop, to: Xmm) {
        self.unkept = Some(self.position());
        self.evex(op, to.0, 0, Vm::Reg(Xmm(MASK)), 0);
        self.wrote_vector(to);
    }

    /// `to = op(to, from)`, one of the SHA instructions, which have no VEX form and so neither registers
    /// 16 to 31 nor memory that is not aligned. `map` is 0F's third byte.
    pub(crate) fn sha(&mut self, map: u8, opcode: u8, to: Xmm, from: Xmm, value: Option<u8>) {
        assert!(to.0 | from.0 < 16, "no form for 32 registers");
        let from = Rm::Reg(Gpr(from.0));
        self.legacy(Form::default(), &[ESCAPE, map, opcode], to.0, from);
        if let Some(value) = value {
            self.byte(value);
        }
        self.wrote_vector(to);
    }

    /// A constant for a source of 256 bits: this one in both halves.
    pub(crate) fn constant_twice(&mut self, value: u128) -> Vm {
        self.constant_pair([value; 2])
    }

    /// A constant for a source of 256 bits, the lower half first.
    pub(crate) fn constant_pair(&mut self, pair: [u128; 2]) -> Vm {
        let known = self.constants.windows(2).position(|known| known == pair);
        let index = known.unwrap_or_else(|| {
            self.constants.extend(pair);
            self.constants.len() - 2
        }) as u16;
        if !self.pairs.contains(&index) {
            self.pairs.push(index);
        }
        Vm::Constant(index)
    }

    /// A constant for a source of 512 bits, the lowest part first.
    pub(crate) fn constant_four(&mut self, four: [u128; 4]) -> Vm {
        let known = self.constants.windows(4).position(|known| known == four);
        let index = known.unwrap_or_else(|| {
            self.constants.extend(four);
            self.constants.len() - 4
        }) as u16;
        for pair in [index, index + 2] {
            if !self.pairs.contains(&pair) {
                self.pairs.push(pair);
            }
        }
        Vm::Constant(index)
    }

    /// A constant for [`Vm::Constant`]. The same value is kept once.
    pub(crate) fn constant(&mut self, value: u128) -> Vm {
        let known = self.constants.iter().position(|&known| known == value);
        let index = known.unwrap_or_else(|| {
            self.constants.push(value);
            self.constants.len() - 1
        });
        Vm::Constant(index as u16)
    }

    /// `to` = an address behind the unit's code, which [`Asm::table`] says.
    pub(crate) fn lea_here(&mut self, to: Gpr) -> Near {
        self.bytes(&[
            0x48 | (to.0 >> 3) << 2,
            0x8d,
            (to.0 & 7) << 3 | 5,
            0,
            0,
            0,
            0,
        ]);
        self.wrote(to);
        Near(self.code.len())
    }

    /// A table behind the unit's code: for each of these places its distance from the table, in 32 bits
    /// with a sign.
    pub(crate) fn table(&mut self, from: Near, places: Vec<u32>) {
        self.tables.push((from, places));
    }

    /// `ldmxcsr` and `stmxcsr`.
    pub(crate) fn load_mxcsr(&mut self, from: Mem) {
        self.legacy(Form::default(), &[ESCAPE, 0xae], 2, from.into());
        // It has the flags of FPSR.
        self.change();
    }

    pub(crate) fn store_mxcsr(&mut self, to: Mem) {
        self.legacy(Form::default(), &[ESCAPE, 0xae], 3, to.into());
        self.wrote_memory(to);
    }

    /// `reg` and `v` are vector or general registers, or an extension.
    fn vex(&mut self, op: Vop, reg: u8, v: u8, rm: Vm, immediate: u8) {
        #[cfg(debug_assertions)]
        self.may_raise(op);
        let high = match rm {
            Vm::Reg(register) => register.0,
            Vm::Mem(_) | Vm::Constant(_) => 0,
        };
        if let Vm::Constant(index) = rm {
            let pair = |index| self.pairs.contains(&index);
            let whole = !op.wide || is_half(op) || pair(index) && (!op.widest || pair(index + 2));
            debug_assert!(whole, "half a constant: {op:?}");
        }
        if (reg | v | high) >= 16 || !op.vex || op.masked.is_some() || op.widest {
            return self.evex(op, reg, v, rm, immediate);
        }
        let rm = self.vector_added(rm);
        let (x, b) = extension(rm);
        let prefix = u8::from(op.wide) << 2 | op.prefix;
        self.vex_prefix(prefix, op.map, op.w, reg, v, x, b);
        self.byte(op.opcode);
        self.vector_operand(reg, rm, immediate, true);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fields of one prefix, each a different one"
    )]
    fn vex_general(
        &mut self,
        prefix: u8,
        map: u8,
        opcode: u8,
        width: Width,
        reg: u8,
        v: u8,
        rm: Rm,
        immediate: u8,
    ) {
        let rm = match rm {
            Rm::Reg(register) => Vm::Reg(Xmm(register.0)),
            Rm::Mem(memory) => self.vector_added(Vm::Mem(memory)),
        };
        let (x, b) = extension(rm);
        self.vex_prefix(prefix, map, width == Width::B64, reg, v, x, b);
        self.byte(opcode);
        self.vector_operand(reg, rm, immediate, true);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fields of one prefix, each a different one"
    )]
    /// `prefix` with the length above it.
    fn vex_prefix(&mut self, prefix: u8, map: u8, w: bool, reg: u8, v: u8, x: u8, b: u8) {
        let r = (reg >> 3 ^ 1) << 7;
        let last = (!v & 15) << 3 | prefix;
        if x == 0 && b == 0 && map == 1 && !w {
            self.bytes(&[0xc5, r | last]);
        } else {
            self.bytes(&[
                0xc4,
                r | (x ^ 1) << 6 | (b ^ 1) << 5 | map,
                u8::from(w) << 7 | last,
            ]);
        }
    }

    /// [`Asm::added`] for vector instructions.
    fn vector_added(&mut self, rm: Vm) -> Vm {
        match rm {
            Vm::Mem(memory) if self.added.is_some() => Vm::Mem(self.added(memory)),
            _ => rm,
        }
    }

    /// The form that reaches registers 16 to 31, and 512 bits.
    fn evex(&mut self, op: Vop, reg: u8, v: u8, rm: Vm, immediate: u8) {
        #[cfg(debug_assertions)]
        self.may_raise(op);
        assert!(op.evex.is_some(), "no form for 32 registers: {op:?}");
        let rm = self.vector_added(rm);
        let (x, b) = match rm {
            Vm::Reg(register) => (register.0 >> 4 & 1, register.0 >> 3 & 1),
            Vm::Mem(_) | Vm::Constant(_) => extension(rm),
        };
        let not = |bit: u8| bit & 1 ^ 1;
        self.bytes(&[
            0x62,
            not(reg >> 3) << 7 | not(x) << 6 | not(b) << 5 | not(reg >> 4) << 4 | op.map,
            u8::from(op.evex == Some(true)) << 7 | (!v & 15) << 3 | 4 | op.prefix,
            u8::from(op.masked == Some(Off::Zero)) << 7
                | (u8::from(op.wide) + u8::from(op.widest)) << 5
                | not(v >> 4) << 3
                | (u8::from(op.masked.is_some()) * MASK),
            op.opcode,
        ]);
        // One byte would count in units of the operand's size.
        self.vector_operand(reg, rm, immediate, false);
    }

    fn vector_operand(&mut self, reg: u8, rm: Vm, immediate: u8, short: bool) {
        match rm {
            Vm::Reg(register) => self.byte(0xc0 | (reg & 7) << 3 | register.0 & 7),
            Vm::Mem(memory) => self.put(Self::operand(reg, memory, short)),
            Vm::Constant(index) => {
                self.byte((reg & 7) << 3 | 5);
                self.to_constants.push((self.position(), index, immediate));
                self.bytes(&[0; 4]);
            }
        }
    }

    // ------------------------------------------------------------------ the end

    /// The finished code, with its constants behind it, at a multiple of 16. Units are placed at
    /// multiples of 64, so that holds in memory too.
    pub(crate) fn finish(&mut self, buffers: &mut Buffers) -> Vec<u8> {
        let moves = &mut buffers.moves;
        self.shorten(moves);
        if !self.to_constants.is_empty() {
            self.code.resize(self.code.len().next_multiple_of(16), 0xcc);
            let start = self.code.len();
            for constant in &self.constants {
                self.code.extend_from_slice(&constant.to_le_bytes());
            }
            for &(at, index, immediate) in &self.to_constants {
                let at = moves.to(at) as usize;
                let end = at + 4 + usize::from(immediate);
                let distance = (start + usize::from(index) * 16 - end) as u32;
                self.code[at..at + 4].copy_from_slice(&distance.to_le_bytes());
            }
        }
        for (from, places) in take(&mut self.tables) {
            self.code.resize(self.code.len().next_multiple_of(4), 0xcc);
            let start = self.position();
            self.aim(Near(moves.to(from.end()) as usize), start);
            for place in places {
                let distance = moves.to(place).wrapping_sub(start);
                self.code.extend_from_slice(&distance.to_le_bytes());
            }
        }
        buffers.constants = emptied(take(&mut self.constants));
        buffers.to_constants = emptied(take(&mut self.to_constants));
        buffers.loose = emptied(take(&mut self.loose));
        take(&mut self.code)
    }
}

/// Whether an instruction for 256 bits reads 128 of memory.
fn is_half(op: Vop) -> bool {
    op.map == 2 && matches!(op.opcode, 0x20..=0x35)
        || op.map == 3 && matches!(op.opcode, 0x38 | 0x39)
}

/// The third bits of index and base.
fn extension(rm: Vm) -> (u8, u8) {
    match rm {
        Vm::Reg(register) => (0, register.0 >> 3 & 1),
        Vm::Mem(memory) => (
            memory.index.map_or(0, |(index, _)| index.0 >> 3),
            memory.base.0 >> 3,
        ),
        Vm::Constant(_) => (0, 0),
    }
}

/// The form of a move or conversion for a general register of this width.
fn widened(op: Vop, width: Width) -> Vop {
    let w = width == Width::B64;
    Vop {
        w,
        evex: op.evex.map(|_| w),
        ..op
    }
}

#[cfg(test)]
mod tests;
