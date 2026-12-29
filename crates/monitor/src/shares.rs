//! Who may take how much of the memory. All shares and their reasons are here.
//!
//! [`divide`] puts the border between the heap and translated code where what is kept about programs' code has six sevenths of the
//! code's room, so that both run full at about the same time. macOS 27.3 had 0.69 to 0.72 bytes of notes for one of programs' code
//! after some ten minutes with many programs and a full translation file, and 0.83 in a start that had made all of it: there the notes
//! are full first, with as much code as fits where both have the same room. With 4 GiB and eight vCPUs that is
//! some 46 % for code. Of the memory for code the kernel's has an eighth, three times what
//! its code took after ten minutes of use. If that runs full all the same, the kernel's pages go that nobody has used for longest, and
//! come back from the translation file: a program's go only for programs. Up to 64 MiB, half of all is for code, and a
//! quarter of that the kernel's. In EL0's part 32 MiB are for
//! lookup tables and in the kernel's 16, or a quarter if that is less. Each context has one of 1 MiB, and one of EL0's another behind it,
//! of up to 4 MiB. macOS uses four contexts at EL0 and 16 at EL1.
//!
//! The x86 page tables come first, once: half of the heap, or 32 MiB for each vCPU if that is less
//! ([`tables::make`](crate::tables::make)). They reuse their own frames and ask for no more. [`Shares`] divides the rest:
//!
//! | who | how much | what it gives up first |
//! |---|---|---|
//! | work | an eighth, at least 2.5 MiB, at most 32 MiB, and room for the largest unit on each vCPU if that is no more than a fifth | nothing: it is free but while a unit is made. What stays for long takes none of it |
//! | lost | an eighth | nothing: what the allocator can't use |
//! | the translation file and the units at hand | a quarter, at most 256 MiB | the units asked for longest ago |
//! | what the code cache keeps about units | what is left | the page that has slept for longest |
//!
//! `work` is for the requests that can't be refused. The largest unit needs [`UNIT`] at once,
//! and a batch for the file has a head of less than 64 KiB. All vCPUs may make one at the same time: a heap of
//! 512 MiB has room for the largest on each of 12, and that of a monitor with 1 GiB on each of 32, and for the lists of a page's entries. Those
//! are made by one vCPU at a time, under the cache's lock, and no page has more than some 20,000 entries, so they take less than 1 MiB. If less than `work` is free,
//! others lost more than their share is, and whoever is about to make a unit first has the units at hand given back, and then up to an eighth of the
//! notes.
//! It need not lie in one block: see [`joined`](crate::joined).
//!
//! What vCPUs read of the translation file takes no more than half of `work`: one that finds less left makes its unit without the file.
//!
//! What is known of hot code and the work that makes its second versions take [`BETTER`] at most, out of `lost`, as no share is as large as it
//! says all the time. Where `lost` is less, there are no second versions: they would take of `work`, and an ARM program that has the code
//! cache ask for memory then would end the machine.
//!
//! They rest on the first start of macOS 26 with 2 GiB. Its notes filled 1 GB, 1.5 KB for each of 680,000 units, and 130,000
//! had to go for others while 40 % of the heap were free. Of the units it wanted, 420,000 were at hand and 390,000 had to be
//! made, with 250 MiB for the units at hand and the file.

use crate::frames::FRAME;

/// Bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shares {
    /// Kept free for what is allocated for a moment, which can't be done without.
    pub(crate) work: u64,
    /// For the translation file, and units at hand.
    pub(crate) kept: u64,
    /// For what the code cache keeps about units.
    pub(crate) notes: u64,
}

/// Where the memory for translated code is to begin, if the VMM gave the heap in `heap` and right behind it that for code up to `end`: where
/// one ends and the other begins is for the monitor to say.
pub(crate) fn divide(heap: u64, end: u64, cpus: u64) -> u64 {
    let all = end - heap;
    let least = (all / 2).min(64 * MIB);
    let is_enough = |code: &u64| 6 * programs(*code) >= 7 * notes(all - code, cpus);
    let code = (least..all).step_by(LARGE as usize).find(is_enough);
    (end - code.unwrap_or(least)).next_multiple_of(LARGE)
}

