//! Flags of one instruction as another one reads them.
#![cfg(target_arch = "x86_64")]

use a64_tests::block;
use a64_tests::case::Case;
use a64_tests::compare::compare_program;
use a64_tests::random::Random;
use a64_tests::{CODE_AT, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use by_hand::Translator;
use run_user::Tester;
use state::{Features, Plan};

#[test]
fn the_carry_of_a_floating_point_comparison_is_added() {
    const FCMP_D0_D1: u32 = 0x1e61_2000;
    const NOP: u32 = 0xd503_201f;
    // x2 = x3 + x4, or x3 - x4.
    const ADC: u32 = 0x9a04_0062;
    const ADCS: u32 = 0xba04_0062;
    const SBC: u32 = 0xda04_0062;
    const SBCS: u32 = 0xfa04_0062;

    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut memory = Box::new([0; WINDOW_BYTES]);
    let numbers = [1.0, 2.0, f64::NAN];
    for (d0, d1) in numbers.into_iter().flat_map(|a| numbers.map(|b| (a, b))) {
        // C is clear for "less" alone.
        let carry = u64::from(!matches!(
            d0.partial_cmp(&d1),
            Some(std::cmp::Ordering::Less)
        ));
        for (word, sum) in [
            (ADC, 70 + carry),
            (ADCS, 70 + carry),
            (SBC, 29 + carry),
            (SBCS, 29 + carry),
        ] {
            // The comparison takes its operands in the order that suits what comes right behind it.
            for words in [&[FCMP_D0_D1, word][..], &[FCMP_D0_D1, NOP, word]] {
                let mut state = State {
                    x: [0; 31],
                    sp: 0,
                    pc: CODE_AT,
                    nzcv: 0,
                    v: [0; 32],
                    fpcr: 0,
                    fpsr: 0,
                };
                (state.x[3], state.x[4]) = (50, 20);
                (state.v[0], state.v[1]) = (d0.to_bits().into(), d1.to_bits().into());
                let mut window = Window {
                    at: WINDOW_AT,
                    bytes: &mut memory,
                };
                let outcome = tester.run(words, &mut state, &mut window);
                assert_eq!(outcome, Outcome::Done);
                assert_eq!(state.x[2], sum, "{words:08x?} on {d0} and {d1}");
            }
        }
    }
}

/// A comparison that traps for a NaN is begun with the flags that decide whether it is done.
#[test]
fn a_comparison_that_traps_is_done_if_its_condition_holds() {
    // x2 = x3 + x4, x3 - x4 and x3 & x4, and FCMP of d2 and d3.
    const BEFORE: [u32; 4] = [0xab04_0062, 0xeb04_0062, 0xea04_0062, 0x1e63_2040];
    // fccmp and fccmpe d0, d1, #7
    const FCCMP: [u32; 2] = [0x1e61_0407, 0x1e61_0417];
    const SIGNALING: u64 = 0x7ff0_0000_0000_0001;

    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let integers = [(0, 0), (1, u64::MAX), (2, u64::MAX), (u64::MAX, 1), (1, 2)];
    let floats: [(f64, f64); 4] = [(1.0, 2.0), (2.0, 1.0), (1.0, 1.0), (f64::NAN, 1.0)];
    for (before, fccmp) in BEFORE.iter().flat_map(|a| FCCMP.map(|b| (*a, b))) {
        for (cond, at) in (0..14).flat_map(|cond| (0..20).map(move |at| (cond, at))) {
            let words = [before, fccmp | cond << 12];
            let ((x3, x4), (d2, d3)) = (integers[at % 5], floats[at % 4]);
            let mut from = State {
                x: [0; 31],
                sp: 0,
                pc: CODE_AT,
                nzcv: 0,
                v: [0; 32],
                fpcr: 0,
                fpsr: 0,
            };
            (from.x[3], from.x[4]) = (x3, x4);
            from.v[1] = SIGNALING.into();
            (from.v[2], from.v[3]) = (d2.to_bits().into(), d3.to_bits().into());
            let mut run = |words: &[u32], mut state: State| {
                let mut window = Window {
                    at: WINDOW_AT,
                    bytes: &mut Box::new([0; WINDOW_BYTES]),
                };
                let outcome = tester.run(words, &mut state, &mut window);
                assert_eq!(outcome, Outcome::Done);
                state
            };
            let alone = run(&words[..1], from);
            let alone = run(&words[1..], alone);
            assert_eq!(run(&words, from), alone, "{words:08x?} from {from:x?}");
        }
    }
}

/// Whatever condition reads the flags of an FCCMP finds what its own constant or its comparison says, though EFLAGS may have others for
/// those that nobody reads, and so does whoever a branch behind it leads to.
#[test]
fn each_condition_finds_its_flags_behind_a_conditional_comparison() {
    const FCMP_D2_D3: u32 = 0x1e63_2040;
    const FCCMP_D0_D1: u32 = 0x1e61_0400;
    // cset x2, whose field has the other condition
    const CSET_X2: u32 = 0x9a9f_07e2;
    const CMP_X3_X4: u32 = 0xeb04_007f;
    // b.eq over the next two
    const B_COND: u32 = 0x5400_0060;
    const ADD_X2_1: u32 = 0x9100_0442;
    const NOP: u32 = 0xd503_201f;
    let holds = |cond: u32, nzcv: u32| {
        let [n, z, c, v] = [8, 4, 2, 1].map(|flag| nzcv & flag != 0);
        let holds = match cond / 2 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            _ => n == v && !z,
        };
        holds != (cond % 2 != 0)
    };
    let compared = |(a, b): (f64, f64)| match a.partial_cmp(&b) {
        Some(std::cmp::Ordering::Less) => 0b1000,
        Some(std::cmp::Ordering::Equal) => 0b0110,
        Some(std::cmp::Ordering::Greater) => 0b0010,
        None => 0b0011,
    };
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut run = |words: &[u32], (first, second): ((f64, f64), (f64, f64))| {
        let mut state = State {
            x: [0; 31],
            sp: 0,
            pc: CODE_AT,
            nzcv: 0,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
        };
        let numbers = [second.0, second.1, first.0, first.1];
        for (register, number) in state.v.iter_mut().zip(numbers) {
            *register = number.to_bits().into();
        }
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut Box::new([0; WINDOW_BYTES]),
        };
        let outcome = tester.run(words, &mut state, &mut window);
        assert_eq!(outcome, Outcome::Done);
        (state.x[2], state.nzcv >> 28)
    };
    let pairs = [(1.0, 2.0), (2.0, 1.0), (1.0, 1.0), (f64::NAN, 1.0)];
    for (cond, nzcv) in (0..14).flat_map(|cond| (0..16).map(move |nzcv| (cond, nzcv))) {
        for (read, at) in (0..14).flat_map(|read| (0..16).map(move |at| (read, at))) {
            let numbers = (pairs[at % 4], pairs[at / 4]);
            let flags = if holds(cond, compared(numbers.0)) {
                compared(numbers.1)
            } else {
                nzcv
            };
            let is_so = holds(read, flags);
            let compare = [FCMP_D2_D3, FCCMP_D0_D1 | cond << 12 | nzcv];
            // The last one overwrites them.
            let words = [&compare[..], &[CSET_X2 | (read ^ 1) << 12, CMP_X3_X4]].concat();
            let expected = (is_so.into(), 0b0110);
            assert_eq!(run(&words, numbers), expected, "{words:08x?} {numbers:?}");
            // Somebody may read them where the branch leads, and on the other way or not.
            for (on, its) in [(CMP_X3_X4, 0b0110), (NOP, flags)] {
                let words = [&compare[..], &[B_COND | read, ADD_X2_1, on]].concat();
                let expected = if is_so { (0, flags) } else { (1, its) };
                assert_eq!(run(&words, numbers), expected, "{words:08x?} {numbers:?}");
            }
        }
    }
}

