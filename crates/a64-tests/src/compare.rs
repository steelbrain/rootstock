//! Whether a machine answers as the chip did.

use std::fmt::Write as _;
use std::io::{self, Read};

use a64::{Flow, Inst, decode};

use crate::answers::{Answer, Reader, run};
use crate::block::{self, Kind, Maker, Trace};
use crate::case::Case;
use crate::table::Table;
use crate::{
    CODE_AT, Disturbance, Disturbed, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window,
};

/// What is known to end otherwise than on the chip where the translator does it, and in how many cases.
///
/// An ordered access that is not aligned and crosses 16 bytes gets an alignment fault there. Here it is
/// done, in order but not at once, as other ARM CPUs may do too: a test at each such access would cost
/// every program something, and none counts on the fault.
///
/// The others are bits of FPSR that docs/differences.md names: a product rounded up to the least normal
/// number, without its underflow; and a result flushed to zero, with an inexact result too many.
pub const ACCEPTED: [(&str, usize); 7] = [
    ("LDLAR_LR64_ldstord", 1),
    ("LDAPURSW_64_ldapstl_unscaled", 1),
    ("STLUR_64_ldapstl_unscaled", 1),
    ("FMUL_D_floatdp2", 1),
    ("FMUL_asimdelem_R_SD", 1),
    ("FCVT_SD_floatdp1", 1),
    ("FMULX_asisdsame_only", 1),
];

/// How a machine did on one encoding.
#[derive(Debug)]
pub struct Score {
    /// The encoding's name.
    pub name: String,
    /// How many cases it has.
    pub cases: usize,
    /// The cases the machine calls undefined and the chip does not. They count as nothing else.
    pub unknown: usize,
    /// The cases that came out otherwise.
    pub wrong: usize,
    /// The first of them, in words.
    pub example: Option<String>,
}

/// Runs a machine on every recorded case whose encoding `wanted` picks, and returns how it did on
/// each encoding.
///
/// # Errors
/// Where the recording cannot be read, or was made with other cases.
pub fn compare(
    machine: &mut dyn Machine,
    recording: impl Read,
    table: &Table,
    wanted: impl Fn(&str) -> bool,
) -> io::Result<Vec<Score>> {
    let mut scores = Vec::new();
    for recorded in Reader::new(recording, table)? {
        let recorded = recorded?;
        if !wanted(&recorded.encoding.name) {
            continue;
        }
        let mut score = Score {
            name: recorded.encoding.name,
            cases: 0,
            unknown: 0,
            wrong: 0,
            example: None,
        };
        for (case, chip) in recorded.cases.iter().zip(&recorded.encoding.answers) {
            score.cases += 1;
            let answer = run(machine, case);
            if answer.outcome == Outcome::Undefined && chip.outcome != Outcome::Undefined {
                score.unknown += 1;
            } else if answer != *chip {
                score.wrong += 1;
                score
                    .example
                    .get_or_insert_with(|| explain(case, chip, &answer));
            }
        }
        scores.push(score);
    }
    Ok(scores)
}

/// A case whose answers differ: the instruction, what it read, and what each side made of it.
#[must_use]
pub fn explain(case: &Case, chip: &Answer, other: &Answer) -> String {
    let mut text = String::new();
    // Writing to a string does not fail.
    let _ = describe(&mut text, case, chip, other);
    text
}

/// A case's words, and the registers they read.
pub(crate) fn from(case: &Case) -> String {
    let mut text = String::new();
    // Writing to a string does not fail.
    let mut uses = a64::Mask::default();
    for &word in &case.words {
        let inst = decode(word);
        uses = uses | inst.uses();
        let _ = writeln!(text, "{word:08x} {inst}");
    }
    let before = &case.state;
    let _ = write!(text, "  from");
    for n in (0..31).filter(|n| uses.x >> n & 1 != 0) {
        let _ = write!(text, " x{n}={:#x}", before.x[n]);
    }
    if uses.x >> 31 != 0 {
        let _ = write!(text, " sp={:#x}", before.sp);
    }
    for n in (0..32).filter(|n| uses.v >> n & 1 != 0) {
        let _ = write!(text, " v{n}={:#034x}", before.v[n]);
    }
    let _ = writeln!(
        text,
        " nzcv={:#x} fpcr={:#x} fpsr={:#x}",
        before.nzcv >> 28,
        before.fpcr,
        before.fpsr
    );
    text
}

