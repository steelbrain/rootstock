//! With FPCR.AH and NEP, FIZ is MXCSR's DAZ and FZ its FTZ, and x86's scalar instructions give what ARM's give, NaNs and the rest of the
//! register too, and tell the same: so this CPU says what is right.
#![cfg(target_arch = "x86_64")]

use core::arch::asm;
use core::arch::x86_64::__m128i;

use by_hand::operate;
use state::Cpu;

const FIZ: u32 = 1 << 0;
const AH: u32 = 1 << 1;
const NEP: u32 = 1 << 2;
const FZ: u32 = 1 << 24;

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = self.0;
        let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number of so many bits, of which so many are the fraction: often one that something is special about.
    fn number(&mut self, bits: u32, fraction: u32) -> u64 {
        let any = self.next() >> (64 - bits);
        let sign = any & 1 << (bits - 1);
        let digits = any & ((1 << fraction) - 1);
        let largest = (1 << (bits - 1 - fraction)) - 1;
        let bias = largest >> 1;
        let of_exponent = |exponent: u64| sign | exponent << fraction | digits;
        match self.next() % 12 {
            0 => any,
            // Zeros, infinities, and NaNs of both kinds.
            1 => sign,
            2 => sign | largest << fraction,
            3 => of_exponent(largest),
            // Denormal ones, and about the least that is none.
            4 => of_exponent(0),
            5 => sign | ((1 << fraction) + any % 5 - 2),
            // Products and quotients of these are about there too.
            6 => of_exponent(bias / 2 + any % 3),
            7 => of_exponent(bias + bias / 2 + any % 3),
            8 => of_exponent(1 + any % 60),
            _ => of_exponent(bias - 2 + any % 5),
        }
    }
}

fn vector(register: [u64; 2]) -> __m128i {
    // SAFETY: these are as many bytes, of which any are allowed.
    unsafe { core::mem::transmute(register) }
}

/// The instruction on three registers, of which it writes the first, under this MXCSR, and MXCSR behind it.
macro_rules! on_this_cpu {
    ($instruction:literal, $mxcsr:expr, $registers:expr) => {{
        let registers: [[u64; 2]; 3] = $registers;
        let [mut first, second, third] = registers.map(vector);
        let (mut mxcsr, mut own): (u32, u32) = ($mxcsr, 0);
        // SAFETY: MXCSR masks every exception, and it is put back. The CPU has the instruction, as the caller asked for it.
        unsafe {
            asm!(
                "stmxcsr [{own}]",
                "ldmxcsr [{mxcsr}]",
                $instruction,
                // Some have two operands.
                "/* {a} {b} {c} */",
                "stmxcsr [{mxcsr}]",
                "ldmxcsr [{own}]",
                own = in(reg) &raw mut own,
                mxcsr = in(reg) &raw mut mxcsr,
                a = inout(xmm_reg) first,
                b = in(xmm_reg) second,
                c = in(xmm_reg) third,
                options(nostack),
            );
        }
        // SAFETY: these are as many bytes, of which any are allowed.
        let first = unsafe { core::mem::transmute::<__m128i, [u64; 2]>(first) };
        (first, mxcsr)
    }};
}

