//! Memory and address spaces that change hands: a page is used for something else as soon as the DSB
//! after its TLBI is done, and no vCPU's load or store may reach it any more by the old address.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

use runtime::Stopped;

use super::arm::*;
use super::pages::{
    DEVICE, FLAG, Form, LOOK, LOW, MIB, NOT_GLOBAL, PAGES, READ_ONLY, TABLE, Tables, Test, USER,
    at, block, by_address, by_range, change, look, own_tables, ram,
};
use super::programs::{Bench, WELL, load, own, shared};
use super::{meet, rounds};
use crate::percpu::taken;
use crate::vcpus::El;
use crate::{apic, log, patience, start, x86};

/// Several entries that say of themselves that they are one mapping.
const CONTIGUOUS: u64 = 1 << 52;
/// An address space of all vCPUs.
const ASID: u64 = 0xfff1;

/// Where the vCPUs' common tables for the low half are.
fn common_tables(n: u64) -> u64 {
    ram((76 + n) * MIB)
}

/// Each TLBI for all vCPUs, with its operand for the page at `va` of `asid`.
fn for_all(form: Form, asid: u64, va: u64) -> [(u32, u64); 5] {
    [
        (TLBI_VAE1IS, by_address(asid, va)),
        (TLBI_VAAE1IS, by_address(0, va)),
        (TLBI_ASIDE1IS, asid << 48),
        (TLBI_VMALLE1IS, 0),
        (TLBI_RVAE1IS, by_range(form, asid, va)),
    ]
}

/// Changes an entry of ARM's tables, with the TLBI for it.
fn set(t: &Test, b: &mut Bench, entry: u64, value: u64, (tlbi, operand): (u32, u64)) {
    let registers = [(2, value), (4, t.form.all(entry)), (5, operand)];
    t.kernel(b, &change(tlbi), &registers);
}

/// Says that the `count` pages from `va` on have changed, by one TLBI for each.
fn forget_pages(t: &Test, b: &mut Bench, asid: u64, va: u64, count: u64) {
    let program = [
        DSB_ISH,
        TLBI_VAE1IS | 5,
        add(5, 5, 1 << (t.form.page - 12)),
        sub(0, 0, 1),
        cbnz(0, -3),
        DSB_ISH,
        ISB,
        svc(WELL),
    ];
    t.kernel(b, &program, &[(0, count), (5, by_address(asid, va))]);
}

