//! Loops whose one instruction meets numbers that x86 raises an exception for: ARM has an answer of its own for each. A ray that passes by
//! a ball makes a root of a negative number, a picture that nothing is to be seen of a quotient of zeros, and a table with gaps has NaNs.
use core::arch::asm;

use super::measure;
use crate::mmu::{Granule, climb};

const TURNS: u64 = 1000;

const FOUR: u128 = 0x4080_0000;
const MINUS_FOUR: u128 = 0xc080_0000;
const ONE: u128 = 0x3f80_0000;
const INFINITY: u128 = 0x7f80_0000;
const LARGE: u128 = 0x7149_f2ca;
/// The one that ARM makes itself.
const NAN: u128 = 0x7fc0_0000;

const FOUR_D: u128 = 0x4010 << 48;
const MINUS_FOUR_D: u128 = 0xc010 << 48;
const ONE_D: u128 = 0x3ff0 << 48;
const INFINITY_D: u128 = 0x7ff0 << 48;
const LARGE_D: u128 = 0x4629 << 48;
const NAN_D: u128 = 0x7ff8 << 48;

/// Four singles.
const fn four(lane: u128) -> u128 {
    lane << 96 | lane << 64 | lane << 32 | lane
}

/// The instruction of V0, V1 and V2, or of `x9`, a thousand times, with V0 zero at first and these in the others. In the end V0 is as it says.
macro_rules! part {
    ($name:literal, $instruction:literal, $n:expr, $m:expr, $answer:expr) => {
        measure($name, TURNS, || {
            let ([n, n_high], [m, m_high]) = (halves($n), halves($m));
            let (low, high): (u64, u64);
            // SAFETY: takes no memory, and says which registers it writes.
            unsafe {
                asm!(".arch_extension fp", ".arch_extension simd", "movi v0.2d, #0", "fmov d1, {n}", "ins v1.d[1], {n_high}", "fmov d2, {m}", "ins v2.d[1], {m_high}", ".balign 32", "2:",
                    $instruction, "subs {turns}, {turns}, #1", "b.ne 2b", "umov {n}, v0.d[0]", "umov {n_high}, v0.d[1]",
                    n = inout(reg) n => low, n_high = inout(reg) n_high => high, m = in(reg) m, m_high = in(reg) m_high,
                    turns = inout(reg) TURNS => _, out("x9") _, out("v0") _, out("v1") _, out("v2") _)
            };
            let answer = u128::from(high) << 64 | u128::from(low);
            assert!(answer == $answer, "{}: {answer:x}", $name);
        });
    };
}