/// A product and a sum go straight into the register of a factor if that has nothing above its number, and give what they give elsewhere.
#[test]
fn a_product_and_a_sum_are_the_same_in_the_register_of_a_factor() {
    // fmov d0, x0, which leaves zeros above, and the same for the others
    const FMOV: u32 = 0x9e67_0000;
    // fmadd, fmsub, fnmadd and fnmsub
    const FUSED: [u32; 4] = [0x1f40_0000, 0x1f40_8000, 0x1f60_0000, 0x1f60_8000];
    const NUMBERS: [u64; 9] = [
        0,
        1 << 63,
        0x3ff8_0000_0000_0000,
        0xc00c_0000_0000_0000,
        0x7ff0_0000_0000_0000,
        0xfff0_0000_0000_0000,
        0x7ff8_0000_0000_0123,
        0xfff8_0000_0000_0456,
        0x7ff0_0000_0000_0789,
    ];
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut run = |words: &[u32], x: [u64; 3]| {
        let mut state = State {
            x: [0; 31],
            sp: 0,
            pc: CODE_AT,
            nzcv: 0,
            v: [u128::MAX; 32],
            fpcr: 0,
            fpsr: 0,
        };
        state.x[..3].copy_from_slice(&x);
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut Box::new([0; WINDOW_BYTES]),
        };
        let outcome = tester.run(words, &mut state, &mut window);
        assert_eq!(outcome, Outcome::Done);
        (state.v, state.fpsr)
    };
    let [set_0, set_1, set_2] = [0, 1, 2].map(|at: u32| FMOV | at << 5 | at);
    for (op, at) in FUSED
        .into_iter()
        .flat_map(|op| (0..729).map(move |at| (op, at)))
    {
        let x = [at % 9, at / 9 % 9, at / 81].map(|at: usize| NUMBERS[at]);
        // d3, or the register of a factor, = d0, d1 and d2.
        let fused = |to: u32| [set_0, set_1, set_2, op | 1 << 16 | 2 << 10 | to];
        let (elsewhere, flags) = run(&fused(3), x);
        for to in [0, 1] {
            let (here, its) = run(&fused(to), x);
            let words = fused(to);
            assert_eq!(
                (here[to as usize], its),
                (elsewhere[3], flags),
                "{words:08x?} on {x:016x?}"
            );
        }
    }
}