/// One vCPU gives an address page after page. All others store to it without end, each to words of its
/// own. A page that has been replaced belongs to the first vCPU again, which writes something else to
/// it and looks for a while whether it stays.
pub(super) fn reused_pages(t: &Test, b: &mut Bench) {
    const MINE: u64 = 0x5ea1_5ea1_5ea1_5ea1;
    /// Bytes for the stores of each vCPU.
    const EACH: u64 = 64;
    let form = t.form;
    let cpus = u64::from(start::boot().cpus);
    let stop = shared();
    // Three, in turn: so each is looked at again before it is mapped again.
    let page = |n: u64| ram(80 * MIB) + n % 3 * form.size();
    let words = |n: u64| {
        let cpus = (1..cpus).flat_map(|cpu| [cpu * EACH, cpu * EACH + 8]);
        cpus.map(move |offset| at(page(n) + offset))
    };
    let still_mine = |n: u64| {
        for word in words(n) {
            let found = word.load(SeqCst);
            assert!(found == MINE, "store {found} went to a page after its DSB");
        }
    };
    assert!(cpus * EACH <= form.size());
    let high_va = form.all(49 << 30);
    let low = for_all(form, ASID, LOW).map(|tlbi| (LOW, tlbi));
    let high = for_all(form, 0, high_va).map(|tlbi| (high_va, tlbi));
    for (va, tlbi) in low.into_iter().chain(high) {
        if va != LOW && tlbi.0 == TLBI_ASIDE1IS {
            continue; // The high half's pages are no space's own.
        }
        meet();
        let first = b.number == 0;
        let root = common_tables(0);
        let mut entry = 0;
        if first {
            let mut low = Tables::new(form, root);
            entry = if va == LOW {
                low.entry(va, form.page)
            } else {
                t.high_entry(va)
            };
            at(stop).store(0, SeqCst);
            for n in 0..3 {
                words(n).for_each(|word| word.store(MINE, SeqCst));
            }
        }
        let asid = if va == LOW { ASID } else { t.asid(b, 2) };
        t.space(b, asid, root);
        let rights = if va == LOW { USER | NOT_GLOBAL } else { USER };
        let value = |n| form.value(page(n), form.page, rights);
        if first {
            set(t, b, entry, value(0), (TLBI_VMALLE1IS, 0));
        }
        meet();
        if !first {
            let program = [
                add(1, 1, 1),
                str(1, 10, 0),
                str(1, 10, 8),
                ldr(7, 6, 0),
                cbz(7, -4),
                svc(WELL),
            ];
            let pc = t.program(b, 0, &program);
            let own = va + u64::from(b.number) * EACH;
            b.run(pc, &[(1, 0), (6, form.code(stop)), (10, own)]);
            continue;
        }
        for n in 1..=rounds(40) {
            // Someone uses the old page, if there is anyone.
            while cpus > 1 && words(n - 1).all(|word| word.load(SeqCst) == MINE) {
                core::hint::spin_loop();
            }
            still_mine(n);
            // The page is written right behind the DSB: a store that comes later than it should stays.
            let (tlbi, operand) = tlbi;
            let program = [
                str(2, 4, 0),
                DSB_ISH,
                tlbi | 5,
                DSB_ISH,
                str(9, 8, 0),
                str(9, 8, 8),
                add(8, 8, EACH as u32),
                sub(0, 0, 1),
                cbnz(0, -4),
                svc(WELL),
            ];
            let registers = [
                (0, cpus),
                (2, value(n)),
                (4, form.all(entry)),
                (5, operand),
                (8, form.all(page(n - 1))),
                (9, MINE),
            ];
            t.kernel(b, &program, &registers);
            let end = x86::rdtsc() + start::boot().tsc_hz / 100_000;
            while x86::rdtsc() < end {
                still_mine(n - 1);
            }
        }
        at(stop).store(1, SeqCst);
    }
}

/// One vCPU puts another page of code in the place of the one that all others are in, each in a loop inside one unit, which only an
/// interrupt ends. Each page's code counts in a word of its own. Behind the DSB the old one goes on by one at most, for an instruction
/// that had begun, however late the host lets the vCPU go on: it may have had no CPU at the DSB.
///
/// It fails if a vCPU without a CPU gets no interrupt. It proves nothing of the wait for those that have one, nor of what comes between the
/// interrupt and the look at who has no CPU: with a DSB that waits for nobody it passes, where KVM does the sending. A CPU that sends by itself
/// may tell more.
pub(super) fn left_code(t: &Test, b: &mut Bench) {
    /// How many words of 8 bytes lie between two of a vCPU's.
    const APART: u64 = 8;
    let form = t.form;
    let cpus = u64::from(start::boot().cpus);
    let stop = shared();
    let seen_at = stop + 1024;
    let page = |n: u64| ram(80 * MIB) + n % 3 * form.size();
    let own_words = |cpu: u64| own(cpu as u32) + 8 * cache::PAGE;
    let word = |n: u64, cpu: u64| own_words(cpu) + n % 3 * APART * 8;
    let rights = USER | READ_ONLY | NOT_GLOBAL;
    let value = |n| form.value(page(n), form.page, rights);
    let first = b.number == 0;
    for (tlbi, operand) in for_all(form, ASID, LOW) {
        meet();
        let mut entry = 0;
        if first {
            entry = Tables::new(form, common_tables(0)).entry(LOW, form.page);
            at(stop).store(0, SeqCst);
            for n in 0..3 {
                let words = [
                    add(1, 1, 1),
                    str(1, 10, (n * APART * 8) as u32),
                    ldr(7, 6, 0),
                    cbz(7, -3),
                    svc(WELL),
                ];
                load(page(n), &words);
                (1..cpus).for_each(|cpu| at(word(n, cpu)).store(0, SeqCst));
            }
            t.space(b, ASID, common_tables(0));
            set(t, b, entry, value(0), (TLBI_VMALLE1IS, 0));
        }
        meet();
        if !first {
            t.space(b, ASID, common_tables(0));
            let counts = form.free(own_words(b.number.into()), b.el);
            b.run(LOW, &[(1, 0), (6, form.code(stop)), (10, counts)]);
            continue;
        }
        let mut before = [0; abi::MAX_CPUS as usize];
        for n in 1..=rounds(100) {
            let mut seen = [0; abi::MAX_CPUS as usize];
            for cpu in 1..cpus {
                // By now the code of the last round is over, and this vCPU has a CPU.
                while at(word(n - 1, cpu)).load(SeqCst) == before[cpu as usize] {
                    core::hint::spin_loop();
                }
                before[cpu as usize] = at(word(n, cpu)).load(SeqCst);
            }
            // The words are read right behind the DSB.
            let program = [
                str(2, 4, 0),
                DSB_ISH,
                tlbi | 5,
                DSB_ISH,
                ldr(9, 8, 0),
                str(9, 11, 0),
                add_high(8, 8, 256),
                add(11, 11, 8),
                sub(0, 0, 1),
                cbnz(0, -5),
                svc(WELL),
            ];
            let registers = [
                (0, cpus - 1),
                (2, value(n)),
                (4, form.all(entry)),
                (5, operand),
                (8, form.all(word(n - 1, 1))),
                (11, form.all(seen_at + 8)),
            ];
            t.kernel(b, &program, &registers);
            for cpu in 1..cpus {
                let seen = &mut seen[cpu as usize];
                *seen = at(seen_at + cpu * 8).load(SeqCst);
                loop {
                    let goes_on = at(word(n, cpu)).load(SeqCst) != before[cpu as usize];
                    let now = at(word(n - 1, cpu)).load(SeqCst);
                    assert!(
                        now <= *seen + 1,
                        "old code of vCPU {cpu} went on from {seen} to {now} behind the DSB"
                    );
                    if goes_on {
                        break;
                    }
                    core::hint::spin_loop();
                }
            }
        }
        at(stop).store(1, SeqCst);
    }
}