fn describe(text: &mut String, case: &Case, chip: &Answer, other: &Answer) -> std::fmt::Result {
    text.push_str(&from(case));
    if chip.outcome != other.outcome {
        writeln!(
            text,
            "  ended: chip {:x?}, here {:x?}",
            chip.outcome, other.outcome
        )?;
    }
    let (a, b) = (&chip.state, &other.state);
    for n in (0..31).filter(|&n| a.x[n] != b.x[n]) {
        writeln!(text, "  x{n}: chip {:#x}, here {:#x}", a.x[n], b.x[n])?;
    }
    for n in (0..32).filter(|&n| a.v[n] != b.v[n]) {
        writeln!(text, "  v{n}: chip {:#034x}, here {:#034x}", a.v[n], b.v[n])?;
    }
    let rest = [
        ("sp", a.sp, b.sp),
        ("pc", a.pc, b.pc),
        ("nzcv", (a.nzcv >> 28).into(), (b.nzcv >> 28).into()),
        ("fpcr", a.fpcr.into(), b.fpcr.into()),
        ("fpsr", a.fpsr.into(), b.fpsr.into()),
    ];
    for (name, a, b) in rest.into_iter().filter(|(_, a, b)| a != b) {
        writeln!(text, "  {name}: chip {a:#x}, here {b:#x}")?;
    }
    if chip.stored != other.stored {
        writeln!(
            text,
            "  stored: chip {:x?}, here {:x?}",
            chip.stored, other.stored
        )?;
    }
    Ok(())
}

/// How a machine did on blocks of one kind.
#[derive(Debug, Default)]
pub struct BlockScore {
    /// How many were compared.
    pub blocks: usize,
    /// Those with an instruction that the machine calls undefined. They count as nothing else.
    pub unknown: usize,
    /// Those that came out otherwise.
    pub wrong: usize,
    /// Some of them, in words: the block without what the difference does not need.
    pub examples: Vec<String>,
}

/// How many wrong blocks are made smaller and told. Each may be another mistake, but takes its time.
const EXAMPLES: usize = 4;

/// Runs a machine on recorded blocks, those with these numbers.
///
/// A block must do what its instructions do one at a time, and that must be what they did on the chip.
/// Of those with a number beyond the recorded ones only the first is asked, so there is no end of them.
///
/// # Errors
/// Where the recording cannot be read, or was made with other blocks.
pub fn compare_blocks(
    machine: &mut impl Machine,
    maker: &Maker,
    kind: Kind,
    numbers: impl Iterator<Item = u32>,
) -> io::Result<BlockScore> {
    each_block(machine, maker, kind, numbers, |machine, block| {
        whole(machine, block)
    })
}

/// The same with every block disturbed: with an interrupt at each of its host instructions in turn, and with
/// many in one run, or with every access faulting once, and once for each page. What the disturbance finds must be the state between two
/// instructions, and the end must be the same.
///
/// # Errors
/// As [`compare_blocks`].
pub fn compare_disturbed(
    machine: &mut impl Disturbed,
    maker: &Maker,
    kind: Kind,
    numbers: impl Iterator<Item = u32>,
    faults: bool,
) -> io::Result<BlockScore> {
    each_block(machine, maker, kind, numbers, |machine, block| {
        let trace = block::trace(machine, block, true)?;
        if faults {
            that_faults(machine, block, &trace)
        } else {
            interrupted(machine, block, &trace)
        }
    })
}