/// A test of one instruction: ARM's word with V0 for the result, V1, V2 and V3 as operands, and x86's on the registers that it names.
type OnThisCpu = fn(u32, [[u64; 2]; 4]) -> ([u64; 2], u32);
/// Its name, ARM's word, and x86's.
type Row = (&'static str, u32, OnThisCpu);

/// `$from`: what x86's destination holds before, which has the bits above the result.
macro_rules! row {
    ($name:literal, $word:literal, $instruction:literal, $from:literal, $first:literal, $second:literal) => {
        (
            $name,
            $word,
            (|mxcsr, v| on_this_cpu!($instruction, mxcsr, [v[$from], v[$first], v[$second]]))
                as OnThisCpu,
        )
    };
}

/// S forms. Those of D have bit 22 set.
const SINGLE: &[Row] = &[
    row!("fadd", 0x1e22_2820, "addss {a}, {b}", 1, 2, 2),
    row!("fsub", 0x1e22_3820, "subss {a}, {b}", 1, 2, 2),
    row!("fmul", 0x1e22_0820, "mulss {a}, {b}", 1, 2, 2),
    row!("fdiv", 0x1e22_1820, "divss {a}, {b}", 1, 2, 2),
    row!("fmax", 0x1e22_4820, "maxss {a}, {b}", 1, 2, 2),
    row!("fmin", 0x1e22_5820, "minss {a}, {b}", 1, 2, 2),
    row!("fsqrt", 0x1e21_c020, "sqrtss {a}, {b}", 0, 1, 1),
    row!("fcvt to D", 0x1e22_c020, "cvtss2sd {a}, {b}", 0, 1, 1),
];
const DOUBLE: &[Row] = &[
    row!("fadd", 0x1e62_2820, "addsd {a}, {b}", 1, 2, 2),
    row!("fsub", 0x1e62_3820, "subsd {a}, {b}", 1, 2, 2),
    row!("fmul", 0x1e62_0820, "mulsd {a}, {b}", 1, 2, 2),
    row!("fdiv", 0x1e62_1820, "divsd {a}, {b}", 1, 2, 2),
    row!("fmax", 0x1e62_4820, "maxsd {a}, {b}", 1, 2, 2),
    row!("fmin", 0x1e62_5820, "minsd {a}, {b}", 1, 2, 2),
    row!("fsqrt", 0x1e61_c020, "sqrtsd {a}, {b}", 0, 1, 1),
    row!("fcvt to S", 0x1e62_4020, "cvtsd2ss {a}, {b}", 0, 1, 1),
];
/// V0 = V3 + V1 * V2 and its kind, for CPUs with FMA.
const SINGLE_SUMS: &[Row] = &[
    row!("fmadd", 0x1f02_0c20, "vfmadd231ss {a}, {b}, {c}", 3, 1, 2),
    row!("fmsub", 0x1f02_8c20, "vfnmadd231ss {a}, {b}, {c}", 3, 1, 2),
    row!("fnmadd", 0x1f22_0c20, "vfnmsub231ss {a}, {b}, {c}", 3, 1, 2),
    row!("fnmsub", 0x1f22_8c20, "vfmsub231ss {a}, {b}, {c}", 3, 1, 2),
];
const DOUBLE_SUMS: &[Row] = &[
    row!("fmadd", 0x1f42_0c20, "vfmadd231sd {a}, {b}, {c}", 3, 1, 2),
    row!("fmsub", 0x1f42_8c20, "vfnmadd231sd {a}, {b}, {c}", 3, 1, 2),
    row!("fnmadd", 0x1f62_0c20, "vfnmsub231sd {a}, {b}, {c}", 3, 1, 2),
    row!("fnmsub", 0x1f62_8c20, "vfmsub231sd {a}, {b}, {c}", 3, 1, 2),
];

/// FPSR for what MXCSR has noted.
fn told(mxcsr: u32) -> u32 {
    // Invalid, denormal operand, division by zero, overflow, underflow, inexact.
    let bits = [1, 1 << 7, 1 << 1, 1 << 2, 1 << 3, 1 << 4];
    bits.iter()
        .enumerate()
        .filter(|(at, _)| mxcsr >> at & 1 != 0)
        .fold(0, |all, (_, bit)| all | bit)
}

#[test]
fn scalar_instructions_do_what_those_of_this_cpu_do() {
    let has_fma = std::is_x86_feature_detected!("fma");
    let sums = |rows: &'static [Row]| if has_fma { rows } else { &[] };
    let sizes = [
        (32, 23, SINGLE, sums(SINGLE_SUMS)),
        (64, 52, DOUBLE, sums(DOUBLE_SUMS)),
    ];
    let mut random = Random(1);
    let (mut wrong, mut first) = (0, String::new());
    for _ in 0..200_000 {
        let choice = random.next();
        // Every exception is masked.
        let (mut fpcr, mut mxcsr) = (AH | NEP, 0x3f << 7);
        if choice & 1 != 0 {
            fpcr |= FIZ;
            mxcsr |= 1 << 6;
        }
        if choice & 2 != 0 {
            fpcr |= FZ;
            mxcsr |= 1 << 15;
        }
        // Up and down have each other's number.
        let rounding = (choice >> 2 & 3) as u32;
        fpcr |= rounding << 22;
        mxcsr |= (rounding >> 1 | (rounding & 1) << 1) << 13;
        for (bits, fraction, rows, sums) in sizes {
            let v: [[u64; 2]; 4] = core::array::from_fn(|_| {
                let above = random.next() & !(!0 >> (64 - bits));
                [random.number(bits, fraction) | above, random.next()]
            });
            for (name, word, on_this_cpu) in rows.iter().chain(sums) {
                let mut cpu = Cpu::RESET;
                cpu.set_fpcr(fpcr);
                cpu.v[..4].copy_from_slice(&v);
                assert!(operate(&mut cpu, 0, *word), "{name}");
                let ours = (cpu.v[0], cpu.fpsr());
                let (expected, after) = on_this_cpu(mxcsr, v);
                if ours != (expected, told(after)) {
                    wrong += 1;
                    if first.len() < 4000 {
                        first += &format!(
                            "{name} of {bits} bits, fpcr {fpcr:x}, of {v:x?}: {ours:x?}, and the CPU {expected:x?} {:x}\n",
                            told(after)
                        );
                    }
                }
            }
        }
    }
    assert!(wrong == 0, "{wrong} are wrong:\n{first}");
}