/// A space that no other vCPU is in when one changes it is another when they enter it again: after one
/// TLBI, or after more than anybody takes note of.
pub(super) fn left_spaces(t: &Test, b: &mut Bench) {
    let form = t.form;
    let looks = t.program(b, 1, &LOOK);
    let rights = USER | READ_ONLY | NOT_GLOBAL;
    let value = |n| form.value(form.page(n), form.page, rights);
    let mut own = Tables::new(form, own_tables(b.number));
    own.map(LOW, form.page(9), form.size(), form.page, rights);
    let once = for_all(form, ASID, LOW).map(|tlbi| (tlbi, 0));
    let often = [((TLBI_VAE1IS, by_address(ASID, LOW)), 5000)];
    for (tlbi, more) in once.into_iter().chain(often) {
        meet();
        let first = b.number == 0;
        let mut entry = 0;
        if first {
            entry = Tables::new(form, common_tables(0)).entry(LOW, form.page);
            set(t, b, entry, value(1), (TLBI_VMALLE1IS, 0));
        }
        meet();
        t.space(b, ASID, common_tables(0));
        look(b, looks, LOW, 1);
        t.space(b, t.asid(b, 0), own.root);
        look(b, looks, LOW, 9);
        meet();
        if first {
            set(t, b, entry, value(2), tlbi);
            if more > 0 {
                let program = [
                    TLBI_VAE1IS | 5,
                    sub(0, 0, 1),
                    cbnz(0, -2),
                    DSB_ISH,
                    svc(WELL),
                ];
                let elsewhere = by_address(ASID, LOW + 64 * MIB);
                t.kernel(b, &program, &[(0, more), (5, elsewhere)]);
            }
        }
        meet();
        t.space(b, ASID, common_tables(0));
        look(b, looks, LOW, 2);
    }
}

/// An ASID is given to other tables once a TLBI has ended its old use, and later to the first ones.
pub(super) fn reused_asid(t: &Test, b: &mut Bench) {
    let form = t.form;
    let looks = t.program(b, 1, &LOOK);
    let value = |n| form.value(form.page(n), form.page, USER | READ_ONLY | NOT_GLOBAL);
    let first = b.number == 0;
    let end = (TLBI_ASIDE1IS, ASID << 48);
    let mut entries = [0; 2];
    meet();
    if first {
        for (n, entry) in (0..).zip(&mut entries) {
            *entry = Tables::new(form, common_tables(n)).entry(LOW, form.page);
        }
        set(t, b, entries[0], value(0), (TLBI_VMALLE1IS, 0));
    }
    for n in 0..rounds(20) {
        let [now, next] = [n % 2, (n + 1) % 2];
        meet();
        t.space(b, ASID, common_tables(now));
        look(b, looks, LOW, n);
        meet();
        if first {
            at(entries[next as usize]).store(value(n + 1), SeqCst);
            set(t, b, entries[now as usize], 0, end);
        }
    }
}

