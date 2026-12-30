//! Integer arithmetic, logic, shifts, moves and selections on general registers.

use a64::{
    BitfieldOp, Cond, Extend, Fill, Inst, LogicOp, MinMaxOp, MovOp, Reg, SelOp, Shift as ArmShift,
    Size, UnaryOp,
};

use crate::asm::{Alu, Cc, Count, Gpr, Mem, RAX, RCX, RDX, Rm, Shift, Short, Wide, Width};
use crate::branch::unread_modifier;
use crate::emit::{Done, Emitter, Form, Test, Uncovered};
use crate::region::Kind;

const fn width(sf: bool) -> Width {
    if sf { Width::B64 } else { Width::B32 }
}

const fn bits(width: Width) -> u8 {
    match width {
        Width::B8 => 8,
        Width::B16 => 16,
        Width::B32 => 32,
        Width::B64 => 64,
    }
}

/// Where BFM and its kin take a field from, and where it goes: its length, and the lowest bit of each.
const fn field(size: u8, r: u8, s: u8) -> (u8, u8, u8) {
    if s >= r {
        (s - r + 1, r, 0)
    } else {
        (s + 1, 0, size - r)
    }
}

/// The part of a register that has this many bits, if one does.
const fn part(length: u8) -> Option<Width> {
    match length {
        8 => Some(Width::B8),
        16 => Some(Width::B16),
        32 => Some(Width::B32),
        _ => None,
    }
}

/// `length` ones, from bit 0 on.
const fn low_ones(length: u8) -> u64 {
    u64::MAX >> (64 - length)
}

/// A constant as an operand of 32 bits, whose sign the CPU extends to 64.
fn short(w: Width, value: u64) -> Option<i32> {
    match w {
        Width::B64 => i32::try_from(value as i64).ok(),
        _ => Some(value as i32),
    }
}

