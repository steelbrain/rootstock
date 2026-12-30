//! Who may take how much of the memory. All shares and their reasons are here.
//!
//! [`divide`] puts the border between the heap and translated code where what is kept about programs' code has 0.58 of the
//! code's room. In 14 starts of macOS 27.3 with 3,456 to 4,064 MiB whose code ran full, 0.45 to 0.67 would have had both full, 0.55 on
//! average, and with 2 GiB 0.65. With 4 GiB and eight vCPUs that is 53 % for code. Of the memory for code the kernel's has an eighth, and at most
//! [`KERNELS`]: with its tables that is what the largest
//! of some hundred starts took and half as much again, 46 to 49 MiB of code nearly always and 55 once. If that runs full all the same, the
//! kernel's pages go that nobody has used for longest, and come back from the translation file: a program's go only for programs. Up to
//! 64 MiB, half of all is for code, and a quarter of that the kernel's. In EL0's part 32 MiB are for
//! lookup tables and in the kernel's 16, or a quarter if that is less. Each context has one of 1 MiB, and one of EL0's another behind it,
//! of up to 4 MiB. macOS uses four contexts at EL0 and 16 at EL1.
//!
//! One part is right for one kind of use. In 30 starts of macOS that filled the room, one side stood up to half empty at the end, and not always the
//! same one. So each run that is short of room tells the next one, by the translation file, what part would have let both run full
//! together ([`wanted`]), and that goes by the last four and that 0.58 ([`part`]). Both full together is where the fewest
//! units go, by ten borders for each of three cases of `cargo xtask case --file` with 320 MiB of memory: `apps` with a part of 300, `full` and `rush`
//! with 400. Only where the heap was just too small for that many page tables, and so got half of them, did fewer go in the last two.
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
//! 512 MiB has room for the largest on each of 12, and that of a monitor with 1 GiB on each of 32, whatever the border goes by, and for the lists of a page's entries. Those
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
/// one ends and the other begins is for the monitor to say. The ARM system has `ram` bytes of memory, for whose pages the heap has a table.
///
/// `part` says how much of programs' code is for what is kept about it, in thousandths: [`part`].
pub(crate) fn divide(heap: u64, end: u64, cpus: u64, ram: u64, part: u64) -> u64 {
    let all = end - heap;
    let least = (all / 2).min(64 * MIB);
    let has_work = |code| has_work_for_all(behind_tables(all - code, cpus, ram), cpus);
    let is_enough = |code: &u64| {
        let is_even = part * programs(*code) >= 1000 * notes(all - code, cpus, ram);
        // One step more, and all vCPUs together could be out of memory.
        is_even || has_work(*code) && !has_work(code + LARGE)
    };
    let code = (least..all).step_by(LARGE as usize).find(is_enough);
    (end - code.unwrap_or(least)).next_multiple_of(LARGE)
}

/// The part to divide by, where the last starts with this translation file ended with these. The mean of all and [`PART`], so that a single start,
/// which may have been an odd one, moves the border by half of what it asks for, and one of four by a fifth.
pub(crate) fn part(ends: impl Iterator<Item = u16>) -> u64 {
    let its = ends.map(|end| u64::from(end).clamp(LEAST_PART, MOST_PART));
    let (sum, count) = its.fold((PART, 1), |(sum, count), end| (sum + end, count + 1));
    sum / count
}

/// The side that units went for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Short {
    Notes,
    Code,
}

/// The part that would have let both run full together, where the memory was divided like this and units went for one side while the other was so
/// many percent full. What is full by itself says little of the first: code takes a tenth less than there is where its units are of many sizes.
pub(crate) fn wanted([heap, code]: [u64; 2], cpus: u64, ram: u64, short: Short, other: u64) -> u16 {
    /// A 32nd of each is kept free.
    const FULL: u64 = 97;
    let had = 1000 * notes(heap, cpus, ram) / programs(code).max(1);
    let other = other.clamp(1, FULL);
    let wanted = match short {
        Short::Notes => had * FULL / other,
        Short::Code => had * other / FULL,
    };
    wanted.clamp(LEAST_PART, MOST_PART) as u16
}

/// The size of a machine, for the file: what the ends of another one say is of no use.
pub(crate) const fn size(all: u64, cpus: u64, ram: u64) -> u64 {
    (all / LARGE) | (cpus << 16) | ((ram / LARGE) << 32)
}

/// How much of `code` bytes for translated code programs' units have.
fn programs(code: u64) -> u64 {
    let part = code - kernel(code);
    part - lookups_of_programs(part)
}