/// What a mapping says of whom it is for, and an ASID that a `TLBI` for it may name: the program's own, or if it is for all
/// any, as one that nobody has.
fn whose(t: &Test, b: &Bench) -> [(u64, u64); 2] {
    [(NOT_GLOBAL, t.asid(b, 0)), (0, t.asid(b, 1))]
}

/// A run of pages that say that they are one mapping, then pages by themselves in its place, some the same as before, and back.
/// Of a run any address will do for a `TLBI`.
pub(super) fn runs(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let looks = t.program(b, 1, &LOOK);
    let crosses = t.program(b, 3, &[blr(10), svc(WELL)]);
    let count = if form.page == 12 { 16 } else { 128 };
    let aligned = |n: &u64| form.page(*n).is_multiple_of(count * form.size());
    let start = (0..PAGES).find(aligned).unwrap_or(PAGES);
    assert!(start + count <= PAGES);
    let mut low = Tables::new(form, own_tables(b.number));
    let entry = low.entry(LOW, form.page);
    t.space(b, asid, low.root);
    let turns = whose(t, b).into_iter().flat_map(|whose| [whose; 4]);
    for ((global, named), round) in turns.zip((0..4).cycle()) {
        let rights = USER | READ_ONLY | global;
        let run = round % 2 == 0;
        let page = |n: u64| {
            if run || n % 4 == round / 2 {
                start + n
            } else {
                (n * 3 + round) % PAGES
            }
        };
        for n in 0..count {
            let one = if run { CONTIGUOUS } else { 0 };
            let value = form.value(form.page(page(n)), form.page, rights | one);
            at(entry + n * 8).store(value, SeqCst);
        }
        for n in (0..count).rev().step_by(5).chain(0..count) {
            look(b, looks, LOW + n * form.size(), page(n));
        }
        for n in 1..count {
            b.run(crosses, &[(10, LOW + n * form.size() - 4), (1, !0)]);
            assert_eq!(b.vcpu.cpu.x[1], page(n), "from the page before {n}");
        }
        for n in 0..count {
            at(entry + n * 8).store(0, SeqCst);
        }
        if run {
            forget_pages(t, b, named, LOW + 7 * form.size(), 1);
        } else {
            forget_pages(t, b, named, LOW, count);
        }
    }
}

/// A block becomes a table of pages and a block again, with nothing mapped in between or at once.
pub(super) fn split_blocks(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let looks = t.program(b, 1, &LOOK);
    let size = 1 << form.block();
    let start = LOW & !(size - 1);
    let (other, last) = (5 * form.size(), size - form.size());
    let mut low = Tables::new(form, own_tables(b.number));
    let link = low.entry(start, form.block());
    let pages = low.table();
    t.space(b, asid, low.root);
    for (global, named_asid) in whose(t, b) {
        let rights = USER | READ_ONLY | global;
        for n in 0..size / form.size() {
            let offset = n * form.size();
            let pa = if offset == other {
                form.page(50)
            } else {
                block(0) + offset
            };
            at(pages + n * 8).store(form.value(pa, form.page, rights), SeqCst);
        }
        let as_block = form.value(block(1), form.block(), rights);
        let everything = (TLBI_VMALLE1IS, 0);
        for (named, at_once) in [
            (0, false),
            (other, false),
            (last, false),
            (0, true),
            (last, true),
        ] {
            let one = (TLBI_VAE1IS, by_address(named_asid, start + named));
            for (value, here) in [(as_block, [1, 1, 1]), (pages | TABLE, [0, 50, 0])] {
                if at_once {
                    set(t, b, link, value, everything);
                } else {
                    // From a table, each of its pages must go; of a block, any address will do.
                    set(
                        t,
                        b,
                        link,
                        0,
                        if value == as_block { everything } else { one },
                    );
                    at(link).store(value, SeqCst);
                }
                for (offset, page) in [last, other, 0].into_iter().zip(here) {
                    look(b, looks, start + offset, page);
                }
            }
        }
        set(t, b, link, 0, everything);
    }
}

