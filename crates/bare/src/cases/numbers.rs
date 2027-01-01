//! What a JavaScript engine does to see if a number is an integer of 32 bits: it converts it, or rounds it to one, and compares. Most
//! numbers are none, and some that programs have often are out of reach: times in milliseconds, infinity, no number at all. A loop does one
//! such instruction and nothing else, with a number that is in reach and with others. Then the same for 4 at once, as programs for images
//! do it, and to numbers of 16 bits; and the other way, from an integer without a sign; and how compilers count the ones of an integer.
//! And the instructions that give NZCV another CPU's flags, or some of them from a register.
//! Then a sum that goes round a loop which uses as many vector registers as a CPU without AVX-512 has: from memory it would be late.
//! At last what a compiler makes that follows a program as it runs: a loop with a guard behind each sum, and its numbers in the registers that
//! the plan has no home for.
use core::arch::asm;

use crate::cases::{Samples, now};
use crate::mmu::{Granule, climb};

const TIMES: u64 = 4096;

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

macro_rules! part {
    ($name:expr, $number:expr, $code:literal) => {{
        let number: f64 = $number;
        let round = || {
            // SAFETY: the code changes these registers alone, and this program doesn't use those of floating point otherwise.
            unsafe {
                asm!(".arch_extension fp", ".arch_extension simd", "fmov d1, {number}", "fcvt s2, d1", "dup v3.4s, v2.s[0]", ".balign 64", "2:", $code,
                    "subs {n}, {n}, #1", "b.ne 2b", ".arch_extension nosimd", ".arch_extension nofp",
                    number = in(reg) number.to_bits(), n = inout(reg) TIMES => _, out("x4") _, out("v0") _, out("v1") _, out("v2") _, out("v3") _,
                    out("v4") _, out("v5") _, out("v6") _, out("v7") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                    out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v14") _, out("v15") _, out("x5") _,
                    options(nostack))
            }
        };
        (0..64).for_each(|_| round());
        let mut samples = Samples::begin($name);
        while !samples.is_full() {
            let since = now();
            (0..4).for_each(|_| round());
            samples.add(now() - since, 4 * TIMES);
        }
        samples.tell();
    }};
}

const TIME: f64 = 1_800_000_000_000.25;
const LEAST: f64 = -2_147_483_648.0;
const LARGE: f64 = -9_223_372_036_854_775_808.0;

extern "C" fn main() {
    // Floating point for both levels.
    set!("cpacr_el1", 3 << 20);
    part!("FCVTZS of 3.5", 3.5, "fcvtzs w4, d1");
    part!("FCVTZS of a time", TIME, "fcvtzs w4, d1");
    part!("FCVTZS of no number", f64::NAN, "fcvtzs w4, d1");
    // What a program has that keeps numbers within 32 bits.
    part!("FCVTZS of -2^31", LEAST, "fcvtzs w4, d1");
    part!("FCVTNS of a time", TIME, "fcvtns w4, d1");
    part!("FCVTNS of -2^31", LEAST, "fcvtns w4, d1");
    part!("FCVTZU of a time", TIME, "fcvtzu w4, d1");
    part!("FCVTZU of 2^63 to 64 bits", -LARGE, "fcvtzu x4, d1");
    part!("FCVTZU of -0.25", -0.25, "fcvtzu w4, d1");
    // By their words, as an assembler wants to be told of a CPU that has them.
    part!("FRINT32Z of 3.5", 3.5, ".inst 0x1e684020");
    part!("FRINT32Z of a time", TIME, ".inst 0x1e684020");
    part!("FRINT32Z of no number", f64::NAN, ".inst 0x1e684020");
    part!("FRINT32Z of -2^31", LEAST, ".inst 0x1e684020");
    part!("FRINT32X of a time", TIME, ".inst 0x1e68c020");
    part!("FRINT32X of 2^31 - 1", -LEAST - 1.0, ".inst 0x1e68c020");
    part!("FRINTA of -2^63", LARGE, "frinta d0, d1");
    part!("FRINT64Z of a time", TIME, ".inst 0x1e694020");
    part!("FRINT64Z of infinity", f64::INFINITY, ".inst 0x1e694020");
    part!("FRINT32Z of a time as a single", TIME, ".inst 0x1e284040");
    part!("4 at once: FCVTZS of 3.5", 3.5, "fcvtzs v0.4s, v3.4s");
    part!("4 at once: FCVTZU of 3.5", 3.5, "fcvtzu v0.4s, v3.4s");
    part!("4 at once: FCVTZU of -3.5", -3.5, "fcvtzu v0.4s, v3.4s");
    part!("4 at once: FCVTNU of 3.5", 3.5, "fcvtnu v0.4s, v3.4s");
    part!("4 at once: FCVTNU of -3.5", -3.5, "fcvtnu v0.4s, v3.4s");
    part!(
        "4 at once: FCVTZS of 3.5 with 15 bits behind the point",
        3.5,
        "fcvtzs v0.4s, v3.4s, #15"
    );
    part!(
        "4 at once: FCVTZU of 3.5 with 15 bits behind the point",
        3.5,
        "fcvtzu v0.4s, v3.4s, #15"
    );
    part!("UCVTF of 64 bits", TIME, "ucvtf d0, {number}");
    part!(
        "UCVTF of 64 bits after UBFX",
        TIME,
        "ubfx x4, {number}, #3, #50\n ucvtf d0, x4"
    );
    part!(
        "the ones of 64 bits",
        TIME,
        "fmov d0, {number}\n cnt v0.8b, v0.8b\n addv b0, v0.8b\n fmov w4, s0"
    );
    // Flags that are read behind them, as in a program. By their words again.
    part!(
        "a comparison, its flags as other CPUs have them",
        3.5,
        "fcmp d1, d1\n .inst 0xd500405f\n cset w4, ls"
    );
    part!(
        "flags from other CPUs' (XAFLAG)",
        3.5,
        ".inst 0xd500403f\n cset w4, ls"
    );
    part!(
        "C from a bit of a register (RMIF)",
        3.5,
        ".inst 0xba030442\n cset w4, ls"
    );
    part!(
        "flags of a byte (SETF8)",
        3.5,
        ".inst 0x3a00084d\n cset w4, ls"
    );
    part!("BFCVT of 3.51", 3.51, ".inst 0x1e634040");
    part!("4 at once: BFCVTN of 3.51", 3.51, ".inst 0x0ea16860");
    part!(
        "4 at once: FMLA beside 21 others of 15 registers",
        3.5,
        "fmla v0.4s, v2.4s, v3.4s
        .rept 3
        eor v1.16b, v2.16b, v3.16b
        eor v1.16b, v4.16b, v5.16b
        eor v1.16b, v6.16b, v7.16b
        eor v1.16b, v16.16b, v17.16b
        eor v1.16b, v18.16b, v19.16b
        eor v1.16b, v20.16b, v21.16b
        eor v1.16b, v22.16b, v23.16b
        .endr"
    );
    // The guards are `b.vs` to code 64 KiB behind them, and never taken.
    part!(
        "a trace with five guards, its sum in D15",
        3.5,
        ".rept 5
        adds w5, {n:w}, #1
        .inst 0x54080006
        .endr
        scvtf d14, w5
        fmul d14, d14, d1
        fadd d14, d14, d2
        fdiv d14, d1, d14
        fmul d14, d14, d1
        fadd d15, d14, d15"
    );
}
