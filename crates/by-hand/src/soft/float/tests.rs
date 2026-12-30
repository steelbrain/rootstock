extern crate std;

use std::{format, string::String};

use super::*;

const RANDOM: usize = 20_000;

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }

    /// A number of the format: any, or one near 1, where sums cancel, or a denormal one.
    fn number(&mut self, f: Format) -> u64 {
        let bits = self.next() & f.mask();
        let fraction = bits & (f.sign(true) | ((1 << f.fraction) - 1));
        let near = f.bias() as u64 - 2 + self.next() % 5;
        let bits = match self.next() % 4 {
            0 => bits,
            1 => fraction,
            _ => fraction | near << f.fraction,
        };
        let is_nan = bits & !f.sign(true) > f.infinity(false);
        if is_nan { f.infinity(false) } else { bits }
    }
}

/// This CPU's answer, whose NaN has another sign than ARM's on some.
fn same(f: Format, ours: u64, cpu: u64, what: impl Fn() -> String) {
    let is_nan = cpu & !f.sign(true) > f.infinity(false);
    let expected = if is_nan { f.default_nan() } else { cpu };
    assert_eq!(ours, expected, "{}", what());
}

#[test]
fn results_are_those_of_this_cpu() {
    let mut random = Random(1);
    let mut env = Env::new(0);
    for _ in 0..RANDOM {
        let [a, n, m] = [(); 3].map(|()| random.number(DOUBLE));
        let [x, y, z] = [a, n, m].map(f64::from_bits);
        let binary: [(u64, f64); 7] = [
            (env.add(DOUBLE, n, m), y + z),
            (env.sub(DOUBLE, n, m), y - z),
            (env.mul(DOUBLE, n, m), y * z),
            (env.div(DOUBLE, n, m), y / z),
            (env.sqrt(DOUBLE, n), y.sqrt()),
            (env.mul_add(DOUBLE, a, n, m), y.mul_add(z, x)),
            (env.convert(DOUBLE, SINGLE, n), f64::from(y as f32)),
        ];
        for (at, (ours, cpu)) in binary.into_iter().enumerate() {
            let ours = if at == 6 {
                env.convert(SINGLE, DOUBLE, ours)
            } else {
                ours
            };
            same(DOUBLE, ours, cpu.to_bits(), || {
                format!("{at}: {x:e} {y:e} {z:e}")
            });
        }

        let [a, n, m] = [(); 3].map(|()| random.number(SINGLE));
        let [x, y, z] = [a, n, m].map(|bits| f32::from_bits(bits as u32));
        let binary: [(u64, f32); 6] = [
            (env.add(SINGLE, n, m), y + z),
            (env.sub(SINGLE, n, m), y - z),
            (env.mul(SINGLE, n, m), y * z),
            (env.div(SINGLE, n, m), y / z),
            (env.sqrt(SINGLE, n), y.sqrt()),
            (env.mul_add(SINGLE, a, n, m), y.mul_add(z, x)),
        ];
        for (at, (ours, cpu)) in binary.into_iter().enumerate() {
            same(SINGLE, ours, cpu.to_bits().into(), || {
                format!("{at}: {x:e} {y:e} {z:e}")
            });
        }
    }
}

#[test]
fn integers_are_those_of_this_cpu() {
    const I64: Integer = Integer {
        signed: true,
        bits: 64,
    };
    const U32: Integer = Integer {
        signed: false,
        bits: 32,
    };
    let mut random = Random(2);
    let mut env = Env::new(0);
    for _ in 0..RANDOM {
        // Up to 2^66, with a fraction or none.
        let shift = random.next() % 66;
        let size = random.next() as i64 as f64 / (1_u64 << 62) as f64;
        let x = size * 2_f64.powi(shift as i32);
        let n = x.to_bits();
        let roundings = [
            (Rounding::Even, x.round_ties_even()),
            (Rounding::Up, x.ceil()),
            (Rounding::Down, x.floor()),
            (Rounding::Zero, x.trunc()),
            (Rounding::Away, x.round()),
        ];
        for (by, whole) in roundings {
            assert_eq!(
                env.round(DOUBLE, n, by, false),
                whole.to_bits(),
                "{x:e} {by:?}"
            );
            // `as` saturates, as ARM does.
            let ours = env.integer_of(DOUBLE, n, by, I64, 0);
            assert_eq!(ours as i64, whole as i64, "{x:e} {by:?}");
            let ours = env.integer_of(DOUBLE, n, by, U32, 0);
            assert_eq!(ours, u64::from(whole as u32), "{x:e} {by:?}");
        }
        let i = random.next() >> (random.next() % 64);
        let ours = env.float_of(DOUBLE, i, I64, 0);
        assert_eq!(ours, (i as i64 as f64).to_bits(), "{i}");
        let ours = env.float_of(SINGLE, i, U32, 0);
        assert_eq!(ours, (i as u32 as f32).to_bits().into(), "{i}");
    }
}