/// How much of `code` bytes for translated code programs' units have.
fn programs(code: u64) -> u64 {
    let part = code - kernel(code);
    part - lookups_of_programs(part)
}

/// How much of a heap of so many bytes there is for what is kept about units.
fn notes(heap: u64, cpus: u64) -> u64 {
    let page_tables = (FRAME * cpus) << page_tables(heap / FRAME, cpus);
    Shares::of(heap - page_tables, cpus).notes
}

/// How many frames of x86 page tables each vCPU has if so many are free, as a power of two.
pub(crate) fn page_tables(frames: u64, cpus: u64) -> u32 {
    /// 32 MiB, whose last tables map 16 GiB.
    const MOST: u32 = 13;
    (frames / 2 / cpus)
        .checked_ilog2()
        .unwrap_or_default()
        .min(MOST)
}

/// How much of the memory for translated code is the kernel's.
pub(crate) fn kernel(code: u64) -> u64 {
    (code / 8).max((code / 4).min(16 * MIB))
}

/// How much of one level's part of that is for its lookup tables.
pub(crate) fn lookups(part: u64) -> u64 {
    (part / 4).min(16 * MIB)
}

/// How much EL0's part has for them, which has two for each context.
pub(crate) fn lookups_of_programs(part: u64) -> u64 {
    (part / 4).min(32 * MIB)
}

/// How many entries the second table of a context has, if there are so many bytes for tables: up to 2^18, with room for
/// six contexts.
pub(crate) fn second_entries(tables: u64) -> u32 {
    ((tables / 8).max(16) as usize / size_of::<cache::Entry>()).next_power_of_two() as u32
}

/// Whether so much behind the page tables is enough for so many vCPUs: with less, the machine would end as one of them is started, or later.
pub(crate) const fn is_enough(rest: u64, cpus: u64) -> bool {
    /// What a vCPU keeps for as long as the machine runs, or more: copies of ARM's page tables, marks, and buffers.
    const OWN: u64 = 3 << 19;
    rest >= cpus * OWN + 2 * UNIT
}

/// Whether second versions of hot code are made with so much behind the page tables: in 192 MiB or more.
pub(crate) const fn has_better(rest: u64) -> bool {
    lost(rest) >= BETTER
}

/// What the allocator can't use of so much, or more.
const fn lost(rest: u64) -> u64 {
    rest / 8
}

const MIB: u64 = 1 << 20;
/// The code is mapped with pages of so many bytes.
const LARGE: u64 = 2 * MIB;
/// `xlate::MOST_BYTES`, or more.
const UNIT: u64 = 5 << 19;
/// Second versions, with all that is known for them.
const BETTER: u64 = 24 * MIB;

