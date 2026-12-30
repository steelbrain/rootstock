//! Floating point under FPCR.AH, NEP and FIZ (FEAT_AFP), which a program sets that translates x86 code itself.
//!
//! With AH and NEP both set, ARM's answers are x86's: which NaN comes out and with which sign, what FMAX gives for two zeros, when a result
//! is tiny, and that a scalar result leaves the rest of a register alone. So the plain instruction is all there is, no exception is
//! unmasked, and MXCSR has FIZ and FZ as its own two modes ([`Ctx::FP_AS_X86`]). What programs of that kind have no use for is the
//! runtime's, and so is everything under any other mixture of the three bits ([`Ctx::FP_BY_HAND`]).

use a64::{
    Fp1Op, Fp2Op, Fp3Op, Inst, Lanes, Round, Size, V, V2Op, V3Op, VAcrossOp, VNarrowOp, VPairOp,
};
use unit::Ctx;

use super::lanes::Shape;
use super::{AS_MXCSR, DOWN, QUIET, TO_EVEN, TO_ZERO, UP, by, width};
use crate::asm::{Alu, Cc, RAX, Vop, Width, Xmm};
use crate::emit::{Done, Emitter, Uncovered};
use crate::vop::*;

/// The predicates of `VCMPPS` for comparisons as FCMEQ, FCMGE and FCMGT do them, with the operands exchanged: only the first is quiet for
/// a quiet NaN.
const EQUAL: u8 = 0;
const LESS: u8 = 1;
const LESS_OR_EQUAL: u8 = 2;

/// Whether what the instruction gives, or tells of, may depend on the three bits.
fn calculates(inst: &Inst) -> bool {
    match *inst {
        Inst::Fp1 { op, .. } => op != Fp1Op::Mov,
        Inst::Fp2 { .. }
        | Inst::Fp3 { .. }
        | Inst::Fcvt { .. }
        | Inst::Bfcvt { .. }
        | Inst::Fcmp { .. }
        | Inst::FcmpZero { .. }
        | Inst::Fccmp { .. }
        | Inst::FpToInt { .. }
        | Inst::IntToFp { .. }
        | Inst::Fjcvtzs { .. }
        | Inst::Fcvtl { .. }
        | Inst::VFixed { .. }
        | Inst::Fcadd { .. }
        | Inst::Fcmla { .. }
        | Inst::FcmlaElem { .. } => true,
        Inst::V3 { op, .. } | Inst::VElem { op, .. } => {
            use V3Op::{
                Bfdot, Bfmlalb, Bfmlalt, Bfmmla, Fabd, Facge, Facgt, Fadd, Faddp, Fcmeq, Fcmge,
                Fcmgt, Fdiv, Fmax, Fmaxnm, Fmaxnmp, Fmaxp, Fmin, Fminnm, Fminnmp, Fminp, Fmla,
                Fmlal, Fmlal2, Fmls, Fmlsl, Fmlsl2, Fmul, Fmulx, Frecps, Frsqrts, Fsub,
            };
            matches!(
                op,
                Bfdot
                    | Bfmlalb
                    | Bfmlalt
                    | Bfmmla
                    | Fabd
                    | Facge
                    | Facgt
                    | Fadd
                    | Faddp
                    | Fcmeq
                    | Fcmge
                    | Fcmgt
                    | Fdiv
                    | Fmax
                    | Fmaxnm
                    | Fmaxnmp
                    | Fmaxp
                    | Fmin
                    | Fminnm
                    | Fminnmp
                    | Fminp
                    | Fmla
                    | Fmlal
                    | Fmlal2
                    | Fmls
                    | Fmlsl
                    | Fmlsl2
                    | Fmul
                    | Fmulx
                    | Frecps
                    | Frsqrts
                    | Fsub
            )
        }
        Inst::V2 { op, .. } => {
            use V2Op::{
                Fabs, Fcmeq, Fcmge, Fcmgt, Fcmle, Fcmlt, Fcvtas, Fcvtau, Fcvtms, Fcvtmu, Fcvtns,
                Fcvtnu, Fcvtps, Fcvtpu, Fcvtzs, Fcvtzu, Fneg, Frecpe, Frecpx, Frint32x, Frint32z,
                Frint64x, Frint64z, Frinta, Frinti, Frintm, Frintn, Frintp, Frintx, Frintz,
                Frsqrte, Fsqrt, Scvtf, Ucvtf,
            };
            matches!(
                op,
                Fabs | Fcmeq
                    | Fcmge
                    | Fcmgt
                    | Fcmle
                    | Fcmlt
                    | Fcvtas
                    | Fcvtau
                    | Fcvtms
                    | Fcvtmu
                    | Fcvtns
                    | Fcvtnu
                    | Fcvtps
                    | Fcvtpu
                    | Fcvtzs
                    | Fcvtzu
                    | Fneg
                    | Frecpe
                    | Frecpx
                    | Frint32x
                    | Frint32z
                    | Frint64x
                    | Frint64z
                    | Frinta
                    | Frinti
                    | Frintm
                    | Frintn
                    | Frintp
                    | Frintx
                    | Frintz
                    | Frsqrte
                    | Fsqrt
                    | Scvtf
                    | Ucvtf
            )
        }
        Inst::VNarrow { op, .. } => {
            matches!(op, VNarrowOp::Fcvtn | VNarrowOp::Fcvtxn | VNarrowOp::Bfcvtn)
        }
        Inst::VAcross { op, .. } => matches!(
            op,
            VAcrossOp::Fmaxv | VAcrossOp::Fminv | VAcrossOp::Fmaxnmv | VAcrossOp::Fminnmv
        ),
        Inst::VPair { op, .. } => op != VPairOp::Addp,
        _ => false,
    }
}

