//! Which vector registers have nothing above a lone number, or above 8 bytes of lanes, where a loop begins.
//!
//! ARM clears the rest of the register with each scalar result, and x86 takes it from the first source. So an instruction whose first
//! source has zeros there needs no other to clear it: [the module for numbers](crate::fp). For a sum that goes round in a loop that
//! source comes from the turn before, and the instruction to clear it would be in the chain that the loop waits for. So it is with
//! operations on 8 bytes of a vector register, whose result is zero above them by itself if the sources are: a picture's rows are made so
//! from the pixel before.
//!
//! That holds as FEAT_AFP is not offered: with it a program could have such results keep the rest (FPCR.NEP).
//!
//! A register has zeros where a step begins if every way there comes from an instruction that left them, with no other that wrote it
//! in between. Where the unit is entered anything may be. A vCPU that comes back to the middle of the unit has gone none of these
//! ways, so [`unit::Unit::low`] says what has to be so for it.

use alloc::vec::Vec;

use a64::{Inst, Lanes, Size, V, V3Op};

use crate::region::{Kind, Region, Step};

/// Registers whose bits are zero from 32 on, and from 64 on.
pub(crate) type Lows = [u32; 2];
const NONE: Lows = [0; 2];
const ALL: Lows = [!0; 2];

/// Whether an instruction may be shorter by what is known of its sources where a loop begins: the ways are gone through only for these.
/// One of numbers has its first source as its result, and one of vectors gives zeros for zeros.
fn asks(inst: &Inst) -> bool {
    use V3Op::*;
    match *inst {
        Inst::Fp2 { size, vd, vn, .. } => vd == vn && size >= Size::S,
        Inst::Fp3 { size, vd, va, .. } => vd == va && size >= Size::S,
        Inst::V3 {
            op,
            lanes: Lanes::Low,
            ..
        } => matches!(
            op,
            Add | Sub
                | And
                | Orr
                | Eor
                | Bic
                | Bsl
                | Bit
                | Bif
                | Smax
                | Umax
                | Smin
                | Umin
                | Sabd
                | Uabd
                | Cmgt
                | Cmhi
                | Cmtst
        ),
        _ => false,
    }
}

/// The registers that an instruction leaves with one number, or with 8 bytes of lanes, and zeros above.
fn lone(inst: &Inst) -> Option<(Size, [V; 2])> {
    Some(match *inst {
        Inst::Fp1 { size, vd, .. }
        | Inst::Fp2 { size, vd, .. }
        | Inst::Fp3 { size, vd, .. }
        | Inst::Fcvt { to: size, vd, .. }
        | Inst::Fcsel { size, vd, .. }
        | Inst::FmovImm { size, vd, .. }
        | Inst::IntToFp { size, vd, .. }
        | Inst::FmovFromGp {
            size,
            top: false,
            vd,
            ..
        }
        | Inst::VLoad { size, vt: vd, .. }
        | Inst::VLoadLit { size, vt: vd, .. } => (size, [vd; 2]),
        Inst::VLoadPair { size, vt, vt2, .. } => (size, [vt, vt2]),
        Inst::VLoadDup {
            q: false,
            regs: 1,
            vt: vd,
            ..
        }
        | Inst::VDupGp { q: false, vd, .. }
        | Inst::VImm { q: false, vd, .. }
        | Inst::VExt { q: false, vd, .. }
        | Inst::VTable { q: false, vd, .. } => (Size::D, [vd; 2]),
        Inst::V2 { esz, lanes, vd, .. }
        | Inst::V3 { esz, lanes, vd, .. }
        | Inst::VElem { esz, lanes, vd, .. }
        | Inst::VNarrow { esz, lanes, vd, .. }
        | Inst::VShift { esz, lanes, vd, .. }
        | Inst::VShiftNarrow { esz, lanes, vd, .. }
        | Inst::VDup { esz, lanes, vd, .. } => match lanes {
            Lanes::One => (esz, [vd; 2]),
            Lanes::Low => (Size::D, [vd; 2]),
            Lanes::Full => return None,
        },
        _ => return None,
    })
}

/// What is so behind a step, if `low` is where it begins.
fn behind(step: &Step, low: Lows) -> Lows {
    let goes_on = matches!(step.kind, Kind::Next | Kind::Cond | Kind::Jump)
        || step.kind == Kind::JumpReg && step.switch.is_some();
    // From what isn't done here something else may come back.
    if !goes_on
        || matches!(
            step.inst,
            Inst::Exc { .. } | Inst::Msr { .. } | Inst::Sys { .. }
        )
    {
        return NONE;
    }
    if step.defs.v == 0 {
        return low;
    }
    let kept = low.map(|low| low & !step.defs.v);
    // A copy has what its source has.
    if let Inst::V3 {
        op: V3Op::Orr,
        lanes: Lanes::Full,
        vd,
        vn,
        vm,
        ..
    } = step.inst
        && vn == vm
    {
        let its = low.map(|low| (low >> vn.0 & 1) << vd.0);
        return [kept[0] | its[0], kept[1] | its[1]];
    }
    let Some((size, registers)) = lone(&step.inst) else {
        return kept;
    };
    let its = registers.iter().fold(0, |all, v| all | 1 << v.0);
    [
        kept[0] | if size <= Size::S { its } else { 0 },
        kept[1] | if size <= Size::D { its } else { 0 },
    ]
}

/// For each step, what is so where it begins. Empty where nobody would ask. Of a step that nothing leads to it says all: whoever comes
/// there comes from outside, and the emitter has no entry where the code counts on something.
pub(crate) fn lows(region: &Region) -> Vec<Lows> {
    let steps = &region.steps;
    // Rounds that are done together say nothing of what they write. Most units have no loop.
    let asks = region.goes_back
        && region.rounds.is_none()
        && steps
            .iter()
            .any(|step| step.defs.v != 0 && asks(&step.inst));
    if !asks {
        return Vec::new();
    }
    let mut lows = alloc::vec![ALL; steps.len()];
    lows[region.entry] = NONE;
    loop {
        let mut changed = false;
        for (at, step) in steps.iter().enumerate() {
            let low = behind(step, lows[at]);
            let mut leads = |to: usize| {
                for (there, low) in lows[to].iter_mut().zip(low) {
                    changed |= *there & !low != 0;
                    *there &= low;
                }
            };
            let next = steps.get(at + 1).filter(|on| on.word == step.word + 1);
            if (step.next || step.kind == Kind::Call) && next.is_some() {
                leads(at + 1);
            }
            if let Some(to) = step.to() {
                leads(to);
            }
            if let Some(switch) = step.switch {
                region.switches[usize::from(switch)]
                    .iter()
                    .for_each(|&to| leads(to as usize));
            }
        }
        if !changed {
            return lows;
        }
    }
}
