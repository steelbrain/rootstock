//! NZCV's rarer instructions, and what takes the signature off a pointer.

use a64::{FlagOp, Inst, Reg, Size};
use state::{Cpu, Flags, to_arm};
use unit::FlagsAt;

/// As [`super::operate`]. `tags`: data addresses carry a tag.
pub(super) fn operate(cpu: &mut Cpu, tags: bool, inst: &Inst) -> bool {
    let before = to_arm(FlagsAt::Saved, cpu.flags, 0) >> 28;
    let value = |register: Reg| cpu.x.get(usize::from(register.0)).copied().unwrap_or(0);
    let after = match *inst {
        Inst::Rmif { rn, rotate, mask } => {
            let new = value(rn).rotate_right(rotate.into()) as u32;
            before & !u32::from(mask) | new & u32::from(mask)
        }
        Inst::Setf { size, rn } => set(before, size, value(rn)),
        Inst::Flag { op } => convert(before, op),
        Inst::Xpac { data, rd, .. } => {
            let stripped = strip(value(rd), data && tags);
            if let Some(x) = cpu.x.get_mut(usize::from(rd.0)) {
                *x = stripped;
            }
            return true;
        }
        _ => return false,
    };
    // Those between ARM's comparisons and others clear Intel's flags, and the rest leave them.
    let intel = match inst {
        Inst::Flag {
            op: FlagOp::Axflag | FlagOp::Xaflag,
        } => 0,
        _ => cpu.flags.intel(),
    };
    cpu.flags = Flags::from_arm(after << 28 | intel);
    true
}

const N: u32 = 8;
const Z: u32 = 4;
const C: u32 = 2;
const V: u32 = 1;

const fn flag(holds: bool, bit: u32) -> u32 {
    if holds { bit } else { 0 }
}

/// SETF8 and SETF16: the flags of a small value, with a bit above it that tells of overflow.
fn set(before: u32, size: Size, value: u64) -> u32 {
    let sign = size.bits() - 1;
    let [top, above] = [sign, sign + 1].map(|bit| value >> bit & 1 != 0);
    let zero = value << (64 - size.bits()) == 0;
    before & C | flag(top, N) | flag(zero, Z) | flag(top != above, V)
}

/// Between ARM's flags of a floating-point comparison and those of other CPUs.
fn convert(before: u32, op: FlagOp) -> u32 {
    let [z, c, v] = [Z, C, V].map(|bit| before & bit != 0);
    match op {
        FlagOp::Cfinv => before ^ C,
        FlagOp::Axflag => flag(z || v, Z) | flag(c && !v, C),
        FlagOp::Xaflag => flag(!c && !z, N) | flag(z && c, Z) | flag(c || z, C) | flag(!c && z, V),
    }
}

/// An address of 47 bits, bit 55 saying which half it is in, with nothing else above it but a tag.
///
/// Only the low half's has one, as macOS has it (TCR_EL1.TBI1 is 0).
fn strip(pointer: u64, tag: bool) -> u64 {
    const ADDRESS: u64 = (1 << 47) - 1;
    const TAG: u64 = 0xff << 56;
    if pointer >> 55 & 1 != 0 {
        pointer | !ADDRESS
    } else {
        pointer & if tag { ADDRESS | TAG } else { ADDRESS }
    }
}