#[test]
fn rounding_up_and_down_encloses_the_value() {
    const FPCR_UP: u32 = 1 << 22;
    const FPCR_DOWN: u32 = 2 << 22;
    /// Finite numbers in their order.
    fn place(f: Format, bits: u64) -> i64 {
        let size = (bits & !f.sign(true)) as i64;
        if f.is_negative(bits) { -size } else { size }
    }
    let mut random = Random(3);
    for f in [HALF, SINGLE, DOUBLE] {
        for _ in 0..RANDOM {
            let [a, n, m] = [(); 3].map(|()| random.number(f));
            let run = |fpcr| {
                let mut env = Env::new(fpcr);
                let bits = env.mul_add(f, a, n, m);
                (bits, env.raised & (fpsr::INEXACT | fpsr::INVALID))
            };
            let ((up, raised), (down, also)) = (run(FPCR_UP), run(FPCR_DOWN));
            assert_eq!(raised, also);
            if raised & fpsr::INVALID != 0 {
                continue;
            }
            let apart = place(f, up) - place(f, down);
            let expected = i64::from(raised & fpsr::INEXACT != 0);
            assert_eq!(apart, expected, "{a:x} + {n:x} * {m:x}");
        }
    }
}

#[test]
fn a_wider_format_holds_every_number_of_a_narrower_one() {
    for fpcr in [0, fpcr::AHP] {
        for bits in 0..1 << 16 {
            let mut env = Env::new(fpcr);
            let wide = env.convert(HALF, DOUBLE, bits);
            let back = env.convert(DOUBLE, HALF, wide);
            if env.raised == 0 {
                assert_eq!(back, bits);
            } else {
                // A signalling NaN became a quiet one.
                assert_eq!((back, env.raised), (bits | HALF.quiet(), fpsr::INVALID));
            }
        }
    }
}

/// What x86 has no instruction for, by the manual's pseudocode. The rest is in `tests/as_x86.rs`.
#[test]
fn the_alternate_handling_leaves_nans_and_estimates_as_the_manual_says() {
    const QUIET: u64 = 0x7fc0_0001;
    const SIGNALLING: u64 = 0xff80_0002;
    const ONE: u64 = 0x3f80_0000;
    let (f, mut env) = (SINGLE, Env::new(fpcr::AH));
    // A NaN has no sign to change.
    assert_eq!(env.negated(f, QUIET, true), QUIET);
    assert_eq!(env.absolute(f, SIGNALLING), SIGNALLING);
    assert_eq!(env.negated(f, ONE, true), ONE | f.sign(true));
    // Of three the first factor's, then the second's, and the addend's last. Any signalling one tells.
    assert_eq!(env.mul_add(f, SIGNALLING, QUIET, ONE), QUIET);
    assert_eq!(env.raised, fpsr::INVALID);
    assert_eq!(env.mul_add(f, QUIET, ONE, QUIET + 4), QUIET + 4);
    assert_eq!(env.mul_add(f, QUIET, ONE, ONE), QUIET);
    // Zero times infinity with a NaN for the addend is only that NaN.
    env.raised = 0;
    assert_eq!(env.mul_add(f, QUIET, 0, f.infinity(false)), QUIET);
    assert_eq!(env.raised, 0);
    // The default NaN has a sign.
    assert_eq!(env.mul(f, 0, f.infinity(false)), 0xffc0_0000);
    // FMAXNM still takes the number.
    env.raised = 0;
    assert_eq!(env.extreme(f, QUIET, ONE, true, true), ONE);
    assert_eq!(env.extreme(f, QUIET, QUIET + 4, true, true), QUIET);
    assert_eq!(env.raised, 0);
    // Estimates and steps tell nothing, and take what is denormal for zero.
    assert_eq!(env.estimate_reciprocal(f, 1), f.infinity(false));
    assert_eq!(env.estimate_root(f, 1), f.infinity(false));
    assert_eq!(env.estimate_root(f, f.sign(true) | ONE), 0xffc0_0000);
    assert_eq!(env.reciprocal_step(f, 1, f.infinity(false)), f.two());
    assert_eq!(env.raised, 0);
}