/// The instruction for one S, one D, all S or all D.
type Four = [Vop; 4];

const fn of(four: Four, shape: Shape) -> Vop {
    let is_double = matches!(shape.esz, Size::D) as usize;
    match shape.lanes {
        Lanes::One => four[is_double],
        _ => four[2 + is_double],
    }
}

const COMPARE: Four = [VCMPSS, VCMPSD, VCMPPS, VCMPPD];
const ROOT: Four = [VSQRTSS, VSQRTSD, VSQRTPS, VSQRTPD];
const ROUND: Four = [VROUNDSS, VROUNDSD, VROUNDPS, VROUNDPD];

const fn of_two(op: Fp2Op) -> Option<Four> {
    Some(match op {
        Fp2Op::Add => [VADDSS, VADDSD, VADDPS, VADDPD],
        Fp2Op::Sub => [VSUBSS, VSUBSD, VSUBPS, VSUBPD],
        Fp2Op::Mul => [VMULSS, VMULSD, VMULPS, VMULPD],
        Fp2Op::Div => [VDIVSS, VDIVSD, VDIVPS, VDIVPD],
        Fp2Op::Max => [VMAXSS, VMAXSD, VMAXPS, VMAXPD],
        Fp2Op::Min => [VMINSS, VMINSD, VMINPS, VMINPD],
        // x86 has nothing that takes a number rather than a NaN, nor the negative of a product.
        Fp2Op::MaxNm | Fp2Op::MinNm | Fp2Op::Nmul => return None,
    })
}

