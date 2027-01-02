//! Forms: every immediate and operation an encoding can name, as far as they can be counted out, with
//! other registers and values each time.
//!
//! [`crate::answers`] has some 30 cases of each encoding with all that the chip did. This has hundreds to
//! thousands of each, for what is wrong for one shift or one bit pattern alone, and of the chip's answer
//! only a byte. A wrong case passes with a chance of 1 in 255, and what is wrong is seldom wrong once.
//!
//! Floating-point operations have some more, all with numbers that FPCR.FZ flushes or nearly does, as these are rare elsewhere.

use std::fmt::Write as _;
use std::io;

use a64::{Inst, decode};

use crate::answers::{Answer, Group, run};
use crate::block::{on_chip, reach, registers};
use crate::case::{Case, Hash};
use crate::random::Random;
use crate::table::{Leaf, Table};
use crate::values;
use crate::{Machine, Outcome};

/// Encodings with no more bits of immediates than this have a case for each value.
const COUNTED: u32 = 13;

/// The bits of an encoding that are neither fixed nor a register's number.
fn immediates(leaf: &Leaf) -> u32 {
    registers(leaf).fold(!(leaf.mask | leaf.loose), |bits, (_, low)| {
        bits & !(31 << low)
    })
}

/// Each floating-point encoding has this many forms more, all about denormal numbers with FPCR.FZ set.
const FLUSHED: u32 = 512;

/// How many forms of an encoding are tried.
#[must_use]
pub fn forms(leaf: &Leaf) -> u32 {
    let usual = usual(leaf);
    let is_float = (usual..usual + 64).any(|number| form(leaf, number).is_some());
    if is_float { usual + FLUSHED } else { usual }
}

/// How many forms has an encoding that is about no floating-point numbers.
fn usual(leaf: &Leaf) -> u32 {
    // Of a vector operation each case has several values.
    let least = match Group::of(leaf) {
        Group::Float => 2048,
        Group::Integer => 512,
        Group::Memory | Group::Vector => 256,
    };
    let every = 1 << immediates(leaf).count_ones().min(COUNTED);
    // Those with some immediates get other values with each of them too.
    u32::max(least, if every > 1024 { every } else { 4 * every })
}

/// Puts the low bits of `value` where `bits` has ones.
fn spread(mut value: u64, bits: u32) -> u32 {
    let mut word = 0;
    for bit in (0..32).filter(|bit| bits >> bit & 1 != 0) {
        word |= (value as u32 & 1) << bit;
        value >>= 1;
    }
    word
}

/// Form `number` of an encoding, or `None` where it has no answer, or one that ARM chips may differ in.
#[must_use]
pub fn form(leaf: &Leaf, number: u32) -> Option<Case> {
    let mut random = Random(u64::from(leaf.value) << 32 | 1 << 31 | u64::from(number));
    random.bits();
    let bits = immediates(leaf);
    let width = bits.count_ones();
    let immediate = if width <= COUNTED {
        number.into()
    } else {
        values::integer(&mut random, width)
    };
    let mut word = leaf.value | spread(immediate, bits);
    // Often one register is another one too, or none.
    let few = [random.below(31), random.below(31)];
    let shared = random.below(3) == 0;
    for (_, low) in registers(leaf) {
        let n = match random.below(16) {
            0 => 31,
            n if shared => few[n as usize % 2],
            _ => random.below(32),
        };
        word |= (n as u32) << low;
    }
    let mut numbers = Random(!random.0);
    let mut case = Case::of(leaf, word, random)?;
    if number >= usual(leaf) {
        case = case.flushed(&mut numbers)?;
    }
    let inst = decode(*case.words.last()?);
    if !on_chip(inst.need()) {
        return None;
    }
    // An ordered access that crosses 16 bytes may fault or not. Exclusives always do.
    let exclusive = matches!(
        inst,
        Inst::LoadEx { .. }
            | Inst::LoadExPair { .. }
            | Inst::StoreEx { .. }
            | Inst::StoreExPair { .. }
    );
    if let (Some(access), Some(at)) = (inst.access(), reach(&inst, &case.state))
        && access.ordered
        && !exclusive
        && at % 16 + u64::from(access.bytes) > 16
    {
        return None;
    }
    Some(case)
}

