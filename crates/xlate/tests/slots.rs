//! A branch on a register whose value is in its place in the vCPU, or in one of the host's registers, while the flags are another sum's.
#![cfg(target_arch = "x86_64")]

use std::error::Error;

use a64_tests::case::Case;
use a64_tests::compare::compare_program;
use a64_tests::{CODE_AT, State, WINDOW_AT, WINDOW_BYTES};
use by_hand::Translator;
use run_user::{Tester, features};
use state::Plan;

/// Without a home in the plan, and so is the next.
const A: u32 = 5;
const B: u32 = 17;

/// What comes between a difference and a branch on it writes a place in memory or flags of its own, and the branch goes by the register.
#[test]
fn a_branch_on_a_register_goes_by_what_it_has() -> Result<(), Box<dyn Error>> {
    const OTHERS: [u32; 6] = [
        0x8b00_0000, // add OTHER, OTHER, x0
        0xab00_0000, // adds OTHER, OTHER, x0
        0x0b00_0000, // add w, w, w0
        0xcb00_0000, // sub OTHER, OTHER, x0
        0x9100_0400, // add OTHER, OTHER, #1
        0xf100_0400, // subs OTHER, OTHER, #1
    ];
    // cbz, cbnz, each of 32 and 64 bits, tbz and tbnz of bit 0, two words on.
    const BRANCHES: [u32; 6] = [
        0x3400_0040,
        0xb400_0040,
        0x3500_0040,
        0xb500_0040,
        0x3600_0040,
        0x3700_0040,
    ];
    let mut tester = Tester::new(
        Translator::new(Plan::new(features())),
        Plan::new(features()),
    )?;
    for its in [2, A, B, 20, 28] {
        for other in [3, 6, 16, 21, 27] {
            for between in OTHERS {
                for branch in BRANCHES {
                    let words = vec![
                        0xd100_0400 | its << 5 | its, // sub ITS, ITS, #1
                        between | other << 5 | other,
                        branch | its,
                        0x9100_0421, // add x1, x1, #1
                        0x9100_0821, // add x1, x1, #2
                    ];
                    // Each of the two comes to zero, and the other one doesn't.
                    for (first, second) in [(1, 5), (2, u64::MAX), (2, 1), (1 << 32 | 1, 7)] {
                        let mut x = [0; 31];
                        (x[0], x[its as usize], x[other as usize]) = (1, first, second);
                        let state = State {
                            x,
                            sp: WINDOW_AT + 0x1000,
                            pc: CODE_AT,
                            nzcv: 0,
                            v: [0; 32],
                            fpcr: 0,
                            fpsr: 0,
                        };
                        let case = Case {
                            words: words.clone(),
                            state,
                            memory: Box::new([0; WINDOW_BYTES]),
                        };
                        let what = compare_program(&mut tester, &case);
                        assert_eq!(what, None, "{words:08x?} with {first} and {second}");
                    }
                }
            }
        }
    }
    Ok(())
}