impl Emitter<'_> {
    /// The instructions of this module.
    pub(crate) fn integer(&mut self, inst: &Inst) -> Done {
        match *inst {
            Inst::Adr { rd, off } => {
                self.address_of(rd, i64::from(self.word()) * 4 + i64::from(off))
            }
            Inst::Adrp { rd, off } => {
                let mut to = ((i64::from(self.word()) * 4) & !0xfff) + off;
                // With the ADD that follows it is one address.
                if let Some(Inst::AddSubImm {
                    sf: true,
                    sub: false,
                    s: false,
                    rd: sum,
                    rn,
                    imm,
                }) = self.next()
                    && sum == rd
                    && rn == rd
                    && rd != Reg::ZR
                {
                    to += i64::from(imm);
                    self.fuse();
                }
                self.address_of(rd, to);
            }
            Inst::AddSubImm {
                sf,
                sub,
                s,
                rd,
                rn,
                imm,
            } => self.add_constant(width(sf), sub, s, rd, rn, imm as i32),
            Inst::AddSubReg {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
                shift,
                amount,
            } => {
                let w = width(sf);
                if !sub && !s && shift == ArmShift::Lsl && (1..=3).contains(&amount) {
                    let m = self.read(rm, RCX);
                    self.add_scaled(w, rd, rn, m, amount);
                } else {
                    let place = self.operand_place(!sub && !s, rd, rn);
                    let m = self.shifted(w, rm, shift, amount, place);
                    self.add(w, sub, s, rd, rn, m);
                }
            }
            Inst::AddSubExt {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
                ext,
                amount,
            } => {
                let w = width(sf);
                let m = self.extended(w, rm, ext);
                if !sub && !s && (1..=3).contains(&amount) {
                    let m = self.in_register(w, m, RCX);
                    self.add_scaled(w, rd, rn, m, amount);
                } else {
                    let m = self.times(w, m, amount);
                    self.add(w, sub, s, rd, rn, m);
                }
            }
            Inst::AddSubCarry {
                sf,
                sub,
                s,
                rd,
                rn,
                rm,
            } => self.add_carry(width(sf), sub, s, rd, rn, rm),
            Inst::LogicImm {
                sf,
                op,
                rd,
                rn,
                imm,
            } => self.logic_constant(width(sf), op, rd, rn, imm),
            Inst::LogicReg {
                sf,
                op,
                invert,
                rd,
                rn,
                rm,
                shift,
                amount,
            } => {
                let w = width(sf);
                let commutes = op == LogicOp::Eor || !invert && op != LogicOp::Ands;
                let place = self.operand_place(commutes, rd, rn);
                let m = self.shifted(w, rm, shift, amount, place);
                self.logic(w, op, invert, rd, rn, m);
            }
            Inst::MovWide {
                sf,
                op,
                rd,
                imm,
                shift,
            } => self.move_wide(sf, op, rd, imm, shift),
            Inst::Bitfield {
                sf,
                op,
                rd,
                rn,
                immr,
                imms,
            } => match op {
                BitfieldOp::Bfm => self.insert_field(width(sf), rd, rn, immr, imms),
                BitfieldOp::Sbfm => self.extract_field(width(sf), true, rd, rn, immr, imms),
                BitfieldOp::Ubfm => self.extract_field(width(sf), false, rd, rn, immr, imms),
            },
            Inst::Extr {
                sf,
                rd,
                rn,
                rm,
                lsb,
            } => self.extract(width(sf), rd, rn, rm, lsb),
            Inst::ShiftReg { sf, op, rd, rn, rm } => {
                self.shift_by_register(width(sf), op, rd, rn, rm);
            }
            Inst::Div {
                sf,
                signed,
                rd,
                rn,
                rm,
            } => self.divide(width(sf), signed, rd, rn, rm),
            Inst::Crc32 {
                c: true,
                size,
                rd,
                rn,
                rm,
            } => {
                let w = match size {
                    Size::B => Width::B8,
                    Size::H => Width::B16,
                    Size::S => Width::B32,
                    Size::D | Size::Q => Width::B64,
                };
                self.copy(Width::B32, RAX, rn);
                let m = self.operand(rm, RCX);
                self.asm.crc32c(w, RAX, m);
                self.write(rd, RAX);
            }
            Inst::MulAdd {
                sf,
                sub,
                rd,
                rn,
                rm,
                ra,
            } => self.multiply_add(width(sf), sub, rd, rn, rm, ra),
            Inst::MulAddLong {
                signed,
                sub,
                rd,
                rn,
                rm,
                ra,
            } => {
                let wait = self.flags_wait();
                for (to, from) in [(if wait { RDX } else { RAX }, rn), (RCX, rm)] {
                    let from = self.operand(from, to);
                    if signed {
                        self.asm.sign_extend(Width::B64, Width::B32, to, from);
                    } else {
                        self.asm.mov(Width::B32, to, from);
                    }
                }
                if wait {
                    self.asm.mulx(RCX, RAX, RCX);
                } else {
                    self.asm.imul(Width::B64, RAX, RCX);
                }
                self.accumulate(Width::B64, sub, rd, ra);
            }
            Inst::MulHigh { signed, rd, rn, rm } => {
                if self.whole_product([rn, rm], rd, Some(signed)) {
                    return Ok(());
                }
                if signed {
                    self.copy(Width::B64, RAX, rn);
                    let m = self.operand(rm, RCX);
                    self.asm.wide(Width::B64, Wide::Imul, m);
                    self.write(rd, RDX);
                } else {
                    self.copy(Width::B64, RDX, rn);
                    let m = self.operand(rm, RCX);
                    let to = self.dest(rd, RAX);
                    self.asm.mulx(to, RCX, m);
                    self.write(rd, to);
                }
            }
            Inst::Unary { sf, op, rd, rn } => self.unary(width(sf), op, rd, rn),
            Inst::MinMax { sf, op, rd, rn, rm } => {
                let m = self.read(rm, RCX);
                self.min_max(width(sf), op, rd, rn, m);
            }
            Inst::MinMaxImm {
                sf,
                op,
                rd,
                rn,
                imm,
            } => {
                self.asm.mov_imm(RCX, i64::from(imm) as u64);
                self.min_max(width(sf), op, rd, rn, RCX);
            }
            Inst::CondSel {
                sf,
                op,
                rd,
                rn,
                rm,
                cond,
            } => {
                let test = self.test(cond);
                self.select(width(sf), op, rd, rn, rm, test);
            }
            Inst::CondCmpReg { .. } | Inst::CondCmpImm { .. } => {
                let Some(first) = CompareIf::of(inst) else {
                    return Err(Uncovered);
                };
                if !self.compare_and_go(first) {
                    self.compare_if(first);
                }
            }
            _ => return Err(Uncovered),
        }
        Ok(())
    }

    fn address_of(&mut self, rd: Reg, add: i64) {
        let to = self.dest(rd, RAX);
        self.guest_address(to, add);
        self.write(rd, to);
    }

    // ------------------------------------------------------------------ second operands

    /// Where to make the second operand of `rd = rn op ..`: where the result goes, if `op` commutes and
    /// `rn` is elsewhere, which saves a copy; or `rcx`.
    fn operand_place(&self, commutes: bool, rd: Reg, rn: Reg) -> Gpr {
        let (home, to) = (self.home(rn), self.dest(rd, RAX));
        if commutes
            && ![rd, rn].contains(&Reg::ZR)
            && home != Some(to)
            && (home.is_some() || to != RAX)
        {
            to
        } else {
            RCX
        }
    }

    /// `rm` shifted, in `to` if it isn't as it is somewhere.
    fn shifted(&mut self, w: Width, rm: Reg, shift: ArmShift, amount: u8, to: Gpr) -> Rm {
        let m = self.operand(rm, RCX);
        if amount == 0 || rm == Reg::ZR {
            return m;
        }
        let op = match shift {
            ArmShift::Ror => {
                self.asm.rorx(w, to, m, amount);
                return to.into();
            }
            ArmShift::Lsl => Shift::Shl,
            ArmShift::Lsr => Shift::Shr,
            ArmShift::Asr => Shift::Sar,
        };
        self.shift(w, op, to, m, amount);
        to.into()
    }

    /// `to`, scratch or the destination's home, `= from op by`. May overwrite `rcx`; `by` isn't 0.
    fn shift(&mut self, w: Width, op: Shift, to: Gpr, from: impl Into<Rm>, by: u8) {
        let from = from.into();
        match from {
            Rm::Reg(from) if op == Shift::Shl && by <= 3 && (from != to || self.flags_wait()) => {
                self.asm.lea_scaled(w, to, from, by);
            }
            _ if self.flags_wait() && from != Rm::Reg(RCX) => {
                self.asm.mov_imm(RCX, by.into());
                self.asm.shift_by(w, op, to, from, RCX);
            }
            _ => {
                if from != Rm::Reg(to) {
                    self.asm.mov(w, to, from);
                }
                self.asm.shift(w, op, to, by);
            }
        }
    }

    /// The operand in a register: where it is, or in `scratch`.
    fn in_register(&mut self, w: Width, operand: Rm, scratch: Gpr) -> Gpr {
        match operand {
            Rm::Reg(register) => register,
            Rm::Mem(_) => {
                self.asm.mov(w, scratch, operand);
                scratch
            }
        }
    }

    /// `rm` extended to `w`, in `rcx` if it isn't as it is somewhere.
    fn extended(&mut self, w: Width, rm: Reg, ext: Extend) -> Rm {
        let m = self.operand(rm, RCX);
        let (from, signed) = match ext {
            Extend::Uxtb => (Width::B8, false),
            Extend::Uxth => (Width::B16, false),
            Extend::Uxtw => (Width::B32, false),
            Extend::Uxtx => (Width::B64, false),
            Extend::Sxtb => (Width::B8, true),
            Extend::Sxth => (Width::B16, true),
            Extend::Sxtw => (Width::B32, true),
            Extend::Sxtx => (Width::B64, true),
        };
        if bits(from) >= bits(w) {
            return m;
        }
        self.extend(w, signed, from, RCX, m);
        RCX.into()
    }

    fn extend(&mut self, w: Width, signed: bool, part: Width, to: Gpr, from: impl Into<Rm>) {
        if signed {
            self.asm.sign_extend(w, part, to, from);
        } else {
            self.asm.zero_extend(part, to, from);
        }
    }

    /// `m` shifted left by up to 4, in `rcx` if that is anything.
    fn times(&mut self, w: Width, m: Rm, amount: u8) -> Rm {
        if amount == 0 {
            return m;
        }
        let m = self.in_register(w, m, RCX);
        self.asm.lea_scaled(w, RCX, m, amount.min(3));
        if amount > 3 {
            self.asm.lea_scaled(w, RCX, RCX, amount - 3);
        }
        RCX.into()
    }

    // ------------------------------------------------------------------ addition

    /// `rd = rn op m`, for an `op` that commutes. `m` is as for [`Emitter::logic`].
    fn binary(&mut self, w: Width, op: Alu, rd: Reg, rn: Reg, m: Rm) {
        let to = self.dest(rd, RAX);
        if m == Rm::Reg(to) {
            let n = self.operand(rn, RAX);
            self.asm.alu(w, op, to, n);
        } else {
            self.copy_to(w, to, rn);
            self.asm.alu(w, op, to, m);
        }
    }

    /// `to`, scratch or the destination's home, = the value.
    fn copy_to(&mut self, w: Width, to: Gpr, from: Reg) {
        let from = self.operand(from, to);
        // A copy of 32 bits to itself is one: it clears the upper half. All that follow here do.
        if from != Rm::Reg(to) {
            self.asm.mov(w, to, from);
        }
    }

    /// The register = `value`.
    pub(crate) fn write_constant(&mut self, rd: Reg, value: u64) {
        if rd != Reg::ZR
            && let Ok(value) = i32::try_from(value.cast_signed())
            && let Rm::Mem(slot) = self.operand(rd, RAX)
        {
            return self.asm.store_imm(Width::B64, slot, value);
        }
        let to = self.dest(rd, RAX);
        self.asm.mov_imm(to, value);
        self.write(rd, to);
    }

    fn add(&mut self, w: Width, sub: bool, s: bool, rd: Reg, rn: Reg, m: Rm) {
        if s {
            return self.add_and_compare(w, sub, rd, rn, m);
        }
        if rd == Reg::ZR {
            return;
        }
        if !sub {
            let n = self.operand(rn, RAX);
            let to = self.dest(rd, RAX);
            if !self.flags_wait() && n == Rm::Reg(to) {
                self.asm.alu(w, Alu::Add, to, m);
            } else if !self.flags_wait() && m == Rm::Reg(to) {
                self.asm.alu(w, Alu::Add, to, n);
            } else {
                let m = self.in_register(w, m, RCX);
                return self.add_scaled(w, rd, rn, m, 0);
            }
            return self.write(rd, to);
        }
        let to = self.dest(rd, RAX);
        if self.flags_wait() {
            // rn - m = rn + !m + 1
            if m != Rm::Reg(RCX) {
                self.asm.mov(w, RCX, m);
            }
            self.asm.not(w, RCX);
            if rn == Reg::ZR {
                self.asm.lea(w, to, Mem::at(RCX, 1));
            } else {
                let n = self.read(rn, RAX);
                self.asm.lea(w, to, Mem::indexed(n, RCX, 0, 1));
            }
        } else if rn == Reg::ZR {
            if m != Rm::Reg(to) {
                self.asm.mov(w, to, m);
            }
            self.asm.neg(w, to);
        } else if m == Rm::Reg(to) {
            let n = self.operand(rn, RAX);
            if n != m {
                self.asm.neg(w, to);
                self.asm.alu(w, Alu::Add, to, n);
            } else {
                self.asm.mov_imm(to, 0);
            }
        } else {
            self.copy_to(w, to, rn);
            self.asm.alu(w, Alu::Sub, to, m);
        }
        self.write(rd, to);
    }

    /// ADDS and SUBS.
    fn add_and_compare(&mut self, w: Width, sub: bool, rd: Reg, rn: Reg, m: Rm) {
        if rd == Reg::ZR {
            return self.compare(w, sub, rn, m);
        }
        let mut to = self.dest(rd, RAX);
        if m == Rm::Reg(to) {
            to = RAX;
        }
        self.copy_to(w, to, rn);
        self.asm
            .alu(w, if sub { Alu::Sub } else { Alu::Add }, to, m);
        self.set_flags(if sub { Form::Borrow } else { Form::Carry });
        self.write(rd, to);
    }

    /// `rd = rn + (m << amount)`. `m` is not `rax`.
    fn add_scaled(&mut self, w: Width, rd: Reg, rn: Reg, m: Gpr, amount: u8) {
        if rd == Reg::ZR {
            return;
        }
        let to = self.dest(rd, RAX);
        if rn == Reg::ZR {
            if amount == 0 {
                self.asm.mov(w, to, m);
            } else {
                self.asm.lea_scaled(w, to, m, amount);
            }
            return self.write(rd, to);
        }
        let mut address = Mem::indexed(self.read(rn, RAX), m, amount, 0);
        // As a base, rbp and r13 take a displacement, which some CPUs are slower with.
        if amount == 0 && address.base.0 & 7 == 5 {
            address = Mem::indexed(m, address.base, 0, 0);
        }
        self.asm.lea(w, to, address);
        self.write(rd, to);
    }

    pub(crate) fn add_constant(
        &mut self,
        w: Width,
        sub: bool,
        s: bool,
        rd: Reg,
        rn: Reg,
        value: i32,
    ) {
        if s && rd == Reg::ZR {
            return self.compare_constant(w, sub, rn, value);
        }
        let to = self.dest(rd, RAX);
        if !s {
            let n = self.read(rn, RAX);
            if value == 0 {
                if w == Width::B64 {
                    return self.write(rd, n);
                }
                self.asm.mov(w, to, n);
            } else {
                let value = if sub { -value } else { value };
                self.asm.lea(w, to, Mem::at(n, value));
            }
            return self.write(rd, to);
        }
        self.copy_to(w, to, rn);
        if !sub && self.has_intels_flags() {
            // AF would be the inverse.
            self.asm.alu_imm(w, Alu::Add, to, value);
            self.set_flags(Form::Carry);
        } else if sub || value != 0 {
            // Adding is subtracting the negative, flag for flag, but for 0.
            let value = if sub { value } else { -value };
            self.asm.alu_imm(w, Alu::Sub, to, value);
            self.set_flags(Form::Borrow);
        } else {
            self.asm.mov(w, to, to);
            self.asm.test(w, to, to);
            self.set_flags(Form::Logic);
        }
        self.write(rd, to);
    }

    /// The flags of `rn - m` or `rn + m`.
    fn compare(&mut self, w: Width, sub: bool, rn: Reg, m: Rm) {
        if sub {
            let n = self.read(rn, RAX);
            self.asm.alu(w, Alu::Cmp, n, m);
            self.set_flags(Form::Borrow);
        } else {
            self.copy(w, RAX, rn);
            self.asm.alu(w, Alu::Add, RAX, m);
            self.set_flags(Form::Carry);
        }
    }

    fn compare_constant(&mut self, w: Width, sub: bool, rn: Reg, value: i32) {
        if !sub && self.has_intels_flags() {
            self.copy(w, RAX, rn);
            self.asm.alu_imm(w, Alu::Add, RAX, value);
            return self.set_flags(Form::Carry);
        }
        let n = self.operand(rn, RAX);
        if sub || value != 0 {
            let value = if sub { value } else { -value };
            self.asm.alu_imm(w, Alu::Cmp, n, value);
            self.set_flags(Form::Borrow);
        } else {
            match n {
                Rm::Reg(n) => self.asm.test(w, n, n),
                Rm::Mem(_) => self.asm.alu_imm(w, Alu::Cmp, n, 0),
            }
            // A comparison with 0 leaves CF and OF clear, as AND does.
            self.set_flags(Form::Logic);
        }
    }

    fn add_carry(&mut self, w: Width, sub: bool, s: bool, rd: Reg, rn: Reg, rm: Reg) {
        // SBB takes a borrow, which is the inverse of ARM's carry.
        self.carry(sub);
        let m = self.operand(rm, RCX);
        let op = if sub { Alu::Sbb } else { Alu::Adc };
        let mut to = self.dest(rd, RAX);
        if m == Rm::Reg(to) {
            to = RAX;
        }
        self.copy_to(w, to, rn);
        self.asm.alu(w, op, to, m);
        if s {
            self.set_flags(if sub { Form::Borrow } else { Form::Carry });
        }
        self.write(rd, to);
    }

    // ------------------------------------------------------------------ logic

    fn logic_constant(&mut self, w: Width, op: LogicOp, rd: Reg, rn: Reg, value: u64) {
        if op == LogicOp::Orr && rn == Reg::ZR {
            return self.whole_constant(w, rd, value);
        }
        let s = op == LogicOp::Ands;
        let and = matches!(op, LogicOp::And | LogicOp::Ands);
        // Up to 31 bits, AND is the same in both widths, flags included.
        let w = if and && value <= 0x7fff_ffff {
            Width::B32
        } else {
            w
        };
        if s && rd == Reg::ZR && !self.has_intels_flags() {
            let n = self.operand(rn, RAX);
            if let Some(value) = short(w, value) {
                self.asm.test_imm(w, n, value);
            } else {
                self.asm.mov_imm(RCX, value);
                self.asm.test(w, n, RCX);
            }
            return self.set_flags(Form::Logic);
        }
        let to = self.dest(rd, RAX);
        let part = match value {
            0xff => Some(Width::B8),
            0xffff => Some(Width::B16),
            0xffff_ffff => Some(Width::B32),
            _ => None,
        };
        if op == LogicOp::And
            && let Some(part) = part
        {
            let n = self.operand(rn, RAX);
            self.asm.zero_extend(part, to, n);
            return self.write(rd, to);
        }
        self.copy_to(w, to, rn);
        let op = match op {
            LogicOp::And | LogicOp::Ands => Alu::And,
            LogicOp::Orr => Alu::Or,
            LogicOp::Eor => Alu::Xor,
        };
        if let Some(value) = short(w, value) {
            self.asm.alu_imm(w, op, to, value);
        } else {
            self.asm.mov_imm(RCX, value);
            self.asm.alu(w, op, to, RCX);
        }
        if s {
            self.set_logic_flags(w, to);
        }
        self.write(rd, to);
    }

    /// `m` is in `rax` only if that is where the result goes, and `rn` is in a register.
    fn logic(&mut self, w: Width, op: LogicOp, invert: bool, rd: Reg, rn: Reg, m: Rm) {
        let s = op == LogicOp::Ands;
        if rd == Reg::ZR && !s {
            return;
        }
        let to = self.dest(rd, RAX);
        if op == LogicOp::Orr && rn == Reg::ZR {
            if let (Rm::Reg(m), Width::B64, false) = (m, w, invert) {
                return self.write(rd, m);
            }
            self.asm.mov(w, to, m);
            if invert {
                self.asm.not(w, to);
            }
            return self.write(rd, to);
        }
        match op {
            LogicOp::And | LogicOp::Ands if invert => {
                let m = self.in_register(w, m, RCX);
                let n = self.operand(rn, RAX);
                self.asm.andn(w, to, m, n);
            }
            LogicOp::Ands if rd == Reg::ZR && !self.has_intels_flags() => {
                let n = self.read(rn, RAX);
                self.asm.test(w, m, n);
            }
            LogicOp::And | LogicOp::Ands => self.binary(w, Alu::And, rd, rn, m),
            LogicOp::Eor => {
                self.binary(w, Alu::Xor, rd, rn, m);
                if invert {
                    self.asm.not(w, to);
                }
            }
            LogicOp::Orr => {
                let m = if invert {
                    if m != Rm::Reg(RCX) {
                        self.asm.mov(w, RCX, m);
                    }
                    self.asm.not(w, RCX);
                    RCX.into()
                } else {
                    m
                };
                self.binary(w, Alu::Or, rd, rn, m);
            }
        }
        if s {
            self.set_logic_flags(w, to);
        }
        self.write(rd, to);
    }

    fn move_wide(&mut self, sf: bool, op: MovOp, rd: Reg, imm: u16, shift: u8) {
        let w = width(sf);
        let to = self.dest(rd, RAX);
        if op == MovOp::Movk {
            let old = self.operand(rd, RAX);
            // A load that is wider than the store before it waits until that is in the cache, and with it all that was stored
            // earlier. So a part alone is stored only where nobody reads the whole soon.
            if let (Rm::Mem(mut slot), true, false) = (old, sf, self.is_read_soon(rd)) {
                slot.disp += i32::from(shift / 8);
                return self.asm.store_imm(Width::B16, slot, i32::from(imm));
            }
            if let (Rm::Mem(_), Some((value, since))) = (old, self.constant_before(rd)) {
                // Whoever was stopped in between may come back with another value there, and then gets another unit.
                self.count_on_since(since);
                let value = value & !(0xffff << shift) | u64::from(imm) << shift;
                let bits = if sf { u64::MAX } else { u32::MAX.into() };
                return self.write_constant(rd, value & bits);
            }
            // Rotations bring its bits to the bottom and back, and leave EFLAGS alone.
            if shift != 0 || !sf || old != Rm::Reg(to) {
                self.rotate(w, to, old, shift);
            }
            self.asm.insert16(to, imm);
            if shift != 0 {
                self.asm.rorx(w, to, to, bits(w) - shift);
            }
            return self.write(rd, to);
        }
        let mut value = u64::from(imm) << shift;
        if op == MovOp::Movn {
            value = !value;
        }
        self.whole_constant(w, rd, value);
    }

    /// Whether one of the next few instructions reads this register, which this one changes a part of. Another MOVK of it is none, nor is
    /// one that signs a pointer with it, which reads nothing, as pointers aren't signed.
    fn is_read_soon(&self, register: Reg) -> bool {
        const NEXT: usize = 6;
        let bit = 1_u32.checked_shl(register.0.into()).unwrap_or(0);
        let (steps, here) = (self.steps(), self.here());
        for (step, before) in steps[here + 1..].iter().zip(&steps[here..]).take(NEXT) {
            if !before.next || step.word != before.word + 1 {
                return false;
            }
            if step.uses.x & bit != 0 && unread_modifier(&step.inst) != Some(register) {
                return !matches!(step.inst, Inst::MovWide { rd, op: MovOp::Movk, .. } if rd == register);
            }
            if step.defs.x & bit != 0 {
                return false;
            }
        }
        false
    }

    /// If one of the last few instructions has left a register of 64 bits with a top bit of 0, whatever it was made from, that one's word.
    pub(crate) fn positive_since(&self, register: Reg) -> Option<u32> {
        const LAST: usize = 12;
        let bit = 1_u32.checked_shl(register.0.into())?;
        let (steps, here) = (self.steps(), self.here());
        for at in (here.saturating_sub(LAST)..here).rev() {
            let (step, behind) = (&steps[at], &steps[at + 1]);
            if step.kind != Kind::Next || behind.leader || behind.word != step.word + 1 {
                return None;
            }
            if step.defs.x & bit == 0 {
                continue;
            }
            let is_positive = match step.inst {
                Inst::Bitfield {
                    op: BitfieldOp::Ubfm,
                    immr,
                    imms,
                    ..
                } => imms != 63 && (imms >= immr || immr - imms > 1) || immr != 0 && imms == 63,
                Inst::LogicImm {
                    op: LogicOp::And | LogicOp::Ands,
                    imm,
                    ..
                } => imm >> 63 == 0,
                Inst::Load { size, fill, .. } => {
                    fill == Fill::Zero && size != Size::D || fill == Fill::Sign32
                }
                Inst::AddSubImm { sf, .. }
                | Inst::AddSubReg { sf, .. }
                | Inst::AddSubExt { sf, .. }
                | Inst::LogicReg { sf, .. }
                | Inst::MovWide { sf, .. }
                | Inst::Extr { sf, .. }
                | Inst::ShiftReg { sf, .. }
                | Inst::Div { sf, .. }
                | Inst::MulAdd { sf, .. }
                | Inst::CondSel { sf, .. } => !sf,
                _ => false,
            };
            return is_positive.then_some(step.word);
        }
        None
    }

    /// The constant that the last few instructions have made in a register of 64 bits, if they have, and the word of the first of them.
    pub(crate) fn constant_before(&self, register: Reg) -> Option<(u64, u32)> {
        const LAST: usize = 12;
        let bit = 1_u32.checked_shl(register.0.into())?;
        let (steps, here) = (self.steps(), self.here());
        // What the MOVKs since then have put there: the bits, and which those are.
        let (mut put, mut mask) = (0, 0);
        for at in (here.saturating_sub(LAST)..here).rev() {
            let (step, behind) = (&steps[at], &steps[at + 1]);
            if step.kind != Kind::Next || behind.leader || behind.word != step.word + 1 {
                return None;
            }
            if step.defs.x & bit == 0 {
                continue;
            }
            let first = match step.inst {
                Inst::MovWide {
                    sf: true,
                    op,
                    imm,
                    shift,
                    ..
                } => {
                    let field = u64::from(imm) << shift;
                    match op {
                        MovOp::Movk => {
                            put |= field & !mask;
                            mask |= 0xffff << shift;
                            continue;
                        }
                        MovOp::Movz => field,
                        MovOp::Movn => !field,
                    }
                }
                Inst::LogicImm {
                    sf: true,
                    op: LogicOp::Orr,
                    rn: Reg::ZR,
                    imm,
                    ..
                } => imm,
                _ => return None,
            };
            return Some((first & !mask | put, step.word));
        }
        None
    }

    /// The register = `value`, as the MOVKs that follow change it.
    fn whole_constant(&mut self, w: Width, rd: Reg, mut value: u64) {
        while let Some(Inst::MovWide {
            sf: same,
            op: MovOp::Movk,
            rd: again,
            imm,
            shift,
        }) = self.next()
            && (width(same), again) == (w, rd)
        {
            value = value & !(0xffff << shift) | u64::from(imm) << shift;
            self.fuse();
        }
        if w == Width::B32 {
            value &= 0xffff_ffff;
        }
        self.write_constant(rd, value);
    }

    // ------------------------------------------------------------------ fields and shifts

    /// SBFM and UBFM: bits `low..=high` of `rn` to the bottom, or the low bits up, with the sign or
    /// zeros around them.
    fn extract_field(&mut self, w: Width, signed: bool, rd: Reg, rn: Reg, r: u8, s: u8) {
        let to = self.dest(rd, RAX);
        let n = self.operand(rn, RAX);
        let size = bits(w);
        let right = if signed { Shift::Sar } else { Shift::Shr };
        // A field of `length` bits at `from` goes to `place`.
        let (length, from, place) = field(size, r, s);
        let end = from + length;
        if place == 0 {
            match (part(length), n) {
                _ if end == size && from != 0 => self.shift(w, right, to, n, from),
                _ if length == size => self.asm.mov(w, to, n),
                (Some(part), _) if from == 0 => self.extend(w, signed, part, to, n),
                (Some(part), Rm::Mem(slot)) if from % 8 == 0 => {
                    let at = Mem {
                        disp: slot.disp + i32::from(from / 8),
                        ..slot
                    };
                    self.extend(w, signed, part, to, at);
                }
                // A rotation brings it to the bottom without a copy first,
                (Some(part), _) => {
                    self.asm.rorx(w, to, n, from);
                    self.extend(w, signed, part, to, to);
                }
                (None, _) if !signed && length <= 31 && !self.flags_wait() => {
                    self.rotate(w, to, n, from);
                    self.asm
                        .alu_imm(Width::B32, Alu::And, to, low_ones(length) as i32);
                }
                // or to the top.
                (None, _) => {
                    self.asm.rorx(w, to, n, end % size);
                    self.shift(w, right, to, to, size - length);
                }
            }
            return self.write(rd, to);
        }
        let mask = low_ones(length) << place;
        if place + length == size {
            self.shift(w, Shift::Shl, to, n, place);
        } else if let Some(part) = part(length) {
            self.extend(w, signed, part, to, n);
            self.shift(w, Shift::Shl, to, to, place);
        } else if let (Ok(mask), false, false) = (i32::try_from(mask), signed, self.flags_wait()) {
            self.asm.rorx(w, to, n, size - place);
            self.asm.alu_imm(Width::B32, Alu::And, to, mask);
        } else {
            self.shift(w, Shift::Shl, to, n, size - length);
            self.shift(w, right, to, to, size - length - place);
        }
        self.write(rd, to);
    }

    /// BFM: a field of `rn` into `rd`, whose other bits stay.
    fn insert_field(&mut self, w: Width, rd: Reg, rn: Reg, r: u8, s: u8) {
        if rd == Reg::ZR {
            return;
        }
        let size = bits(w);
        let (length, from, place) = field(size, r, s);
        let mask = low_ones(length) << place;
        let to = self.dest(rd, RAX);
        if rn == Reg::ZR {
            self.copy_to(w, to, rd);
            self.and_constant(w, to, !mask);
            return self.write(rd, to);
        }
        let n = self.operand(rn, RCX);
        if let (Width::B64, 32, 32) = (w, length, place) {
            // The lower half of each.
            self.shift(w, Shift::Shl, RCX, n, 32);
            let low = self.operand(rd, RAX);
            self.asm.mov(Width::B32, to, low);
            self.asm.lea(w, to, Mem::indexed(to, RCX, 0, 0));
            return self.write(rd, to);
        }
        // What differs, there alone.
        self.rotate(w, RCX, n, (size + from - place) % size);
        let old = self.operand(rd, RAX);
        self.asm.alu(w, Alu::Xor, RCX, old);
        if let Some(mask) = short(w, mask) {
            self.asm.alu_imm(w, Alu::And, RCX, mask);
        } else {
            self.asm.mov_imm(RDX, mask);
            self.asm.alu(w, Alu::And, RCX, RDX);
        }
        self.copy_to(w, to, rd);
        self.asm.alu(w, Alu::Xor, to, RCX);
        self.write(rd, to);
    }

    /// `to = from` rotated right by `by`, which may be 0.
    fn rotate(&mut self, w: Width, to: Gpr, from: Rm, by: u8) {
        if by == 0 {
            self.asm.mov(w, to, from);
        } else {
            self.asm.rorx(w, to, from, by);
        }
    }

    /// `register` is not `rcx`.
    fn and_constant(&mut self, w: Width, register: Gpr, value: u64) {
        if let Some(value) = short(w, value) {
            self.asm.alu_imm(w, Alu::And, register, value);
        } else {
            self.asm.mov_imm(RCX, value);
            self.asm.alu(w, Alu::And, register, RCX);
        }
    }

    /// The bits of `rn:rm` from `lsb` on.
    fn extract(&mut self, w: Width, rd: Reg, rn: Reg, rm: Reg, lsb: u8) {
        let to = self.dest(rd, RAX);
        if rn == rm {
            let n = self.operand(rn, RAX);
            self.asm.rorx(w, to, n, lsb);
            return self.write(rd, to);
        }
        if lsb == 0 {
            let m = self.operand(rm, RAX);
            self.asm.mov(w, to, m);
            return self.write(rd, to);
        }
        // SHRD does it at once, but on Intel's small cores that of 64 bits is a program.
        let left = if w == Width::B64 { 64 } else { 32 } - lsb;
        if self.flags_wait() {
            // Long products shift so between their additions with carry.
            let n = self.operand(rn, RAX);
            self.shift(w, Shift::Shl, RAX, n, left);
            let m = self.operand(rm, RDX);
            self.shift(w, Shift::Shr, RDX, m, lsb);
            self.asm.lea(w, to, Mem::indexed(RAX, RDX, 0, 0));
        } else {
            self.copy(w, RCX, rn);
            self.copy_to(w, to, rm);
            self.asm.shift(w, Shift::Shl, RCX, left);
            self.asm.shift(w, Shift::Shr, to, lsb);
            self.asm.alu(w, Alu::Or, to, RCX);
        }
        self.write(rd, to);
    }

    fn shift_by_register(&mut self, w: Width, op: ArmShift, rd: Reg, rn: Reg, rm: Reg) {
        let by = self.read(rm, RCX);
        let op = match op {
            ArmShift::Lsl => Shift::Shl,
            ArmShift::Lsr => Shift::Shr,
            ArmShift::Asr => Shift::Sar,
            ArmShift::Ror => {
                self.asm.mov(Width::B64, RCX, by);
                self.copy(w, RAX, rn);
                self.asm.shift_cl(w, Shift::Ror, RAX);
                return self.write(rd, RAX);
            }
        };
        let n = self.operand(rn, RAX);
        let to = self.dest(rd, RAX);
        self.asm.shift_by(w, op, to, n, by);
        self.write(rd, to);
    }

    // ------------------------------------------------------------------ multiplication and division

    /// MUL and UMULH or SMULH of the same two registers, behind each other in either order: the CPU's instruction for the upper half gives
    /// the lower one too. This one writes `rd`; `high`: it is for the upper half, and signed or not. False, and nothing is done, if the
    /// other one doesn't follow.
    fn whole_product(&mut self, factors: [Reg; 2], rd: Reg, high: Option<bool>) -> bool {
        let same = |n: Reg, m: Reg| factors == [n, m] || factors == [m, n];
        let (signed, upper, lower) = match (high, self.next()) {
            (
                None,
                Some(Inst::MulHigh {
                    signed,
                    rd: other,
                    rn,
                    rm,
                }),
            ) if same(rn, rm) => (signed, other, rd),
            (
                Some(signed),
                Some(Inst::MulAdd {
                    sf: true,
                    sub: false,
                    rd: other,
                    rn,
                    rm,
                    ra: Reg::ZR,
                }),
            ) if same(rn, rm) => (signed, rd, other),
            _ => return false,
        };
        if factors.contains(&rd) && rd != Reg::ZR || upper == lower {
            return false;
        }
        self.fuse();
        let [n, m] = factors;
        if signed {
            self.copy(Width::B64, RAX, n);
            let m = self.operand(m, RCX);
            self.asm.wide(Width::B64, Wide::Imul, m);
            self.write(lower, RAX);
            self.write(upper, RDX);
        } else {
            self.copy(Width::B64, RDX, n);
            let m = self.operand(m, RCX);
            let (high, low) = (self.dest(upper, RAX), self.dest(lower, RCX));
            self.asm.mulx(high, low, m);
            self.write(upper, high);
            self.write(lower, low);
        }
        true
    }

    fn multiply_add(&mut self, w: Width, sub: bool, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        if w == Width::B64 && !sub && ra == Reg::ZR && self.whole_product([rn, rm], rd, None) {
            return;
        }
        if self.flags_wait() {
            // Long sums have products between their additions with carry.
            self.copy(w, RDX, rn);
            let m = self.operand(rm, RCX);
            self.asm.mulx(RCX, RAX, m);
            if w == Width::B32 {
                self.asm.mov(w, RAX, RAX);
            }
            return self.accumulate(w, sub, rd, ra);
        }
        if ra == Reg::ZR && !sub {
            let to = self.dest(rd, RAX);
            let m = self.operand(rm, RCX);
            if m == Rm::Reg(to) {
                let n = self.operand(rn, RAX);
                self.asm.imul(w, to, n);
            } else {
                self.copy_to(w, to, rn);
                self.asm.imul(w, to, m);
            }
            return self.write(rd, to);
        }
        self.copy(w, RAX, rn);
        let m = self.operand(rm, RCX);
        self.asm.imul(w, RAX, m);
        self.accumulate(w, sub, rd, ra);
    }

    /// `rd = ra + rax`, or `ra - rax`.
    fn accumulate(&mut self, w: Width, sub: bool, rd: Reg, ra: Reg) {
        if sub && self.flags_wait() {
            // ra - rax = ra + !rax + 1
            self.asm.not(w, RAX);
            let to = self.dest(rd, RAX);
            let sum = match ra {
                Reg::ZR => Mem::at(RAX, 1),
                _ => Mem::indexed(RAX, self.read(ra, RCX), 0, 1),
            };
            self.asm.lea(w, to, sum);
            return self.write(rd, to);
        }
        if ra == Reg::ZR {
            if sub {
                self.asm.neg(w, RAX);
            }
            return self.write(rd, RAX);
        }
        if sub {
            let to = self.dest(rd, RCX);
            self.copy_to(w, to, ra);
            self.asm.alu(w, Alu::Sub, to, RAX);
            return self.write(rd, to);
        }
        let a = self.read(ra, RCX);
        let to = self.dest(rd, RAX);
        self.asm.lea(w, to, Mem::indexed(RAX, a, 0, 0));
        self.write(rd, to);
    }

    /// x86 raises an exception for a divisor of 0, where ARM gives 0, and for the smallest integer
    /// divided by -1, where ARM gives it back.
    fn divide(&mut self, w: Width, signed: bool, rd: Reg, rn: Reg, rm: Reg) {
        self.copy(w, RCX, rm);
        self.copy(w, RAX, rn);
        let special = if signed {
            // -1, 0 and 1 are the ones from 0 to 2 here.
            self.asm.lea(w, RDX, Mem::at(RCX, 1));
            self.asm.alu_imm(w, Alu::Cmp, RDX, 2);
            self.asm.skip_if(Cc::Be)
        } else {
            self.asm.test(w, RCX, RCX);
            self.asm.skip_if(Cc::E)
        };
        if signed {
            self.asm.sign_to_rdx(w);
            self.asm.wide(w, Wide::Idiv, RCX);
        } else {
            self.asm.alu(Width::B32, Alu::Xor, RDX, RDX);
            self.asm.wide(w, Wide::Div, RCX);
        }
        let done = self.asm.skip();
        self.asm.land(special);
        // Multiplying does the same for all of them.
        let remainder = self.remainder(w, rd, rn, rm);
        if remainder.is_some() {
            self.asm.mov(w, RDX, RAX);
        }
        self.asm.imul(w, RAX, RCX);
        if remainder.is_some() {
            self.asm.imul(w, RCX, RAX);
            self.asm.alu(w, Alu::Sub, RDX, RCX);
        }
        self.asm.land(done);
        self.write(rd, RAX);
        if let Some(to) = remainder {
            self.write(to, RDX);
        }
    }

    /// Where the MSUB that comes next has the remainder of this division, which x86 has made with the quotient.
    fn remainder(&mut self, w: Width, quotient: Reg, rn: Reg, rm: Reg) -> Option<Reg> {
        match self.next()? {
            Inst::MulAdd {
                sf,
                sub: true,
                rd,
                rn: a,
                rm: b,
                ra,
            } if width(sf) == w
                && ra == rn
                && ((a, b) == (quotient, rm) || (a, b) == (rm, quotient))
                && ![rn, rm, Reg::ZR].contains(&quotient) =>
            {
                self.fuse();
                Some(rd)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------ one operand

    fn unary(&mut self, w: Width, op: UnaryOp, rd: Reg, rn: Reg) {
        let count = match op {
            UnaryOp::Clz => Some(Count::LeadingZeros),
            UnaryOp::Ctz => Some(Count::TrailingZeros),
            UnaryOp::Cnt => Some(Count::Ones),
            _ => None,
        };
        let n = self.operand(rn, RAX);
        let to = self.dest(rd, RAX);
        if let Some(count) = count {
            self.asm.count(w, count, to, n);
            return self.write(rd, to);
        }
        match op {
            UnaryOp::Rev => {
                self.asm.mov(w, to, n);
                self.asm.bswap(w, to);
                return self.write(rd, to);
            }
            UnaryOp::Rev32 => {
                self.asm.mov(w, to, n);
                self.asm.bswap(w, to);
                if w == Width::B64 {
                    self.asm.rorx(w, to, to, 32);
                }
                return self.write(rd, to);
            }
            UnaryOp::Rbit => {
                // With the CLZ that follows it counts zeros from the bottom.
                if let Some(Inst::Unary {
                    sf,
                    op: UnaryOp::Clz,
                    rd: count,
                    rn: reversed,
                }) = self.next()
                    && width(sf) == w
                    && (count, reversed) == (rd, rd)
                    && rd != Reg::ZR
                {
                    self.fuse();
                    self.asm.count(w, Count::TrailingZeros, to, n);
                    return self.write(rd, to);
                }
                self.asm.mov(w, RAX, n);
                self.asm.bswap(w, RAX);
                for (mask, by) in [
                    (0x0f0f_0f0f_0f0f_0f0f, 4),
                    (0x3333_3333_3333_3333, 2),
                    (0x5555_5555_5555_5555, 1),
                ] {
                    self.swap_neighbours(w, mask, by);
                }
            }
            UnaryOp::Rev16 if w == Width::B32 => {
                self.asm.mov(w, to, n);
                self.asm.bswap(w, to);
                self.asm.rorx(w, to, to, 16);
                return self.write(rd, to);
            }
            UnaryOp::Rev16 => {
                self.asm.mov(w, RAX, n);
                self.swap_neighbours(w, 0x00ff_00ff_00ff_00ff, 8);
            }
            UnaryOp::Cls => {
                self.asm.mov(w, RAX, n);
                self.asm.mov(w, RCX, RAX);
                self.asm.shift(w, Shift::Sar, RCX, 1);
                // Zeros from the top, as long as each bit is as the one above it; the first always is.
                self.asm.alu(w, Alu::Xor, RAX, RCX);
                self.asm.count(w, Count::LeadingZeros, RAX, RAX);
                self.asm.alu_imm(w, Alu::Sub, RAX, 1);
            }
            UnaryOp::Abs => {
                self.asm.mov(w, RCX, n);
                self.asm.mov(w, RAX, RCX);
                self.asm.neg(w, RAX);
                self.asm.cmov(w, Cc::S, RAX, RCX);
            }
            UnaryOp::Clz | UnaryOp::Ctz | UnaryOp::Cnt => {}
        }
        self.write(rd, RAX);
    }

    /// Exchanges the groups of `by` bits in `rax` that `mask` has with those above them.
    fn swap_neighbours(&mut self, w: Width, mask: u64, by: u8) {
        let mask = if w == Width::B64 {
            mask
        } else {
            mask & 0xffff_ffff
        };
        self.asm.mov_imm(RDX, mask);
        self.asm.mov(w, RCX, RAX);
        self.asm.shift(w, Shift::Shr, RCX, by);
        self.asm.alu(w, Alu::And, RCX, RDX);
        self.asm.alu(w, Alu::And, RAX, RDX);
        self.asm.shift(w, Shift::Shl, RAX, by);
        self.asm.alu(w, Alu::Or, RAX, RCX);
    }

    /// `m` may be `rcx`.
    fn min_max(&mut self, w: Width, op: MinMaxOp, rd: Reg, rn: Reg, m: Gpr) {
        self.copy(w, RAX, rn);
        self.asm.alu(w, Alu::Cmp, RAX, m);
        let other = match op {
            MinMaxOp::Smax => Cc::L,
            MinMaxOp::Umax => Cc::B,
            MinMaxOp::Smin => Cc::G,
            MinMaxOp::Umin => Cc::A,
        };
        self.asm.cmov(w, other, RAX, m);
        self.write(rd, RAX);
    }

    // ------------------------------------------------------------------ on a condition

    /// Nothing here overwrites EFLAGS while they are to be read.
    fn select(&mut self, w: Width, op: SelOp, rd: Reg, rn: Reg, rm: Reg, test: Test) {
        if rd == Reg::ZR {
            return;
        }
        let to = self.dest(rd, RAX);
        match (op, test) {
            // CSET.
            (SelOp::Csinc, Test::One(cc)) if (rn, rm) == (Reg::ZR, Reg::ZR) => {
                self.asm.set(cc.not(), RAX);
                self.asm.zero_extend(Width::B8, to, RAX);
                return self.write(rd, to);
            }
            // CINC on the carry adds it.
            (SelOp::Csinc, Test::One(cc @ (Cc::B | Cc::Ae))) if rn == rm && !self.flags_wait() => {
                self.copy_to(w, to, rn);
                if cc == Cc::Ae {
                    self.asm.alu_imm(w, Alu::Adc, to, 0);
                } else {
                    self.asm.alu_imm(w, Alu::Sbb, to, -1);
                }
                return self.write(rd, to);
            }
            _ => {}
        }
        // The value for when the condition doesn't hold, in `rcx` if it isn't somewhere.
        let other = if rm == Reg::ZR {
            let value = match op {
                SelOp::Csel | SelOp::Csneg => 0,
                SelOp::Csinc => 1,
                SelOp::Csinv => u64::MAX >> (64 - bits(w)),
            };
            self.asm.mov_imm(RCX, value);
            RCX.into()
        } else {
            match op {
                SelOp::Csel => {}
                SelOp::Csinc => {
                    let m = self.read(rm, RCX);
                    self.asm.lea(w, RCX, Mem::at(m, 1));
                }
                SelOp::Csinv => {
                    self.copy(w, RCX, rm);
                    self.asm.not(w, RCX);
                }
                // -m = !(m - 1)
                SelOp::Csneg => {
                    let m = self.read(rm, RCX);
                    self.asm.lea(w, RCX, Mem::at(m, -1));
                    self.asm.not(w, RCX);
                }
            }
            if op == SelOp::Csel {
                self.operand(rm, RCX)
            } else {
                RCX.into()
            }
        };
        let (test, from) = if other == Rm::Reg(to) {
            (test, self.operand(rn, RAX))
        } else {
            self.copy_to(w, to, rn);
            (test.not(), other)
        };
        self.move_if(w, test, to, from);
        if w == Width::B32 && test == Test::Never {
            self.asm.mov(w, to, to);
        }
        self.write(rd, to);
    }

    /// `to = from` if the test holds. EFLAGS stays.
    pub(crate) fn move_if(&mut self, w: Width, test: Test, to: Gpr, from: Rm) {
        match test {
            Test::Never => {}
            Test::Always => self.asm.mov(w, to, from),
            Test::One(cc) => self.asm.cmov(w, cc, to, from),
            Test::Either(a, b) => {
                self.asm.cmov(w, a, to, from);
                self.asm.cmov(w, b, to, from);
            }
            Test::Both(a, b) => {
                // A CMOV that doesn't move still clears the upper half, so one always runs.
                let not = self.asm.skip_if(a.not());
                self.asm.cmov(w, b, to, from);
                self.asm.land(not);
                if w == Width::B32 {
                    self.asm.mov(w, to, to);
                }
            }
        }
    }

    /// The flags of a comparison where the condition holds, else these.
    fn compare_if(&mut self, step: CompareIf) {
        let not = match self.test(step.cond) {
            Test::Always => return self.compare_as(step),
            test => self.skip_unless(test),
        };
        let keeps = self.keeps_intels();
        self.compare_as(step);
        // Both ways end in one form.
        self.borrow_form();
        let done = self.asm.skip();
        for not in not.into_iter().flatten() {
            self.asm.land(not);
        }
        self.constant_to_ax(step.nzcv, keeps);
        self.constant_with_intels(step.nzcv, keeps);
        self.asm.ax_to_flags();
        self.asm.land(done);
        self.set_flags(Form::Borrow);
    }

    fn compare_as(&mut self, step: CompareIf) {
        match step.with {
            Ok(rm) => {
                let m = self.operand(rm, RCX);
                self.compare(step.w, step.sub, step.rn, m);
            }
            Err(imm) => self.compare_constant(step.w, step.sub, step.rn, imm.into()),
        }
    }

    /// Jumps that are taken if the test doesn't hold.
    fn skip_unless(&mut self, test: Test) -> [Option<Short>; 2] {
        match test {
            Test::Always => [None, None],
            Test::Never => [Some(self.asm.skip()), None],
            Test::One(a) => [Some(self.asm.skip_if(a.not())), None],
            Test::Both(a, b) => {
                let first = self.asm.skip_if(a.not());
                [Some(first), Some(self.asm.skip_if(b.not()))]
            }
            Test::Either(a, b) => {
                let holds = self.asm.skip_if(a);
                let not = self.asm.skip_if(b.not());
                self.asm.land(holds);
                [Some(not), None]
            }
        }
    }

    /// CCMP, or up to three of them, and the B.cond behind them: a comparison and a branch for each. Flags
    /// are made from a constant only where someone may read them later. False, and nothing is done, if
    /// that is not what comes.
    fn compare_and_go(&mut self, first: CompareIf) -> bool {
        let mut chain = [first; 3];
        let mut length = 1;
        let (cond, off, live) = loop {
            match self.ahead(length as u8 - 1) {
                Some((Inst::BCond { cond, off, .. }, live)) => break (cond, off, live != 0),
                Some((next, _)) if length < chain.len() => match CompareIf::of(&next) {
                    Some(next) => chain[length] = next,
                    None => return false,
                },
                _ => return false,
            }
            length += 1;
        };
        let branch = self.word() + length as u32;
        let to = i64::from(branch) + i64::from(off / 4);
        let next = i64::from(branch) + 1;
        for _ in 0..length {
            self.fuse();
        }
        let chain = &chain[..length];
        // Jumps to the comparison with this number, or past all of it. The first condition may take two.
        let mut jumps = [const { None::<(usize, Short)> }; 4];
        for (number, step) in chain.iter().enumerate() {
            // The way here is through all those before it.
            self.done(number as u8);
            let test = self.test(step.cond);
            // Where the constant leads that it gives if its condition doesn't hold.
            let mut nzcv = step.nzcv;
            let rest = &chain[number + 1..];
            let compares = rest.iter().position(|later| {
                let holds = holds(later.cond, nzcv);
                nzcv = later.nzcv;
                holds
            });
            let nzcv = rest.last().unwrap_or(step).nzcv;
            match compares {
                // A way out can bring no flags but these.
                None if live && self.has_intels_flags() => self.skip_with(test.not(), nzcv),
                None if holds(cond, nzcv) => {
                    self.go_with(test.not(), to, live.then_some((nzcv, branch)));
                }
                None if live && self.is_inside(next) => {
                    self.go_with(test.not(), next, Some((nzcv, branch)));
                }
                None if live => self.skip_with(test.not(), nzcv),
                _ => {
                    let place = compares.map_or(length, |skipped| number + 1 + skipped);
                    let new = self.skip_unless(test).into_iter().flatten();
                    let mut free = jumps.iter_mut().filter(|jump| jump.is_none());
                    for jump in new {
                        let free = free.next();
                        debug_assert!(free.is_some(), "only the first takes two");
                        if let Some(free) = free {
                            *free = Some((place, jump));
                        }
                    }
                }
            }
            self.land_at(number, &mut jumps);
            self.compare_as(*step);
        }
        self.done(length as u8);
        self.land_with_flags();
        let test = self.test(cond);
        self.go_with(test, to, None);
        self.land_at(length, &mut jumps);
        true
    }

    /// The jumps that lead to `place` end here.
    fn land_at(&mut self, place: usize, jumps: &mut [Option<(usize, Short)>]) {
        for jump in jumps {
            if let Some((_, jump)) = jump.take_if(|(to, _)| *to == place) {
                self.asm.land(jump);
            }
        }
    }
}

/// CCMP or CCMN.
#[derive(Clone, Copy)]
struct CompareIf {
    w: Width,
    sub: bool,
    rn: Reg,
    /// A register or a constant.
    with: Result<Reg, u8>,
    nzcv: u8,
    cond: Cond,
}

impl CompareIf {
    fn of(inst: &Inst) -> Option<CompareIf> {
        let (sf, sub, rn, with, nzcv, cond) = match *inst {
            Inst::CondCmpReg {
                sf,
                sub,
                rn,
                rm,
                nzcv,
                cond,
            } => (sf, sub, rn, Ok(rm), nzcv, cond),
            Inst::CondCmpImm {
                sf,
                sub,
                rn,
                imm,
                nzcv,
                cond,
            } => (sf, sub, rn, Err(imm), nzcv, cond),
            _ => return None,
        };
        Some(CompareIf {
            w: width(sf),
            sub,
            rn,
            with,
            nzcv,
            cond,
        })
    }
}

/// Whether a condition holds for these flags.
fn holds(cond: Cond, nzcv: u8) -> bool {
    let [n, z, c, v] = [8, 4, 2, 1].map(|flag| nzcv & flag != 0);
    match cond {
        Cond::Eq => z,
        Cond::Ne => !z,
        Cond::Cs => c,
        Cond::Cc => !c,
        Cond::Mi => n,
        Cond::Pl => !n,
        Cond::Vs => v,
        Cond::Vc => !v,
        Cond::Hi => c && !z,
        Cond::Ls => !c || z,
        Cond::Ge => n == v,
        Cond::Lt => n != v,
        Cond::Gt => n == v && !z,
        Cond::Le => n != v || z,
        Cond::Al | Cond::Nv => true,
    }
}