/// What a program that is no recorded block does otherwise than its instructions one at a time: by itself, with
/// all kinds of disturbances. `None` as well where [`block::trace`] has none, or an instruction is undefined.
pub fn compare_program(machine: &mut impl Disturbed, program: &Case) -> Option<String> {
    let what = in_all_ways(machine, program)?;
    Some(tell(machine, program.clone(), what, in_all_ways))
}

/// [`compare_program`] for whoever makes the program smaller himself.
pub fn in_all_ways(machine: &mut impl Disturbed, program: &Case) -> Option<String> {
    let trace = block::trace(machine, program, true)?;
    if trace.outcome == Outcome::Undefined {
        return None;
    }
    whole(machine, program)
        .or_else(|| that_faults(machine, program, &trace))
        .or_else(|| interrupted(machine, program, &trace))
}

fn that_faults(machine: &mut impl Disturbed, block: &Case, trace: &Trace) -> Option<String> {
    let ways = [Disturbance::Faults, Disturbance::Pages];
    ways.into_iter()
        .find_map(|by| disturbed(machine, block, trace, by).1)
}

fn interrupted(machine: &mut impl Disturbed, block: &Case, trace: &Trace) -> Option<String> {
    // Long runs repeat themselves: of those not every place is tried.
    let places = (0..300).chain((300..).step_by(7));
    for after in places {
        match disturbed(machine, block, trace, Disturbance::Interrupt(after)) {
            (true, None) => {}
            (_, wrong @ Some(_)) => return wrong,
            (false, None) => break,
        }
    }
    (1..8)
        .find_map(|after| disturbed(machine, block, trace, Disturbance::Interrupts(after)).1)
        .or_else(|| changed(machine, block))
}

/// The same where a run comes back from an interrupt with other registers. As that takes long, each block has it at a few places, and
/// others at other ones.
fn changed(machine: &mut impl Disturbed, block: &Case) -> Option<String> {
    let first = block.words.iter().fold(0, |all, word| all ^ word) % 29;
    let places = (first..).step_by(29).zip(Others::ALL.into_iter().cycle());
    places
        .take(Others::ALL.len())
        .map_while(|(after, others)| changed_at(machine, block, after, others))
        .find_map(|wrong| wrong)
}

/// What a program that comes back from an interrupt with other registers does otherwise than its instructions do with those, one at a
/// time: for each place that it can be interrupted at.
pub fn compare_changed(machine: &mut impl Disturbed, program: &Case) -> Option<String> {
    Others::ALL.into_iter().find_map(|others| {
        (0..)
            .map_while(|after| changed_at(machine, program, after, others))
            .find_map(|wrong| wrong)
    })
}

/// Which registers are others.
#[derive(Clone, Copy, Debug)]
enum Others {
    All,
    Even,
    Odd,
    /// The even ones, but these a little: what counts something is still in range mostly.
    EvenByTwo,
    /// Addresses of the window alone, which are a page further on or back: something as good may be there.
    Page,
}

impl Others {
    const ALL: [Others; 5] = [
        Others::All,
        Others::Even,
        Others::Odd,
        Others::EvenByTwo,
        Others::Page,
    ];
}

