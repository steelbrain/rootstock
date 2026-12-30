//! The translator: ARM instructions in, a unit of x86-64 code out (docs/interfaces.md, section 5).
//!
//! - `region`: which instructions a unit is made of, and which flags are still read.
//! - `switch`: where a branch through a compiler's table goes.
//! - `maps`: which host registers hold which ARM registers, in each part of it.
//! - `maps`: which registers each part of a unit has in the host's.
//! - `emit`: what every emitter works with: registers, flags, the side table, the ways out.
//! - `integer`, `branch`, `memory`, `atomics`, `system`: one instruction each to host code.
//! - `fp`: the same for scalar floating point.
//! - `vector`: the same for vector instructions.
//! - `asm`: the host code's bytes; `vop`: the vector instructions it is given.
//! - `maker`: all of it with the settings of a machine.
//! - `better`, with the feature of that name: a second version of a loop that runs often.
//!
//! An instruction that no emitter covers becomes a call of [`unit::Stub::Undefined`], which the host
//! reports with its word: never a guess, and never nothing.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the instructions that come next")
)]
mod asm;
mod atomics;
// These two lines as they are: `made-of` leaves the directory out of `MADE_OF` by them while the feature is off.
#[cfg(feature = "better")]
pub mod better;
mod branch;
mod emit;
mod fp;
mod integer;
mod lone;
mod maker;
mod maps;
mod memory;
mod region;
mod switch;
mod system;
mod vector;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the vector instructions, which come next")
)]
mod vop;

use alloc::vec::Vec;
use core::mem::take;

use a64::Inst;
use state::Plan;
use unit::{Ctx, Home, Peek, Stub, Unit, Words};

use emit::{Done, Emitter, Uncovered};
pub use fp::learns;
pub use maker::{MOST_BYTES, MadeBy, Maker, base};
use region::Start;
pub use region::goes_on;
pub use system::{DC_ZVA, cleans_address};
use vector::rounds::Rounds;

include!(concat!(env!("OUT_DIR"), "/made_of.rs"));

/// What to translate.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The ARM page, whose address is a multiple of 4096: at most 4096 words.
    pub words: &'a [u32],
    /// The index to start from.
    pub entry: u32,
    pub ctx: Ctx,
    /// Words, in order, that have met addresses with a tag: see [`unit::Hints::tagged`].
    pub tagged: &'a [u16],
    /// The words that end the unit: see [`unit::Hints::ends`].
    pub ends: &'a Words,
    /// Those that end it everywhere: see [`unit::Hints::splits`].
    pub splits: &'a Words,
    /// The ways that conditional branches were seen to take: see [`unit::Hints::ways`].
    pub ways: Option<[&'a Words; 2]>,
    pub plan: &'a Plan,
    /// ARM instructions at most.
    pub limit: u32,
}

/// Makes the unit entered at `request.entry`, which is one of the words. `out` is empty.
///
/// The words' address is not asked for, as no unit has an address in it but by a relocation.
///
/// `peek` reads the tables of the code's switches. The unit is right whatever it gives.
pub fn translate(request: &Request<'_>, peek: &mut dyn Peek, out: &mut Unit) {
    translate_with(&mut Buffers::default(), request, peek, out);
}

/// What the translator works with, kept from one unit to the next. All are empty in between.
#[derive(Clone, Debug, Default)]
struct Buffers {
    region: region::Buffers,
    emit: emit::Buffers,
}

/// A vector's memory for the next unit.
fn emptied<T>(mut buffer: Vec<T>) -> Vec<T> {
    empty(&mut buffer);
    buffer
}

/// Empties a vector, and gives its memory back if it is so much that few units need it: [`MOST_BYTES`] has room for what is
/// used, not for what is kept beside.
fn empty<T>(buffer: &mut Vec<T>) {
    const MOST: usize = 16 << 10;
    if buffer.capacity() * size_of::<T>() > MOST {
        drop(take(buffer));
    } else {
        buffer.clear();
    }
}

