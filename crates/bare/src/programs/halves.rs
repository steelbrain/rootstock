//! Every instruction that calculates in half precision, at both levels.
//!
//! A machine may leave them out of its ID registers, as programs that look there do the same work faster in single precision on a
//! CPU without such arithmetic. But programs made for CPUs that all have it don't look, so the instructions have to be there, and give what
//! ARM's give. The program says nothing of those registers, as a chip's have it.
use core::arch::asm;

use bare::halves::halves;

use super::regions::Random;
use crate::cpu::{DONE, SVC, enter, forget, seen, user};
use crate::mmu::{
    Granule, MEMORY, PXN, READ_ONLY, Tables, USER, UXN, climb, fresh, reach, use_low,
};

const PAGE: u64 = 1 << 14;
const CODE: u64 = 0x10_0000_0000;
const CODE_PAGES: u64 = 2;
const DATA: u64 = CODE + CODE_PAGES * PAGE;
/// The bytes of each function below.
const EACH: u64 = 64;
/// Where EL0 comes back to: a place before the first of them.
const BACK: u64 = 0;
/// For each instruction at each level: a third with either FPCR.
const ROUNDS: usize = 48;
/// As it is at the start of a program; rounded up; FZ16 and DN.
const FPCR: [u64; 3] = [0, 1 << 22, 1 << 19 | 1 << 25];

/// The words in front of the instruction and behind it, written as numbers, as the compiler has no such registers here. X9 is where the operands are.
const BEFORE: [u32; 7] = [
    0xad40_0520, // ldp q0, q1, [x9]
    0xad41_0d22, // ldp q2, q3, [x9, #32]
    0xa944_0520, // ldp x0, x1, [x9, #64]
    0xf940_292a, // ldr x10, [x9, #80]
    0xd51b_440a, // msr fpcr, x10
    0xd51b_443f, // msr fpsr, xzr
    0xd51b_421f, // msr nzcv, xzr
];
const BEHIND: [u32; 7] = [
    0xd53b_420b, // mrs x11, nzcv
    0xd53b_442c, // mrs x12, fpsr
    0x3d80_1920, // str q0, [x9, #96]
    0xa907_2d20, // stp x0, x11, [x9, #112]
    0xf900_412c, // str x12, [x9, #128]
    0xd51b_441f, // msr fpcr, xzr
    0xd65f_03c0, // ret
];

/// Four registers of 128 bits, two of 64, and FPCR.
const GIVEN: usize = 11;
const ANSWER: u64 = 96;
/// The register of 128 bits, that of 64, the flags and FPSR.
const ANSWERS: u64 = 5;

/// Numbers in which something ends: zeros, the least and the largest of each kind, one, infinities, NaNs of both kinds, and what lies halfway.
const ENDS: [u16; 16] = [
    0, 0x8000, 1, 0x83ff, 0x0400, 0x3c00, 0xbc00, 0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x7e00, 0x7d01,
    0xfe55, 0x3801, 0x1400,
];

fn half(random: &mut Random) -> u64 {
    match random.below(3) {
        0 => ENDS[random.below(ENDS.len())].into(),
        // Around one, where sums and products stay numbers.
        1 => (0x3000 + random.below(0x1800) as u64) | (random.below(2) as u64) << 15,
        _ => random.below(1 << 16) as u64,
    }
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    set!("cpacr_el1", 3 << 20);
    let low = Tables::new(Granule::K16);
    let (code, data) = (fresh(CODE_PAGES), fresh(1));
    let put = |at: u64, word: u32| {
        // SAFETY: pages of ours.
        unsafe { reach::<u32>(code + at).write_volatile(word) };
    };
    for (word, at) in halves().zip((EACH..).step_by(EACH as usize)) {
        for (word, off) in BEFORE
            .iter()
            .chain(&[word])
            .chain(&BEHIND)
            .zip((0..).step_by(4))
        {
            put(at + off, *word);
        }
    }
    // svc #0xfff
    put(BACK, 0xd400_0001 | (DONE as u32) << 5);
    for line in (0..CODE_PAGES * PAGE).step_by(64) {
        maintain!("dc cvau", reach::<u8>(code + line) as u64);
    }
    maintain!("ic ialluis");
    for page in 0..CODE_PAGES {
        let at = page * PAGE;
        low.map(CODE + at, 3, code + at, MEMORY | READ_ONLY | USER);
    }
    low.map(DATA, 3, data, MEMORY | USER | PXN | UXN);
    use_low(low.root);

    for (word, at) in halves().zip((CODE + EACH..).step_by(EACH as usize)) {
        let [el1, el0] = [false, true].map(|el0| {
            // The same numbers at both levels.
            let mut random = Random(0x2545_f491_4f6c_dd1d ^ u64::from(word));
            let (mut hash, mut undefined) = (0_u64, 0);
            for round in 0..ROUNDS {
                let mut given: [u64; GIVEN] = core::array::from_fn(|_| {
                    (0..4).fold(0, |all, _| all << 16 | half(&mut random))
                });
                // X1 is an integer to convert too, of any size.
                given[9] >>= random.below(64);
                given[10] = FPCR[round % FPCR.len()];
                for (value, off) in given.iter().zip((0..).step_by(8)) {
                    // SAFETY: a page of ours.
                    unsafe { reach::<u64>(data + off).write_volatile(*value) };
                }
                if !goes(at, el0) {
                    undefined += 1;
                    continue;
                }
                for n in 0..ANSWERS {
                    // SAFETY: as above.
                    let word = unsafe { reach::<u64>(data + ANSWER + 8 * n).read_volatile() };
                    hash = (hash ^ word)
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        .rotate_left(29);
                }
            }
            (hash, undefined)
        });
        say!("{word:08x}: {:016x}, undefined {}", el1.0, el1.1);
        if el0 != el1 {
            say!("at EL0: {:016x}, undefined {}", el0.0, el0.1);
        }
    }
    set!("cpacr_el1", 0);
}

/// Runs a function, and says whether it came to its end.
fn goes(at: u64, el0: bool) -> bool {
    if el0 {
        let mut frame = user(at, 0, 0);
        (frame.x[9], frame.x[30]) = (DATA, CODE + BACK);
        enter(&mut frame);
        return frame.class() == SVC && frame.esr & 0xffff == DONE;
    }
    forget();
    // SAFETY: the words above, which change no register that a function has to keep, and no memory of the compiler's.
    unsafe { asm!("blr {f}", f = in(reg) at, in("x9") DATA, clobber_abi("C")) };
    seen().is_none()
}