/// `None`: the run ends before that.
fn changed_at<M: Disturbed>(
    machine: &mut M,
    block: &Case,
    after: u32,
    others: Others,
) -> Option<Option<String>> {
    type Memory = Box<[u8; WINDOW_BYTES]>;
    // The state it goes on with, and what comes of it.
    let run = |machine: &mut M, by, change: &dyn Fn(&State) -> State| {
        let (mut state, mut memory) = (block.state, block.memory.clone());
        let mut window = Window {
            at: WINDOW_AT,
            bytes: &mut memory,
        };
        let mut from: Option<(State, Memory)> = None;
        let mut seen = |state: &mut State, memory: &[u8; WINDOW_BYTES]| {
            *state = change(state);
            from = Some((*state, Box::new(*memory)));
        };
        let outcome = machine.run_disturbed(&block.words, &mut state, &mut window, by, &mut seen);
        Some((from?, outcome, (state, memory)))
    };
    let other = |state: &State| other_registers(state, others);
    // A run with other registers may never end, which this finds out beforehand.
    let (mut from, ..) = run(machine, Disturbance::Interrupt(after), &|state| *state)?;
    from.0 = other(&from.0);
    if block::trace_from(machine, block, from, false).is_none() {
        return Some(None);
    }
    let by = Disturbance::Changes(after);
    let (from, outcome, end) = run(machine, by, &other)?;
    let pc = from.0.pc;
    // Mostly it is the same state. But there may have been units already, or others.
    let trace = block::trace_from(machine, block, from, false);
    let what = trace.and_then(|trace| unlike(block, &trace, outcome, &end));
    Some(what.map(|what| format!("{by:x?}, {others:?} other registers at {pc:#x}: {what}")))
}

/// Others in these registers. Addresses of the window stay there, and have the same alignment. SP and the flags count as even.
fn other_registers(state: &State, others: Others) -> State {
    let window = WINDOW_AT..WINDOW_AT + WINDOW_BYTES as u64;
    if matches!(others, Others::Page) {
        let mut to = *state;
        let all = to.x.iter_mut().chain([&mut to.sp]);
        all.filter(|x| window.contains(x)).for_each(|x| *x ^= 4096);
        return to;
    }
    let is_one = |n: usize| match others {
        Others::All | Others::Page => true,
        Others::Even | Others::EvenByTwo => n.is_multiple_of(2),
        Others::Odd => !n.is_multiple_of(2),
    };
    let other = |x: u64| match others {
        _ if window.contains(&x) => x ^ 64,
        Others::EvenByTwo => x ^ 2,
        _ => !x,
    };
    let mut to = *state;
    for n in (0..32).filter(|&n| is_one(n)) {
        // No zeros above a scalar any more, and quite a few NaNs.
        to.v[n] = !to.v[n];
        if let Some(x) = to.x.get_mut(n) {
            *x = other(*x);
        }
    }
    if is_one(0) {
        (to.sp, to.nzcv) = (other(to.sp), to.nzcv ^ 15 << 28);
    }
    to
}

/// Calls `wrong` for each block whose instructions do alone what the chip did, and again for smaller
/// ones once it said that something is.
fn each_block<M: Machine>(
    machine: &mut M,
    maker: &Maker,
    kind: Kind,
    numbers: impl Iterator<Item = u32>,
    mut wrong: impl FnMut(&mut M, &Case) -> Option<String>,
) -> io::Result<BlockScore> {
    let answers = block::recording(maker, kind)?;
    let mut score = BlockScore::default();
    for number in numbers {
        let chip = answers.get(number as usize).copied();
        if chip == Some(0) {
            continue;
        }
        let block = maker.block(kind, number);
        let trace = block::trace(machine, &block, false);
        if chip.is_none() && trace.is_none() {
            continue;
        }
        score.blocks += 1;
        let outcome = trace.as_ref().map(|trace| trace.outcome);
        if outcome == Some(Outcome::Undefined) {
            score.unknown += 1;
            continue;
        }
        if let Some(chip) = chip
            && trace.is_none_or(|trace| trace.hash.max(1) != chip)
        {
            // Which one, the hash does not say.
            score.wrong += 1;
            if score.examples.len() < EXAMPLES {
                let trace = block::trace(machine, &block, true);
                let told = trace.map_or("no end".into(), |trace| trace.tell());
                score.examples.push(format!(
                    "{kind:?} {number}: an instruction by itself does not do what it did on the chip, \
                     which `record show {kind:?} {number}` tells on an ARM Mac. Here:\n{told}"
                ));
            }
            continue;
        }
        let Some(what) = wrong(machine, &block) else {
            continue;
        };
        score.wrong += 1;
        if score.examples.len() == EXAMPLES {
            continue;
        }
        let text = tell(machine, block, what, &mut wrong);
        score.examples.push(format!("{kind:?} {number}: {text}"));
    }
    Ok(score)
}

