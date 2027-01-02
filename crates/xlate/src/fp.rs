//! Scalar floating point.
//!
//! x86 rounds as ARM does, so the ordinary case is x86's instruction for it. Where the answer is another
//! one, the CPU traps and the runtime does the instruction (docs/interfaces/host.md, section 6): for a
//! signaling NaN, an invalid operation, and, with FPCR.FZ set, for denormal numbers. This asks two
//! things of the code here. What may trap comes before the destination is written, which may be a source
//! too. And where ARM looks at an operand that x86 passes over, an instruction is added that looks.
//!
//! With FPCR.FZ set, x86's own modes for denormal numbers may be on or off, as FPSR says: then such a number is zero
//! for each x86 instruction, and nothing traps. That is what ARM does with operands and results of its instructions, but not
//! with what lies between them. So where an ARM instruction takes several of x86's, none before the last may have a denormal
//! result, or it is tested for. By that rule FRSQRTS, whose first step halves an operand, and FCVT of a double to a half,
//! which goes by way of a single, test; FJCVTZS compares with the operand's own bits, as ARM does. In all the
//! others what lies between is an integer or its fraction, a product or sum of halves as singles or doubles, or has an MXCSR of
//! its own (`products`), and none of these is a denormal number.
//!
//! What x86 says nothing about is tested for: `Emitter::rare_if` leaves it to the runtime. In FPCR's
//! default state that is only numbers too large for a rounding, and those at the end of the integers.
//!
//! Numbers that no integer is near enough to are tested for too, though x86 traps for them, and
//! converted off the main way: some programs do that all the time.
//!
//! The rest of the destination register becomes zero. x86 takes those bits from the first source, so an
//! instruction whose first source is known to be zero there needs nothing more.

#[cfg(all(test, target_arch = "x86_64"))]
mod tests;

mod estimates;
mod halves;
mod lanes;
mod nans;
mod products;

use a64::{
    Cond, Fp1Op, Fp2Op, Fp3Op, Inst, Lanes, Reg, Round, Size, V, V2Op, V3Op, VAcrossOp, decode,
};
use state::Flags;
use unit::Ctx;

use self::lanes::{ADD, DIV, Float, MUL, SUB, Shape};
use crate::asm::{Alu, Cc, Count, Gpr, Mem, RAX, RCX, RDX, Rm, Shift, Short, Vm, Vop, Width, Xmm};
use crate::emit::{Done, Emitter, Form, Test, Uncovered};
use crate::integer::holds;
use crate::vector::number_bits;
use crate::vop::*;

/// The immediates of `VROUNDSD`: the first three tell of an inexact result.
const TO_EVEN: u8 = 0;
const DOWN: u8 = 1;
const UP: u8 = 2;
const AS_MXCSR: u8 = 4;
/// Added: it doesn't tell.
const QUIET: u8 = 8;
const TO_ZERO: u8 = 3 | QUIET;

/// `ax` with EFLAGS as [`Form::Compare`] in `ah`, that stand for NZCV in all bits of `live`, if a comparison may leave such ones.
fn as_compared(nzcv: u8, live: u8, swapped: bool) -> Option<u32> {
    const CF: u32 = 1;
    const PF: u32 = 1 << 2;
    const ZF: u32 = 1 << 6;
    let (less, greater) = if swapped { (0, CF) } else { (CF, 0) };
    let results = [
        (0b1000, less),
        (0b0110, ZF),
        (0b0010, greater),
        (0b0011, ZF | PF | CF),
    ];
    let one = results.iter().find(|(its, _)| (its ^ nzcv) & live == 0);
    one.map(|(_, eflags)| eflags << 8)
}

/// Whether one test does for one of these conditions, a bit for each, behind a comparison with its operands exchanged, and two without.
/// For GE and GT, and their inverses, it is the other way round.
fn is_swapped(conditions: u16) -> bool {
    use Cond::{Cc, Cs, Hi, Ls, Mi, Pl};
    let swapped = [Cs, Cc, Mi, Pl, Hi, Ls];
    swapped
        .iter()
        .any(|&cond| conditions >> cond as u16 & 1 != 0)
}

/// The instruction for S or for D.
fn by(size: Size, single: Vop, double: Vop) -> Vop {
    if size == Size::D { double } else { single }
}

/// The bits of 2 to the power of `exponent`, S or D.
const fn power(size: Size, exponent: i32) -> u64 {
    match size {
        Size::D => ((1023 + exponent) as u64) << 52,
        _ => ((127 + exponent) as u64) << 23,
    }
}

/// The upper 32 bits of that, or all.
const fn power_top(size: Size, exponent: i32) -> u32 {
    match size {
        Size::D => (power(size, exponent) >> 32) as u32,
        _ => power(size, exponent) as u32,
    }
}

const fn sign(size: Size) -> u128 {
    1 << (size.bits() - 1)
}

const fn width(sf: bool) -> Width {
    if sf { Width::B64 } else { Width::B32 }
}