/// Whether an access of `word`, by X0, goes through.
fn allowed(t: &Test, b: &mut Bench, word: u32, va: u64) -> bool {
    let pc = t.program(b, 0, &[ISB, word, svc(WELL)]);
    assert_eq!(b.start(pc, &[(0, va), (2, 0)]), Stopped::Left);
    let stopped = b.vcpu.cpu.pc - pc;
    assert!(stopped == 4 || stopped == 8, "stopped {stopped} bytes on");
    stopped == 8
}

/// The access flag and rights go and come back, for the vCPU that changes them.
pub(super) fn rights(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let mut low = Tables::new(form, own_tables(b.number));
    let entry = low.entry(LOW, form.page);
    t.space(b, asid, low.root);
    let open = form.value(
        own(b.number) + 8 * cache::PAGE,
        form.page,
        USER | NOT_GLOBAL,
    );
    let el1 = b.el == El::El1;
    for (value, tell, reads, writes) in [
        (open, true, true, true),
        (open & !FLAG, true, false, false),
        // Whoever sets the flag need not say so.
        (open, false, true, true),
        (open | READ_ONLY, true, true, false),
        (open, true, true, true),
        // For EL1 alone, which the monitor does by hand.
        (open & !USER, true, el1, el1),
        (open, true, true, true),
        (0, true, false, false),
    ] {
        if tell {
            set(t, b, entry, value, (TLBI_VAE1IS, by_address(asid, LOW)));
        } else {
            at(entry).store(value, SeqCst);
        }
        assert_eq!(allowed(t, b, ldr(2, 0, 8), LOW), reads, "{value:#x}");
        assert_eq!(allowed(t, b, str(2, 0, 8), LOW), writes, "{value:#x}");
    }
}

/// One vCPU takes the right to write from a page that all others store to. After its DSB nothing there
/// changes any more, and each of the others has been stopped at its store.
pub(super) fn rights_from_afar(t: &Test, b: &mut Bench) {
    let form = t.form;
    let first = b.number == 0;
    let cpus = u64::from(start::boot().cpus);
    let page = ram(80 * MIB);
    let words = || (1..cpus).map(|cpu| at(page + cpu * 64));
    let open = form.value(page, form.page, USER | NOT_GLOBAL);
    for (n, tlbi) in for_all(form, ASID, LOW).into_iter().enumerate() {
        // Read only, or not even that by its access flag.
        let taken = if n % 2 == 0 {
            open | READ_ONLY
        } else {
            open & !FLAG
        };
        meet();
        let mut entry = 0;
        if first {
            entry = Tables::new(form, common_tables(0)).entry(LOW, form.page);
            words().for_each(|word| word.store(0, SeqCst));
            set(t, b, entry, open, (TLBI_VMALLE1IS, 0));
        }
        meet();
        t.space(b, ASID, common_tables(0));
        if first {
            for word in words() {
                while word.load(SeqCst) == 0 {
                    core::hint::spin_loop();
                }
            }
            set(t, b, entry, taken, tlbi);
            for word in words() {
                let last = word.load(SeqCst);
                let end = x86::rdtsc() + start::boot().tsc_hz / 100_000;
                while x86::rdtsc() < end {
                    assert_eq!(word.load(SeqCst), last, "a store after the DSB");
                }
            }
        } else {
            let pc = t.program(b, 0, &[ISB, add(1, 1, 1), str(1, 10, 0), cbnz(1, -2)]);
            let own = LOW + u64::from(b.number) * 64;
            assert_eq!(b.start(pc, &[(1, 0), (10, own)]), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 8);
        }
    }
}

/// The sleepers of [`devices_memory`] are to be told right before their first sleep, and how many have come there.
static IS_EARLY: AtomicBool = AtomicBool::new(false);
static THERE: AtomicU64 = AtomicU64::new(0);