/// The byte that is kept of an answer: never 0, which stands for no case.
#[must_use]
pub fn digest(answer: &Answer) -> u8 {
    let mut hash = Hash::default();
    let (kind, detail) = match answer.outcome {
        Outcome::Done => (0, 0),
        Outcome::Undefined => (1, 0),
        Outcome::Fault { va, write } => (2 + u64::from(write), va),
        Outcome::Exception(syndrome) => (4, syndrome.into()),
        Outcome::Endless => (5, 0),
    };
    let state = &answer.state;
    let system = [state.nzcv, state.fpcr, state.fpsr].map(u64::from);
    let numbers = [kind, detail, state.sp, state.pc].into_iter();
    let vectors = state.v.iter().flat_map(|&v| [v as u64, (v >> 64) as u64]);
    let numbers = numbers.chain(system).chain(state.x).chain(vectors);
    numbers.for_each(|number| hash.add(number));
    for (at, bytes) in &answer.stored {
        hash.add(u64::from(*at) << 32 | bytes.len() as u64);
        bytes.iter().for_each(|&byte| hash.add(byte.into()));
    }
    (hash.0 % 255) as u8 + 1
}

/// The encodings that have forms with an answer, of a group.
pub fn encodings(table: &Table, group: Group) -> impl Iterator<Item = &Leaf> {
    let leaves = table.leaves.iter();
    leaves.filter(move |leaf| {
        leaf.decoded()
            && Group::of(leaf) == group
            && (0..64).any(|number| form(leaf, number).is_some())
    })
}

/// Tells whether an encoding's forms are still made as they were.
fn mark(leaf: &Leaf) -> u32 {
    let mut hash = Hash::default();
    let first = [0, usual(leaf)]
        .into_iter()
        .flat_map(|first| first..first + 16);
    for case in first.filter_map(|number| form(leaf, number)) {
        hash.add(case.hash());
    }
    hash.0 as u32
}