/// CFINV, AXFLAG, XAFLAG, RMIF and SETF, by Arm's words for them.
fn changed(word: u32, x1: u64, nzcv: u32) -> u32 {
    let [n, z, c, v] = [8, 4, 2, 1].map(|flag| nzcv & flag != 0);
    let of = |flags: [bool; 4]| {
        flags
            .iter()
            .fold(0, |all, &flag| all << 1 | u32::from(flag))
    };
    match word {
        CFINV => of([n, z, !c, v]),
        AXFLAG => of([false, z || v, c && !v, false]),
        XAFLAG => of([!c && !z, z && c, c || z, !c && z]),
        SETF8_X1 | SETF16_X1 => {
            let bits = if word == SETF8_X1 { 8 } else { 16 };
            let bit = |at: u32| x1 >> at & 1 != 0;
            let is_zero = x1 & ((1 << bits) - 1) == 0;
            of([bit(bits - 1), is_zero, c, bit(bits) != bit(bits - 1)])
        }
        _ => {
            assert_eq!(word & !(63 << 15 | 15), RMIF_X1);
            let (rotate, mask) = (word >> 15 & 63, word & 15);
            nzcv & !mask | x1.rotate_right(rotate) as u32 & mask
        }
    }
}

const CFINV: u32 = 0xd500_401f;
const AXFLAG: u32 = 0xd500_405f;
const XAFLAG: u32 = 0xd500_403f;
const SETF8_X1: u32 = 0x3a00_082d;
const SETF16_X1: u32 = 0x3a00_482d;
/// Neither a rotation nor a mask yet.
const RMIF_X1: u32 = 0xba00_0420;