// By itself, or its frame, the largest of the monitor, would be a part of the caller's.
#[inline(never)]
fn translate_with(
    buffers: &mut Buffers,
    request: &Request<'_>,
    peek: &mut dyn Peek,
    out: &mut Unit,
) {
    let limit = request.limit.max(1);
    let (words, entry, ctx) = (request.words, request.entry, request.ctx);
    let together = |all: &Rounds| {
        // A word that has met something else goes by itself.
        let words = all.first..all.behind_first().end;
        let met = |&word: &u16| words.contains(&word.into());
        can_be_together(request.plan, ctx, all) && !request.tagged.iter().any(met)
    };
    let mut region = region::region_from(
        Start::new(words, entry, ctx, &together),
        limit,
        [request.ends, request.splits],
        peek,
        &mut buffers.region,
    );
    if request.ctx.has(Ctx::EL1) {
        region.open_for_users();
    }
    if let Some(ways) = request.ways {
        region.put_aside(ways, &mut buffers.region);
    }
    let mut emitter = Emitter::new(request.plan, request.ctx, &region, out, &mut buffers.emit);
    emitter.know_tagged(request.tagged);
    // Made once more while a vCPU had nothing to do, to stay.
    if request.ways.is_some() {
        emitter.shorten_jumps();
    }
    emitter.run(emit);
    for exit in &mut out.exits {
        let word = u32::try_from(exit.target / 4);
        exit.stays = word.is_ok_and(|word| request.splits.has(word));
    }
    buffers.region.take_back(region);
}

/// Whether these rounds of SHA-512 may be done together: [`vector::rounds`].
fn can_be_together(plan: &Plan, ctx: Ctx, all: &Rounds) -> bool {
    // What was counted was an instruction.
    let as_always = cfg!(feature = "count") || ctx.has(Ctx::FP_TRAPPED);
    // The words are worked on where they are.
    let has_home = |v: &a64::V| matches!(plan.map.v[usize::from(v.0)], Home::Reg(_));
    // They are done in more registers than a wide machine has.
    !as_always && !plan.wide && all.words.iter().all(has_home)
}

fn emit(emitter: &mut Emitter<'_>, inst: &Inst) -> Done {
    if emitter.ctx.has(Ctx::FP_TRAPPED) && inst.needs_float() {
        emitter.stub(Stub::FloatTrapped);
        return Ok(());
    }
    if emitter.alternate(inst).is_ok() {
        return Ok(());
    }
    if let Some(all) = emitter.begins_rounds() {
        emitter.all_rounds(all);
        return Ok(());
    }
    // No other has a branch.
    if emitter.is_branch() && emitter.branch(inst).is_ok() {
        return Ok(());
    }
    // The most frequent first. Where two have forms of one instruction, the order matters.
    let modules = [
        Emitter::integer,
        Emitter::memory,
        Emitter::system,
        Emitter::branch,
        Emitter::vector_memory,
        Emitter::scalar_float,
        Emitter::atomics,
        Emitter::half_float,
        Emitter::vector_float,
        Emitter::vector_pairs,
        Emitter::vector_arithmetic,
        Emitter::vector_lanes,
        Emitter::vector_shifts,
        Emitter::vector_products,
        Emitter::vector_hashes,
        Emitter::vector_saturating,
    ];
    for module in modules {
        if module(emitter, inst).is_ok() {
            return Ok(());
        }
    }
    Err(Uncovered)
}

#[cfg(test)]
mod tests {
    use state::Features;
    use unit::{NoPeek, Reloc};

    use super::*;

    #[test]
    fn a_change_of_pan_opens_or_closes_the_pages_of_programs() {
        const CLAC: [u8; 3] = [0x0f, 0x01, 0xca];
        const STAC: [u8; 3] = [0x0f, 0x01, 0xcb];
        let plan = Plan::new(Features::default());
        // msr PAN, #1; msr PAN, #0
        for (word, expected) in [(0xd500_419f, CLAC), (0xd500_409f, STAC)] {
            let made = |ctx| {
                let mut unit = Unit::default();
                let request = Request {
                    words: &[word],
                    entry: 0,
                    ctx,
                    tagged: &[],
                    ends: &Words::NONE,
                    splits: &Words::NONE,
                    ways: None,
                    plan: &plan,
                    limit: 1,
                };
                translate(&request, &mut NoPeek, &mut unit);
                let has = |bytes: [u8; 3]| unit.code.windows(3).any(|three| three == bytes);
                (has(CLAC), has(STAC), unit)
            };
            let (clac, stac, _) = made(Ctx::EL1);
            assert_eq!((clac, stac), (expected == CLAC, expected == STAC));
            let (clac, stac, unit) = made(Ctx(0));
            assert!(!clac && !stac, "EL0 has none, and the host says so");
            let asks = |r: &Reloc| {
                matches!(
                    r,
                    Reloc::Stub {
                        id: Stub::SysWrite,
                        ..
                    }
                )
            };
            assert!(unit.relocs.iter().any(asks));
        }
    }