/// What is wrong with a block, and the block without what that does not need.
fn tell<M>(
    machine: &mut M,
    mut block: Case,
    mut what: String,
    mut wrong: impl FnMut(&mut M, &Case) -> Option<String>,
) -> String {
    while let Some((smaller, still)) = smaller(&block, |block| wrong(machine, block)) {
        (block, what) = (smaller, still);
    }
    let mut text = format!("{what}\n  from {:x?}\n", block.state);
    let words = (0..).step_by(4).zip(&block.words);
    for (at, &word) in words.filter(|&(_, &word)| word != NOP) {
        // Writing to a string does not fail.
        let _ = writeln!(text, "{at:4x}: {word:08x} {}", decode(word));
    }
    let _ = writeln!(
        text,
        "{:4x}: the end. What is left out is NOP",
        4 * block.words.len()
    );
    text
}

const NOP: u32 = 0xd503_201f;

/// The block without its last word, or with a NOP for one of the others, if it is wrong still.
fn smaller(block: &Case, mut wrong: impl FnMut(&Case) -> Option<String>) -> Option<(Case, String)> {
    let mut shorter = block.clone();
    shorter.words.pop();
    if let Some(what) = wrong(&shorter) {
        return Some((shorter, what));
    }
    let words = 0..block.words.len();
    words.filter(|&at| block.words[at] != NOP).find_map(|at| {
        let mut plainer = block.clone();
        plainer.words[at] = NOP;
        wrong(&plainer).map(|what| (plainer, what))
    })
}

/// What a block run as a whole does otherwise than its instructions one at a time.
fn whole(machine: &mut dyn Machine, block: &Case) -> Option<String> {
    let trace = block::trace(machine, block, false)?;
    let (mut state, mut memory) = (block.state, block.memory.clone());
    let mut window = Window {
        at: WINDOW_AT,
        bytes: &mut memory,
    };
    let outcome = machine.run(&block.words, &mut state, &mut window);
    let last = (state.pc.wrapping_sub(block.state.pc) / 4) as usize;
    if let (Outcome::Fault { write: false, .. }, Some(&word)) = (outcome, block.words.get(last))
        && machine.loads_in_part()
    {
        let loaded = decode(word).defs().v;
        for n in (0..32).filter(|&n| loaded >> n & 1 != 0) {
            state.v[n] = trace.state.v[n];
        }
    }
    let end = (state, memory);
    unlike(block, &trace, outcome, &end)
}

/// How an end differs from the one a trace has.
fn unlike(
    block: &Case,
    trace: &Trace,
    outcome: Outcome,
    end: &(State, Box<[u8; WINDOW_BYTES]>),
) -> Option<String> {
    if trace.outcome != outcome {
        let (alone, pc) = (trace.outcome, trace.state.pc);
        let at = end.0.pc;
        return Some(format!(
            "ends with {outcome:x?} at {at:#x}, not {alone:x?} at {pc:#x}"
        ));
    }
    let [here, there] = [&end.1, &trace.memory].map(|memory| block::settled(outcome, memory));
    let state = but_for_unread_flags(&live_flags(&block.words), &trace.state, &end.0);
    let state = match outcome {
        Outcome::Fault { write: false, .. } => {
            but_for_half_a_pair(word_at(&block.words, &state), &trace.state, &state)
        }
        _ => state,
    };
    differences(&trace.state, &state)
        .map(|what| format!("ends with {what}"))
        .or_else(|| {
            let at = here.iter().zip(there).position(|(a, b)| a != b)?;
            Some(format!("ends with other memory, first at byte {at:#x}"))
        })
}