impl Shares {
    /// Of what the page tables have left.
    pub(crate) fn of(rest: u64, cpus: u64) -> Shares {
        let part = rest / 8;
        // The largest unit on each, and the lists of a page's entries.
        let of_all = cpus * UNIT + MIB;
        let least = if rest / 5 >= of_all { of_all } else { UNIT };
        let work = part.min(32 * MIB).max(least);
        let lost = lost(rest);
        let kept = (2 * part).min(256 * MIB);
        Shares {
            work,
            kept,
            notes: rest.saturating_sub(work + lost + kept),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_better_code_on_the_smallest_machines_that_macos_gets() {
        // 1 GiB of memory for the monitor, and eight vCPUs with their page tables.
        let heap = divide(0, 1024 * MIB, 8);
        assert!(has_better(heap - 8 * 32 * MIB));
        // The tests of whole machines have so much, and no more room for these. Those of `cargo xtask vm --better` have more.
        assert!(!has_better(64 * MIB));
        let heap = divide(0, 512 * MIB, 4);
        assert!(has_better(heap - 4 * 32 * MIB));
    }

    #[test]
    fn all_vcpus_can_make_the_largest_unit_at_once_while_a_page_goes() {
        for (heap, cpus) in [
            (512, 12),
            (divide(0, 1024 * MIB, 8) / MIB, 8),
            (divide(0, 1024 * MIB, 32) / MIB, 32),
        ] {
            let page_tables = (FRAME * cpus) << page_tables(heap * MIB / FRAME, cpus);
            let work = Shares::of(heap * MIB - page_tables, cpus).work;
            assert!(
                work >= cpus * UNIT + MIB,
                "{heap} MiB, {cpus} vCPUs: {work}"
            );
        }
    }

    #[test]
    fn as_many_vcpus_as_there_can_be_have_enough_of_the_least_that_a_monitor_gets() {
        // QEMU gives 1 GiB or more, and each vCPU has 256 KiB of stacks.
        let rest = |all: u64, cpus: u64| {
            let heap = divide(0, all * MIB, cpus) - cpus * MIB / 4;
            heap - ((FRAME * cpus) << page_tables(heap / FRAME, cpus))
        };
        assert!(is_enough(rest(1024, 64), 64));
        // As the tests of whole machines have it.
        assert!(is_enough(rest(128, 16), 16));
        assert!(!is_enough(rest(128, 24), 24));
    }

    #[test]
    fn notes_have_six_sevenths_of_the_room_of_programs_code() {
        for (all, cpus) in [
            (4096, 8),
            (4096, 2),
            (2048, 4),
            (1024, 2),
            (512, 4),
            (288, 1),
            (256, 1),
        ] {
            let start = divide(7 * MIB, all * MIB, cpus);
            assert_eq!(start % LARGE, 0);
            let (code, notes) = (all * MIB - start, notes(start - 7 * MIB, cpus));
            let programs = programs(code);
            assert!(
                (programs * 6 / 7).abs_diff(notes) <= 4 * MIB,
                "{programs} and {notes} of {all} MiB, {cpus} vCPUs"
            );
        }
    }

    #[test]
    fn macos_has_nearly_half_for_code() {
        let code = 4096 * MIB - divide(7 * MIB, 4096 * MIB, 8);
        assert!(code.abs_diff(1904 * MIB) < 32 * MIB, "{} MiB", code / MIB);
        let kernel = kernel(code);
        let tables = [lookups(kernel), lookups_of_programs(code - kernel)];
        assert_eq!(tables, [16, 32].map(|mib| mib * MIB));
        assert_eq!(second_entries(tables[1]), 1 << 18);
    }

    #[test]
    fn a_machine_with_little_memory_has_enough_for_its_lookup_tables() {
        // What the tests' machines have: 64 MiB of each.
        let start = divide(8 * MIB, 136 * MIB, 2);
        let code = 136 * MIB - start;
        let kernel = kernel(code);
        let parts = [code - kernel, kernel];
        assert_eq!([start, code], [72 * MIB, 64 * MIB]);
        let [user, kernel] = parts;
        let tables = [lookups_of_programs(user), lookups(kernel)];
        assert_eq!(tables, [12 * MIB, 4 * MIB]);
        let each = MIB + u64::from(second_entries(tables[0])) * 16;
        assert_eq!(tables[0] / each, 4, "macOS has so many contexts");
    }

    #[test]
    fn the_shares_are_less_than_there_is_by_what_the_allocator_may_lose() {
        for rest in [12, 24, 46, 382, 1406, 1998, 9000].map(|mib| mib * MIB) {
            let Shares { work, kept, notes } = Shares::of(rest, 8);
            assert_eq!(work + kept + notes + rest / 8, rest);
            assert!(notes >= rest * 2 / 5, "{rest}");
            assert!(work >= xlate::MOST_BYTES as u64, "{rest}");
        }
    }
}
