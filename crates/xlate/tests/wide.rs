//! Units of a wide machine ask about each address before they access it (docs/interfaces/wide-machines.md, section 8).
use a64::{Inst, decode};
use a64_tests::random::Random;
use a64_tests::table::Table;
use state::{Features, Plan, wide};
use unit::{Ctx, NoPeek, Reloc, Stub, Unit, Words};
use xlate::{Request, translate};

fn unit(words: &[u32], ctx: Ctx, plan: &Plan) -> Unit {
    let mut unit = Unit::default();
    let request = Request {
        words,
        entry: 0,
        ctx,
        tagged: &[],
        ends: &Words::NONE,
        splits: &Words::NONE,
        plan,
        limit: words.len() as u32,
    };
    translate(&request, &mut NoPeek, &mut unit);
    unit
}

/// How often the code has `rorx rax, register, 40` with a comparison of `al` right behind.
fn asks(code: &[u8], number: u8) -> usize {
    let is_ask = |at: &[u8]| {
        let [0xc4, _, 0xfb, 0xf0, operand, wide::NUMBER, rest @ ..] = at else {
            return false;
        };
        operand >> 3 == 0o30 && (rest[..2] == [0x3c, number] || rest[..3] == [0x80, 0xf8, number])
    };
    code.windows(9).filter(|at| is_ask(at)).count()
}

const LEVELS: [(Ctx, u8); 2] = [
    (Ctx(0), wide::USERS_NUMBER),
    (Ctx::EL1, wide::KERNELS_NUMBER),
];

#[test]
fn every_form_of_access_asks_and_is_not_left_to_be_done_by_hand() {
    let table = Table::new();
    let mut random = Random(48);
    let mut forms = 0;
    for features in [Features::default(), Features::AVX512] {
        let plan = Plan::for_wide(features);
        for leaf in table.leaves.iter().filter(|leaf| leaf.decoded()) {
            let mut seen = false;
            for _ in 0..100 {
                let word = random.word() & !(leaf.mask | leaf.loose) | leaf.value;
                let inst = decode(word);
                let Some(access) = inst.access() else {
                    continue;
                };
                for (ctx, number) in LEVELS {
                    if access.user && ctx.has(Ctx::EL1) {
                        // Its tests say it too, and more.
                        continue;
                    }
                    let unit = unit(&[word], ctx, &plan);
                    // As those for tags of memory, which this CPU doesn't have.
                    let undefined = |reloc: &Reloc| {
                        matches!(
                            reloc,
                            Reloc::Stub {
                                id: Stub::Undefined,
                                ..
                            }
                        )
                    };
                    if unit.relocs.iter().any(undefined) {
                        continue;
                    }
                    let (name, code) = (&leaf.name, &unit.code);
                    assert!(asks(code, number) != 0, "{name}: {inst:?}: {code:02x?}");
                    // A jump first of all is one to where it is done by hand.
                    let first = code[unit.entries[0].host as usize];
                    assert!(![0xe9, 0xeb].contains(&first), "{name}: {inst:?}");
                    seen = true;
                }
            }
            forms += usize::from(seen);
        }
    }
    assert!(forms > 100, "{forms} forms");
}

const LDR: u32 = 0xf940_0001; // ldr x1, [x0]
const LATER: u32 = 0xf940_0402; // ldr x2, [x0, #8]
const ON: u32 = 0x9104_0000; // add x0, x0, #0x100
const FAR: u32 = 0x9140_0400 | 0xff << 10; // add x0, x0, #0xff000 or more
const OTHER: u32 = 0xf940_0000; // ldr x0, [x0]
const RET: u32 = 0xd65f_03c0;

#[test]
fn one_ask_does_until_the_base_is_another() {
    let plan = Plan::for_wide(Features::default());
    let asked = |words: &[u32]| {
        assert!(!matches!(decode(words[0]), Inst::Undefined(_)));
        asks(&unit(words, Ctx(0), &plan).code, wide::USERS_NUMBER)
    };
    assert_eq!(asked(&[LDR, LATER, ON, LDR, RET]), 1);
    assert_eq!(asked(&[LDR, FAR, LDR, RET]), 2);
    assert_eq!(asked(&[LDR, OTHER, LDR, RET]), 2);
    // Others may come in where a branch leads to.
    const BACK: u32 = 0xb5ff_ffe3; // cbnz x3, to the word before
    assert_eq!(asked(&[LDR, LATER, BACK, RET]), 2);
}

#[test]
fn other_machines_ask_nothing() {
    for (ctx, number) in LEVELS {
        let code = unit(&[LDR, RET], ctx, &Plan::new(Features::default())).code;
        assert_eq!(asks(&code, number), 0);
    }
}