/// Those that change NZCV by themselves find all sixteen of it wherever they are: in `Cpu`, in EFLAGS as an instruction of integers or
/// of numbers left them, or as constants. Whoever reads them next finds what they made.
#[test]
fn whatever_changes_the_flags_alone_does_so_from_every_state_of_them() {
    const MSR_NZCV_X0: u32 = 0xd51b_4200;
    const NOP: u32 = 0xd503_201f;
    const FCMP_D0_D1: u32 = 0x1e61_2000;
    const FCMP_D1_D0: u32 = 0x1e60_2020;
    const FCMP_D0_0: u32 = 0x1e60_2008;
    // fccmp d0, d1, #nzcv, and ccmp x3, x4, #nzcv: both on "always" and "le"
    const FCCMP: u32 = 0x1e61_0400;
    const CCMP: u32 = 0xfa44_0060;
    // cmp, cmn and tst of x3 and x4, of 64 bits and of 32
    const INTEGERS: [u32; 6] = [
        0xeb04_007f,
        0xab04_007f,
        0xea04_007f,
        0x6b04_007f,
        0x2b04_007f,
        0x6a04_007f,
    ];
    // cset x2, whose field has the other condition
    const CSET_X2: u32 = 0x9a9f_07e2;
    // adc x2, xzr, xzr
    const ADC_X2: u32 = 0x9a1f_03e2;
    let holds = |cond: u32, nzcv: u32| {
        let [n, z, c, v] = [8, 4, 2, 1].map(|flag| nzcv & flag != 0);
        let holds = match cond / 2 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            _ => n == v && !z,
        };
        holds != (cond % 2 != 0)
    };

    let mut before = vec![vec![MSR_NZCV_X0], vec![MSR_NZCV_X0, NOP]];
    before.extend([FCMP_D0_D1, FCMP_D1_D0, FCMP_D0_0].map(|word| vec![word]));
    before.push(vec![FCMP_D0_D1, NOP]);
    before.extend(INTEGERS.map(|word| vec![word]));
    for cond in [13 << 12, 14 << 12] {
        for nzcv in [0, 3, 6, 9, 15] {
            before.push(vec![FCMP_D1_D0, FCCMP | cond | nzcv]);
            before.push(vec![INTEGERS[0], CCMP | cond | nzcv]);
        }
    }
    let rmif = (0..64).flat_map(|rotate| (0..16).map(move |mask| RMIF_X1 | rotate << 15 | mask));
    let all: Vec<u32> = [CFINV, AXFLAG, XAFLAG, SETF8_X1, SETF16_X1]
        .into_iter()
        .chain(rmif)
        .collect();

    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut memory = Box::new([0; WINDOW_BYTES]);
    let mut run = |words: &[u32], x: [u64; 5], d: [f64; 2]| {
        let mut state = State {
            x: [0; 31],
            sp: 0,
            pc: CODE_AT,
            nzcv: 0,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
        };
        state.x[..5].copy_from_slice(&x);
        (state.v[0], state.v[1]) = (d[0].to_bits().into(), d[1].to_bits().into());
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut memory,
        };
        let outcome = tester.run(words, &mut state, &mut window);
        assert_eq!(outcome, Outcome::Done, "{words:08x?}");
        assert_eq!(state.x[1], x[1], "{words:08x?}");
        (state.x[2], state.nzcv >> 28)
    };
    let mut random = Random(5);
    for (turn, word) in all.into_iter().enumerate() {
        // The many forms of RMIF take turns with what is before them, but for the sixteen.
        let is_rmif = turn > 4;
        let some = |at: &usize| !is_rmif || *at == 0 || *at == 1 + turn % (before.len() - 1);
        for before in (0..before.len()).filter(some).map(|at| &before[at]) {
            let is_set = before[0] == MSR_NZCV_X0;
            // All sixteen, or what the comparisons make of these.
            for at in 0..16_u32 {
                let x1 = match at {
                    0..4 => [0, 0x80, 0x100, 0x8000][at as usize],
                    4 => 0x1_0000,
                    _ => random.bits(),
                };
                let few = [0, 1, u64::MAX, 1 << 63];
                let x3 = few[at as usize % 4];
                let x = [u64::from(at) << 28, x1, 0, x3, few[at as usize / 4]];
                let d = [[1.0, 2.0], [2.0, 1.0], [0.0, 0.0], [f64::NAN, 1.0]][at as usize % 4];
                let nzcv = if is_set { at } else { run(before, x, d).1 };
                let expected = changed(word, x1, nzcv);
                let words = [&before[..], &[word]].concat();
                assert_eq!(run(&words, x, d).1, expected, "{words:08x?} {x:x?} {d:?}");
                // One reads them right behind it, another condition each time.
                let cond = (at + word % 7) % 14;
                let (reader, is_so) = if at % 5 == 4 {
                    (ADC_X2, expected & 2 != 0)
                } else {
                    (CSET_X2 | (cond ^ 1) << 12, holds(cond, expected))
                };
                let words = [&words[..], &[reader]].concat();
                let expected = (is_so.into(), expected);
                assert_eq!(run(&words, x, d), expected, "{words:08x?} {x:x?} {d:?}");
                // The next one of them begins with what this one made.
                let next = [AXFLAG, XAFLAG, SETF8_X1, RMIF_X1 | 7 << 15 | 5][at as usize % 4];
                let words = [&before[..], &[word, next]].concat();
                let expected = changed(next, x1, expected.1);
                assert_eq!(run(&words, x, d).1, expected, "{words:08x?} {x:x?} {d:?}");
            }
        }
    }
}