fn halves(all: u128) -> [u64; 2] {
    [all as u64, (all >> 64) as u64]
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    set!("cpacr_el1", 3 << 20);
    // Its default modes.
    set!("s3_3_c4_c4_0", 0);
    part!("a root", "fsqrt d0, d1", FOUR_D, 0, 0x4000 << 48);
    part!(
        "a root of a negative number",
        "fsqrt d0, d1",
        MINUS_FOUR_D,
        0,
        NAN_D
    );
    part!(
        "four roots, one of a negative number",
        "fsqrt v0.4s, v1.4s",
        four(FOUR) & !0xffff_ffff | MINUS_FOUR,
        0,
        four(0x4000_0000) & !0xffff_ffff | NAN
    );
    part!("zero by zero", "fdiv d0, d1, d2", 0, 0, NAN_D);
    part!(
        "four times zero by zero",
        "fdiv v0.4s, v1.4s, v2.4s",
        0,
        0,
        four(NAN)
    );
    part!(
        "infinity less infinity",
        "fsub d0, d1, d2",
        INFINITY_D,
        INFINITY_D,
        NAN_D
    );
    part!(
        "zero times infinity",
        "fmul d0, d1, d2",
        0,
        INFINITY_D,
        NAN_D
    );
    part!(
        "four times zero times infinity",
        "fmul v0.4s, v1.4s, v2.4s",
        0,
        four(INFINITY),
        four(NAN)
    );
    part!(
        "is a NaN more than one, by FCMPE",
        "fcmpe d1, d2",
        NAN_D,
        ONE_D,
        0
    );
    part!(
        "are four NaNs more than one",
        "fcmgt v0.4s, v1.4s, v2.4s",
        four(NAN),
        four(ONE),
        0
    );
    part!(
        "the larger of a NaN and one",
        "fmax d0, d1, d2",
        NAN_D,
        ONE_D,
        NAN_D
    );
    part!(
        "the larger of a NaN and one, by FMAXNM",
        "fmaxnm d0, d1, d2",
        NAN_D,
        ONE_D,
        ONE_D
    );
    part!(
        "a sum of products with a NaN",
        "fmadd d0, d1, d2, d0",
        NAN_D,
        ONE_D,
        NAN_D
    );
    part!(
        "four sums of products with a NaN",
        "fmla v0.4s, v1.4s, v2.4s",
        four(NAN),
        four(ONE),
        four(NAN)
    );
    // As macOS draws a window: products of matrices of 4 by 4 with a NaN in them, each one of many instructions by turns.
    part!(
        "sixty sums of two products by an element, a NaN",
        ".rept 60\nfmla v0.2d, v1.2d, v2.d[1]\n.endr",
        ONE_D << 64 | ONE_D,
        NAN_D << 64,
        NAN_D << 64 | NAN_D
    );
    part!("an integer of a NaN", "fcvtzs x9, d1", NAN_D, 0, 0);
    part!(
        "an integer of what is too large",
        "fcvtzs x9, d1",
        LARGE_D,
        0,
        0
    );
    part!(
        "four integers of what is too large",
        "fcvtzs v0.4s, v1.4s",
        four(LARGE),
        0,
        four(0x7fff_ffff)
    );
    part!(
        "four integers of NaNs",
        "fcvtzs v0.4s, v1.4s",
        four(NAN),
        0,
        0
    );
    part!(
        "an estimate of a root",
        "frsqrte v0.4s, v1.4s",
        four(FOUR),
        0,
        four(0x3eff_8000)
    );
    part!(
        "estimates of roots, one of zero",
        "frsqrte v0.4s, v1.4s",
        four(FOUR) & !0xffff_ffff,
        0,
        four(0x3eff_8000) & !0xffff_ffff | INFINITY
    );
    part!(
        "estimates of one by zero",
        "frecpe v0.4s, v1.4s",
        0,
        0,
        four(INFINITY)
    );
    part!(
        "an estimate of a negative number's root",
        "frsqrte v0.4s, v1.4s",
        four(MINUS_FOUR),
        0,
        four(NAN)
    );
    // Denormal numbers are zero, as libraries for pictures, sound and neural networks set it.
    set!("s3_3_c4_c4_0", 1 << 24);
    part!("a root, FZ", "fsqrt d0, d1", FOUR_D, 0, 0x4000 << 48);
    part!(
        "four products, one of a NaN, FZ",
        "fmul v0.4s, v1.4s, v2.4s",
        four(FOUR) & !0xffff_ffff | NAN,
        four(ONE),
        four(FOUR) & !0xffff_ffff | NAN
    );
    part!(
        "are four NaNs more than one, FZ",
        "fcmgt v0.4s, v1.4s, v2.4s",
        four(NAN),
        four(ONE),
        0
    );
    part!(
        "the larger of a NaN and one, FZ",
        "fmax d0, d1, d2",
        NAN_D,
        ONE_D,
        NAN_D
    );
    part!(
        "four sums of products with a NaN, FZ",
        "fmla v0.4s, v1.4s, v2.4s",
        four(NAN),
        four(ONE),
        four(NAN)
    );
    // And only one NaN comes out.
    set!("s3_3_c4_c4_0", 1 << 25);
    part!(
        "a sum with a NaN, DN",
        "fadd d0, d1, d2",
        NAN_D | 1 << 63 | 1,
        ONE_D,
        NAN_D
    );
    part!(
        "four integers of NaNs, DN",
        "fcvtzs v0.4s, v1.4s",
        four(NAN),
        0,
        0
    );
}
