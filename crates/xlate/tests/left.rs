//! Which instructions the translator leaves to the runtime. Each of these costs a hundred times what one with code of its own does, and a
//! program that has one in a loop is as much slower, so none is left by oversight: `left-to-runtime.txt` names them all and says why.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use a64::{Inst, decode};
use a64_tests::random::Random;
use a64_tests::table::{Leaf, Table};
use state::{Features, Plan};
use unit::{Ctx, NoPeek, Reloc, Stub, Unit, Words};
use xlate::Request;

/// How many words of each encoding are tried, with other registers and immediates each.
const WORDS: usize = 64;

/// What the unit of this one word asks of the runtime whatever its registers hold.
fn asks(word: u32, ctx: Ctx, plan: &Plan) -> Option<Stub> {
    let mut unit = Unit::default();
    let request = Request {
        words: &[word],
        entry: 0,
        ctx,
        tagged: &[],
        ends: &Words::NONE,
        splits: &Words::NONE,
        ways: None,
        plan,
        limit: 1,
    };
    xlate::translate(&request, &mut NoPeek, &mut unit);
    // What only some values need is behind the way on.
    let on = unit.exits.iter().map(|exit| exit.host).min();
    let stubs = unit.relocs.iter().filter_map(|reloc| match *reloc {
        Reloc::Stub { at, id } => Some((at, id)),
        _ => None,
    });
    let (at, id) = stubs.min()?;
    on.is_none_or(|on| at < on).then_some(id)
}

/// Words of an encoding that the decoder takes for an instruction.
fn words(leaf: &Leaf) -> Vec<u32> {
    let mut random = Random(leaf.value.into());
    let fixed = leaf.mask | leaf.loose;
    let words = (0..WORDS).map(|_| leaf.value & fixed | random.word() & !fixed);
    words
        .filter(|&word| !matches!(decode(word), Inst::Undefined { .. }))
        .collect()
}

/// The stub's name, without the numbers it has.
fn kind(stub: Stub) -> String {
    let name = format!("{stub:?}");
    name.split('(').next().unwrap_or_default().to_owned()
}

#[test]
fn every_instruction_that_is_left_to_the_runtime_is_on_the_list() {
    // Those with AVX-512, and those without it that have all there is beside it.
    let common = Features::SHA.with(Features::GFNI);
    let others = [Features::DOT, Features::SHA512, Features::VNNI];
    let plans = [
        Features::default(),
        common.with(Features::AVX512),
        others.into_iter().fold(common, Features::with),
    ]
    .map(Plan::new);
    let table = Table::new();
    let mut left: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for leaf in table.leaves.iter().filter(|leaf| leaf.decoded()) {
        for word in words(leaf) {
            for (ctx, plan) in [Ctx::default(), Ctx::EL1]
                .into_iter()
                .flat_map(|ctx| plans.iter().map(move |plan| (ctx, plan)))
            {
                if let Some(stub) = asks(word, ctx, plan) {
                    left.entry(leaf.name).or_default().insert(kind(stub));
                }
            }
        }
    }
    let list = include_str!("../left-to-runtime.txt");
    let mut listed: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for line in list.lines().filter(|line| !line.starts_with('#')) {
        let mut fields = line.split('\t');
        let (name, stubs) = (fields.next().unwrap(), fields.next().unwrap());
        let why = fields.next().unwrap_or_default();
        assert!(!why.is_empty(), "{name} without a reason");
        let stubs = stubs.split(' ').map(str::to_owned).collect();
        assert!(listed.insert(name, stubs).is_none(), "{name} twice");
    }
    let mut differences = String::new();
    for name in left.keys().chain(listed.keys()).collect::<BTreeSet<_>>() {
        let (found, said) = (left.get(name), listed.get(name));
        if found != said {
            let _ = writeln!(differences, "{name}: is {found:?}, listed {said:?}");
        }
    }
    assert!(
        differences.is_empty(),
        "code for these, or a line that says why not:\n{differences}"
    );
}