impl Emitter<'_> {
    /// Whether FPCR has any of the three bits.
    pub(super) fn is_alternate(&self) -> bool {
        self.ctx.is_alternate()
    }

    /// Every instruction for which the three bits matter, if one is set.
    pub(crate) fn alternate(&mut self, inst: &Inst) -> Done {
        if !self.is_alternate() || !calculates(inst) {
            return Err(Uncovered);
        }
        if self.ctx.has(Ctx::FP_AS_X86) && self.as_x86(inst) {
            return Ok(());
        }
        self.operate();
        if inst.defs().nzcv != 0 {
            self.flags_are_saved();
        }
        Ok(())
    }

    /// By x86's instruction for it. False, and nothing is done, if that is left to the runtime.
    fn as_x86(&mut self, inst: &Inst) -> bool {
        match *inst {
            Inst::Fp1 {
                op,
                size: esz @ (Size::S | Size::D),
                vd,
                vn,
            } => {
                let shape = Shape {
                    lanes: Lanes::One,
                    esz,
                };
                match op {
                    Fp1Op::Sqrt => self.beside(of(ROOT, shape), None, vd, vd, vn),
                    Fp1Op::RintN => self.rounded(TO_EVEN | QUIET, shape, vd, vn),
                    Fp1Op::RintM => self.rounded(DOWN | QUIET, shape, vd, vn),
                    Fp1Op::RintP => self.rounded(UP | QUIET, shape, vd, vn),
                    Fp1Op::RintZ => self.rounded(TO_ZERO, shape, vd, vn),
                    Fp1Op::RintX => self.rounded(AS_MXCSR, shape, vd, vn),
                    Fp1Op::RintI => self.rounded(AS_MXCSR | QUIET, shape, vd, vn),
                    Fp1Op::Rint32Z => self.rounded_within(Width::B32, TO_ZERO, esz, vd, vn),
                    Fp1Op::Rint64Z => self.rounded_within(Width::B64, TO_ZERO, esz, vd, vn),
                    Fp1Op::Rint32X => {
                        self.rounded_within(Width::B32, AS_MXCSR | QUIET, esz, vd, vn);
                    }
                    Fp1Op::Rint64X => {
                        self.rounded_within(Width::B64, AS_MXCSR | QUIET, esz, vd, vn);
                    }
                    Fp1Op::Mov | Fp1Op::Abs | Fp1Op::Neg | Fp1Op::RintA => return false,
                }
            }
            Inst::Fp2 {
                op,
                size: esz @ (Size::S | Size::D),
                vd,
                vn,
                vm,
            } => {
                let Some(four) = of_two(op) else {
                    return false;
                };
                let shape = Shape {
                    lanes: Lanes::One,
                    esz,
                };
                self.beside(of(four, shape), None, vd, vn, vm);
            }
            Inst::Fp3 {
                op,
                size: size @ (Size::S | Size::D),
                vd,
                vn,
                vm,
                va,
            } => {
                let (single, double) = match op {
                    Fp3Op::Madd => (VFMADD231SS, VFMADD231SD),
                    Fp3Op::Msub => (VFNMADD231SS, VFNMADD231SD),
                    Fp3Op::Nmadd => (VFNMSUB231SS, VFNMSUB231SD),
                    Fp3Op::Nmsub => (VFMSUB231SS, VFMSUB231SD),
                };
                self.product_added(by(size, single, double), vd, va, vn, vm);
            }
            Inst::Fcvt { from, to, vd, vn } => {
                let op = match (from, to) {
                    (Size::S, Size::D) => VCVTSS2SD,
                    (Size::D, Size::S) => VCVTSD2SS,
                    _ => return false,
                };
                self.beside(op, None, vd, vd, vn);
            }
            Inst::Fcmp {
                signal,
                size: size @ (Size::S | Size::D),
                vn,
                vm,
            } => self.compare_float(signal, size, vn, Some(vm)),
            Inst::FcmpZero {
                signal,
                size: size @ (Size::S | Size::D),
                vn,
            } => self.compare_float(signal, size, vn, None),
            Inst::Fccmp {
                signal,
                size: size @ (Size::S | Size::D),
                vn,
                vm,
                nzcv,
                cond,
            } => self.compare_float_if(cond, nzcv, signal, size, vn, vm),
            Inst::FpToInt {
                sf,
                signed: true,
                round: Round::Z,
                size: size @ (Size::S | Size::D),
                fbits: 0,
                rd,
                vn,
            } => {
                let [t, ..] = self.vector_scratch();
                let n = self.vector_read_low(vn, size, t);
                self.cut(size, width(sf), RAX, n);
                self.leave_the_least(width(sf));
                let to = self.dest(rd, RAX);
                if to != RAX {
                    self.asm.mov(Width::B64, to, RAX);
                }
                self.write(rd, to);
            }
            Inst::IntToFp {
                sf,
                signed: true,
                size: size @ (Size::S | Size::D),
                fbits: 0,
                vd,
                rn,
            } => {
                let [t, ..] = self.vector_scratch();
                let from = self.operand(rn, RAX);
                let rest = self.vector_read(vd, t);
                let to = self.vector_dest(vd, t);
                let op = by(size, VCVTSI2SS, VCVTSI2SD);
                self.asm.vector_from(op, width(sf), to, rest, from);
                self.vector_write(vd, to);
            }
            Inst::V3 {
                op,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
                vm,
            } => return self.lanes_as_x86(op, Shape { lanes, esz }, vd, vn, vm),
            Inst::V2 {
                op,
                esz: esz @ (Size::S | Size::D),
                lanes,
                vd,
                vn,
            } => return self.one_vector_as_x86(op, Shape { lanes, esz }, vd, vn),
            Inst::Fcvtl {
                esz: Size::S,
                q,
                vd,
                vn,
            } => {
                let [t, ..] = self.vector_scratch();
                let mut from = self.vector_operand(vn);
                if q {
                    self.vector1_imm(VPSHUFD, t, from, 0b1110);
                    from = t.into();
                }
                let to = self.vector_dest(vd, t);
                self.vector1(VCVTPS2PD, to, from);
                self.vector_write(vd, to);
            }
            Inst::VNarrow {
                op: VNarrowOp::Fcvtn,
                esz: Size::S,
                lanes: Lanes::Low,
                vd,
                vn,
            } => {
                let [t, ..] = self.vector_scratch();
                let n = self.vector_operand(vn);
                let to = self.vector_dest(vd, t);
                self.vector1(VCVTPD2PS, to, n);
                self.vector_write_low(vd, Size::D, to);
            }
            _ => return false,
        }
        true
    }

    /// `vd` = `op` of `vn` and `vm`, or of `vm` alone, with what `vn` has above it.
    fn beside(&mut self, op: Vop, immediate: Option<u8>, vd: V, vn: V, vm: V) {
        let [t, ..] = self.vector_scratch();
        let m = self.vector_operand(vm);
        let n = self.vector_read(vn, t);
        let to = self.vector_dest(vd, t);
        match immediate {
            Some(immediate) => self.asm.vector_imm(op, to, n, m, immediate),
            None => self.asm.vector(op, to, n, m),
        }
        self.vector_write(vd, to);
    }

    /// `vd` = `op` of the addend `va` and the factors. Of NaNs x86 takes the first factor's, then the second's.
    fn product_added(&mut self, op: Vop, vd: V, va: V, vn: V, vm: V) {
        let [t, u, _] = self.vector_scratch();
        let a = self.vector_read(va, t);
        let n = self.vector_read(vn, u);
        let m = self.vector_operand(vm);
        let to = if va == vd { a } else { t };
        self.asm.vector_copy(to, a);
        self.asm.vector(op, to, n, m);
        self.vector_write(vd, to);
    }

    fn rounded(&mut self, rounding: u8, shape: Shape, vd: V, vn: V) {
        let op = of(ROUND, shape);
        match shape.lanes {
            Lanes::One => self.beside(op, Some(rounding), vd, vd, vn),
            _ => {
                let [t, ..] = self.vector_scratch();
                let n = self.source(vn, shape, t);
                self.vector1_imm(op, t, n, rounding);
                self.write_lanes(vd, shape, t, false);
            }
        }
    }

    /// FRINT32 and FRINT64: as an integer is made of it, which tells of what is lost, and then the number itself.
    fn rounded_within(&mut self, integer: Width, rounding: u8, size: Size, vd: V, vn: V) {
        let [_, u, _] = self.vector_scratch();
        let n = self.vector_read_low(vn, size, u);
        if rounding == TO_ZERO {
            self.cut(size, integer, RAX, n);
        } else {
            let op = by(size, VCVTSS2SI, VCVTSD2SI);
            self.asm.general_from(op, integer, RAX, n);
        }
        self.leave_the_least(integer);
        let one = Shape {
            lanes: Lanes::One,
            esz: size,
        };
        self.rounded(rounding, one, vd, vn);
    }

    /// Leaves the least integer in `rax` to the runtime: x86 makes that of a NaN and of all that is out of reach.
    fn leave_the_least(&mut self, integer: Width) {
        self.asm.alu_imm(integer, Alu::Cmp, RAX, 1);
        self.rare_if(Cc::O);
    }

    /// The same for each S lane.
    fn leave_least_lanes(&mut self, integers: Xmm) {
        let [_, u, _] = self.vector_scratch();
        let least = self.asm.constant(0x8000_0000_8000_0000_8000_0000_8000_0000);
        self.asm.vector(VPCMPEQD, u, integers, least);
        self.asm.vector_flags(VPTEST, u, u);
        self.rare_if(Cc::Ne);
    }

    fn lanes_as_x86(&mut self, op: V3Op, shape: Shape, vd: V, vn: V, vm: V) -> bool {
        let [t, u, _] = self.vector_scratch();
        let is_double = shape.esz == Size::D;
        let two = match op {
            V3Op::Fadd => Fp2Op::Add,
            V3Op::Fsub => Fp2Op::Sub,
            V3Op::Fmul => Fp2Op::Mul,
            V3Op::Fdiv => Fp2Op::Div,
            V3Op::Fmax => Fp2Op::Max,
            V3Op::Fmin => Fp2Op::Min,
            // The operands are exchanged, and what is above a scalar's comes from the second one on ARM too.
            V3Op::Fcmeq => return self.compared(EQUAL, shape, vd, [vm, vn]),
            V3Op::Fcmge => return self.compared(LESS_OR_EQUAL, shape, vd, [vm, vn]),
            V3Op::Fcmgt => return self.compared(LESS, shape, vd, [vm, vn]),
            V3Op::Fmla | V3Op::Fmls if shape.lanes == Lanes::Full => {
                let op = match (op, is_double) {
                    (V3Op::Fmla, false) => VFMADD231PS,
                    (V3Op::Fmla, true) => VFMADD231PD,
                    (_, false) => VFNMADD231PS,
                    (_, true) => VFNMADD231PD,
                };
                self.product_added(op, vd, vd, vn, vm);
                return true;
            }
            _ => return false,
        };
        let Some(four) = of_two(two) else {
            return false;
        };
        match shape.lanes {
            Lanes::Full => self.beside(of(four, shape), None, vd, vn, vm),
            // Zero by zero, as above the two lanes, is invalid.
            Lanes::Low if two != Fp2Op::Div => {
                let n = self.source(vn, shape, t);
                let m = self.source(vm, shape, u);
                self.asm.vector(of(four, shape), t, n, m);
                self.write_lanes(vd, shape, t, false);
            }
            _ => return false,
        }
        true
    }

    /// Masks of a comparison. A scalar's has what the first one has above it.
    fn compared(&mut self, predicate: u8, shape: Shape, vd: V, [first, second]: [V; 2]) -> bool {
        let [t, u, _] = self.vector_scratch();
        let a = match shape.lanes {
            Lanes::Low => self.source(first, shape, t),
            _ => self.vector_read(first, t),
        };
        let b = self.source(second, shape, u);
        let (a, b) = (self.known(a, t), self.known(b, u));
        self.asm.vector_imm(of(COMPARE, shape), t, a, b, predicate);
        match shape.lanes {
            Lanes::One => self.vector_write(vd, t),
            _ => self.write_lanes(vd, shape, t, false),
        }
        true
    }

    fn one_vector_as_x86(&mut self, op: V2Op, shape: Shape, vd: V, vn: V) -> bool {
        let [t, u, w] = self.vector_scratch();
        let compared = match op {
            V2Op::Fcmeq => Some((EQUAL, false)),
            V2Op::Fcmge => Some((LESS_OR_EQUAL, false)),
            V2Op::Fcmgt => Some((LESS, false)),
            V2Op::Fcmle => Some((LESS_OR_EQUAL, true)),
            V2Op::Fcmlt => Some((LESS, true)),
            _ => None,
        };
        if let Some((predicate, number_first)) = compared {
            let n = self.source(vn, shape, u);
            let n = self.known(n, u);
            self.zero(w);
            let (a, b) = if number_first { (n, w) } else { (w, n) };
            self.asm.vector_imm(of(COMPARE, shape), t, a, b, predicate);
            // Beside a scalar's there are zeros in each mode.
            self.write_lanes(vd, shape, t, false);
            return true;
        }
        if shape.lanes == Lanes::One {
            return false;
        }
        let rounding = match op {
            V2Op::Fsqrt => {
                let n = self.source(vn, shape, t);
                self.vector1(of(ROOT, shape), t, n);
                self.write_lanes(vd, shape, t, false);
                return true;
            }
            V2Op::Frintn => TO_EVEN | QUIET,
            V2Op::Frintm => DOWN | QUIET,
            V2Op::Frintp => UP | QUIET,
            V2Op::Frintz => TO_ZERO,
            V2Op::Frintx => AS_MXCSR,
            V2Op::Frinti => AS_MXCSR | QUIET,
            // Of doubles only AVX-512 has the first and the last of these.
            V2Op::Fcvtzs | V2Op::Scvtf | V2Op::Frint32z | V2Op::Frint32x
                if shape.esz == Size::S =>
            {
                let n = self.source(vn, shape, t);
                if op == V2Op::Scvtf {
                    self.vector1(VCVTDQ2PS, t, n);
                    self.write_lanes(vd, shape, t, false);
                    return true;
                }
                let is_cut = op != V2Op::Frint32x;
                let to_integers = if is_cut { VCVTTPS2DQ } else { VCVTPS2DQ };
                self.vector1(to_integers, w, n);
                self.leave_least_lanes(w);
                if op == V2Op::Fcvtzs {
                    self.write_lanes(vd, shape, w, false);
                    return true;
                }
                if is_cut { TO_ZERO } else { AS_MXCSR | QUIET }
            }
            _ => return false,
        };
        self.rounded(rounding, shape, vd, vn);
        true
    }
}
