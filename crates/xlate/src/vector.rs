//! What every emitter of vector instructions works with: where an ARM vector register is, and how a
//! result gets there.
//!
//! An emitter reads its sources where they are, in a host register or in the vCPU, works in the three
//! scratch registers, and writes the destination last, since that may be one of the sources.

mod arithmetic;
mod hash;
mod lanes;
mod memory;
mod multiply;
mod pairs;
pub(crate) mod rounds;
mod saturate;
mod shift;
mod sums;
mod together;

use a64::{Lanes, Size, V};

use crate::asm::{Mem, Off, Vm, Vop, Xmm};
use crate::emit::Emitter;
use crate::lone::Lows;
use crate::memory::above;
use crate::vop::*;

/// A shift by an immediate: the opcode, and its extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ByImmediate(Vop, u8);

/// An instruction for each size of element.
pub(crate) type Sizes = [Vop; 4];

pub(crate) const PADD: Sizes = [VPADDB, VPADDW, VPADDD, VPADDQ];
pub(crate) const PSUB: Sizes = [VPSUBB, VPSUBW, VPSUBD, VPSUBQ];
pub(crate) const PCMPEQ: Sizes = [VPCMPEQB, VPCMPEQW, VPCMPEQD, VPCMPEQQ];
pub(crate) const PCMPGT: Sizes = [VPCMPGTB, VPCMPGTW, VPCMPGTD, VPCMPGTQ];
// The last of each of these is AVX-512's.
const PMAXS: Sizes = [VPMAXSB, VPMAXSW, VPMAXSD, VPMAXSQ];
const PMAXU: Sizes = [VPMAXUB, VPMAXUW, VPMAXUD, VPMAXUQ];
const PMINU: Sizes = [VPMINUB, VPMINUW, VPMINUD, VPMINUQ];
const PABS: Sizes = [VPABSB, VPABSW, VPABSD, VPABSQ];
const PMINS: [Vop; 3] = [VPMINSB, VPMINSW, VPMINSD];
const PUNPCKL: Sizes = [VPUNPCKLBW, VPUNPCKLWD, VPUNPCKLDQ, VPUNPCKLQDQ];
const PUNPCKH: Sizes = [VPUNPCKHBW, VPUNPCKHWD, VPUNPCKHDQ, VPUNPCKHQDQ];
const PBROADCAST: Sizes = [VPBROADCASTB, VPBROADCASTW, VPBROADCASTD, VPBROADCASTQ];
// There are no shifts of bytes: those of words, whose user sees to the bits that change bytes.
pub(crate) const PSLL: [ByImmediate; 4] = [SLLW, SLLW, SLLD, SLLQ];
pub(crate) const PSRL: [ByImmediate; 4] = [SRLW, SRLW, SRLD, SRLQ];
/// The last one is AVX-512's.
pub(crate) const PSRA: [ByImmediate; 4] = [SRAW, SRAW, SRAD, SRAQ];

const SLLW: ByImmediate = ByImmediate(VPSLLW_6, 6);
pub(crate) const SLLD: ByImmediate = ByImmediate(VPSLLD_6, 6);
pub(crate) const SLLQ: ByImmediate = ByImmediate(VPSLLQ_6, 6);
const SRLW: ByImmediate = ByImmediate(VPSRLW_2, 2);
pub(crate) const SRLD: ByImmediate = ByImmediate(VPSRLD_2, 2);
pub(crate) const SRLQ: ByImmediate = ByImmediate(VPSRLQ_2, 2);
const SRAW: ByImmediate = ByImmediate(VPSRAW_4, 4);
pub(crate) const SRAD: ByImmediate = ByImmediate(VPSRAD_4, 4);
const SRAQ: ByImmediate = ByImmediate(VPSRAQ_4, 4);
/// Of all 16 bytes, by bytes.
pub(crate) const SRLDQ: ByImmediate = ByImmediate(VPSRLDQ_3, 3);
const SLLDQ: ByImmediate = ByImmediate(VPSLLDQ_7, 7);

impl ByImmediate {
    pub(crate) const fn wide_if(self, wide: bool) -> ByImmediate {
        ByImmediate(self.0.wide_if(wide), self.1)
    }
}

/// The instruction for elements of this size.
pub(crate) fn of<T: Copy, const N: usize>(table: [T; N], esz: Size) -> T {
    table[esz as usize]
}

/// The next larger size.
pub(crate) fn wider(esz: Size) -> Size {
    Size::of(esz.log2() + 1)
}

/// The sign bit of an element.
pub(crate) fn sign(esz: Size) -> u64 {
    1 << (esz.bits() - 1)
}