/// How much of a heap of so many bytes there is for what is kept about units.
fn notes(heap: u64, cpus: u64, ram: u64) -> u64 {
    Shares::of(behind_tables(heap, cpus, ram), cpus).notes
}

/// What a heap has left behind the page tables and the table of the ARM system's pages.
fn behind_tables(heap: u64, cpus: u64, ram: u64) -> u64 {
    let page_tables = (FRAME * cpus) << page_tables(heap / FRAME, cpus);
    (heap - page_tables).saturating_sub(of_pages(ram))
}

/// The largest unit on each vCPU, and the lists of a page's entries.
const fn work_of_all(cpus: u64) -> u64 {
    cpus * UNIT + MIB
}

/// Whether so much behind the page tables has room for that.
const fn has_work_for_all(rest: u64, cpus: u64) -> bool {
    rest / 5 >= work_of_all(cpus)
}

/// What [`tables::make`](crate::tables::make) takes for each page of the ARM system's memory.
fn of_pages(ram: u64) -> u64 {
    ram / FRAME * size_of::<u64>() as u64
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
    (code / 8).min(KERNELS).max((code / 4).min(16 * MIB))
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
/// What is kept about programs' code, in thousandths of that, as long as a file knows nothing better; and the least and the most that it may say.
const PART: u64 = 580;
const LEAST_PART: u64 = 400;
const MOST_PART: u64 = 1200;
/// The code is mapped with pages of so many bytes.
const LARGE: u64 = 2 * MIB;
/// The most that the kernel's code has with its lookup tables.
pub(crate) const KERNELS: u64 = 96 * MIB;
/// `xlate::MOST_BYTES`, or more.
const UNIT: u64 = 5 << 19;
/// Second versions, with all that is known for them.
const BETTER: u64 = 24 * MIB;

impl Shares {
    /// Of what the page tables have left.
    pub(crate) fn of(rest: u64, cpus: u64) -> Shares {
        let part = rest / 8;
        let has_all = has_work_for_all(rest, cpus);
        let least = if has_all { work_of_all(cpus) } else { UNIT };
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
        for part in [LEAST_PART, PART, MOST_PART] {
            let heap = divide(0, 1024 * MIB, 8, 0, part);
            assert!(has_better(heap - 8 * 32 * MIB));
        }
        // The tests of whole machines have so much, and no more room for these. Those of `cargo xtask vm --better` have more.
        assert!(!has_better(64 * MIB));
        let heap = divide(0, 576 * MIB, 4, 0, PART);
        assert!(has_better(heap - 4 * 32 * MIB));
    }

    #[test]
    fn all_vcpus_can_make_the_largest_unit_at_once_while_a_page_goes() {
        for (heap, cpus) in [
            (512, 12),
            (divide(0, 1024 * MIB, 8, 0, PART) / MIB, 8),
            // Whatever the last starts came to.
            (divide(0, 1024 * MIB, 8, 0, LEAST_PART) / MIB, 8),
            (divide(0, 1024 * MIB, 32, 0, PART) / MIB, 32),
            (divide(0, 1024 * MIB, 32, 0, LEAST_PART) / MIB, 32),
        ] {
            let page_tables = (FRAME * cpus) << page_tables(heap * MIB / FRAME, cpus);
            let work = Shares::of(heap * MIB - page_tables, cpus).work;
            assert!(
                work >= work_of_all(cpus),
                "{heap} MiB, {cpus} vCPUs: {work}"
            );
        }
    }

    #[test]
    fn as_many_vcpus_as_there_can_be_have_enough_of_the_least_that_a_monitor_gets() {
        // QEMU gives 1 GiB or more, and each vCPU has 256 KiB of stacks.
        let rest = |all: u64, cpus: u64, part: u64| {
            let heap = divide(0, all * MIB, cpus, 0, part) - cpus * MIB / 4;
            heap - ((FRAME * cpus) << page_tables(heap / FRAME, cpus))
        };
        for part in [LEAST_PART, PART, MOST_PART] {
            assert!(is_enough(rest(1024, 64, part), 64));
            // As the tests of whole machines have it.
            assert!(is_enough(rest(128, 16, part), 16));
            assert!(!is_enough(rest(128, 24, part), 24));
        }
    }

    #[test]
    fn notes_have_their_part_of_the_room_of_programs_code() {
        for (all, cpus, ram) in [
            (4096, 8, 8192),
            // With as little as QEMU gives, and a table of 72 MiB for the pages of the guest.
            (1024, 10, 36 << 10),
            (4096, 2, 0),
            (2048, 4, 0),
            (1024, 2, 0),
            (512, 4, 0),
            (288, 1, 0),
            (256, 1, 0),
        ] {
            let ram = ram * MIB;
            let start = divide(7 * MIB, all * MIB, cpus, ram, PART);
            assert_eq!(start % LARGE, 0);
            let (code, notes) = (all * MIB - start, notes(start - 7 * MIB, cpus, ram));
            let programs = programs(code);
            assert!(
                (programs * PART / 1000).abs_diff(notes) <= 4 * MIB,
                "{programs} and {notes} of {all} MiB, {cpus} vCPUs"
            );
        }
    }

    #[test]
    fn macos_has_a_little_over_half_for_code() {
        let code = 4096 * MIB - divide(7 * MIB, 4096 * MIB, 8, 0, PART);
        assert!(code.abs_diff(2160 * MIB) < 32 * MIB, "{} MiB", code / MIB);
        let kernel = kernel(code);
        assert_eq!(kernel, KERNELS);
        let tables = [lookups(kernel), lookups_of_programs(code - kernel)];
        assert_eq!(tables, [16, 32].map(|mib| mib * MIB));
        assert_eq!(second_entries(tables[1]), 1 << 18);
    }

    #[test]
    fn a_machine_with_little_memory_has_enough_for_its_lookup_tables() {
        // What the tests' machines have: 64 MiB of each.
        let start = divide(8 * MIB, 136 * MIB, 2, 0, PART);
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

    /// A machine whose code takes notes of `its` thousandths, in one start after the other with one file.
    fn after(starts: usize, its: impl Fn(usize) -> u64, [all, cpus, ram]: [u64; 3]) -> [u64; 2] {
        let mut ends: Vec<u16> = Vec::new();
        let mut full = [0; 2];
        for start in 0..starts {
            let border = divide(0, all, cpus, ram, part(ends.iter().rev().take(4).copied()));
            let (heap, code) = (border, all - border);
            let had = 1000 * notes(heap, cpus, ram) / programs(code);
            // What is full first ends it for both.
            let its = its(start);
            full = [97 * had.min(its) / its, 97 * its.min(had) / had];
            let (short, other) = if had < its {
                (Short::Notes, full[0])
            } else {
                (Short::Code, full[1])
            };
            ends.push(wanted([heap, code], cpus, ram, short, other));
        }
        full
    }

    #[test]
    fn both_run_full_together_after_a_few_starts_of_one_kind() {
        let machine = [2304 * MIB, 8, 8192 * MIB];
        for its in [450, 600, 900, 1200] {
            let [first, later] = [1, 6].map(|starts| after(starts, |_| its, machine));
            let empty = |full: [u64; 2]| 97 - full[0].min(full[1]);
            assert!(empty(later) <= 12, "{its}: {later:?}");
            assert!(empty(later) <= empty(first), "{its}: {first:?} {later:?}");
        }
    }

    #[test]
    fn one_odd_start_moves_the_border_by_no_more_than_half_of_what_it_asks_for() {
        assert_eq!(part([].into_iter()), PART);
        assert_eq!(part([1000].into_iter()), 790);
        assert_eq!(part([1200, 600, 600, 600].into_iter()), 716);
        // Whatever stands in the file, it is within the ends.
        assert_eq!(part([1, 1, 1, 1].into_iter()), 436);
        assert_eq!(part([u16::MAX; 4].into_iter()), 1076);
    }

    #[test]
    fn what_a_start_asks_for_doesnt_depend_on_the_border_that_it_had() {
        let [all, cpus, ram] = [2304 * MIB, 8, 8192 * MIB];
        for by in [500, 600, 800, 1000] {
            let border = divide(0, all, cpus, ram, by);
            let spans = [border, all - border];
            // As much of both as its border gives.
            for short in [Short::Notes, Short::Code] {
                assert!(wanted(spans, cpus, ram, short, 97).abs_diff(by as u16) < 10);
            }
            assert!(wanted(spans, cpus, ram, Short::Notes, 80) > by as u16);
            assert!(wanted(spans, cpus, ram, Short::Code, 80) < by as u16);
        }
    }

    #[test]
    fn machines_of_other_sizes_have_other_names() {
        let its = size(2304 * MIB, 8, 8192 * MIB);
        assert_ne!(its, size(2306 * MIB, 8, 8192 * MIB));
        assert_ne!(its, size(2304 * MIB, 9, 8192 * MIB));
        assert_ne!(its, size(2304 * MIB, 8, 8194 * MIB));
        assert_ne!(size(0, 0, 0), its);
    }
}
