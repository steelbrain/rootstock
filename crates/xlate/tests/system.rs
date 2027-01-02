//! What the recorded cases do not show of system instructions.
#![cfg(target_arch = "x86_64")]

use std::collections::BTreeSet;
use std::mem::offset_of;
use std::sync::{Mutex, PoisonError};

use a64_tests::places::{What, Wrong, wrong};
use a64_tests::{CODE_AT, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use by_hand::Translator;
use run_user::Tester;
use runtime::NoPeek;
use state::{Cpu, Features, Plan};
use unit::{Ctx, Reloc, Stub, Unit};
use xlate::{Request, translate};

/// A process has room for one tester.
static ALONE: Mutex<()> = Mutex::new(());

const START: State = State {
    x: [0; 31],
    sp: 0,
    pc: CODE_AT,
    nzcv: 0,
    v: [1; 32],
    fpcr: 0,
    fpsr: 0,
};

/// `mrs x1, DCZID_EL0`
const READ_BLOCK_SIZE: u32 = 0xd53b_00e1;
/// `dc zva, x0`
const CLEAR_BLOCK: u32 = 0xd50b_7420;

/// `fmov d0, x0`, `fmov d1, x2`, `fdiv d2, d0, d1`, `mrs x4, FPSR`, `msr FPSR, x3`, `mrs x1, FPSR`
const NOTE_AND_SET: [u32; 6] = [
    0x9e67_0000,
    0x9e67_0041,
    0x1e61_1802,
    0xd53b_4424,
    0xd51b_4423,
    0xd53b_4421,
];

#[test]
fn a_write_of_fpsr_replaces_what_instructions_before_it_have_noted() {
    const INEXACT: u64 = 1 << 4;
    const SATURATED: u64 = 1 << 27;
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    for set in [0, 1, SATURATED, SATURATED | INEXACT] {
        let mut state = START;
        state.x[0] = 1f64.to_bits();
        state.x[2] = 3f64.to_bits();
        state.x[3] = set;
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut Box::new([0; WINDOW_BYTES]),
        };
        let outcome = tester.run(&NOTE_AND_SET, &mut state, &mut memory);
        assert_eq!(outcome, Outcome::Done);
        assert_eq!([state.x[4], state.x[1]], [INEXACT, set]);
        assert_eq!(u64::from(state.fpsr), set);
    }
}

/// Each of them tells it at another place than the one before it, and FPSR is all places together.
#[test]
fn fpsr_tells_of_whichever_instruction_saturated_until_it_is_cleared() {
    const SATURATED: u64 = 1 << 27;
    const COUNT: u32 = 2 * Cpu::QCS as u32;
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    // SQADD V31.8H, Vn.8H, Vn.8H for each, MRS X1, FPSR, MSR FPSR, XZR and MRS X2, FPSR
    let sum = |n: u32| 0x4e60_0c1f | n << 16 | n << 5;
    let words: Vec<u32> = (0..COUNT)
        .map(sum)
        .chain([0xd53b_4421, 0xd51b_443f, 0xd53b_4422])
        .collect();
    for saturates in (0..COUNT as usize).map(Some).chain([None]) {
        for lane in [0, 7] {
            let mut state = START;
            if let Some(n) = saturates {
                state.v[n] = 0x7fff << (16 * lane);
            }
            let mut memory = Window {
                at: WINDOW_AT,
                bytes: &mut Box::new([0; WINDOW_BYTES]),
            };
            let outcome = tester.run(&words, &mut state, &mut memory);
            assert_eq!(outcome, Outcome::Done);
            let told = if saturates.is_some() { SATURATED } else { 0 };
            assert_eq!([state.x[1], state.x[2]], [told, 0], "{saturates:?}");
        }
    }
}

