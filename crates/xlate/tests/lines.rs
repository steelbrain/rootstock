//! Where in the CPU's cache lines a unit's code lies. That changes no answer, and only a clock would tell.
use state::{Features, Plan};
use unit::{BEGINS_AT, Ctx, Hints, NoPeek, Unit};
use xlate::Maker;

const RET: u32 = 0xd65f_03c0;
/// `adds x3, x4, x5`, which takes some bytes and leaves the loop alone.
const BEFORE: u32 = 0xab05_0083;

/// The conditional jumps back in some code that has nothing like them in its other bytes: where each goes and where it ends.
fn jumps_back(code: &[u8]) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    for at in 0..code.len() {
        let (len, distance) = match code[at..] {
            [0x72 | 0x75, to, ..] => (2, i32::from(to as i8)),
            [0x0f, 0x82 | 0x85, a, b, c, d, ..] => (6, i32::from_le_bytes([a, b, c, d])),
            _ => continue,
        };
        let end = at as u32 + len;
        if (-64..0).contains(&distance) {
            found.push((end.wrapping_add_signed(distance), end));
        }
    }
    found
}

/// The loops that clear and copy memory went at half speed for as long as their code lay in two lines, by nothing but what came before
/// them.
#[test]
fn the_code_of_a_short_loop_lies_in_one_cache_line() {
    // `str x11, [x9], #8`, `cmp x9, x8`, `b.lo`; and the same with `ldr x14, [x13], #8` in front.
    const CLEARS: &[u32] = &[0xf800_852b, 0xeb08_013f, 0x54ff_ffc3];
    const COPIES: &[u32] = &[0xf840_85ae, 0xf800_852e, 0xeb08_013f, 0x54ff_ffa3];
    // `subs x10, x10, #1`, `b.ne`
    const COUNTS: &[u32] = &[0xf100_054a, 0x54ff_ffe1];
    let mut padded = 0;
    for new in [Plan::new, Plan::for_macos] {
        let mut maker = Maker::new(new(Features::default()));
        for body in [CLEARS, COPIES, COUNTS] {
            for before in 0..32 {
                let words = [&vec![BEFORE; before][..], body, &[RET]].concat();
                let mut unit = Unit::default();
                maker.make(&words, 0, Ctx::EL1, &Hints::NONE, &mut NoPeek, &mut unit);
                let [(head, end)] = jumps_back(&unit.code)[..] else {
                    panic!("not one loop in {:02x?}", unit.code);
                };
                let line = |at: u32| (at + BEGINS_AT) / 64;
                assert_eq!(
                    line(head),
                    line(end - 1),
                    "{} instructions behind {before}: {head} to {end}",
                    body.len()
                );
                padded += u32::from((head + BEGINS_AT) % 64 == 0);
            }
        }
    }
    assert!(padded > 10, "only {padded} begin with a line");
}
