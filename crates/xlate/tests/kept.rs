//! What a recipe has in registers that an interrupt does not keep.

use std::fmt::Display;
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

/// Every set of features that [`Features::of`] can give, also those that no CPU has yet. AVX-512 beside an instruction that can't name registers
/// 16 to 31 once ended the translator.
fn every_set() -> Vec<Features> {
    let of = |bits: u32| {
        let if_bit = |at: u32, value: u32| if bits >> at & 1 != 0 { value } else { 0 };
        // What goes with AVX-512 is only there with everything else of its leaf: SHA and GFNI.
        let first = [
            if_bit(0, u32::MAX) | if_bit(1, 1 << 29),
            if_bit(0, u32::MAX) | if_bit(2, 1 << 8),
        ];
        // SHA512 and AVX-VNNI; AVX-VNNI-INT8.
        let second = [if_bit(3, 1) | if_bit(4, 1 << 4), if_bit(5, 1 << 4)];
        Features::of(first, second, 0xe7)
    };
    let mut all: Vec<Features> = (0..1 << 6).map(of).collect();
    all.sort_by_key(|features| features.0);
    all.dedup();
    // A new one in `of` has to be above as well.
    let union = all.iter().fold(0, |union, features| union | features.0);
    assert_eq!(
        union,
        Features::of([u32::MAX; 2], [u32::MAX; 2], u32::MAX).0
    );
    assert_eq!(all.len(), 32 + 8);
    all
}

/// The plans for them, of both kinds in turns: they differ in the general registers alone.
fn every_plan() -> Vec<Plan> {
    let kinds = [Plan::new, Plan::for_macos].into_iter().cycle();
    let sets = every_set().into_iter().zip(kinds);
    sets.map(|(features, plan)| plan(features)).collect()
}

/// Translates for each of the plans, and asserts that nothing is lost. Most features change few instructions, so a unit that is the same as
/// one before, by a plan with the same homes, isn't looked through again. `tagged`: the words whose addresses have the tag taken out, in macOS's.
fn assert_kept(plans: &[Plan], words: &[u32], tagged: &[u16], what: &dyn Display) {
    let macos = Plan::for_macos(Features::default()).id;
    let mut seen: Vec<(u32, Unit)> = Vec::new();
    for plan in plans {
        let request = Request {
            words,
            entry: 0,
            ctx: Ctx::TBI,
            tagged: if plan.id >= macos { tagged } else { &[] },
            ends: &unit::Words::NONE,
            splits: &unit::Words::NONE,
            plan,
            limit: 4096,
        };
        let mut unit = Unit::default();
        translate(&request, &mut NoPeek, &mut unit);
        if seen
            .iter()
            .any(|(id, seen)| *id == plan.id && *seen == unit)
        {
            continue;
        }
        let lost = wrong(&unit, words, &plan.map);
        assert_eq!(lost, [], "{what} with {:?}", plan.features);
        seen.push((plan.id, unit));
    }
}

/// A unit is asserted to need no upper half of a `ymm`, and no `k1`, where an instruction may not be
/// started again (docs/interfaces/rules.md, section 9, rule 2). So each instruction gets the flags of the one
/// before it in EFLAGS alone, once with a reader behind it and once without.
#[test]
fn no_instruction_needs_what_an_interrupt_loses() {
    // ands x9, x10, x11; cset x12, hi; ret
    const ANDS: u32 = 0xea0b_0149;
    const CSET: u32 = 0x9a9f_97ec;
    const RET: u32 = 0xd65f_03c0;
    let table = Table::new();
    let mut random = Random(0);
    let plans = every_plan();
    for leaf in table.leaves.iter().filter(|leaf| leaf.decoded()) {
        for _ in 0..60 {
            let word = random.word() & !(leaf.mask | leaf.loose) | leaf.value;
            if matches!(decode(word), Inst::Undefined(_)) {
                continue;
            }
            for words in [[ANDS, word, CSET, RET], [ANDS, word, ANDS, RET]] {
                assert_kept(&plans, &words, &[1], &decode(word));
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
    let plans = every_plan();
    for kind in Kind::ALL {
        for number in LARGE..LARGE + 150 {
            let words = maker.block(kind, number).words;
            // A page at most, as the runtime asks.
            let words = &words[..words.len().min(4096)];
            assert_kept(&plans, words, &[], &format_args!("{kind:?} {number}"));
        }
    }
}