/// A denormal number is told of each time that FPSR has been cleared since, by whichever way: MXCSR's modes for them are on after the
/// first.
#[test]
fn fpsr_tells_of_denormal_numbers_again_once_it_is_cleared() {
    /// `fmul s2, s0, s1`, which has a denormal operand, and `fmul s3, s4, s4`, whose result is denormal.
    const OPERAND: u32 = 0x1e21_0802;
    const RESULT: u32 = 0x1e24_0883;
    const READ: [u32; 4] = [0xd53b_4425, 0xd53b_4426, 0xd53b_4427, 0xd53b_4428]; // mrs x5 to x8, FPSR
    const CLEAR: u32 = 0xd51b_443f; // msr FPSR, xzr
    const FLUSH: u32 = 0xd51b_4409; // msr FPCR, x9
    const KEEP: u32 = 0xd51b_441f; // msr FPCR, xzr
    const TOLD: u64 = 1 << 7;
    const FLUSHED: u64 = 1 << 3;
    /// As nearly any sum notes it. Without it the modes stay off.
    const INEXACT: u32 = 1 << 4;
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let run = |words: &[u32], fpcr, fpsr| {
        let plan = Plan::new(Features::default());
        let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
        let mut state = State {
            fpcr,
            fpsr,
            ..START
        };
        state.x[9] = 1 << 24;
        state.v[0] = 5;
        state.v[1] = f32::to_bits(1.5).into();
        state.v[4] = f32::to_bits(1e-30).into();
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut Box::new([0; WINDOW_BYTES]),
        };
        let outcome = tester.run(words, &mut state, &mut memory);
        assert_eq!(outcome, Outcome::Done);
        state
    };
    for (word, bit, kept) in [(OPERAND, TOLD, 8), (RESULT, FLUSHED, 0)] {
        let its = |state: &State| [5, 6, 7, 8].map(|n| state.x[n] & (TOLD | FLUSHED));
        let result = |state: &State| state.v[if word == OPERAND { 2 } else { 3 }];
        // In one unit, twice each, and cleared between.
        let words = [word, word, READ[0], CLEAR, READ[1], word, word, READ[2]];
        for before in [0, INEXACT, 1 << 7 | 1 << 3 | INEXACT] {
            let state = run(&words, 1 << 24, before);
            let [first, cleared, second, _] = its(&state);
            assert_eq!([first & bit, cleared, second], [bit, 0, bit], "{before:#x}");
            assert_eq!(result(&state), 0);
        }
        // Between them the program has FPCR keep such numbers, and then not.
        let words = [word, KEEP, CLEAR, word, READ[0], FLUSH, word, READ[1]];
        let state = run(&words, 1 << 24, INEXACT);
        let [kept_them, again, ..] = its(&state);
        // Kept, one is exact and the other, whose nearest number is 0, still tells of an underflow.
        assert_eq!([kept_them & TOLD, again], [0, bit | kept_them]);
        assert_eq!(result(&state), 0);
        // And ends with them kept, although FPSR has told of them.
        let state = run(&[word, word, KEEP, word], 1 << 24, INEXACT);
        assert_eq!(result(&state), kept);
    }
}

#[test]
fn a_program_sets_and_reads_dit() {
    const WRITE_AND_READ: [u32; 6] = [
        0xd51b_42a0, // msr DIT, x0
        0xd53b_42a1, // mrs x1, DIT
        0xd503_415f, // msr DIT, #1
        0xd53b_42a2, // mrs x2, DIT
        0xd503_405f, // msr DIT, #0
        0xd53b_42a3, // mrs x3, DIT
    ];
    const DIT: u64 = 1 << 24;
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    for from in [0, DIT, !DIT, !0] {
        let mut state = START;
        state.x[0] = from;
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut Box::new([0; WINDOW_BYTES]),
        };
        let outcome = tester.run(&WRITE_AND_READ, &mut state, &mut memory);
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(state.x[1..4], [from & DIT, DIT, 0]);
    }
}

