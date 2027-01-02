//! Every instruction on an arm64 host with its words replaced, against what a real Apple chip did. The
//! same is asked of the translator in `xlate`'s test of this name.
#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use a64_tests::answers::{Group, recording};
use a64_tests::compare::{Score, compare};
use a64_tests::table::Table;
use a64_tests::{CODE_AT, Machine as _, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use inplace::LOOP_WORDS;
use run_user::Tester;

/// What is known to end otherwise than on the chip, and in how many cases: an ordered access that is not
/// aligned and crosses 16 bytes gets an alignment fault there, and is done here, in order but not at
/// once. `xlate` has the same (docs/differences.md, section 6).
const ACCEPTED: [(&str, usize); 2] = [
    ("LDAPURSW_64_ldapstl_unscaled", 1),
    ("STLUR_64_ldapstl_unscaled", 1),
];

fn accepted(score: &Score) -> bool {
    let known = ACCEPTED.iter().find(|(name, _)| *name == score.name);
    score.wrong == known.map_or(0, |(_, cases)| *cases)
}

/// Every word of every stub gets its turn as the place where the guest is interrupted. A stub that is
/// left there and gone into again must end as the chip did, and so must one that is finished.
#[test]
#[ignore = "with the other one; both need /dev/kvm"]
fn a_stub_can_be_left_at_every_word() {
    let mut tester = Tester::new().unwrap();
    let table = Table::new();
    let mut wrong = 0;
    for index in 0.. {
        tester.stop_in_stubs(Some(index));
        for group in Group::ALL {
            let scores = compare(&mut tester, recording(group), &table, |_| true).unwrap();
            for score in scores.iter().filter(|score| !accepted(score)) {
                wrong += score.wrong;
                let example = score.example.as_deref().unwrap_or_default();
                println!(
                    "at {index}: {}: {} wrong\n{example}",
                    score.name, score.wrong
                );
            }
        }
        if !tester.has_stopped() {
            println!("no stub has a word {index}");
            assert!(index > 10, "stubs are longer than that");
            break;
        }
    }
    assert_eq!(wrong, 0, "see above");
}

/// A load that has hit a copy of code reads the page itself, where bit 47 of the address is inverted, and nobody can
/// tell: not by what it reads, by where it faults, nor when it is interrupted.
#[test]
#[ignore = "it needs /dev/kvm"]
fn a_load_through_the_other_view_ends_as_on_the_chip() {
    let mut tester = Tester::new().unwrap();
    tester.load_through(true);
    let table = Table::new();
    let mut wrong = 0;
    for stop in std::iter::once(None).chain((0..).map(Some)) {
        tester.stop_in_stubs(stop);
        for group in Group::ALL {
            let is_load = |name: &str| name.starts_with("LD");
            let scores = compare(&mut tester, recording(group), &table, is_load).unwrap();
            for score in scores.iter().filter(|score| !accepted(score)) {
                wrong += score.wrong;
                let example = score.example.as_deref().unwrap_or_default();
                println!("{stop:?}: {}: {} wrong\n{example}", score.name, score.wrong);
            }
        }
        let stopped = tester.has_stopped();
        assert!(stop != Some(0) || stopped, "no load has a stub");
        if stop.is_some() && !stopped {
            break;
        }
    }
    assert_eq!(wrong, 0, "see above");
}

/// A store of 16 bytes that is done in one step ends as the CPU's own, at any address, wherever it faults and wherever it is
/// interrupted.
#[test]
#[ignore = "it needs /dev/kvm"]
fn a_whole_store_ends_as_on_the_chip() {
    let mut tester = Tester::new().unwrap();
    tester.store_whole(true);
    let table = Table::new();
    let mut wrong = 0;
    for stop in std::iter::once(None).chain((0..).map(Some)) {
        tester.stop_in_stubs(stop);
        for group in Group::ALL {
            let is_store = |name: &str| name.starts_with("ST");
            let scores = compare(&mut tester, recording(group), &table, is_store).unwrap();
            for score in scores.iter().filter(|score| !accepted(score)) {
                wrong += score.wrong;
                let example = score.example.as_deref().unwrap_or_default();
                println!("{stop:?}: {}: {} wrong\n{example}", score.name, score.wrong);
            }
        }
        let stopped = tester.has_stopped();
        assert!(stop != Some(8) || stopped, "no store has a stub so long");
        if stop.is_some() && !stopped {
            break;
        }
    }
    assert_eq!(wrong, 0, "see above");
}

const NOP: u32 = 0xd503_201f;
/// `ADR XZR, #0`, which has nothing to do either, but keeps the loop around it where it is.
const BOUND: u32 = 0x1000_001f;

/// Loops that are done whole in one stub, each with a `NOP` in it.
const LOOPS: [&[u32]; 4] = [
    // A dot product.
    &[
        0xacc1_0801, // 0: ldp q1, q2, [x0], #32
        0x4e82_9420, // sdot v0.4s, v1.16b, v2.16b
        NOP,
        0xf100_0421, // subs x1, x1, #1
        0x54ff_ff81, // b.ne 0b
    ],
    // Atomics, and a lock taken by a loop of its own.
    &[
        0x9240_0d30, // 0: and x16, x9, #0xf
        0x8b10_0c10, // add x16, x0, x16, lsl #3
        0xf8e9_0210, // ldaddal x9, x16, [x16]
        0x5280_0011, // 1: mov w17, #0
        0x88f1_7d8d, // casa w17, w13, [x12]
        NOP,
        0x35ff_ffb1, // cbnz w17, 1b
        0x8b0a_020a, // add x10, x16, x10
        0xf8e9_21d0, // ldeoral x9, x16, [x14]
        0x889f_fd9f, // stlr wzr, [x12]
        0xf8ea_8010, // swpal x10, x16, [x0]
        0xca0a_020a, // eor x10, x16, x10
        0x9100_0529, // add x9, x9, #1
        0xeb01_013f, // cmp x9, x1
        0x54ff_fe41, // b.ne 0b
    ],
    // Left by branches in its middle, with flags that live over an atomic that compares.
    &[
        0xeb02_003f, // 0: cmp x1, x2
        0x78e1_5003, // ldsminalh w1, w3, [x0]
        0x9a83_b484, // csinc x4, x4, x3, lt
        0x5400_00a0, // b.eq 2f
        0x3730_00a1, // tbnz w1, #6, 3f
        0x9100_0c21, // add x1, x1, #3
        NOP,
        0x17ff_fff9, // b 0b
        0x9100_04a5, // 2: add x5, x5, #1
        0x9100_08c6, // 3: add x6, x6, #2
    ],
    // Until there is no more memory.
    &[
        0xf861_6003, // 0: ldumaxl x1, x3, [x0]
        0xca03_0084, // eor x4, x4, x3
        NOP,
        0x9100_2000, // add x0, x0, #8
        0x9100_2421, // add x1, x1, #9
        0xb5ff_ff60, // cbnz x0, 0b
    ],
];

/// A loop done whole ends as the same one whose words have a stub each, wherever it is interrupted.
#[test]
#[ignore = "it needs /dev/kvm"]
fn a_loop_can_be_left_at_every_word() {
    let mut tester = Tester::new().unwrap();
    let mut before = State {
        x: std::array::from_fn(|n| 0x1111 * (n as u64 + 1)),
        sp: WINDOW_AT + 0x800,
        pc: CODE_AT,
        nzcv: 0x6000_0000,
        v: std::array::from_fn(|n| 0x0123_4567_89ab_cdef_0f1e_2d3c_4b5a_6978 * (n as u128 + 1)),
        fpcr: 0,
        fpsr: 0,
    };
    let memory: Vec<u8> = (0..WINDOW_BYTES)
        .map(|n| (n * 37 + n / 256) as u8)
        .collect();
    let mut run = |words: &[u32], state: &State, stop: Option<usize>| {
        let mut bytes: Box<[u8; WINDOW_BYTES]> = memory.clone().try_into().unwrap();
        // The lock is free.
        bytes[0x100..0x104].fill(0);
        let mut state = *state;
        let at = WINDOW_AT;
        let mut window = Window {
            at,
            bytes: &mut bytes,
        };
        tester.stop_in_stubs(stop);
        let outcome = tester.run(words, &mut state, &mut window);
        (outcome, state, bytes, tester.has_stopped())
    };
    for (number, words) in LOOPS.into_iter().enumerate() {
        before.x[0] = WINDOW_AT
            + if number == 3 {
                WINDOW_BYTES as u64 - 72
            } else {
                0
            };
        before.x[1] = 20;
        before.x[2] = if number == 2 { 41 } else { 77 };
        before.x[9] = 0;
        before.x[12] = WINDOW_AT + 0x100;
        before.x[14] = WINDOW_AT + 0x200;
        let bound: Vec<u32> = words
            .iter()
            .map(|&word| if word == NOP { BOUND } else { word })
            .collect();
        let (outcome, state, bytes, _) = run(&bound, &before, None);
        assert!(
            matches!(outcome, Outcome::Done | Outcome::Fault { .. }),
            "{outcome:?}"
        );
        let mut stops = 0;
        for stop in std::iter::once(None).chain((0..LOOP_WORDS).map(Some)) {
            let whole = run(words, &before, stop);
            assert_eq!(
                (outcome, state),
                (whole.0, whole.1),
                "loop {number}, {stop:?}"
            );
            assert!(bytes == whole.2, "loop {number}, {stop:?}: other memory");
            stops += usize::from(whole.3);
        }
        // Nearly every word of the stub is on the way.
        assert!(
            stops > 2 * words.len(),
            "loop {number} was left at {stops} words"
        );
    }
}

/// FPCR is read where the CPU has it, until it gets a bit that this CPU has none for: then in code that ran before, too.
#[test]
#[ignore = "it needs /dev/kvm"]
fn fpcr_is_read_as_it_was_written() {
    const TURNS: u64 = 3;
    let words = [
        0xd53b_4403, // 0: mrs x3, fpcr
        0x8b03_0084, // add x4, x4, x3
        0xd51b_4400, // msr fpcr, x0
        0xd53b_4405, // mrs x5, fpcr
        0xf100_0421, // subs x1, x1, #1
        0x54ff_ff61, // b.ne 0b
    ];
    let mut tester = Tester::new().unwrap();
    // Rounding up, flushing halves alone, both with what else there is, and nothing.
    let values = [0x0040_0000, 0x0008_0000, 0x0748_0000, 0];
    for first in values {
        for then in values {
            let mut state = State {
                x: [0; 31],
                sp: WINDOW_AT + 0x800,
                pc: CODE_AT,
                nzcv: 0,
                v: [0; 32],
                fpcr: first,
                fpsr: 0,
            };
            (state.x[0], state.x[1]) = (then.into(), TURNS);
            let mut window = Window {
                at: WINDOW_AT,
                bytes: &mut [0; WINDOW_BYTES],
            };
            let outcome = tester.run(&words, &mut state, &mut window);
            let (first, then) = (u64::from(first), u64::from(then));
            let read = [state.x[3], state.x[4], state.x[5]];
            let expected = [then, first + (TURNS - 1) * then, then];
            assert_eq!(
                (outcome, read, u64::from(state.fpcr)),
                (Outcome::Done, expected, then),
                "from {first:#x} to {then:#x}"
            );
        }
    }
}

#[test]
#[ignore = "it needs /dev/kvm"]
fn every_case_ends_as_on_the_chip_or_is_undefined() {
    let mut tester = Tester::new().unwrap();
    let table = Table::new();
    let mut wrong = 0;
    for group in Group::ALL {
        let scores = compare(&mut tester, recording(group), &table, |_| true).unwrap();
        let sum = |of: fn(&Score) -> usize| scores.iter().map(of).sum::<usize>();
        println!(
            "{group:?}: {} encodings, {} cases, {} unknown, {} wrong",
            scores.len(),
            sum(|s| s.cases),
            sum(|s| s.unknown),
            sum(|s| s.wrong)
        );
        wrong += scores.iter().filter(|score| !accepted(score)).count();
        for score in scores {
            if let Some(example) = &score.example {
                println!(
                    "{}: {} of {} wrong\n{example}",
                    score.name, score.wrong, score.cases
                );
            }
            if score.unknown != 0 {
                println!(
                    "{}: {} of {} unknown",
                    score.name, score.unknown, score.cases
                );
            }
        }
    }
    assert_eq!(wrong, 0, "see above");
}