/// The file of a group's answers. Each encoding has a byte for each form.
#[must_use]
pub fn file(answers: &[(&Leaf, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (leaf, bytes) in answers {
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(mark(leaf).to_le_bytes());
        out.extend(bytes);
    }
    out
}

/// What the chip answered: an encoding, and a byte for each of its forms.
///
/// # Errors
/// Where the file is not one of these, or the forms are no longer made as they were.
pub fn recording(table: &Table, group: Group) -> io::Result<Vec<(&Leaf, &'static [u8])>> {
    let mut rest: &[u8] = match group {
        Group::Integer => include_bytes!("../answers/forms-integer.bin"),
        Group::Memory => include_bytes!("../answers/forms-memory.bin"),
        Group::Float => include_bytes!("../answers/forms-float.bin"),
        Group::Vector => include_bytes!("../answers/forms-vector.bin"),
    };
    let mut all = Vec::new();
    for leaf in encodings(table, group) {
        let changed = || {
            let name = leaf.name;
            io::Error::other(format!("the forms of {name} changed: record again"))
        };
        let mut take = |bytes| rest.split_off(..bytes).ok_or_else(changed);
        let count = u32::from_le_bytes(take(4)?.try_into().map_err(io::Error::other)?);
        let made = u32::from_le_bytes(take(4)?.try_into().map_err(io::Error::other)?);
        if (count, made) != (forms(leaf), mark(leaf)) {
            return Err(changed());
        }
        all.push((leaf, take(count as usize)?));
    }
    Ok(all)
}

/// How a machine did on the forms of an encoding.
#[derive(Debug)]
pub struct Score {
    /// The encoding's name.
    pub name: &'static str,
    /// How many forms were run.
    pub forms: u32,
    /// Those that the machine calls undefined and the chip does not.
    pub unknown: u32,
    /// Those that are right but for the bits of FPSR that docs/differences.md lets be otherwise.
    pub nearly: u32,
    /// Those that came out otherwise.
    pub wrong: Vec<u32>,
    /// What the machine did in the first of them.
    pub example: Option<String>,
}

/// Runs one form in `step` of a group's encodings, from the `first`, and tells how a machine did.
///
/// # Errors
/// Those of [`recording`].
pub fn compare(
    machine: &mut dyn Machine,
    table: &Table,
    group: Group,
    first: u32,
    step: u32,
) -> io::Result<Vec<Score>> {
    const UFC: u32 = 1 << 3;
    const IXC: u32 = 1 << 4;
    const IDC: u32 = 1 << 7;
    // What the chip tells of and a machine may leave out, and then what a machine may add.
    const NEARLY: [(u32, u32); 7] = [
        (UFC, 0),
        (0, IXC),
        (IDC, 0),
        (UFC, IXC),
        (UFC | IDC, 0),
        (IDC, IXC),
        (UFC | IDC, IXC),
    ];
    let mut scores = Vec::new();
    for (leaf, chip) in recording(table, group)? {
        let mut score = Score {
            name: leaf.name,
            forms: 0,
            unknown: 0,
            nearly: 0,
            wrong: Vec::new(),
            example: None,
        };
        for number in (first..chip.len() as u32).step_by(step as usize) {
            let expected = chip[number as usize];
            let Some(case) = form(leaf, number).filter(|_| expected != 0) else {
                continue;
            };
            score.forms += 1;
            let answer = run(machine, &case);
            if digest(&answer) == expected {
                continue;
            }
            if answer.outcome == Outcome::Undefined {
                score.unknown += 1;
                continue;
            }
            let near = NEARLY.iter().any(|(less, more)| {
                let mut near = answer.clone();
                near.state.fpsr = near.state.fpsr & !more | less;
                digest(&near) == expected
            });
            if near && matches!(group, Group::Float | Group::Vector) {
                score.nearly += 1;
                continue;
            }
            score.wrong.push(number);
            score.example.get_or_insert_with(|| tell(&case, &answer));
        }
        scores.push(score);
    }
    Ok(scores)
}

/// A case and what became of it, in words.
#[must_use]
pub fn tell(case: &Case, answer: &Answer) -> String {
    let mut text = crate::compare::from(case);
    let (old, new) = (&case.state, &answer.state);
    // Writing to a string does not fail.
    let _ = write!(text, "  {:x?}:", answer.outcome);
    for n in (0..31).filter(|&n| old.x[n] != new.x[n]) {
        let _ = write!(text, " x{n}={:#x}", new.x[n]);
    }
    for n in (0..32).filter(|&n| old.v[n] != new.v[n]) {
        let _ = write!(text, " v{n}={:#034x}", new.v[n]);
    }
    let _ = writeln!(
        text,
        " sp={:#x} pc={:#x} nzcv={:#x} fpcr={:#x} fpsr={:#x} stored {:x?}",
        new.sp,
        new.pc,
        new.nzcv >> 28,
        new.fpcr,
        new.fpsr,
        answer.stored
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_of_an_immediate_that_can_be_counted_out_has_a_form() {
        let table = Table::new();
        for name in ["UBFM_64M_bitfield", "AND_64_log_imm", "LDR_64_ldst_pos"] {
            let leaf = table.leaves.iter().find(|leaf| leaf.name == name).unwrap();
            let bits = immediates(leaf);
            let words = (0..forms(leaf)).filter_map(|number| form(leaf, number));
            let mut seen: Vec<u32> = words.map(|case| case.words[0] & bits).collect();
            seen.sort_unstable();
            seen.dedup();
            let every = (0..1 << bits.count_ones()).map(|value| leaf.value | spread(value, bits));
            let defined = every.filter(|&word| !matches!(decode(word), Inst::Undefined(_)));
            // Some of the forms have registers that ARM says nothing about.
            assert!(seen.len() * 10 > 9 * defined.count(), "{name}");
        }
    }

    /// The chip that they are recorded from says what is right, so this asks only that there is enough to say.
    #[test]
    fn conversions_and_fused_sums_have_forms_with_denormal_numbers() {
        let table = Table::new();
        let float = encodings(&table, Group::Float).chain(encodings(&table, Group::Vector));
        let names = ["FCVT_", "FCVTL_", "FCVTN_", "FMADD_", "FNMSUB_", "FMLA_"];
        let mut seen = [0; 6];
        for leaf in float {
            let Some(at) = names.iter().position(|name| leaf.name.starts_with(name)) else {
                continue;
            };
            let cases = (usual(leaf)..forms(leaf)).filter_map(|number| form(leaf, number));
            let count = cases.filter(|case| case.state.fpcr >> 24 & 1 == 1).count();
            assert!(count > 200, "{}: {count}", leaf.name);
            seen[at] += 1;
        }
        assert!(!seen.contains(&0), "{seen:?}");
    }

    #[test]
    fn the_recordings_are_of_the_forms_as_they_are_made_now() {
        let table = Table::new();
        for group in Group::ALL {
            let recording = recording(&table, group).unwrap();
            let forms = recording.iter().flat_map(|(_, bytes)| *bytes);
            assert!(
                forms.filter(|byte| **byte != 0).count() > 50_000,
                "{group:?}"
            );
        }
    }
}
