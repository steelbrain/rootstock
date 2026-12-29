//! What a recipe has in registers that an interrupt does not keep.

use std::sync::LazyLock;

use a64::{Inst, decode};
use a64_tests::block::{Kind, LARGE, Maker};
use a64_tests::places::wrong;
use a64_tests::random::Random;
use a64_tests::table::Table;
use runtime::NoPeek;
use state::{Features, Plan};
use unit::{Ctx, Unit};
use xlate::{Request, translate};

/// A unit is asserted to need no upper half of a `ymm`, and no `k1`, where an instruction may not be
/// started again (docs/interfaces.md, section 5, rule 2). So each instruction gets the flags of the one
/// before it in EFLAGS alone, once with a reader behind it and once without.
#[test]
fn no_instruction_needs_what_an_interrupt_loses() {
    // ands x9, x10, x11; cset x12, hi; ret
    const ANDS: u32 = 0xea0b_0149;
    const CSET: u32 = 0x9a9f_97ec;
    const RET: u32 = 0xd65f_03c0;
    let table = Table::new();
    let mut random = Random(0);
    let every = Features::AVX512.with(Features::GFNI).with(Features::SHA);
    let new = Features::DOT.with(Features::SHA512);
    let vnni = Features::VNNI;
    let plans = [
        Plan::new(Features::default()),
        Plan::for_macos(every),
        Plan::new(new),
        Plan::new(vnni),
    ];
    for leaf in table.leaves.iter().filter(|leaf| leaf.decoded()) {
        for _ in 0..60 {
            let word = random.word() & !(leaf.mask | leaf.loose) | leaf.value;
            if matches!(decode(word), Inst::Undefined(_)) {
                continue;
            }
            for words in [[ANDS, word, CSET, RET], [ANDS, word, ANDS, RET]] {
                // The second has the tag taken out of its address.
                for (plan, tagged) in plans.iter().zip([&[][..], &[1], &[], &[]]) {
                    let request = Request {
                        words: &words,
                        entry: 0,
                        ctx: Ctx::TBI,
                        tagged,
                        ends: &unit::Words::NONE,
                        splits: &unit::Words::NONE,
                        ways: None,
                        plan,
                        limit: 8,
                    };
                    let mut unit = Unit::default();
                    translate(&request, &mut NoPeek, &mut unit);
                    assert_eq!(wrong(&unit, &words, &plan.map), [], "{}", decode(word));
                }
            }
        }
    }
}

/// The same of instructions that are done together, and that a way out of a unit from the middle of them
/// starts the right one again. A unit asserts that too.
#[test]
fn nor_do_instructions_done_together() {
    static TABLE: LazyLock<Table> = LazyLock::new(Table::new);
    let maker = Maker::new(&TABLE);
    let every = Features::AVX512.with(Features::GFNI).with(Features::SHA);
    for plan in [Plan::new(every), Plan::for_macos(Features::default())] {
        for kind in Kind::ALL {
            for number in LARGE..LARGE + 150 {
                let words = maker.block(kind, number).words;
                let request = Request {
                    // A page at most, as the runtime asks.
                    words: &words[..words.len().min(4096)],
                    entry: 0,
                    ctx: Ctx::TBI,
                    tagged: &[],
                    ends: &unit::Words::NONE,
                    splits: &unit::Words::NONE,
                    ways: None,
                    plan: &plan,
                    limit: 4096,
                };
                let mut unit = Unit::default();
                translate(&request, &mut NoPeek, &mut unit);
                assert_eq!(
                    wrong(&unit, request.words, &plan.map),
                    [],
                    "{kind:?} {number}"
                );
            }
        }
    }
}