/// All bits of an element.
pub(crate) fn ones(esz: Size) -> u64 {
    !0 >> (64 - esz.bits())
}

/// `value` in every element.
pub(crate) fn splat(esz: Size, value: u64) -> u128 {
    let value = u128::from(value & ones(esz));
    (0..128)
        .step_by(esz.bits() as usize)
        .fold(0, |all, at| all | value << at)
}

/// A mask for `VPSHUFB`: to each byte `i` the byte `from(i)`, and 0 from 0x80 on.
pub(crate) fn shuffle(from: impl Fn(u8) -> u8) -> u128 {
    u128::from_le_bytes(core::array::from_fn(|i| from(i as u8)))
}

/// `shuffle`'s value for a byte that becomes 0.
pub(crate) const ZERO: u8 = 0x80;

/// Ones in the lanes that an operation covers.
fn covered(lanes: Lanes, esz: Size) -> u128 {
    match lanes {
        Lanes::Full => !0,
        Lanes::Low => u128::from(!0u64),
        Lanes::One => u128::from(ones(esz)),
    }
}

/// What is known of the vector registers: which are zero from some bit on, a bit for each, which are equal,
/// and what the scratch registers still have. It holds inside a straight run of code: whoever enters it
/// elsewhere may bring anything.
///
/// Whoever is told that something is known counts on it: [`Emitter::counted_on`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Zeros {
    from_32: u32,
    from_64: u32,
    /// Of these, those that are so by all the ways to the last place where some meet, and not written since.
    met: Lows,
    /// Two registers with the same value: the last copy that was made, if neither has changed.
    same: Option<(V, V)>,
    /// The state of SHA-256 in these two, abcd and efgh, is in the second and the third scratch register as
    /// x86 wants it, while [`crate::asm::Asm::scratch_writes`] is this.
    rounds: Option<([V; 2], [u32; 2])>,
    /// The second scratch register has this lane of a register in these lanes, while the first number of
    /// [`crate::asm::Asm::scratch_writes`] is this.
    spread: Option<(Spread, u32)>,
    /// For each register, which of its lanes are known to be no NaN: a bit for each S, and above them one
    /// for each D. Known from a comparison for less, which traps for a quiet NaN as for a signaling one, and
    /// from there on for a result whose operands are all known: only an invalid operation makes a NaN of
    /// numbers, and that traps. After a trap the runtime goes on in a new unit, which knows nothing.
    numbers: [u8; 32],
    /// The upper halves of the CPU's registers 0 to 15 are clear, while [`crate::asm::Asm::halves_writes`] is this.
    clear: Option<u32>,
}

/// A lane of a register in all of some lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spread {
    pub(crate) from: V,
    pub(crate) lane: u8,
    pub(crate) esz: Size,
    pub(crate) lanes: Lanes,
}

impl Zeros {
    /// Where ways meet of which this is known, or nothing.
    pub(crate) fn where_ways_meet(low: Option<&Lows>) -> Zeros {
        let met = low.copied().unwrap_or_default();
        Zeros {
            from_32: met[0],
            from_64: met[1],
            met,
            ..Zeros::default()
        }
    }

    /// Asked for each row, so it takes the bytes of `numbers` eight at a time.
    pub(crate) fn is_any(&self) -> bool {
        let Zeros {
            // `Unit::low` tells of these.
            from_32: _,
            from_64: _,
            met: _,
            same,
            rounds,
            spread,
            numbers,
            clear,
        } = self;
        let numbers = numbers.as_chunks::<8>().0;
        let numbers = numbers
            .iter()
            .fold(0, |all, &of| all | u64::from_ne_bytes(of));
        numbers != 0 || same.is_some() || rounds.is_some() || spread.is_some() || clear.is_some()
    }
}

/// The bits of [`Zeros::numbers`] for these lanes, S or D.
pub(crate) const fn number_bits(lanes: Lanes, esz: Size) -> u8 {
    match (lanes, esz) {
        (Lanes::One, Size::S) => 1,
        (Lanes::Low, Size::S) => 3,
        (Lanes::Full, Size::S) => 15,
        (Lanes::Full, _) => 0x30,
        _ => 0x10,
    }
}