#[test]
fn a_cleared_block_is_64_bytes_and_faults_at_the_address_it_was_named_by() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut run = |word, x0| {
        let mut bytes = Box::new([7; WINDOW_BYTES]);
        let mut state = START;
        state.x[0] = x0;
        let before = state;
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut bytes,
        };
        let outcome = tester.run(&[word], &mut state, &mut memory);
        if outcome != Outcome::Done {
            assert_eq!(state, before);
        }
        (outcome, state.x[1], bytes)
    };
    let (outcome, size, _) = run(READ_BLOCK_SIZE, 0);
    assert_eq!((outcome, 4 << size), (Outcome::Done, 64));
    for inside in [0, 1, 40, 63] {
        let (outcome, _, bytes) = run(CLEAR_BLOCK, WINDOW_AT + 128 + inside);
        assert_eq!(outcome, Outcome::Done);
        let cleared = |at: &usize| (128..192).contains(at);
        assert!((0..WINDOW_BYTES).all(|at| bytes[at] == if cleared(&at) { 0 } else { 7 }));
        // This is what an M3 says; ARM has the fault at the address in the register.
        let va = WINDOW_AT + WINDOW_BYTES as u64 + inside;
        assert_eq!(run(CLEAR_BLOCK, va).0, Outcome::Fault { va, write: true });
    }
}

/// What sets, changes and reads NZCV. The recorded cases have each of them alone.
const FLAGS: [u32; 18] = [
    0x1e61_2000, // fcmp d0, d1
    0xd500_401f, // cfinv
    0xd53b_4203, // mrs x3, NZCV
    0xab01_0002, // adds x2, x0, x1
    0x9a9f_37e4, // cset x4, hs
    0x9a01_0005, // adc x5, x0, x1
    0xba01_0008, // adcs x8, x0, x1
    0xda01_0009, // sbc x9, x0, x1
    0xeb01_0002, // subs x2, x0, x1
    0xea01_0002, // ands x2, x0, x1
    0xd500_405f, // axflag
    0xd500_403f, // xaflag
    0xba01_840f, // rmif x0, #3, #15
    0xba1e_8405, // rmif x0, #61, #5
    0x3a00_080d, // setf8 w0
    0x3a00_482d, // setf16 w1
    0x9a81_8406, // csinc x6, x0, x1, hi
    0xdac1_43e0, // xpaci x0
];

#[test]
fn a_pointer_without_its_signature_has_as_many_bits_as_an_address() {
    const XPACI: u32 = 0xdac1_43e0; // xpaci x0
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut bytes = Box::new([0; WINDOW_BYTES]);
    for (plan, bits) in [
        (Plan::new(Features::default()), 47),
        (Plan::for_wide(Features::default()), 48),
    ] {
        let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
        for signed in [0x2a24_d6ff_a135_82c7, 0xd4b6_468e_0c4d_929a_u64] {
            let mut memory = Window {
                at: WINDOW_AT,
                bytes: &mut bytes,
            };
            let mut state = START;
            state.x[0] = signed;
            let outcome = tester.run(&[XPACI], &mut state, &mut memory);
            assert_eq!(outcome, Outcome::Done);
            let above = u64::MAX << bits;
            let is_high = signed >> 55 & 1 != 0;
            let plain = if is_high {
                signed | above
            } else {
                signed & !above
            };
            assert_eq!(state.x[0], plain, "{signed:#x} with {bits} bits");
        }
    }
}