    #[test]
    fn floating_point_leaves_before_it_does_anything_where_it_traps() {
        let words = [
            0x9100_0400, // add x0, x0, #1
            0x1e60_2800, // fadd d0, d0, d0
            0x3cc1_0400, // ldr q0, [x0], #16
            0xd53b_4400, // mrs x0, fpcr
            0xd65f_03c0, // ret
        ];
        let plan = Plan::new(Features::default());
        let trapped = |ctx| {
            let request = Request {
                words: &words,
                entry: 0,
                ctx,
                tagged: &[],
                ends: &Words::NONE,
                splits: &Words::NONE,
                ways: None,
                plan: &plan,
                limit: 5,
            };
            let mut unit = Unit::default();
            translate(&request, &mut NoPeek, &mut unit);
            let calls = unit.relocs.iter().filter_map(|reloc| match reloc {
                Reloc::Stub {
                    at,
                    id: Stub::FloatTrapped,
                } => Some(*at),
                _ => None,
            });
            // The displacement of the jump behind a call that is the first thing in its row.
            let rows = |at| unit.side.iter().find(|row| row.host + 6 == at);
            let rows = calls.map(|at| rows(at).map(|row| row.word));
            rows.collect::<Vec<_>>()
        };
        assert_eq!(trapped(Ctx::FP_TRAPPED), [Some(1), Some(2), Some(3)]);
        assert_eq!(trapped(Ctx(0)), []);
    }

    /// So an interrupt that came meanwhile is taken there at once, and not only after a step back into the unit.
    #[test]
    fn behind_a_call_in_cold_code_that_does_an_instruction_the_next_one_begins() {
        let words = [
            0xd518_2009, // msr ttbr0_el1, x9
            0x8b01_0001, // add x1, x0, x1
            0xd65f_03c0, // ret
        ];
        let request = Request {
            words: &words,
            entry: 0,
            ctx: Ctx::EL1,
            tagged: &[],
            ends: &Words::NONE,
            splits: &Words::NONE,
            ways: None,
            plan: &Plan::new(Features::default()),
            limit: 3,
        };
        let mut unit = Unit::default();
        translate(&request, &mut NoPeek, &mut unit);
        let calls = unit.relocs.iter().filter_map(|reloc| match reloc {
            Reloc::Stub {
                at,
                id: Stub::SysWrite,
            } => Some(at + 4),
            _ => None,
        });
        let behind = |at| unit.side.iter().find(|row| row.host == at);
        let behind = calls.map(|at| behind(at).map(|row| (row.word, row.commit)));
        assert_eq!(behind.collect::<Vec<_>>(), [Some((1, u16::MAX))]);
    }

    #[test]
    fn code_that_was_not_seen_to_run_stands_behind_the_rest() {
        let words = [
            0xeb01_001f, // cmp x0, x1
            0x5400_0060, // b.eq to 4
            0x9100_0442, // add x2, x2, #1
            0x9100_0463, // add x3, x3, #1
            0x5400_0061, // b.ne to 7
            0x9100_0484, // add x4, x4, #1
            0xd65f_03c0, // ret
            0xd65f_03c0, // ret
        ];
        let made = |ways: Option<[&[u32]; 2]>| {
            let ways = ways.map(|ways| {
                ways.map(|words| {
                    let mut all = Words::NONE;
                    words.iter().for_each(|&word| all.add(word));
                    all
                })
            });
            let mut unit = Unit::default();
            let request = Request {
                words: &words,
                entry: 0,
                ctx: Ctx(0),
                tagged: &[],
                ends: &Words::NONE,
                splits: &Words::NONE,
                ways: ways.as_ref().map(|[on, to]| [on, to]),
                plan: &Plan::new(Features::default()),
                limit: 100,
            };
            translate(&request, &mut NoPeek, &mut unit);
            assert_eq!(unit.check(), Ok(()));
            unit
        };
        // The words in the order in which their code begins.
        let order = |ways| {
            let mut order: Vec<u32> = Vec::new();
            for row in &made(ways).side {
                if !order.contains(&row.word) {
                    order.push(row.word);
                }
            }
            order
        };
        assert_eq!(order(Some([&[4], &[1]])), [0, 1, 4, 5, 6, 2, 3, 7]);
        assert_eq!(order(Some([&[1], &[4]])), [0, 1, 2, 3, 4, 7, 5, 6]);
        assert_eq!(order(Some([&[1, 4], &[4]])), [0, 1, 2, 3, 4, 5, 6, 7]);
        // Nothing is aside where a branch was never seen, or both ways.
        let as_it_is = order(None);
        assert_eq!(order(Some([&[], &[]])), as_it_is);
        assert_eq!(order(Some([&[1, 4], &[1, 4]])), as_it_is);
    }
}