/// What differs between the state there should be and another.
fn differences(right: &State, other: &State) -> Option<String> {
    let mut text = String::new();
    let mut add = |name: String, right: u128, other: u128| {
        if right != other {
            // Writing to a string does not fail.
            let _ = write!(text, " {name} {other:#x} for {right:#x}");
        }
    };
    for n in 0..31 {
        add(format!("x{n}"), right.x[n].into(), other.x[n].into());
    }
    for n in 0..32 {
        add(format!("v{n}"), right.v[n], other.v[n]);
    }
    add("sp".into(), right.sp.into(), other.sp.into());
    add("pc".into(), right.pc.into(), other.pc.into());
    add("nzcv".into(), right.nzcv.into(), other.nzcv.into());
    add("fpcr".into(), right.fpcr.into(), other.fpcr.into());
    add("fpsr".into(), right.fpsr.into(), other.fpsr.into());
    (!text.is_empty()).then_some(text)
}

/// Runs a block with a disturbance. Says whether that took effect, and what was wrong.
fn disturbed(
    machine: &mut impl Disturbed,
    block: &Case,
    trace: &Trace,
    disturbance: Disturbance,
) -> (bool, Option<String>) {
    let (mut state, mut memory) = (block.state, block.memory.clone());
    let mut window = Window {
        at: WINDOW_AT,
        bytes: &mut memory,
    };
    let live = live_flags(&block.words);
    let (mut count, mut wrong) = (0, None);
    let mut seen = |state: &mut State, memory: &[u8; WINDOW_BYTES]| {
        if wrong.is_none() {
            wrong = between(trace, &live, state, memory, disturbance).map(|what| {
                let pc = state.pc;
                format!("{disturbance:x?}, the {count}. time finds at {pc:#x} {what}")
            });
        }
        count += 1;
    };
    let outcome = machine.run_disturbed(
        &block.words,
        &mut state,
        &mut window,
        disturbance,
        &mut seen,
    );
    let end = (state, memory);
    let wrong = wrong.or_else(|| {
        let what = unlike(block, trace, outcome, &end)?;
        Some(format!("{disturbance:x?}, {count} times: {what}"))
    });
    (count != 0, wrong)
}

/// For each word of a block, the flags of NZCV that some way on from there may read before it writes them.
/// Nothing is known of the ways that leave the block, or go to an address in a register.
fn live_flags(words: &[u32]) -> Vec<u32> {
    const ALL: u32 = 15 << 28;
    let mut live = vec![0; words.len()];
    loop {
        let before = live.clone();
        for (at, &word) in words.iter().enumerate().rev() {
            let inst = decode(word);
            let to = |offset: i64| {
                let to = (at as i64).checked_add(offset / 4);
                let to = to.and_then(|to| usize::try_from(to).ok());
                to.and_then(|to| before.get(to)).copied().unwrap_or(ALL)
            };
            let after = match inst.flow() {
                Flow::Next => to(4),
                Flow::Jump(offset) | Flow::Call(offset) => to(offset),
                Flow::Cond(offset) => to(4) | to(offset),
                _ => ALL,
            };
            let [uses, defs] = [inst.uses(), inst.defs()].map(|mask| u32::from(mask.nzcv) << 28);
            live[at] = uses | after & !defs;
        }
        if live == before {
            return live;
        }
    }
}

/// A state with the flags of the right one where nobody reads them any more. A translator may leave an
/// older value there: docs/differences.md, section 6.
fn but_for_unread_flags(live: &[u32], right: &State, state: &State) -> State {
    let index = right.pc.wrapping_sub(CODE_AT) / 4;
    let live = live.get(index as usize).copied().unwrap_or(u32::MAX);
    State {
        nzcv: state.nzcv & live | right.nzcv & !live,
        ..*state
    }
}