/// Three in one unit do what they do one by one, however each leaves the flags for the next.
#[test]
fn flags_pass_from_one_instruction_to_another() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut bytes = Box::new([0; WINDOW_BYTES]);
    let mut run = |words: &[u32], state: &mut State| {
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut bytes,
        };
        assert_eq!(tester.run(words, state, &mut memory), Outcome::Done);
        state.pc = CODE_AT;
    };
    let nan = f64::NAN.to_bits().into();
    let [one, two] = [1.0f64, 2.0].map(|number| number.to_bits().into());
    for (x0, x1, d0, d1, nzcv) in [
        (5, 9, one, two, 0b0010),
        (9, 9, two, one, 0b0100),
        (0x80, 0x8000, one, one, 0b1001),
        (1 << 63, 1, one, nan, 0b0111),
    ] {
        let mut start = START;
        (start.x[0], start.x[1]) = (x0, x1);
        (start.v[0], start.v[1]) = (d0, d1);
        start.nzcv = nzcv << 28;
        for a in FLAGS {
            let mut after_a = start;
            run(&[a], &mut after_a);
            for b in FLAGS {
                let mut after_b = after_a;
                run(&[b], &mut after_b);
                for c in FLAGS {
                    let (mut single, mut together) = (after_b, start);
                    run(&[c], &mut single);
                    run(&[a, b, c], &mut together);
                    assert_eq!(together, single, "{:08x?} from {start:x?}", [a, b, c]);
                }
            }
        }
    }
}

/// `pacga x7, x0, x1`
const MIX: u32 = 0x9ac1_3007;

#[test]
fn a_generic_signature_tells_its_operands_apart() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let plan = Plan::new(Features::default());
    let mut tester = Tester::new(Translator::new(plan.clone()), plan).unwrap();
    let mut bytes = Box::new([0; WINDOW_BYTES]);
    let mut sign = |value, modifier| {
        let mut state = START;
        (state.x[0], state.x[1]) = (value, modifier);
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut bytes,
        };
        assert_eq!(tester.run(&[MIX], &mut state, &mut memory), Outcome::Done);
        assert_eq!(state.x[7] as u32, 0, "ARM leaves the low half clear");
        state.x[7]
    };
    let mut seen = BTreeSet::from([sign(0, 0)]);
    assert_eq!(sign(0, 0), sign(0, 0));
    for bit in (0..64).map(|at| 1 << at) {
        assert!(seen.insert(sign(bit, 0)));
        assert!(seen.insert(sign(0, bit)));
    }
}

/// These four are read by the unit where that is simple, and else by the runtime, whose value the unit then stores.
#[test]
fn a_register_that_the_runtime_reads_at_times_is_new_once_the_unit_has_stored_it() {
    const X5: u32 = 5;
    for read in [
        0xd538_4100, // mrs x0, sp_el0
        0xd538_4260, // mrs x0, pan
        0xd538_4280, // mrs x0, uao
        0xd53b_e320, // mrs x0, cntv_ctl_el0
    ] {
        let words = [
            0xb400_0040, // cbz x0, to 2
            read | X5,
            0x3600_0045, // tbz x5, #0, to 4
            0x9100_00a5, // add x5, x5, #0
            0xd65f_03c0, // ret
        ];
        let plan = Plan::for_macos(Features::default());
        let request = Request {
            words: &words,
            entry: 0,
            ctx: Ctx::EL1,
            tagged: &[],
            ends: &unit::Words::NONE,
            splits: &unit::Words::NONE,
            plan: &plan,
            limit: 512,
        };
        let mut unit = Unit::default();
        translate(&request, &mut NoPeek, &mut unit);
        let by_runtime =
            |reloc: &Reloc| matches!(reloc, Reloc::Stub { id, .. } if *id == Stub::SysRead);
        assert!(unit.relocs.iter().any(by_runtime), "{read:#x}");
        assert_eq!(wrong(&unit, &words, &plan.map), [], "{read:#x}");
        // Without the store nobody has the new value: mov [rbp + the place of X5], rax.
        let place = offset_of!(Cpu, x) as i32 + 8 * X5 as i32 - state::BIAS as i32;
        let store = [0x48, 0x89, 0x45, place as u8];
        let at = unit.code.windows(4).position(|code| code == store);
        let at = at.unwrap_or_else(|| panic!("{read:#x}: X5 is in the vCPU"));
        unit.code[at..at + 4].fill(0x90);
        let found = wrong(&unit, &words, &plan.map);
        let of_x5 = |wrong: &Wrong| wrong.what == What::OldInVcpu(X5 as usize);
        assert!(found.iter().any(of_x5), "{read:#x}: {found:?}");
    }
}