/// For the vCPU of a program without an ARM kernel that comes to a `wfi`. Interrupts are off, but come in here if the test wants that.
pub(crate) fn a_sleep_begins() {
    if IS_EARLY.load(SeqCst) {
        THERE.fetch_add(1, SeqCst);
        while IS_EARLY.load(SeqCst) {
            x86::interrupts_for_a_moment();
        }
        x86::interrupts_for_a_moment();
    }
}

/// Memory that a device has is mapped only where the VMM says so, and until it says otherwise: then whoever sleeps and
/// whoever is in the middle of a loop finds what ARM's tables have, before its next access.
pub(super) fn devices_memory(t: &Test, b: &mut Bench) {
    for is_early in [false, true] {
        meet();
        IS_EARLY.store(is_early, SeqCst);
        meet();
        comes_and_goes(t, b);
    }
}

fn comes_and_goes(t: &Test, b: &mut Bench) {
    let form = t.form;
    let first = b.number == 0;
    let cpus = u64::from(start::boot().cpus);
    let page = ram(80 * MIB);
    let words = || (1..cpus).map(|cpu| at(page + cpu * 64));
    let tell = |span: [u64; 2]| {
        let shared = log::shared();
        for (word, value) in shared.plain[3].iter().zip(span) {
            word.store(value, SeqCst);
        }
        shared.plain_changes.fetch_add(1, SeqCst);
        apic::send_others(abi::VECTOR);
        apic::send(0, abi::VECTOR);
    };
    // An interrupt that comes later than it is wanted would have the program walk ARM's tables again, in the middle of what is looked at here.
    let heard = taken(abi::VECTOR);
    let hears = |times: u64| {
        while taken(abi::VECTOR) - heard < times {
            x86::interrupts_for_a_moment();
        }
    };
    let mut entry = 0;
    let open = form.value(page, form.page, USER | NOT_GLOBAL | DEVICE);
    meet();
    if first {
        entry = Tables::new(form, common_tables(0)).entry(LOW, form.page);
        set(t, b, entry, open, (TLBI_VMALLE1IS, 0));
        words().for_each(|word| word.store(0, SeqCst));
    }
    meet();
    t.space(b, ASID, common_tables(0));
    let own = LOW + u64::from(b.number) * 64;
    // Nobody says when an entry goes, and by hand each access sees that at once.
    for reached in [true, false] {
        meet();
        assert_eq!(allowed(t, b, ldr(2, 0, 8), own), reached);
        meet();
        if first {
            at(entry).store(if reached { 0 } else { open }, SeqCst);
        }
    }
    if first {
        tell([page, 64 << 10]);
    }
    hears(1);
    meet();
    if !first {
        let sleeps = b.number % 2 == 1;
        let program = if sleeps {
            // Any interrupt wakes it.
            [ISB, str(1, 10, 0), WFI, branch(-2)]
        } else {
            [ISB, str(1, 10, 0), add(1, 1, 1), branch(-2)]
        };
        let pc = t.program(b, 0, &program);
        assert_eq!(b.start(pc, &[(1, 1), (10, own)]), Stopped::Left);
        assert_eq!(b.vcpu.cpu.pc, pc + 4);
        return hears(2);
    }
    let come_by = |more: u64| {
        for (cpu, word) in (1..).zip(words()) {
            let last = word.load(SeqCst);
            while word.load(SeqCst) == 0 || cpu % 2 == 0 && word.load(SeqCst) < last + more {
                core::hint::spin_loop();
            }
        }
    };
    come_by(1);
    assert!(allowed(t, b, ldr(2, 0, 8), own));
    // The x86 tables have it now, and need not follow before a TLBI.
    at(entry).store(0, SeqCst);
    come_by(1000);
    assert!(allowed(t, b, ldr(2, 0, 8), own));
    if IS_EARLY.load(SeqCst) {
        while THERE.load(SeqCst) != cpus / 2 {
            core::hint::spin_loop();
        }
    } else {
        // One interrupt is to wake them out of a sleep, and mostly does: a vCPU that naps for a lock counts as asleep too.
        for cpu in (1..cpus as usize).step_by(2) {
            while !patience::is_asleep(cpu) {
                core::hint::spin_loop();
            }
        }
    }
    tell([0; 2]);
    THERE.store(0, SeqCst);
    IS_EARLY.store(false, SeqCst);
    hears(2);
    assert!(!allowed(t, b, ldr(2, 0, 8), own));
}