/// Whoever looks at a program in the middle of such a row goes on from there by rules of his own, as a translator does that runs as a program itself:
/// it takes the flags that the exception saved, and does the rest of an Intel instruction by hand.
#[test]
fn flags_are_there_at_every_place_among_those_that_change_and_read_them() {
    // The low five bits are a register to write, those from 5 and from 16 registers to read, where the mask leaves them open.
    const THREE: u32 = 31 << 16 | 31 << 5 | 31;
    const TWO: u32 = 31 << 16 | 31 << 5;
    const WIDE: u32 = 1 << 31;
    const SETS: [(u32, u32); 9] = [
        (0x6b00_0000, WIDE | THREE),              // subs
        (0x2b00_0000, WIDE | THREE),              // adds
        (0x6a00_0000, WIDE | THREE),              // ands
        (0x6a20_0000, WIDE | THREE),              // bics
        (0x3a00_0000, WIDE | THREE),              // adcs
        (0x7a00_0000, WIDE | THREE),              // sbcs
        (0x7100_001f, WIDE | 31 << 5 | 31 << 10), // cmp with a number
        (0x7200_001f, 31 << 5 | 3 << 10),         // tst with a mask
        (0x1e61_2000, 0),                         // fcmp d0, d1
    ];
    const CHANGES: [(u32, u32); 9] = [
        (SETF8_X1, 0),
        (0x3a00_080d, 31 << 5),                 // setf8
        (0x3a00_480d, 31 << 5),                 // setf16
        (0xba00_0400, 63 << 15 | 31 << 5 | 15), // rmif
        (CFINV, 0),
        (AXFLAG, 0),
        (XAFLAG, 0),
        (0x7a40_0000, 1 << 30 | WIDE | 15 << 12 | TWO | 15), // ccmp and ccmn
        (0x7a40_0800, 1 << 30 | WIDE | 15 << 12 | TWO | 15), // with a number
    ];
    const READS: [(u32, u32); 8] = [
        (0x1a9f_07e0, WIDE | 7 << 13 | 31),    // cset
        (0x1a80_0000, WIDE | 7 << 13 | THREE), // csel
        (0x5a80_0000, WIDE | 7 << 13 | THREE), // csinv
        (0x1a00_0000, WIDE | THREE),           // adc
        (0x5a00_0000, WIDE | THREE),           // sbc
        (0xd53b_4200, 31),                     // mrs x, nzcv
        (0x5400_0040, 7 << 1),                 // b. over the next one
        (0x5400_0060, 15),                     // b. over the next two
    ];
    const OTHERS: [(u32, u32); 7] = [
        (0x8b00_0000, THREE),         // add
        (0x4b00_0000, WIDE | THREE),  // sub
        (0x5300_1c00, 31 << 5 | 31),  // uxtb
        (0x3940_0100, 31 << 10 | 31), // ldrb w, [x8, #n]
        (0xf900_0100, 31 << 10 | 31), // str x, [x8, #n]
        (0x3300_1c00, 31 << 5 | 31),  // bfi w, w, #0, #8
        (0xd51b_4200, 31),            // msr nzcv, x
    ];
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut random = Random(7);
    let (mut ran, programs) = (0, if cfg!(debug_assertions) { 100 } else { 3_000 });
    for _ in 0..programs {
        let words = (0..6 + random.below(9)).map(|_| {
            let all: &[(u32, u32)] = match random.below(10) {
                0..3 => &SETS,
                3..6 => &CHANGES,
                6..9 => &READS,
                _ => &OTHERS,
            };
            let (word, open) = all[random.below(all.len() as u64) as usize];
            // X0 to X7 and nothing else: X8 has the window's address.
            let registers = |word: u32, at: u32| {
                let is_open = open >> at & 31 == 31;
                let few = is_open && (at == 0 || at == 5 || at == 16) && word >> at & 31 == 0;
                if few { !(24 << at) } else { !0 }
            };
            let some = random.word() & open;
            word | some & registers(word, 0) & registers(word, 5) & registers(word, 16)
        });
        let words: Vec<u32> = words.collect();
        let mut state = State {
            x: [0; 31],
            sp: 0,
            pc: CODE_AT,
            nzcv: random.word() & 15 << 28,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
        };
        for x in &mut state.x[..8] {
            *x = [random.bits(), random.bits() & 0xff, 0, u64::MAX][random.below(4) as usize];
        }
        state.x[8] = WINDOW_AT;
        let number = |which| u128::from([1.0_f64, 2.0, f64::NAN][which as usize].to_bits());
        (state.v[0], state.v[1]) = (number(random.below(3)), number(random.below(3)));
        let case = Case {
            words,
            state,
            memory: Box::new([0x5a; WINDOW_BYTES]),
        };
        let wrong = compare_program(&mut tester, &case);
        assert_eq!(wrong, None, "{:08x?}", case.words);
        let trace = block::trace(&mut tester, &case, false);
        ran += usize::from(trace.is_some_and(|trace| trace.outcome == Outcome::Done));
    }
    println!("{ran} of {programs} programs ran to their end");
    assert!(ran * 10 > programs * 9);
}