/// A state behind the fault of a load, with what is right in the registers that it may have changed by then: all that a pair loads but
/// for its base, by docs/interfaces/rules.md, section 9, rule 1.
pub(crate) fn but_for_half_a_pair(word: Option<&u32>, right: &State, state: &State) -> State {
    let mut state = *state;
    if let Some(Inst::LoadPair { rt, rt2, rn, .. }) = word.map(|&word| decode(word)) {
        for register in [rt, rt2].into_iter().filter(|&register| register != rn) {
            let at = usize::from(register.0);
            if let (Some(its), Some(&right)) = (state.x.get_mut(at), right.x.get(at)) {
                *its = right;
            }
        }
    }
    state
}

/// The word of a block that a state is at.
fn word_at<'a>(block: &'a [u32], state: &State) -> Option<&'a u32> {
    block.get((state.pc.wrapping_sub(CODE_AT) / 4) as usize)
}

/// Whether a state is one between two instructions, but for flags that nobody reads. If not, what is unlike the nearest.
fn between(
    trace: &Trace,
    live: &[u32],
    state: &State,
    memory: &[u8; WINDOW_BYTES],
    disturbance: Disturbance,
) -> Option<String> {
    let ends = trace
        .steps
        .iter()
        .map(|step| (&step.state, &step.memory))
        .chain([(&trace.state, &trace.memory)]);
    let ends: Vec<_> = ends.collect();
    let mut what = "a place no instruction was at".into();
    for (at, (right, before)) in ends.iter().enumerate() {
        if right.pc != state.pc {
            continue;
        }
        let is_fault = matches!(disturbance, Disturbance::Faults | Disturbance::Pages);
        let mut state = but_for_unread_flags(live, right, state);
        if is_fault {
            state = but_for_half_a_pair(trace.steps.get(at).map(|step| &step.word), right, &state);
        }
        // An instruction that was interrupted may have told of its exceptions already. It will again.
        let next = ends.get(at + 1).map_or(0, |(next, _)| next.fpsr);
        state.fpsr &= right.fpsr | !next;
        if let Some(differences) = differences(right, &state) {
            what = differences;
            continue;
        }
        // A store that faults may have done a part of what it does.
        let after = ends.get(at + 1).filter(|_| is_fault);
        let after = after.map_or(before, |(_, after)| after);
        let mut bytes = memory.iter().zip(before.iter().zip(after.iter()));
        let at = bytes.position(|(now, (a, b))| now != a && now != b)?;
        what = format!("other memory, first at byte {at:#x}");
    }
    Some(what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answers::{Group, recording};

    /// Goes past the words, and does no more or calls them undefined.
    struct Idle(Outcome);

    impl Machine for Idle {
        fn run(&mut self, words: &[u32], state: &mut State, _: &mut Window<'_>) -> Outcome {
            if self.0 == Outcome::Done {
                state.pc += 4 * words.len() as u64;
            }
            self.0
        }
    }

    fn score(machine: Outcome, name: &str) -> Score {
        let (integer, table) = (recording(Group::Integer), Table::new());
        let scores = compare(&mut Idle(machine), integer, &table, |n| n == name);
        scores.unwrap().pop().unwrap()
    }

    #[test]
    fn a_machine_that_does_nothing_is_right_about_nop_alone() {
        let nop = score(Outcome::Done, "NOP_HI_hints");
        assert_eq!((nop.cases, nop.unknown, nop.wrong), (32, 0, 0));
        let mov = score(Outcome::Done, "MOVZ_64_movewide");
        assert!(mov.wrong > 24, "{mov:?}");
        assert!(mov.example.is_some_and(|text| text.contains("chip")));
    }

    #[test]
    fn what_a_machine_does_not_know_is_not_counted_as_wrong() {
        let mov = score(Outcome::Undefined, "MOVZ_64_movewide");
        assert_eq!((mov.unknown, mov.wrong), (mov.cases, 0));
    }
}