/// Whether a unit does the instruction `word` by itself for all operands, or for more of them, once it has met some that it didn't: a
/// quotient of zeros, a step to one or to a root, of zero and infinity, the root of a negative number, a NaN, or a number too large for an
/// integer.
#[must_use]
pub fn learns(word: u32) -> bool {
    let size = match decode(word) {
        Inst::Fp2 { size, .. }
        | Inst::Fp1 {
            op: Fp1Op::Sqrt,
            size,
            ..
        }
        | Inst::Fp3 { size, .. }
        | Inst::Fcmp {
            signal: true, size, ..
        }
        | Inst::FcmpZero {
            signal: true, size, ..
        }
        | Inst::Fccmp {
            signal: true, size, ..
        } => size,
        Inst::V3 { op, esz, .. } => {
            use V3Op::{
                Fabd, Facge, Facgt, Fadd, Fcmge, Fcmgt, Fdiv, Fmax, Fmaxnm, Fmin, Fminnm, Fmla,
                Fmls, Fmul, Frecps, Frsqrts, Fsub,
            };
            if !matches!(
                op,
                Fabd | Fadd
                    | Fsub
                    | Fmul
                    | Fdiv
                    | Facge
                    | Facgt
                    | Fcmge
                    | Fcmgt
                    | Fmax
                    | Fmaxnm
                    | Fmin
                    | Fminnm
                    | Fmla
                    | Fmls
                    | Frecps
                    | Frsqrts
            ) {
                return false;
            }
            esz
        }
        Inst::VElem {
            op: V3Op::Fmul | V3Op::Fmla | V3Op::Fmls,
            esz,
            ..
        }
        | Inst::V2 {
            op: V2Op::Fcmge | V2Op::Fcmgt | V2Op::Fcmle | V2Op::Fcmlt | V2Op::Fsqrt,
            esz,
            ..
        } => esz,
        Inst::V2 {
            op: V2Op::Fcvtzs | V2Op::Fcvtns | V2Op::Fcvtms | V2Op::Fcvtps,
            esz,
            lanes,
            ..
        } if esz != Size::D || lanes == Lanes::One => esz,
        _ => return false,
    };
    size != Size::H
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn scalar_float(&mut self, inst: &Inst) -> Done {
        // Halves of another format, or of which the denormal ones are zero.
        let halves = !self.ctx.has(Ctx::FP_HALF);
        match *inst {
            Inst::Fp1 { op, size, vd, vn }
                if matches!(op, Fp1Op::Mov | Fp1Op::Abs | Fp1Op::Neg) =>
            {
                self.move_float(op, size, vd, vn);
            }
            Inst::FmovToGp {
                size, top, rd, vn, ..
            } => self.float_to_general(size, top, rd, vn),
            Inst::FmovFromGp {
                size, top, vd, rn, ..
            } => {
                if top || !self.count_ones(size, vd, rn) {
                    self.general_to_float(size, top, vd, rn);
                }
            }
            Inst::FmovImm { size, vd, bits } => {
                let to = self.vector_dest(vd, self.vector_scratch()[0]);
                let bits = self.asm.constant(bits.into());
                self.asm.vector(VMOVAPS, to, Xmm(0), bits);
                self.vector_write_low(vd, size, to);
            }
            Inst::Fcsel {
                size,
                vd,
                vn,
                vm,
                cond,
            } => self.select_float(size, vd, vn, vm, cond),

            Inst::Fp1 { size: Size::H, .. }
            | Inst::Fp2 { size: Size::H, .. }
            | Inst::Fp3 { size: Size::H, .. }
            | Inst::Fcvt { from: Size::H, .. }
            | Inst::Fcvt { to: Size::H, .. }
            | Inst::FpToInt { size: Size::H, .. }
            | Inst::IntToFp { size: Size::H, .. }
                if !halves =>
            {
                self.operate();
            }
            Inst::Fcmp { size: Size::H, .. }
            | Inst::FcmpZero { size: Size::H, .. }
            | Inst::Fccmp { size: Size::H, .. }
                if !halves =>
            {
                self.operate();
                self.flags_are_saved();
            }

            Inst::Fp1 { op, size, vd, vn } => match op {
                Fp1Op::Sqrt => self.root(size, vd, vn),
                Fp1Op::RintA => self.round_away(size, vd, vn),
                Fp1Op::Rint32Z => self.round_within(TO_ZERO & !QUIET, false, size, vd, vn),
                Fp1Op::Rint32X => self.round_within(AS_MXCSR, false, size, vd, vn),
                Fp1Op::Rint64Z => self.round_within(TO_ZERO & !QUIET, true, size, vd, vn),
                Fp1Op::Rint64X => self.round_within(AS_MXCSR, true, size, vd, vn),
                Fp1Op::RintN => self.round(TO_EVEN | QUIET, size, vd, vn),
                Fp1Op::RintM => self.round(DOWN | QUIET, size, vd, vn),
                Fp1Op::RintP => self.round(UP | QUIET, size, vd, vn),
                Fp1Op::RintZ => self.round(TO_ZERO, size, vd, vn),
                Fp1Op::RintX => self.round(AS_MXCSR, size, vd, vn),
                Fp1Op::RintI => self.round(AS_MXCSR | QUIET, size, vd, vn),
                Fp1Op::Mov | Fp1Op::Abs | Fp1Op::Neg => return Err(Uncovered),
            },
            Inst::Fp2 {
                op,
                size,
                vd,
                vn,
                vm,
            } => match op {
                Fp2Op::Add => self.arithmetic(ADD, size, vd, vn, vm),
                Fp2Op::Sub => self.arithmetic(SUB, size, vd, vn, vm),
                Fp2Op::Div => self.arithmetic(DIV, size, vd, vn, vm),
                Fp2Op::Mul => self.multiply(false, size, vd, vn, vm),
                Fp2Op::Nmul => self.multiply(true, size, vd, vn, vm),
                // A quiet NaN is an invalid operand for x86 here, so the two kinds are one.
                Fp2Op::Max | Fp2Op::MaxNm => {
                    self.extreme(true, op == Fp2Op::MaxNm, size, vd, [vn, vm]);
                }
                Fp2Op::Min | Fp2Op::MinNm => {
                    self.extreme(false, op == Fp2Op::MinNm, size, vd, [vn, vm]);
                }
            },
            Inst::Fp3 {
                op,
                size,
                vd,
                vn,
                vm,
                va,
            } => self.fused_multiply(op, size, vd, [vn, vm, va]),
            Inst::Fcvt { from, to, vd, vn } => self.convert_float(from, to, vd, vn)?,
            Inst::Bfcvt { .. } => self.brain_float(inst)?,
            Inst::Fcmp {
                signal,
                size,
                vn,
                vm,
            } => self.compare_float(signal, size, vn, Some(vm)),
            Inst::FcmpZero { signal, size, vn } => self.compare_float(signal, size, vn, None),
            Inst::Fccmp {
                signal,
                size,
                vn,
                vm,
                nzcv,
                cond,
            } => self.compare_float_if(cond, nzcv, signal, size, vn, vm),
            Inst::FpToInt {
                sf,
                signed,
                round,
                size,
                fbits,
                rd,
                vn,
            } => {
                if fbits != 0 {
                    self.convert_to_fixed(sf, signed, size, fbits, rd, vn);
                } else if signed {
                    self.convert_to_signed(sf, round, size, rd, vn);
                } else {
                    self.convert_to_unsigned(sf, round, size, rd, vn);
                }
            }
            Inst::IntToFp {
                size: Size::H,
                fbits: 1..,
                ..
            } => self.operate(),
            Inst::IntToFp {
                sf,
                signed,
                size,
                fbits,
                vd,
                rn,
            } => self.convert_integer(sf, signed, size, fbits, vd, rn),
            Inst::Fjcvtzs { rd, vn } => self.convert_to_low_integer(rd, vn),
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    // ------------------------------------------------------------------ operands and results

    fn flushes(&self) -> bool {
        self.ctx.has(Ctx::FP_FLUSH)
    }

    fn one_nan(&self) -> bool {
        self.ctx.has(Ctx::FP_ONE_NAN)
    }

    /// Whether what [`Emitter::vector_read_low`] gives has nothing but the number.
    fn is_clean(&self, register: V, size: Size) -> bool {
        self.vector_home(register).is_none() || self.vector_is_low(register, size)
    }

    fn zero(&mut self, register: Xmm) {
        self.asm.vector(VXORPS, register, register, register);
    }

    /// `to` = a half as a single, and nothing else that could trap.
    fn widen_half(&mut self, to: Xmm, from: V) {
        let from = self.vector_read(from, to);
        let mask = self.asm.constant(0xffff);
        self.asm.vector(VPAND, to, from, mask);
        self.asm.vector(VCVTPH2PS, to, Xmm(0), to);
    }

    /// The register = a single, with nothing beside it, rounded to a half.
    fn write_half(&mut self, vd: V, from: Xmm) {
        let to = self.vector_dest(vd, from);
        self.asm.vector_into(VCVTPS2PH, to, from, Some(AS_MXCSR));
        self.vector_write_low(vd, Size::H, to);
    }

    /// Tells of an underflow for singles that become halves next, as ARM looks for one before it rounds, and x86 after. What is
    /// below the least normal half and rounded up to it is one for x86 too if it is cut off. Overwrites `scratch`.
    fn tell_underflow(&mut self, wide: bool, scratch: Xmm, from: Xmm) {
        let narrow = VCVTPS2PH.wide_if(wide);
        self.asm
            .vector_into(narrow, scratch, from, Some(TO_ZERO & !QUIET));
    }

    /// The register = `value`, which is in a scratch register or already there.
    fn write_float(&mut self, vd: V, size: Size, value: Xmm, clean: bool) {
        if clean {
            self.vector_write_low(vd, size, value);
        } else {
            self.vector_end(vd, size, value);
        }
    }

    /// Sees to it that a NaN is the one that may come out, if there is only one: [`Emitter::check_lanes`]. `value` is a scratch register then.
    fn check_nan(&mut self, size: Size, value: Xmm) {
        self.check_lanes(Shape::one(size), value, false);
    }

    /// The same for a result that may be the smallest normal number.
    fn check_result(&mut self, size: Size, value: Xmm) {
        self.check_lanes(Shape::one(size), value, true);
    }

    /// Traps for a denormal operand where the instructions for the operation don't.
    fn look_at(&mut self, size: Size, value: Xmm) {
        if self.flushes() {
            self.asm
                .vector_flags(by(size, VUCOMISS, VUCOMISD), value, value);
        }
    }

    // ------------------------------------------------------------------ moves

    fn move_float(&mut self, op: Fp1Op, size: Size, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        let to = self.vector_dest(vd, t);
        let clean = size != Size::H && self.is_clean(vn, size);
        let n = self.vector_read_low(vn, size, to);
        let (mut value, mut clean) = (n, clean);
        if op == Fp1Op::Abs {
            let digits = self.asm.constant(sign(size) - 1);
            self.asm.vector(VANDPS, to, n, digits);
            (value, clean) = (to, true);
        } else if op == Fp1Op::Neg {
            let sign = self.asm.constant(sign(size));
            self.asm.vector(VXORPS, to, n, sign);
            value = to;
        }
        if clean {
            return self.vector_write_low(vd, size, value);
        }
        match size {
            Size::S => self.asm.vector_imm(VINSERTPS, to, value, value, 0b1110),
            Size::D => self.asm.vector(VMOVQ, to, Xmm(0), value),
            _ => {
                let mask = self.asm.constant(0xffff);
                self.asm.vector(VPAND, to, value, mask);
            }
        }
        self.vector_write_low(vd, size, to);
    }

    pub(crate) fn float_to_general(&mut self, size: Size, top: bool, rd: Reg, vn: V) {
        let to = self.dest(rd, RAX);
        match (self.vector_home(vn), size) {
            (Some(home), _) if top => self.asm.high_half(to, home),
            (Some(home), Size::D) => self.asm.low_half(to, home),
            (Some(home), _) => {
                self.asm.general_from_reg(VMOVD_STORE, Width::B32, to, home);
                if size == Size::H {
                    self.asm.zero_extend(Width::B16, to, to);
                }
            }
            (None, _) => {
                let slot = Self::vector_slot(vn);
                let slot = Mem {
                    disp: slot.disp + if top { 8 } else { 0 },
                    ..slot
                };
                match size {
                    Size::H => self.asm.zero_extend(Width::B16, to, slot),
                    _ => self.asm.mov(width(size == Size::D), to, slot),
                }
            }
        }
        self.write(rd, to);
    }

    fn general_to_float(&mut self, size: Size, top: bool, vd: V, rn: Reg) {
        let [t, ..] = self.vector_scratch();
        let to = self.vector_dest(vd, t);
        if top {
            let from = self.operand(rn, RAX);
            let old = self.vector_read(vd, to);
            self.asm.insert_high(old, from);
            return self.vector_write(vd, old);
        }
        if rn == Reg::ZR {
            self.zero(to);
        } else {
            let from = self.operand(rn, RAX);
            match size {
                Size::D => self.asm.low_from(to, from),
                Size::H => {
                    self.asm.zero_extend(Width::B16, RAX, from);
                    self.asm.vector_from(VMOVD, Width::B32, to, Xmm(0), RAX);
                }
                _ => self.asm.vector_from(VMOVD, Width::B32, to, Xmm(0), from),
            }
        }
        self.vector_write_low(vd, size, to);
    }

    /// FMOV, CNT, ADDV or UADDLV, and FMOV back: how code counts the ones of a general register, as few of ARM's CPUs do that by one
    /// instruction. The CPU's does. Each of them writes over what the one before has made. False, and nothing is done, if that is not
    /// what comes.
    fn count_ones(&mut self, size: Size, v: V, rn: Reg) -> bool {
        let counted = matches!(
            self.next(),
            Some(Inst::V2 { op: V2Op::Cnt, lanes: Lanes::Low, vd, vn, .. }) if (vd, vn) == (v, v)
        );
        let sum = counted.then(|| self.ahead(1)).flatten();
        let added = matches!(
            sum,
            Some((Inst::VAcross { op: VAcrossOp::Addv | VAcrossOp::Uaddlv, esz: Size::B, q: false, vd, vn }, _))
                if (vd, vn) == (v, v)
        );
        let back = added.then(|| self.ahead(2)).flatten();
        let Some((
            Inst::FmovToGp {
                size: Size::S | Size::D,
                top: false,
                rd,
                vn,
                ..
            },
            _,
        )) = back
        else {
            return false;
        };
        if vn != v || rn == Reg::ZR || size == Size::H {
            return false;
        }
        for _ in 0..3 {
            self.fuse();
        }
        let from = self.operand(rn, RAX);
        let to = self.dest(rd, RAX);
        self.asm
            .count(width(size == Size::D), Count::Ones, to, from);
        let [t, ..] = self.vector_scratch();
        let vector = self.vector_dest(v, t);
        self.asm.vector_from(VMOVD, Width::B32, vector, Xmm(0), to);
        self.vector_write_low(v, Size::S, vector);
        self.write(rd, to);
        true
    }

    fn select_float(&mut self, size: Size, vd: V, vn: V, vm: V, cond: Cond) {
        let [t, ..] = self.vector_scratch();
        let test = self.test(cond);
        let w = width(size == Size::D);
        let mut read = |register, scratch| match self.vector_home(register) {
            Some(home) if size == Size::D => {
                self.asm.low_half(scratch, home);
                Rm::Reg(scratch)
            }
            Some(home) => {
                self.asm.general_from_reg(VMOVD_STORE, w, scratch, home);
                Rm::Reg(scratch)
            }
            None => Rm::Mem(Self::vector_slot(register)),
        };
        let (n, m) = (read(vn, RAX), read(vm, RCX));
        if n != Rm::Reg(RAX) {
            self.asm.mov(w, RAX, n);
        }
        self.move_if(w, test.not(), RAX, m);
        let to = self.vector_dest(vd, t);
        match size {
            Size::D => self.asm.low_from(to, RAX),
            _ => {
                if size == Size::H {
                    self.asm.zero_extend(Width::B16, RAX, RAX);
                }
                self.asm.vector_from(VMOVD, w, to, Xmm(0), RAX);
            }
        }
        self.vector_write_low(vd, size, to);
    }

    // ------------------------------------------------------------------ arithmetic

    /// Where a result can go that needs no check: to its register, if nothing comes with it.
    fn result(&self, vd: V, direct: bool) -> Xmm {
        let [t, ..] = self.vector_scratch();
        if direct { self.vector_dest(vd, t) } else { t }
    }

    fn arithmetic(&mut self, op: Float, size: Size, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        let one = Shape::one(size);
        if size == Size::H {
            self.widen_half(t, vn);
            self.widen_half(u, vm);
            self.asm.vector(Shape::one(Size::S).of(op), t, t, u);
            self.check_nan(Size::S, t);
            return self.write_half(vd, t);
        }
        let clean = self.is_clean(vn, size);
        let n = self.vector_read_low(vn, size, t);
        let m = self.vector_operand(vm);
        if self.is_again() {
            self.look_at_operands(one, n, m);
            self.calculate_any(op, one, n, m);
            self.settle_nans(one, t, false);
            return self.write_float(vd, size, t, false);
        }
        // JavaScriptCore divides zero by zero some 7,000 times a second in a page that makes functions, always at the same place.
        let learnt = self.has_met(self.word());
        if learnt {
            self.look_for_invalid(op, one, n, m);
        }
        let to = self.result(vd, clean && !self.one_nan());
        self.asm.vector(one.of(op), to, n, m);
        self.check_nan(size, to);
        let known = [vn, vm].map(|v| self.vector_has_numbers(v, number_bits(Lanes::One, size)));
        self.write_float(vd, size, to, clean);
        self.numbers_from_one(known == [true; 2] && !learnt, size, vd);
    }

    fn multiply(&mut self, negate: bool, size: Size, vd: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        if size == Size::H {
            self.widen_half(t, vn);
            self.widen_half(u, vm);
            self.asm.vector(VMULSS, t, t, u);
            self.check_nan(Size::S, t);
            if negate {
                // After it is rounded, and that depends on the sign.
                self.asm.vector_into(VCVTPS2PH, t, t, Some(AS_MXCSR));
                let sign = self.asm.constant(sign(size));
                let to = self.vector_dest(vd, t);
                self.asm.vector(VPXOR, to, t, sign);
                return self.vector_write_low(vd, size, to);
            }
            return self.write_half(vd, t);
        }
        let clean = self.is_clean(vn, size);
        let n = self.vector_read_low(vn, size, t);
        let m = self.vector_operand(vm);
        let one = Shape::one(size);
        let minus = self.asm.constant(sign(size));
        if self.is_again() {
            self.look_at_operands(one, n, m);
            self.calculate_any(MUL, one, n, m);
            self.settle_nans(one, t, true);
            if negate {
                self.asm.vector(VXORPS, t, t, minus);
            }
            return self.write_float(vd, size, t, false);
        }
        let learnt = self.has_met(self.word());
        if learnt {
            self.look_for_invalid(MUL, one, n, m);
        }
        let direct = clean && !negate && !self.one_nan() && !self.flushes();
        let to = self.result(vd, direct);
        self.asm.vector(by(size, VMULSS, VMULSD), to, n, m);
        self.check_result(size, to);
        if negate {
            self.asm.vector(VXORPS, to, to, minus);
        }
        let known = [vn, vm].map(|v| self.vector_has_numbers(v, number_bits(Lanes::One, size)));
        let than = self.factors_no_smaller(size, vn, vm);
        self.write_float(vd, size, to, clean);
        self.numbers_from_one(known == [true; 2] && !learnt, size, vd);
        self.product_is_no_smaller(vd, than);
    }

    /// x86 gives its second operand for two zeros, so it is asked both ways round.
    fn extreme(&mut self, largest: bool, to_numbers: bool, size: Size, vd: V, [vn, vm]: [V; 2]) {
        let [t, u, w] = self.vector_scratch();
        let (op, join) = if largest {
            (by(size, VMAXSS, VMAXSD), VANDPS)
        } else {
            (by(size, VMINSS, VMINSD), VORPS)
        };
        if size != Size::H && self.meets_nans() {
            let shape = Shape::one(size);
            return self.extremes_and_nans(largest, to_numbers, shape, vd, [vn, vm]);
        }
        if size == Size::H {
            self.widen_half(t, vn);
            self.widen_half(u, vm);
            self.asm.vector(op, w, t, u);
            self.asm.vector(op, u, u, t);
            self.asm.vector(join, t, w, u);
            return self.write_half(vd, t);
        }
        let (a, b) = (self.is_clean(vn, size), self.is_clean(vm, size));
        let clean = if largest { a || b } else { a && b };
        let n = self.vector_read_low(vn, size, t);
        let m = self.vector_read_low(vm, size, u);
        self.asm.vector(op, w, n, m);
        self.asm.vector(op, u, m, n);
        let to = self.result(vd, clean);
        self.asm.vector(join, to, w, u);
        self.write_float(vd, size, to, clean);
    }

    /// Rounded once. The addend is negated for x86's `sub` forms, the product for its `n` forms, and a
    /// NaN is not, on either side.
    fn fused_multiply(&mut self, op: Fp3Op, size: Size, vd: V, [vn, vm, va]: [V; 3]) {
        let [t, u, w] = self.vector_scratch();
        // Into the addend, and into the first factor.
        let ((single, double), into_factor) = match op {
            Fp3Op::Madd => ((VFMADD231SS, VFMADD231SD), (VFMADD132SS, VFMADD132SD)),
            Fp3Op::Msub => ((VFNMADD231SS, VFNMADD231SD), (VFNMADD132SS, VFNMADD132SD)),
            Fp3Op::Nmadd => ((VFNMSUB231SS, VFNMSUB231SD), (VFNMSUB132SS, VFNMSUB132SD)),
            Fp3Op::Nmsub => ((VFMSUB231SS, VFMSUB231SD), (VFMSUB132SS, VFMSUB132SD)),
        };
        if size == Size::H {
            for (to, from) in [(t, va), (u, vn), (w, vm)] {
                self.widen_half(to, from);
                self.asm.vector(VCVTSS2SD, to, to, to);
            }
            self.asm.vector(double, t, u, w);
            self.asm.vector_flags(VUCOMISD, t, t);
            self.rare_if(Cc::P);
            self.narrow_to_odd(t);
            self.tell_underflow(false, u, t);
            return self.write_half(vd, t);
        }
        let meets_nans = self.meets_nans();
        if self.is_again() {
            let (op, turned) = nans::of_scalars(op);
            let shape = Shape::one(size);
            let factor = nans::Factor {
                from: vm,
                lane: None,
            };
            return self.sum_and_nans(op, turned, shape, vd, [va, vn], factor);
        }
        let clean = self.is_clean(va, size);
        let a = self.vector_read_low(va, size, t);
        let n = self.vector_read_low(vn, size, u);
        let m = self.vector_operand(vm);
        // ARM takes the addend's NaN first, and makes one of its own of zero times infinity whatever the
        // addend is; x86 takes the addend's last, and before it would make one. ARM also changes the signs of
        // those it negates. A comparison traps for a NaN in the addend or the first factor, unless enough is
        // known from the instructions before. If only the last factor is one, both take that.
        let bits = number_bits(Lanes::One, size);
        let [known_a, known_n, known_m] = [va, vn, vm].map(|v| self.vector_has_numbers(v, bits));
        let enough = known_a && (known_n || op == Fp3Op::Madd);
        if self.one_nan() || self.flushes() {
            // The check covers it.
        } else if !enough && meets_nans {
            self.asm.vector_flags(by(size, VUCOMISS, VUCOMISD), a, n);
            self.again_if(Cc::P);
        } else if !enough {
            if a.0 < 16 && n.0 < 16 {
                const LESS: u8 = 1;
                self.asm.vector_imm(by(size, VCMPSS, VCMPSD), w, a, n, LESS);
            } else {
                self.asm.vector_flags(by(size, VCOMISS, VCOMISD), a, n);
            }
            self.vector_numbers_are(va, bits);
            self.vector_numbers_are(vn, bits);
        }
        let numbers = known_m
            && if meets_nans {
                known_a && known_n
            } else {
                known_n || !enough
            };
        // If it traps, it has written nothing.
        let untested = !self.one_nan() && !self.flushes();
        let direct = untested && va == vd && clean;
        // x86 may take either factor's NaN first where the product goes into one.
        let factors = match m {
            _ if direct || !untested || enough && !known_n => None,
            _ if vn == vd => Some((n, m)),
            Vm::Reg(m) if vm == vd => Some((m, n.into())),
            _ => None,
        };
        if let Some((to, other)) = factors
            && self.is_clean(vd, size)
        {
            let (single, double) = into_factor;
            self.asm.vector(by(size, single, double), to, a, other);
            self.vector_write_low(vd, size, to);
            return self.numbers_from_one(numbers, size, vd);
        }
        let to = if direct { a } else { t };
        self.asm.vector_copy(to, a);
        self.asm.vector(by(size, single, double), to, n, m);
        self.check_result(size, to);
        self.write_float(vd, size, to, clean);
        self.numbers_from_one(numbers, size, vd);
    }

    /// An instruction has written the number `vd`, of which all operands were known to be no NaN, or not.
    /// Then the result is none, as making one traps.
    fn numbers_from_one(&mut self, known: bool, size: Size, vd: V) {
        if known && !self.one_nan() && !self.flushes() {
            // Above are zeros.
            let above = number_bits(Lanes::Full, size);
            self.vector_numbers_are(vd, above);
        }
    }

    /// With FPCR.FZ set, leaves a double to the runtime that is no zero and would be a denormal single. x86 may take that for zero, as
    /// [the module above](self) says, but here it is on the way to a half, which is not zero in each rounding.
    fn leave_tiny(&mut self, value: Xmm) {
        if !self.flushes() {
            return;
        }
        let [_, u, w] = self.vector_scratch();
        let digits = self.asm.constant(sign(Size::D) - 1);
        let least = self.asm.constant(power(Size::D, -126).into());
        self.asm.vector(VANDPS, u, value, digits);
        self.asm.vector_flags(VUCOMISD, u, least);
        let ordinary = self.asm.skip_if(Cc::Ae);
        self.zero(w);
        self.asm.vector_flags(VUCOMISD, u, w);
        self.rare_if(Cc::Ne);
        self.asm.land(ordinary);
    }

    /// `t` = the double there as a single, with a last bit that is set if anything was lost: so rounding
    /// that once more is as rounding once.
    fn narrow_to_odd(&mut self, t: Xmm) {
        const LOST: u128 = (1 << 30) - 1;
        let [_, u, _] = self.vector_scratch();
        let lost = self.asm.constant(LOST);
        let kept = self.asm.constant(u64::MAX as u128 & !LOST);
        self.asm.vector(VPAND, u, t, lost);
        self.asm.vector(VPADDQ, u, u, lost);
        self.asm.vector(VPOR, u, u, t);
        self.asm.vector(VPAND, u, u, kept);
        self.asm.vector(VCVTPD2PS, t, Xmm(0), u);
    }

    /// `op`, from `vn` alone, with an immediate or without. Nothing comes with the result.
    fn alone(&mut self, op: Vop, rounding: Option<u8>, size: Size, to: Xmm, vn: V) {
        let [_, _, w] = self.vector_scratch();
        self.zero(w);
        let n = self.vector_operand(vn);
        match rounding {
            Some(rounding) => self.asm.vector_imm(op, to, w, n, rounding),
            None => self.asm.vector(op, to, w, n),
        }
        self.check_nan(size, to);
    }

    fn root(&mut self, size: Size, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        if size == Size::H {
            self.widen_half(t, vn);
            self.asm.vector(VSQRTSS, t, t, t);
            self.check_nan(Size::S, t);
            return self.write_half(vd, t);
        }
        if self.meets_negatives() {
            let shape = Shape::one(size);
            return self.roots_of_any(shape, vd, vn);
        }
        let to = self.result(vd, !self.one_nan());
        self.alone(by(size, VSQRTSS, VSQRTSD), None, size, to, vn);
        self.vector_write_low(vd, size, to);
    }

    // ------------------------------------------------------------------ comparisons

    /// EFLAGS = `vn` compared with `vm`, or with 0; `swapped`: the other way round.
    fn float_flags(&mut self, signal: bool, swapped: bool, size: Size, vn: V, vm: Option<V>) {
        let [t, u, w] = self.vector_scratch();
        let op = match (signal, size) {
            (false, Size::D) => VUCOMISD,
            (true, Size::D) => VCOMISD,
            (false, _) => VUCOMISS,
            (true, _) => VCOMISS,
        };
        let (first, second) = if size == Size::H {
            self.widen_half(t, vn);
            match vm {
                Some(vm) => self.widen_half(u, vm),
                None => self.zero(u),
            }
            if swapped {
                (u, Vm::Reg(t))
            } else {
                (t, Vm::Reg(u))
            }
        } else {
            match (vm, swapped) {
                (Some(vm), false) => (self.vector_read_low(vn, size, t), self.vector_operand(vm)),
                (Some(vm), true) => (self.vector_read_low(vm, size, t), self.vector_operand(vn)),
                (None, false) => {
                    self.zero(w);
                    (self.vector_read_low(vn, size, t), Vm::Reg(w))
                }
                (None, true) => {
                    self.zero(w);
                    (w, self.vector_operand(vn))
                }
            }
        };
        self.asm.vector_flags(op, first, second);
    }

    /// FCMP and an FCSEL behind it that takes the smaller or the larger of the two, if nobody else reads the
    /// flags: the CPU has an instruction for that. False, and nothing is done, if that is not what comes.
    ///
    /// Any other FCSEL goes by the flags. VCMPSD and VBLENDVPD do it without a jump, but where one choice
    /// waits for the one before, that took 1.77 ns by the flags on Raptor Lake, and 2.32 so.
    fn compare_and_choose(&mut self, size: Size, vn: V, vm: Option<V>) -> bool {
        let Some((
            Inst::Fcsel {
                size: same,
                vd,
                vn: yes,
                vm: no,
                cond,
            },
            0,
        )) = self.ahead(0)
        else {
            return false;
        };
        if size == Size::H || same != size || self.flushes() {
            return false;
        }
        // x86 gives the second operand if they are equal, and traps for a NaN.
        let (first, second, less) = match cond {
            Cond::Mi => (yes, no, true),
            Cond::Pl => (no, yes, true),
            Cond::Gt => (yes, no, false),
            Cond::Le => (no, yes, false),
            _ => return false,
        };
        let least = match vm {
            Some(vm) if (first, second) == (vn, vm) => less,
            Some(vm) if (second, first) == (vn, vm) => !less,
            _ => return false,
        };
        self.fuse();
        let [t, ..] = self.vector_scratch();
        let clean = self.is_clean(first, size);
        let a = self.vector_read_low(first, size, t);
        let b = self.vector_operand(second);
        let to = self.result(vd, clean);
        let op = if least {
            by(size, VMINSS, VMINSD)
        } else {
            by(size, VMAXSS, VMAXSD)
        };
        self.asm.vector(op, to, a, b);
        self.write_float(vd, size, to, clean);
        true
    }

    fn compare_float(&mut self, signal: bool, size: Size, vn: V, vm: Option<V>) {
        if !signal && self.compare_and_choose(size, vn, vm) {
            return;
        }
        let swapped = is_swapped(self.next_conditions());
        self.floats_compared(signal, swapped, size, vn, vm);
        self.set_flags(Form::Compare { swapped });
    }

    /// EFLAGS = what a comparison says.
    fn floats_compared(&mut self, signal: bool, swapped: bool, size: Size, vn: V, vm: Option<V>) {
        if signal && size != Size::H && self.meets_nans() {
            self.signal_flags(swapped, size, vn, vm);
        } else {
            self.float_flags(signal, swapped, size, vn, vm);
        }
    }

    /// FCCMP and the B.cond behind it: a comparison and a branch for each. Its constant only says where to go, and is made flags on the way
    /// to somebody who reads them. False, and nothing is done, if that is not what comes.
    fn compare_float_and_go(
        &mut self,
        cond: Cond,
        nzcv: u8,
        signal: bool,
        size: Size,
        [vn, vm]: [V; 2],
    ) -> bool {
        let Some((
            Inst::BCond {
                cond: then, off, ..
            },
            live,
        )) = self.ahead(0)
        else {
            return false;
        };
        let branch = self.word() + 1;
        let to = i64::from(branch) + i64::from(off / 4);
        let next = i64::from(branch) + 1;
        let live_on = self.are_flags_needed_at(2);
        let (way, live) = if holds(then, nzcv) {
            (Some(to), live != 0)
        } else {
            (live_on.then_some(next), live_on)
        };
        // Both ways would have to meet behind the branch with flags in one form.
        if live && way == Some(next) && !self.is_inside(next) {
            return false;
        }
        self.fuse();
        self.done(0);
        let test = self.test(cond);
        let past = if let Some(way) = way {
            self.go_with(test.not(), way, live.then_some((nzcv, branch)));
            [None, None]
        } else {
            self.skip_unless(test)
        };
        let swapped = is_swapped(1 << then as u16);
        self.floats_compared(signal, swapped, size, vn, Some(vm));
        self.set_flags(Form::Compare { swapped });
        self.done(1);
        let test = self.test(then);
        self.go_with(test, to, None);
        for past in past.into_iter().flatten() {
            self.asm.land(past);
        }
        true
    }

    fn compare_float_if(&mut self, cond: Cond, nzcv: u8, signal: bool, size: Size, vn: V, vm: V) {
        // If the comparison traps, the runtime reads the flags where the row says they were at its start. EFLAGS no longer has them where
        // `signal_flags` looks for a denormal number beside a NaN that it has met.
        let compares_twice = signal && size != Size::H && self.flushes() && self.meets_nans();
        if (self.inverts_carry(cond) || compares_twice) && !self.have_saved() {
            return;
        }
        if self.compare_float_and_go(cond, nzcv, signal, size, [vn, vm]) {
            return;
        }
        let test = self.test(cond);
        let swapped = is_swapped(self.next_conditions());
        // The flags of a comparison will do for those that somebody reads, or NZCV has to be made of it.
        let compared = as_compared(nzcv, self.live_flags(), swapped);
        let swapped = swapped && compared.is_some();
        if compared.is_none() {
            let otherwise = Flags::from_arm(u32::from(nzcv) << 28).0;
            self.asm.mov_imm(RAX, otherwise.into());
        }
        let not = self.skip_unless(test);
        self.floats_compared(signal, swapped, size, vn, Some(vm));
        let Some(otherwise) = compared else {
            self.compared_to_ax(false);
            for not in not.into_iter().flatten() {
                self.asm.land(not);
            }
            self.asm.ax_to_flags();
            return self.set_flags(Form::Borrow);
        };
        if test != Test::Always {
            let done = self.asm.skip();
            for not in not.into_iter().flatten() {
                self.asm.land(not);
            }
            self.asm.mov_imm(RAX, otherwise.into());
            self.asm.ah_to_flags();
            self.asm.land(done);
        }
        self.set_flags(Form::Compare { swapped });
    }

    // ------------------------------------------------------------------ rounding and conversion

    fn convert_float(&mut self, from: Size, to: Size, vd: V, vn: V) -> Done {
        let [t, _, w] = self.vector_scratch();
        let direct = self.result(vd, !self.one_nan());
        match (from, to) {
            (Size::S, Size::D) => {
                self.alone(VCVTSS2SD, None, to, direct, vn);
                self.vector_write_low(vd, to, direct);
            }
            (Size::D, Size::S) => {
                self.zero(w);
                let n = self.vector_operand(vn);
                let value = if self.flushes() { t } else { direct };
                self.asm.vector(VCVTSD2SS, value, w, n);
                self.check_result(to, value);
                self.vector_write_low(vd, to, value);
            }
            (Size::H, Size::S) => {
                let n = self.vector_read(vn, t);
                let mask = self.asm.constant(0xffff);
                self.asm.vector(VPAND, t, n, mask);
                self.asm.vector(VCVTPH2PS, direct, Xmm(0), t);
                self.check_nan(to, direct);
                self.vector_write_low(vd, to, direct);
            }
            (Size::H, Size::D) => {
                self.widen_half(t, vn);
                self.asm.vector(VCVTSS2SD, direct, t, t);
                self.check_nan(to, direct);
                self.vector_write_low(vd, to, direct);
            }
            (Size::S, Size::H) => {
                let mut n = self.vector_read_low(vn, from, t);
                if !self.is_clean(vn, from) {
                    self.asm.vector_imm(VINSERTPS, t, n, n, 0b1110);
                    n = t;
                }
                self.leave_nan(from, n);
                let to = self.vector_dest(vd, t);
                self.asm.vector_into(VCVTPS2PH, to, n, Some(AS_MXCSR));
                self.vector_write_low(vd, Size::H, to);
            }
            (Size::D, Size::H) => {
                let n = self.vector_read_low(vn, from, t);
                self.look_at(from, n);
                self.asm.vector(VMOVQ, t, Xmm(0), n);
                self.check_nan(from, t);
                self.leave_tiny(t);
                self.narrow_to_odd(t);
                self.write_half(vd, t);
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    fn round(&mut self, rounding: u8, size: Size, vd: V, vn: V) {
        let [t, ..] = self.vector_scratch();
        if size == Size::H {
            self.widen_half(t, vn);
            self.asm.vector_imm(VROUNDSS, t, t, t, rounding);
            self.check_nan(Size::S, t);
            return self.write_half(vd, t);
        }
        if self.flushes() {
            let n = self.vector_read_low(vn, size, t);
            self.look_at(size, n);
        }
        let to = self.result(vd, !self.one_nan());
        self.alone(by(size, VROUNDSS, VROUNDSD), Some(rounding), size, to, vn);
        self.vector_write_low(vd, size, to);
    }

    /// `to` = `from` made a little longer, so that halfway between two integers is more than that:
    /// rounding it to the nearest is rounding ties away from 0. For less than 2 to the power of 51, or
    /// 22 for S, where the last bit is less than a half.
    fn break_ties(&mut self, to: Xmm, from: Xmm) {
        let last = self.asm.constant(1);
        self.asm.vector(VORPS, to, from, last);
    }

    fn round_away(&mut self, size: Size, vd: V, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let (n, inner) = if size == Size::H {
            self.widen_half(t, vn);
            (t, Size::S)
        } else {
            let n = self.vector_read_low(vn, size, t);
            self.look_at(size, n);
            (n, size)
        };
        // What is larger is an integer already, or has nothing but a half behind the point, or is a NaN.
        let digits = self.asm.constant(sign(inner) - 1);
        let limit = power(inner, if inner == Size::D { 51 } else { 22 });
        let limit = self.asm.constant(limit.into());
        self.asm.vector(VANDPS, u, n, digits);
        self.asm.vector(VMOVAPS, w, Xmm(0), limit);
        self.asm.vector_flags(by(inner, VUCOMISS, VUCOMISD), w, u);
        if self.is_again() {
            return self.round_large_away(inner, vd, n);
        }
        self.again_if(Cc::Be);
        self.break_ties(t, n);
        self.zero(w);
        let round = by(inner, VROUNDSS, VROUNDSD);
        if size == Size::H {
            self.asm.vector_imm(round, t, w, t, TO_EVEN | QUIET);
            return self.write_half(vd, t);
        }
        let to = self.vector_dest(vd, t);
        self.asm.vector_imm(round, to, w, t, TO_EVEN | QUIET);
        self.vector_write_low(vd, size, to);
    }

    /// The same for a number with nothing but a half behind the point, if anything, whose magnitude is in `u`: twice that half is added to its
    /// integer part, and all of it is exact. The runtime does an infinity and a NaN, and no half is as large.
    fn round_large_away(&mut self, size: Size, vd: V, n: Xmm) {
        let [t, u, w] = self.vector_scratch();
        let infinity = self.asm.constant(nans::infinity(size).into());
        self.asm
            .vector_flags(by(size, VUCOMISS, VUCOMISD), u, infinity);
        // A comparison with a NaN says so too.
        self.rare_if(Cc::E);
        self.zero(w);
        self.asm
            .vector_imm(by(size, VROUNDSS, VROUNDSD), w, w, n, TO_ZERO);
        self.asm.vector(by(size, VSUBSS, VSUBSD), u, n, w);
        self.asm.vector(by(size, VADDSS, VADDSD), u, u, u);
        self.asm.vector(by(size, VADDSS, VADDSD), t, w, u);
        let to = self.vector_dest(vd, t);
        if to != t {
            self.asm.vector_copy(to, t);
        }
        self.vector_write_low(vd, size, to);
    }

    /// To an integer of 32 or 64 bits, still as a floating-point number. What is out of reach becomes the smallest
    /// integer, and so does a NaN. JavaScript engines ask with this whether a number is an integer of 32 bits, so that is
    /// as common [there](Emitter::again_unless_below).
    fn round_within(&mut self, rounding: u8, wide: bool, size: Size, vd: V, vn: V) {
        let [t, _, w] = self.vector_scratch();
        let exponent = if wide { 63 } else { 31 };
        let n = self.vector_read_low(vn, size, t);
        // Of these alone some have bits behind the point next to the limit, and may be rounded to it.
        let near = rounding == AS_MXCSR && size == Size::D && !wide;
        let limit = power_top(size, exponent) - u32::from(near);
        if self.is_again() {
            self.top_bits(size, n);
            let limit = near.then_some(limit);
            let to_limit = limit.map(|limit| self.round_to_limit(limit, rounding, n));
            self.tell_invalid_but_for_smallest(size, exponent, [n, n]);
            let smallest = u128::from(power(size, exponent)) | sign(size);
            let smallest = self.asm.constant(smallest);
            self.asm.vector(VMOVAPS, t, Xmm(0), smallest);
            if let Some(to_limit) = to_limit {
                self.asm.land(to_limit);
            }
            let to = self.vector_dest(vd, t);
            if to != t {
                self.asm.vector_copy(to, t);
            }
            return self.vector_write_low(vd, size, to);
        }
        self.look_at(size, n);
        self.again_unless_under(size, n, limit);
        self.zero(w);
        let to = self.vector_dest(vd, t);
        self.asm
            .vector_imm(by(size, VROUNDSS, VROUNDSD), to, w, n, rounding);
        self.vector_write_low(vd, size, to);
    }

    /// Of a double whose upper bits are those of the limit, to an integer of 32 bits: `t` = it rounded, and the jump that is taken then.
    /// Not for another one, whose upper bits are in `eax`, and not if it is rounded beyond the largest integer. Overwrites `rcx`.
    fn round_to_limit(&mut self, limit: u32, rounding: u8, n: Xmm) -> Short {
        let [t, _, w] = self.vector_scratch();
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm.alu(Width::B32, Alu::Add, RCX, RCX);
        self.asm
            .alu_imm(Width::B32, Alu::Cmp, RCX, (limit << 1).cast_signed());
        let others = self.asm.skip_if(Cc::Ne);
        self.zero(w);
        self.asm.vector_imm(VROUNDSD, w, w, n, rounding | QUIET);
        let beyond = self.asm.constant(power(Size::D, 31).into());
        self.asm.vector_flags(VUCOMISD, w, beyond);
        let too_large = self.asm.skip_if(Cc::E);
        // Once more, to tell if it was no integer.
        self.asm.vector_imm(VROUNDSD, t, w, n, rounding);
        let done = self.asm.skip();
        self.asm.land(others);
        self.asm.land(too_large);
        done
    }

    /// The number to convert to an integer, in a register, and its size: a half is made a single.
    fn convertible(&mut self, size: Size, vn: V) -> (Size, Xmm) {
        let [_, u, _] = self.vector_scratch();
        if size == Size::H {
            self.widen_half(u, vn);
            return (Size::S, u);
        }
        let n = self.vector_read_low(vn, size, u);
        self.look_at(size, n);
        (size, n)
    }

    fn cut(&mut self, size: Size, w: Width, to: Gpr, from: Xmm) {
        self.asm
            .general_from(by(size, VCVTTSS2SI, VCVTTSD2SI), w, to, from);
    }

    /// Sees to it off the main way if the number, without its sign, is not below 2 to the power of `exponent`, or none.
    /// x86's answer to that is a fault, as a NaN or an infinity in place of ARM's could follow from any invalid
    /// operation. But JavaScript engines convert every number that may be an integer to see if it is one, so what is out
    /// of reach is common.
    fn again_unless_below(&mut self, size: Size, n: Xmm, exponent: i32) {
        self.again_unless_under(size, n, power_top(size, exponent));
    }

    /// The same with the [upper bits](Emitter::top_bits) of the limit.
    fn again_unless_under(&mut self, size: Size, n: Xmm, limit: u32) {
        self.top_bits(size, n);
        // Without the sign.
        self.asm.alu(Width::B32, Alu::Add, RAX, RAX);
        self.asm
            .alu_imm(Width::B32, Alu::Cmp, RAX, (limit << 1).cast_signed());
        self.again_if(Cc::Ae);
    }

    /// Notes in FPSR that something was out of reach.
    fn tell_invalid(&mut self) {
        let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
        self.asm.alu_imm(Width::B32, Alu::Or, fpsr, 1);
    }

    /// The same, unless the number, whose [upper bits](Emitter::top_bits) are in `eax`, is the smallest integer, which is in reach though its
    /// positive counterpart isn't. A program that keeps numbers within 32 bits has exactly this one for all that are less. The runtime
    /// does what has only the upper bits of it. The number is `n`, or `itself` before it was rounded with nothing told of that. Overwrites
    /// `rcx`.
    fn tell_invalid_but_for_smallest(&mut self, size: Size, exponent: i32, [itself, n]: [Xmm; 2]) {
        let smallest = power_top(size, exponent) | 1 << 31;
        self.asm
            .alu_imm(Width::B32, Alu::Cmp, RAX, smallest.cast_signed());
        let smallest = if size == Size::D {
            let another = self.asm.skip_if(Cc::Ne);
            self.asm.general_from_reg(VMOVD_STORE, Width::B32, RCX, n);
            self.asm.test(Width::B32, RCX, RCX);
            self.rare_if(Cc::Ne);
            if itself != n {
                self.tell_inexact(size, itself);
            }
            let smallest = self.asm.skip();
            self.asm.land(another);
            smallest
        } else {
            self.asm.skip_if(Cc::E)
        };
        self.tell_invalid();
        self.asm.land(smallest);
    }

    /// `to` = the integer part of the number, or, when all this is done [again](Emitter::is_again) for one that is not
    /// below 2 to the power of `exponent`, the nearest integer there is, and 0 for a NaN. `n` is the number `itself`, or that
    /// rounded with nothing told of it. Singles so large are integers, so that is about doubles.
    fn cut_or_saturate(
        &mut self,
        size: Size,
        wide: bool,
        exponent: i32,
        to: Gpr,
        [itself, n]: [Xmm; 2],
    ) {
        if !self.is_again() {
            self.again_unless_below(size, n, exponent);
            return self.cut(size, width(wide), to, n);
        }
        self.saturate(size, wide, exponent, to, [itself, n]);
    }

    fn saturate(&mut self, size: Size, wide: bool, exponent: i32, to: Gpr, [itself, n]: [Xmm; 2]) {
        self.top_bits(size, n);
        self.tell_invalid_but_for_smallest(size, exponent, [itself, n]);
        self.asm.shift(Width::B32, Shift::Sar, RAX, 31);
        if wide {
            self.asm.sign_extend(Width::B64, Width::B32, RAX, RAX);
            self.asm.mov_imm(RCX, i64::MAX as u64);
            self.asm.alu(Width::B64, Alu::Xor, RAX, RCX);
        } else {
            self.asm.alu_imm(Width::B32, Alu::Xor, RAX, i32::MAX);
        }
        self.no_number_is_0(size, n);
        self.asm.mov(width(wide), to, RAX);
    }

    /// The same for an integer without a sign, of a number that is negative, a NaN, or not below the limit that the main
    /// way has. Of the integer are `fbits` bits behind the point. `n` is the number `itself`, or that rounded with nothing told of it.
    fn saturate_unsigned(
        &mut self,
        size: Size,
        wide: bool,
        fbits: i32,
        to: Gpr,
        [itself, n]: [Xmm; 2],
        round: Round,
    ) {
        self.top_bits(size, n);
        let mut beyond = None;
        if wide {
            // The main way ends earlier.
            let limit = power_top(size, 64 - fbits).cast_signed();
            self.asm.alu_imm(Width::B32, Alu::Cmp, RAX, limit);
            if fbits != 0 || round == Round::A {
                self.rare_if(Cc::B);
            } else {
                // From 2^63 on, where all are integers: the lower 63 bits, and the one above them.
                let others = self.asm.skip_if(Cc::Ae);
                let [_, _, w] = self.vector_scratch();
                let top = self.asm.constant(power(size, 63).into());
                self.asm.vector(by(size, VSUBSS, VSUBSD), w, n, top);
                self.cut(size, Width::B64, RAX, w);
                self.asm.mov_imm(RCX, 1 << 63);
                self.asm.alu(Width::B64, Alu::Xor, RAX, RCX);
                beyond = Some(self.asm.skip());
                self.asm.land(others);
            }
        }
        // What is above -1 is 0, and not out of reach.
        self.asm.mov(Width::B32, RCX, RAX);
        self.asm.alu_imm(Width::B32, Alu::Xor, RCX, i32::MIN);
        let one = power_top(size, -fbits).cast_signed();
        self.asm.alu_imm(Width::B32, Alu::Cmp, RCX, one);
        let others = self.asm.skip_if(Cc::Ae);
        self.tell_inexact(size, itself);
        self.asm.mov_imm(RAX, 0);
        let small = self.asm.skip();
        self.asm.land(others);
        // 0 for what is negative or a NaN, and else ones.
        self.asm.shift(Width::B32, Shift::Sar, RCX, 31);
        self.asm.sign_extend(Width::B64, Width::B32, RAX, RCX);
        self.tell_invalid();
        self.no_number_is_0(size, n);
        self.asm.land(small);
        if let Some(beyond) = beyond {
            self.asm.land(beyond);
        }
        self.asm.mov(width(wide), to, RAX);
    }

    /// `rax` = 0 if the number is a NaN.
    fn no_number_is_0(&mut self, size: Size, n: Xmm) {
        self.asm.vector_flags(by(size, VUCOMISS, VUCOMISD), n, n);
        let number = self.asm.skip_if(Cc::Np);
        self.asm.mov_imm(RAX, 0);
        self.asm.land(number);
    }

    /// `to` = `from` as a double.
    fn widen_single(&mut self, to: Xmm, from: Xmm) {
        let [_, _, w] = self.vector_scratch();
        self.zero(w);
        self.asm.vector(VCVTSS2SD, to, w, from);
    }

    fn convert_to_signed(&mut self, sf: bool, round: Round, size: Size, rd: Reg, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let (mut inner, mut n) = self.convertible(size, vn);
        let to = self.dest(rd, RAX);
        let bits = width(sf);
        let exponent = if sf { 63 } else { 31 };
        let nearest = by(inner, VROUNDSS, VROUNDSD);
        let rounding = match round {
            Round::Z => {
                self.cut_or_saturate(inner, sf, exponent, to, [n, n]);
                return self.write(rd, to);
            }
            Round::N => TO_EVEN,
            Round::P => UP,
            Round::M => DOWN,
            Round::A => {
                if size == Size::S {
                    self.widen_single(u, n);
                    (inner, n) = (Size::D, u);
                }
                if sf && size != Size::H {
                    if self.is_again() {
                        self.saturate(inner, sf, exponent, to, [n, n]);
                        return self.write(rd, to);
                    }
                    self.again_unless_below(inner, n, exponent);
                    // The integer part, and then twice what is left of it.
                    self.cut(inner, bits, RAX, n);
                    self.zero(w);
                    self.asm.vector_from(VCVTSI2SD, bits, t, w, RAX);
                    self.asm.vector(VSUBSD, t, n, t);
                    self.asm.vector(VADDSD, t, t, t);
                    self.cut(inner, bits, RCX, t);
                    let sum = Mem {
                        index: Some((RCX, 0)),
                        ..Mem::at(RAX, 0)
                    };
                    self.asm.lea(bits, to, sum);
                    return self.write(rd, to);
                }
                self.break_ties(t, n);
                let nearest = by(inner, VROUNDSS, VROUNDSD);
                self.asm.vector_imm(nearest, t, t, t, TO_EVEN | QUIET);
                self.cut_or_saturate(inner, sf, exponent, to, [n, t]);
                if !self.is_again() {
                    self.tell_inexact(inner, n);
                }
                return self.write(rd, to);
            }
        };
        if inner == Size::D && !sf {
            // What is out of reach is invalid and nothing more, so the rounding must not tell.
            self.asm.vector_imm(nearest, t, n, n, rounding | QUIET);
            self.cut_or_saturate(inner, sf, exponent, to, [n, t]);
            if !self.is_again() {
                self.tell_inexact(inner, n);
            }
        } else {
            // Numbers so large are integers.
            self.asm.vector_imm(nearest, t, n, n, rounding);
            self.cut_or_saturate(inner, sf, exponent, to, [t, t]);
        }
        self.write(rd, to);
    }

    /// Notes in MXCSR if this number, which is in reach, is no integer.
    fn tell_inexact(&mut self, size: Size, from: Xmm) {
        self.asm.raises_none(true);
        self.cut(size, Width::B64, RCX, from);
        self.asm.raises_none(false);
    }

    /// `eax` = the upper 32 bits of a double, or a single.
    fn top_bits(&mut self, size: Size, from: Xmm) {
        if size == Size::D {
            self.asm.low_half(RAX, from);
            self.asm.shift(Width::B64, Shift::Shr, RAX, 32);
        } else {
            self.asm
                .general_from_reg(VMOVD_STORE, Width::B32, RAX, from);
        }
    }

    /// x86 has only the conversion to a signed one. What is negative, a NaN or too large for that has
    /// larger upper bits than the limit.
    fn convert_to_unsigned(&mut self, sf: bool, round: Round, size: Size, rd: Reg, vn: V) {
        let (inner, n) = self.convertible(size, vn);
        let to = self.dest(rd, RAX);
        if self.is_again() {
            let (inner, n, rounded) = self.round_for_unsigned(round, size, inner, n);
            self.saturate_unsigned(inner, sf, 0, to, [n, rounded], round);
        } else {
            self.unsigned_to_general(sf, round, size, (inner, n), to, Emitter::again_if);
        }
        self.write(rd, to);
    }

    /// The number rounded to an integer, but not towards 0, with nothing told of that; and the number itself, which may
    /// be of another size then.
    fn round_for_unsigned(
        &mut self,
        round: Round,
        size: Size,
        mut inner: Size,
        mut n: Xmm,
    ) -> (Size, Xmm, Xmm) {
        let [t, u, _] = self.vector_scratch();
        if round == Round::A && size == Size::S {
            self.widen_single(u, n);
            (inner, n) = (Size::D, u);
        }
        let nearest = by(inner, VROUNDSS, VROUNDSD);
        match round {
            Round::Z => return (inner, n, n),
            Round::N => self.asm.vector_imm(nearest, t, n, n, TO_EVEN | QUIET),
            Round::P => self.asm.vector_imm(nearest, t, n, n, UP | QUIET),
            Round::M => self.asm.vector_imm(nearest, t, n, n, DOWN | QUIET),
            Round::A => {
                self.break_ties(t, n);
                self.asm.vector_imm(nearest, t, t, t, TO_EVEN | QUIET);
            }
        }
        (inner, n, t)
    }

    /// `to` = `n`, which is an `inner` with the value of a `size`. `other` sees to what x86 has no conversion for, and
    /// to nothing after `to` is written.
    fn unsigned_to_general(
        &mut self,
        sf: bool,
        round: Round,
        size: Size,
        (inner, n): (Size, Xmm),
        to: Gpr,
        other: fn(&mut Self, Cc),
    ) {
        let (inner, n, rounded) = self.round_for_unsigned(round, size, inner, n);
        let limit = match round {
            _ if !sf => 32,
            Round::A if inner == Size::D => 51,
            _ => 63,
        };
        self.top_bits(inner, rounded);
        let limit = power_top(inner, limit).cast_signed();
        self.asm.alu_imm(Width::B32, Alu::Cmp, RAX, limit);
        other(self, Cc::Ae);
        self.cut(inner, Width::B64, to, rounded);
        if round != Round::Z {
            self.tell_inexact(inner, n);
        }
    }

    /// Times 2 to the power of `fbits`, towards 0. The product is exact, if it is in reach.
    fn convert_to_fixed(&mut self, sf: bool, signed: bool, size: Size, fbits: u8, rd: Reg, vn: V) {
        let [t, ..] = self.vector_scratch();
        let (inner, n) = self.convertible(size, vn);
        let bits = if sf { 64 } else { 32 };
        let whole = bits - i32::from(signed || sf) - i32::from(fbits);
        if self.is_again() {
            let to = self.dest(rd, RAX);
            if signed {
                self.saturate(inner, sf, whole, to, [n, n]);
            } else {
                self.saturate_unsigned(inner, sf, fbits.into(), to, [n, n], Round::Z);
            }
            return self.write(rd, to);
        }
        if signed {
            self.again_unless_below(inner, n, whole);
        } else {
            self.top_bits(inner, n);
            let limit = power_top(inner, whole).cast_signed();
            self.asm.alu_imm(Width::B32, Alu::Cmp, RAX, limit);
            self.again_if(Cc::Ae);
        }
        let factor = self.asm.constant(power(inner, fbits.into()).into());
        self.asm.vector(by(inner, VMULSS, VMULSD), t, n, factor);
        let to = self.dest(rd, RAX);
        self.cut(inner, width(sf || !signed), to, t);
        self.write(rd, to);
    }

    fn convert_integer(&mut self, sf: bool, signed: bool, size: Size, fbits: u8, vd: V, rn: Reg) {
        let [t, _, w] = self.vector_scratch();
        let inner = if size == Size::H { Size::S } else { size };
        let to = self.result(vd, fbits == 0 && size != Size::H);
        self.zero(w);
        if signed {
            let from = self.operand(rn, RAX);
            self.signed_from_general(sf, inner, to, from);
        } else {
            let from = if sf {
                self.read(rn, RAX)
            } else {
                // A copy of 32 bits clears the others.
                self.copy(Width::B32, RAX, rn);
                RAX
            };
            self.unsigned_from_general(sf, inner, to, from, rn);
        }
        if size == Size::H {
            return self.write_half(vd, to);
        }
        if fbits == 0 {
            return self.vector_write_low(vd, size, to);
        }
        let factor = self.asm.constant(power(inner, -i32::from(fbits)).into());
        let last = self.vector_dest(vd, t);
        self.asm.vector(by(inner, VMULSS, VMULSD), last, to, factor);
        self.vector_write_low(vd, size, last);
    }

    /// `to` = the integer, S or D, and zeros. The last scratch register is zero.
    fn signed_from_general(&mut self, sf: bool, size: Size, to: Xmm, from: Rm) {
        let [_, _, w] = self.vector_scratch();
        let op = by(size, VCVTSI2SS, VCVTSI2SD);
        self.asm.vector_from(op, width(sf), to, w, from);
    }

    /// The same without a sign; of 32 bits, the register's others are zero. `register`: where the integer is from.
    fn unsigned_from_general(&mut self, sf: bool, size: Size, to: Xmm, from: Gpr, register: Reg) {
        let [_, _, w] = self.vector_scratch();
        let op = by(size, VCVTSI2SS, VCVTSI2SD);
        if sf {
            if self.avx512() {
                let op = by(size, VCVTUSI2SS, VCVTUSI2SD);
                return self.asm.vector_from(op, Width::B64, to, w, from);
            }
            if let Some(since) = self.positive_since(register) {
                // Whoever was stopped in between may come back with another number there.
                self.count_on_since(since);
            } else if self.is_again() {
                // Half of it, with a last bit that says if anything was lost, and that twice.
                self.asm.mov(Width::B32, RCX, from);
                self.asm.mov(Width::B64, RAX, from);
                self.asm.alu_imm(Width::B32, Alu::And, RCX, 1);
                self.asm.shift(Width::B64, Shift::Shr, RAX, 1);
                self.asm.alu(Width::B64, Alu::Or, RAX, RCX);
                self.asm.vector_from(op, Width::B64, to, w, RAX);
                self.asm.raises_none(true);
                self.asm.vector(by(size, VADDSS, VADDSD), to, to, to);
                return self.asm.raises_none(false);
            } else {
                // Hardly any integer of a program is so large.
                self.asm.test(Width::B64, from, from);
                self.again_if(Cc::S);
            }
        }
        self.asm.vector_from(op, Width::B64, to, w, from);
    }

    /// FJCVTZS: the lowest 32 bits of the integer part. Where that is more than there is in 32 bits, they are taken from
    /// the number's own bits.
    fn convert_to_low_integer(&mut self, rd: Reg, vn: V) {
        let [t, u, w] = self.vector_scratch();
        let live = self.live_flags() != 0;
        let n = self.vector_read_low(vn, Size::D, u);
        self.look_at(Size::D, n);
        if self.is_again() {
            self.low_bits(n);
            self.tell_low_bits(n);
        } else {
            self.again_unless_below(Size::D, n, 31);
            self.cut(Size::D, Width::B32, RAX, n);
            if live {
                // Exact, and not a negative zero. Nor a denormal number, which is not exact even where FPCR.FZ makes it zero.
                self.zero(w);
                self.asm.vector_from(VCVTSI2SD, Width::B32, t, w, RAX);
                self.asm.low_half(RCX, t);
                self.asm.low_half(RDX, n);
                self.asm.alu(Width::B64, Alu::Cmp, RCX, RDX);
                self.asm.set(Cc::Ne, RCX);
            }
        }
        let to = self.dest(rd, RAX);
        self.asm.mov(Width::B32, to, RAX);
        self.write(rd, to);
        if live {
            self.asm.test(Width::B8, RCX, RCX);
            self.set_flags(Form::Logic);
        }
    }

    /// `eax` = the lowest 32 bits of the integer part of a double that is no integer of 32 bits, or 0 if it is no
    /// number.
    fn low_bits(&mut self, n: Xmm) {
        self.asm.low_half(RAX, n);
        self.asm.mov(Width::B64, RDX, RAX);
        // The digits, at the top, with the first that every number has.
        self.asm.shift(Width::B64, Shift::Shl, RDX, 11);
        self.asm.mov_imm(RCX, 1 << 63);
        self.asm.alu(Width::B64, Alu::Or, RDX, RCX);
        // How far the last of 64 bits lies above the point.
        self.asm.mov(Width::B64, RCX, RAX);
        self.asm.shift(Width::B64, Shift::Shr, RCX, 52);
        self.asm.alu_imm(Width::B32, Alu::And, RCX, 0x7ff);
        self.asm.alu_imm(Width::B32, Alu::Sub, RCX, 1023 + 63);
        let right = self.asm.skip_if(Cc::Be);
        // Nothing is left of what goes further, as of an infinity.
        self.asm.alu_imm(Width::B32, Alu::Cmp, RCX, 63);
        let some = self.asm.skip_if(Cc::Be);
        self.asm.mov_imm(RDX, 0);
        self.asm.land(some);
        self.asm.shift_cl(Width::B64, Shift::Shl, RDX);
        let done = self.asm.skip();
        self.asm.land(right);
        self.asm.neg(Width::B32, RCX);
        self.asm.shift_cl(Width::B64, Shift::Shr, RDX);
        self.asm.land(done);
        self.asm.shift(Width::B64, Shift::Sar, RAX, 63);
        self.asm.alu(Width::B32, Alu::Xor, RDX, RAX);
        self.asm.alu(Width::B32, Alu::Sub, RDX, RAX);
        self.asm.mov(Width::B32, RAX, RDX);
    }

    /// Notes in FPSR what is lost by that, and `ecx` = 0 if nothing is. Without the runtime, as that has the flags in
    /// another place.
    fn tell_low_bits(&mut self, n: Xmm) {
        const INVALID: u64 = 1;
        const INEXACT: u64 = 1 << 4;
        self.asm.low_half(RDX, n);
        self.asm.mov(Width::B64, RCX, RDX);
        self.asm.shift(Width::B64, Shift::Shr, RCX, 32);
        let smallest = power_top(Size::D, 31) | 1 << 31;
        self.asm
            .alu_imm(Width::B32, Alu::Cmp, RCX, smallest.cast_signed());
        self.asm.mov_imm(RCX, INVALID);
        let invalid = self.asm.skip_if(Cc::Ne);
        // The smallest integer, or behind it by less than 1, or by more.
        self.asm.alu_imm(Width::B32, Alu::Cmp, RDX, 1 << 21);
        let more = self.asm.skip_if(Cc::Ae);
        self.asm.mov(Width::B32, RCX, RDX);
        self.asm.test(Width::B32, RCX, RCX);
        let exact = self.asm.skip_if(Cc::E);
        self.asm.mov_imm(RCX, INEXACT);
        self.asm.land(exact);
        self.asm.land(more);
        self.asm.land(invalid);
        let fpsr = Mem::state(core::mem::offset_of!(state::Cpu, fpsr));
        self.asm.alu_to(Width::B32, Alu::Or, fpsr, RCX);
    }
}