impl Emitter<'_> {
    /// The vector registers that are free inside one ARM instruction.
    pub(crate) fn vector_scratch(&self) -> [Xmm; 3] {
        self.plan.vector_scratch().map(Xmm)
    }

    /// A vector register as an operand: where it is.
    pub(crate) fn vector_operand(&self, register: V) -> Vm {
        self.vector_home(register)
            .map_or(Vm::Mem(Self::vector_slot(register)), Vm::Reg)
    }

    /// A host register with the value: its home, not to be written, or `scratch`.
    pub(crate) fn vector_read(&mut self, register: V, scratch: Xmm) -> Xmm {
        self.vector_home(register).unwrap_or_else(|| {
            self.asm.vector_load(scratch, Self::vector_slot(register));
            scratch
        })
    }

    /// The same for a source of which the lowest `size` count. What is above them is zero if they come
    /// from the vCPU, and else whatever it is.
    pub(crate) fn vector_read_low(&mut self, register: V, size: Size, scratch: Xmm) -> Xmm {
        let load = match size {
            Size::S => VMOVD,
            Size::D => VMOVQ,
            _ => return self.vector_read(register, scratch),
        };
        self.vector_home(register).unwrap_or_else(|| {
            let slot = Self::vector_slot(register);
            self.asm.vector(load, scratch, Xmm(0), slot);
            scratch
        })
    }

    /// Something is known or not. If so, the code that comes counts on it.
    fn counted_on(&self, known: bool) -> bool {
        if known {
            self.count_on_known();
        }
        known
    }

    /// Whether all bits from `size` on, S or D, are known to be zero.
    pub(crate) fn vector_is_low(&self, register: V, size: Size) -> bool {
        let Zeros {
            from_32,
            from_64,
            met,
            ..
        } = self.zeros;
        let (known, met, from) = match size {
            Size::S => (from_32, met[0], 0),
            Size::D => (from_64, met[1], 1),
            _ => return false,
        };
        let bit = 1 << register.0;
        if met & bit != 0 {
            self.count_on_ways(register, from);
            return true;
        }
        if known & bit != 0 {
            self.count_on_cleared(register, from);
        }
        known & bit != 0
    }

    /// From here on `to`, which was just written, has all that `from` has.
    pub(crate) fn vector_is_copy(&mut self, to: V, from: V) {
        self.zeros.numbers[usize::from(to.0)] = self.zeros.numbers[usize::from(from.0)];
        self.zeros.same = Some((to, from));
    }

    /// From here on the last two scratch registers have the state of SHA-256 that is in these, as
    /// ABEF and CDGH.
    pub(crate) fn vector_rounds_are(&mut self, state: [V; 2]) {
        self.zeros.rounds = Some((state, self.asm.scratch_writes()));
    }

    /// Other code may run in between that uses the scratch registers.
    pub(crate) fn vector_scratch_is_gone(&mut self) {
        self.zeros.rounds = None;
        self.zeros.spread = None;
    }

    /// From here on the second scratch register has this.
    pub(crate) fn vector_spread_is(&mut self, spread: Spread) {
        self.zeros.spread = Some((spread, self.asm.scratch_writes()[0]));
    }

    /// Whether it still has it.
    pub(crate) fn vector_has_spread(&self, spread: Spread) -> bool {
        self.counted_on(self.zeros.spread == Some((spread, self.asm.scratch_writes()[0])))
    }

    /// Whether they still have it.
    pub(crate) fn vector_has_rounds(&self, state: [V; 2]) -> bool {
        self.counted_on(self.zeros.rounds == Some((state, self.asm.scratch_writes())))
    }

    /// Sees to it that the upper halves of the CPU's registers are clear.
    ///
    /// SHA's instructions have no VEX form. On Intel's large cores each change between one that has none and one with a
    /// VEX prefix takes about 80 ns, from the first instruction that writes 256 bits, be they zeros, up to a
    /// `vzeroupper` (measured on a 13th-generation Core).
    pub(crate) fn vector_halves_are_clear(&mut self) {
        let writes = Some(self.asm.halves_writes());
        if self.zeros.clear != writes {
            self.asm.clear_halves();
            self.zeros.clear = writes;
        } else {
            self.count_on_known();
        }
    }

    /// A way that may come back leads out here, to code that does with them what it likes.
    pub(crate) fn vector_halves_may_be_written(&mut self) {
        self.zeros.clear = None;
    }

    /// Whether these lanes, of [`number_bits`], are known to be no NaN.
    pub(crate) fn vector_has_numbers(&self, register: V, bits: u8) -> bool {
        self.counted_on(self.zeros.numbers[usize::from(register.0)] & bits == bits)
    }

    /// From here on they are.
    pub(crate) fn vector_numbers_are(&mut self, register: V, bits: u8) {
        self.zeros.numbers[usize::from(register.0)] |= bits;
    }

    /// Whether two registers are known to be equal.
    pub(crate) fn vector_are_same(&self, a: V, b: V) -> bool {
        let known = |(c, d)| (a, b) == (c, d) || (b, a) == (c, d);
        a == b || self.counted_on(self.zeros.same.is_some_and(known))
    }

    /// Where to put a new value: the register's home, or `scratch`. [`Emitter::vector_write`] ends it.
    pub(crate) fn vector_dest(&self, register: V, scratch: Xmm) -> Xmm {
        self.vector_home(register).unwrap_or(scratch)
    }

    /// The register = all 128 bits of `from`.
    pub(crate) fn vector_write(&mut self, register: V, from: Xmm) {
        self.vector_write_low(register, Size::Q, from);
    }

    /// The same where the bits of `from` are zero from `size` on.
    pub(crate) fn vector_write_low(&mut self, register: V, size: Size, from: Xmm) {
        match self.vector_home(register) {
            Some(home) => self.asm.vector_copy(home, from),
            None => self.asm.vector_store_all(Self::vector_slot(register), from),
        }
        self.vector_is_now(register, size);
    }

    /// The register's home has been changed; its bits are zero from `size` on.
    pub(crate) fn vector_is_now(&mut self, register: V, size: Size) {
        self.writes(register);
        let bit = 1 << register.0;
        let same = |(a, b): &(V, V)| register != *a && register != *b;
        self.zeros.same = self.zeros.same.filter(same);
        let kept = |(state, _): &([V; 2], [u32; 2])| !state.contains(&register);
        self.zeros.rounds = self.zeros.rounds.filter(kept);
        let kept = |(spread, _): &(Spread, u32)| spread.from != register;
        self.zeros.spread = self.zeros.spread.filter(kept);
        self.zeros.numbers[usize::from(register.0)] = 0;
        self.zeros.from_32 &= !bit;
        self.zeros.from_64 &= !bit;
        self.zeros.met = self.zeros.met.map(|met| met & !bit);
        if size <= Size::S {
            self.zeros.from_32 |= bit;
        }
        if size <= Size::D {
            self.zeros.from_64 |= bit;
        }
    }

    /// The register = the lowest `size` of `from`, S, D or Q, and zeros. May change `from`.
    pub(crate) fn vector_end(&mut self, register: V, size: Size, from: Xmm) {
        let to = self.vector_dest(register, from);
        match size {
            Size::S => self.asm.vector_imm(VINSERTPS, to, from, from, 0b1110),
            Size::D => self.asm.vector(VMOVQ, to, Xmm(0), from),
            _ => return self.vector_write(register, from),
        }
        self.vector_write_low(register, size, to);
    }

    /// Whether the host has AVX-512, with all that [`state::Features::AVX512`] says.
    pub(crate) fn avx512(&self) -> bool {
        self.plan.features.has(state::Features::AVX512)
    }

    // ------------------------------------------------------------------ elements

    /// A part of a vector register that is in the vCPU, from its byte `at` on.
    pub(crate) fn vector_part(&self, register: V, at: u8) -> Option<Mem> {
        let slot = above(Self::vector_slot(register), at.into());
        self.vector_home(register).is_none().then_some(slot)
    }

    /// The operands of a commutative operation, with the one in the vCPU second.
    pub(crate) fn vector_either(&mut self, a: V, b: V, scratch: Xmm) -> (Xmm, Vm) {
        match (self.vector_home(a), self.vector_home(b)) {
            (None, Some(b)) => (b, self.vector_operand(a)),
            _ => (self.vector_read(a, scratch), self.vector_operand(b)),
        }
    }

    /// Where the last instruction may put its result: into the register's home if it covers all of it.
    pub(crate) fn vector_target(&self, register: V, lanes: Lanes, scratch: Xmm) -> Xmm {
        match lanes {
            Lanes::Full => self.vector_dest(register, scratch),
            Lanes::Low | Lanes::One => scratch,
        }
    }

    /// The register = the lanes of `from`, and zeros. May change `from`.
    pub(crate) fn vector_finish(&mut self, register: V, lanes: Lanes, esz: Size, from: Xmm) {
        match (lanes, esz) {
            (Lanes::Full, _) => self.vector_write(register, from),
            (Lanes::Low, _) => self.vector_end(register, Size::D, from),
            (Lanes::One, Size::B | Size::H) => {
                let to = self.vector_dest(register, from);
                let mask = self.asm.constant(covered(lanes, esz));
                self.asm.vector(VPAND, to, from, mask);
                self.vector_write_low(register, esz, to);
            }
            (Lanes::One, _) => self.vector_end(register, esz, from),
        }
    }

    // ------------------------------------------------------------------ instructions
    //
    // Thin layers over the assembler's, for what has no form for registers 16 to 31.

    pub(crate) fn vector1(&mut self, op: Vop, to: Xmm, from: impl Into<Vm>) {
        self.asm.vector(op, to, Xmm(0), from);
    }

    pub(crate) fn vector1_imm(&mut self, op: Vop, to: Xmm, from: impl Into<Vm>, value: u8) {
        self.asm.vector_imm(op, to, Xmm(0), from, value);
    }

    pub(crate) fn vector_shift(&mut self, op: ByImmediate, to: Xmm, from: Xmm, by: u8) {
        self.asm.vector_shift(op.0, op.1, to, from, by);
    }

    /// Ones where `a` and `b` are equal, or `a` is greater: one of [`PCMPEQ`] and [`PCMPGT`].
    pub(crate) fn vector_compare(
        &mut self,
        table: Sizes,
        esz: Size,
        to: Xmm,
        a: Xmm,
        b: impl Into<Vm>,
    ) {
        let (op, b) = (of(table, esz), b.into());
        let high = matches!(b, Vm::Reg(b) if b.0 >= 16);
        if to.0 | a.0 < 16 && !high {
            return self.asm.vector(op, to, a, b);
        }
        self.asm.vector_mask(op.into_mask(esz == Size::D), a, b);
        self.vector_from_mask(esz, to);
    }

    /// Ones in the lanes whose bit in the mask register is set.
    pub(crate) fn vector_from_mask(&mut self, esz: Size, to: Xmm) {
        let op = of([VPMOVM2B, VPMOVM2W, VPMOVM2D, VPMOVM2Q], esz);
        self.asm.vector_from_mask(op, to);
    }

    /// `to` = `b` where the top bit of `mask`'s element is set, and else `a`. `mask` is a scratch
    /// register. AVX2 has it for all sizes but H: there, `mask` is ones or zeros, and this is for B.
    pub(crate) fn vector_blend(&mut self, esz: Size, to: Xmm, a: Xmm, b: impl Into<Vm>, mask: Xmm) {
        let b = b.into();
        let high = matches!(b, Vm::Reg(b) if b.0 >= 16);
        if to.0 | a.0 < 16 && !high && esz != Size::H {
            let op = of([VPBLENDVB, VPBLENDVB, VBLENDVPS, VBLENDVPD], esz);
            return self.asm.vector_imm(op, to, a, b, mask.0 << 4);
        }
        let to_mask = of([VPMOVB2M, VPMOVW2M, VPMOVD2M, VPMOVQ2M], esz);
        self.asm.vector_mask(to_mask, Xmm(0), mask);
        let blend = of([VPBLENDMB, VPBLENDMW, VPBLENDMD, VPBLENDMQ], esz);
        self.asm.vector(blend.masked(Off::Stays), to, a, b);
    }

    /// The first of each two elements of 32 bits from `a` and then from `b` in `to`, and the second in `a`: what VPHADDD and VHADDPS add,
    /// which are microcode on Intel's small cores and no quicker elsewhere. `wide`: so in each half of 256 bits.
    pub(crate) fn each_second_of(&mut self, wide: bool, to: Xmm, a: Xmm, b: Xmm) {
        let shuffle = VSHUFPS.wide_if(wide);
        self.asm.vector_imm(shuffle, to, a, b, 0b10_00_10_00);
        self.asm.vector_imm(shuffle, a, a, b, 0b11_01_11_01);
    }

    /// `to = from ^ value`.
    pub(crate) fn vector_flip(&mut self, to: Xmm, from: Vm, value: u128) {
        let value = self.asm.constant(value);
        match from {
            Vm::Reg(from) => self.asm.vector(VPXOR, to, from, value),
            from => {
                self.vector1(VMOVDQA, to, value);
                self.asm.vector(VPXOR, to, to, from);
            }
        }
    }

    /// `to = from & value`.
    pub(crate) fn vector_keep(&mut self, to: Xmm, from: Vm, value: u128) {
        let value = self.asm.constant(value);
        match from {
            Vm::Reg(from) => self.asm.vector(VPAND, to, from, value),
            from => {
                self.vector1(VMOVDQA, to, value);
                self.asm.vector(VPAND, to, to, from);
            }
        }
    }

    /// `to` = a constant.
    pub(crate) fn vector_set(&mut self, to: Xmm, value: u128) {
        match value {
            0 => self.asm.vector(VPXOR, to, to, to),
            // On AVX-512's registers a comparison goes the long way.
            u128::MAX if to.0 < 16 => self.asm.vector(VPCMPEQD, to, to, to),
            _ => {
                let value = self.asm.constant(value);
                self.vector1(VMOVDQA, to, value);
            }
        }
    }
}
