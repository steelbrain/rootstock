//! ARM programs under ARM page tables: address spaces, mappings that change while others use them, and
//! each way to say so.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use a64::SysReg;
use mmu::{Regime, Registers};
use runtime::{Access, Host, Memory, Stopped, Undone};

use super::arm::*;
use super::programs::{self, Bench, FLAGS, SERIAL, WELL, WRONG, load, own, shared};
use super::{end, meet, rounds, sharing};
use crate::vcpus::El;
use crate::{apic, guest, host, log, patience, percpu, start, x86};

pub(super) const MIB: u64 = 1 << 20;

// An entry of the ARM tables: what is not said is that EL1 alone reads and writes, and anyone runs.
const BLOCK: u64 = 1;
pub(super) const TABLE: u64 = 3;
/// Of the memory attributes, those in MAIR_EL1's second byte: a device's.
pub(super) const DEVICE: u64 = 1 << 2;
pub(super) const USER: u64 = 1 << 6;
pub(super) const READ_ONLY: u64 = 1 << 7;
pub(super) const NOT_GLOBAL: u64 = 1 << 11;
const NO_RUN: u64 = 3 << 53;
/// The access flag.
pub(super) const FLAG: u64 = 1 << 10;
/// Shared between CPUs, and touched before.
const ALWAYS: u64 = 3 << 8 | FLAG;

/// How many pages there are to map in turn. Page `n` begins with a function that returns `n` in X1, and
/// has `n` at [`DATA`].
pub(super) const PAGES: u64 = 200;
const DATA: u32 = 64;
/// Where the tests map them, in the low half.
pub(super) const LOW: u64 = 0x12_3400_0000;

/// A form of ARM page tables: bits of a page, and of the addresses of one half.
#[derive(Clone, Copy, Debug)]
pub(super) struct Form {
    pub(super) page: u32,
    width: u32,
}

/// Linux's most common one, and macOS's.
const FORMS: [Form; 2] = [
    Form {
        page: 12,
        width: 39,
    },
    Form {
        page: 14,
        width: 47,
    },
];

impl Form {
    pub(super) fn size(self) -> u64 {
        1 << self.page
    }

    /// A mapping of the level above pages: 2 MiB or 32 MiB.
    pub(super) fn block(self) -> u32 {
        2 * self.page - 3
    }

    /// Where the high half has all of the RAM, for EL1.
    pub(super) fn all(self, pa: u64) -> u64 {
        (!0 << self.width) + pa
    }

    /// Where it has the first 72 MiB to run at both levels, and to read.
    pub(super) fn code(self, pa: u64) -> u64 {
        self.all(pa) + (64 << 30)
    }

    /// Where it has them to read, write and run, for `el`.
    pub(super) fn free(self, pa: u64, el: El) -> u64 {
        self.code(pa) + ((1 + el as u64) << 32)
    }

    /// What an entry holds.
    pub(super) fn value(self, pa: u64, bits: u32, rights: u64) -> u64 {
        let kind = if bits == self.page { TABLE } else { BLOCK };
        pa | kind | ALWAYS | rights
    }

    /// The physical address of page `n`.
    pub(super) fn page(self, n: u64) -> u64 {
        shared() + MIB + n * self.size()
    }
}

pub(super) fn ram(offset: u64) -> u64 {
    start::boot().ram.at + offset
}

pub(super) fn at(pa: u64) -> &'static AtomicU64 {
    let at = guest::ram(pa).unwrap_or_else(|| log::crash(format_args!("{pa:#x} is no RAM")));
    // SAFETY: eight bytes of the ARM system's memory, which all accesses take at once.
    unsafe { AtomicU64::from_ptr(at.cast()) }
}

/// ARM tables under construction, in memory from `next` on.
pub(super) struct Tables {
    form: Form,
    pub(super) root: u64,
    next: u64,
}

impl Tables {
    pub(super) fn new(form: Form, start: u64) -> Tables {
        let mut tables = Tables {
            form,
            root: start,
            next: start,
        };
        tables.root = tables.table();
        tables
    }

    pub(super) fn table(&mut self) -> u64 {
        let table = self.next;
        self.next += self.form.size();
        for word in (table..self.next).step_by(8) {
            at(word).store(0, SeqCst);
        }
        table
    }

    /// The physical address of the entry for `va` that maps `1 << bits` bytes, with the tables above it.
    pub(super) fn entry(&mut self, va: u64, bits: u32) -> u64 {
        let (page, stride) = (self.form.page, self.form.page - 3);
        let levels = (self.form.width - page).div_ceil(stride);
        let mut shift = page + (levels - 1) * stride;
        let mut table = self.root;
        let mut width = self.form.width;
        loop {
            let entry = table + (va >> shift & ((1 << (width - shift)) - 1)) * 8;
            if shift == bits {
                return entry;
            }
            if at(entry).load(SeqCst) == 0 {
                let new = self.table();
                at(entry).store(new | TABLE, SeqCst);
            }
            table = at(entry).load(SeqCst) & 0xffff_ffff_f000;
            (width, shift) = (shift, shift - stride);
        }
    }

    pub(super) fn map(&mut self, va: u64, pa: u64, len: u64, bits: u32, rights: u64) {
        for offset in (0..len).step_by(1 << bits) {
            let entry = self.entry(va + offset, bits);
            at(entry).store(self.form.value(pa + offset, bits, rights), SeqCst);
        }
    }
}

/// The registers for these tables.
fn registers(form: Form, asid: u64, low: u64, high: u64) -> Registers {
    let size = u64::from(64 - form.width);
    let (low_page, high_page) = if form.page == 12 { (0, 2) } else { (2, 1) };
    Registers {
        sctlr: 1,
        tcr: size | size << 16 | low_page << 14 | high_page << 30 | 5 << 32 | 1 << 36,
        ttbr0: asid << 48 | low,
        ttbr1: high,
        mair: 0xff,
        ..host::reset()
    }
}

/// The high half, which all vCPUs share: the first makes it.
fn make_high(form: Form) -> u64 {
    let mut high = Tables::new(form, ram(72 * MIB));
    let all = start::boot().ram;
    let first = ram(0);
    high.map(form.all(all.at), all.at, all.len, form.block(), NO_RUN);
    for (va, rights) in [
        (form.code(first), USER | READ_ONLY),
        (form.free(first, El::El0), USER),
        (form.free(first, El::El1), 0),
    ] {
        high.map(va, first, 72 * MIB, form.page, rights);
    }
    // The last page there is, for `copies`.
    high.map(
        form.size().wrapping_neg(),
        first,
        form.size(),
        form.page,
        NO_RUN,
    );
    assert!(high.next <= ram(74 * MIB), "the tables run into others");
    let number = |page: u64, n: u64| {
        load(page, &[movz(1, n as u32, 0), RET]);
        // From its last word on to the next page.
        load(page + form.size() - 4, &[NOP]);
        at(page + u64::from(DATA)).store(n, SeqCst);
    };
    for n in 0..PAGES {
        number(form.page(n), n);
    }
    for n in 0..2 {
        for part in [0, 5 * form.size(), (1 << form.block()) - form.size()] {
            number(block(n) + part, n);
        }
    }
    high.root
}

/// 4 MiB for the tables of one vCPU's low half.
pub(super) fn own_tables(number: u32) -> u64 {
    ram((256 + 4 * u64::from(number)) * MIB)
}

pub(super) struct Test {
    pub(super) form: Form,
    high: u64,
}

/// Code that a `dsb` has ended, while each vCPU has a CPU or while they share one.
pub(super) fn left(number: u32) -> ! {
    let mut b = Bench::new(number);
    let t = Test::new(number, FORMS[1]);
    for el in [El::El0, El::El1] {
        b.el = el;
        sharing::left_code(&t, &mut b);
    }
    b.host.translate(b.vcpu, &host::reset());
    meet();
    if number == 0 {
        let left = patience::LEFT.load(SeqCst);
        log::log!("{left} times a DSB left a vCPU without a CPU behind");
    }
    end(number)
}

pub(super) fn run(number: u32) -> ! {
    let mut b = Bench::new(number);
    for form in FORMS {
        let t = Test::new(number, form);
        // Many vCPUs take turns on fewer CPUs, so each level gets one form of tables there.
        let many = start::boot().cpus > 4;
        for el in [El::El0, El::El1] {
            if many && (el == El::El0) != (form.page == FORMS[0].page) {
                continue;
            }
            b.el = el;
            for (name, test) in [
                ("refusals", refusals as fn(&Test, &mut Bench)),
                ("other registers", other_registers),
                ("a kernel's copies", copies),
                ("cleaning", cleaning),
                ("switches", switches),
                ("tags", tags),
                ("spaces", spaces),
                ("two spaces", two_spaces),
                ("own mappings", own_mappings),
                ("blocks", blocks),
                ("many tables", many_tables),
                ("shared mappings", shared_mappings),
                ("reused pages", sharing::reused_pages),
                ("spaces changed by others", sharing::left_spaces),
                ("a reused ASID", sharing::reused_asid),
                ("contiguous runs", sharing::runs),
                ("blocks and pages in turn", sharing::split_blocks),
                ("rights", sharing::rights),
                ("rights taken by others", sharing::rights_from_afar),
                ("a device's memory", sharing::devices_memory),
                ("programs", the_programs),
            ] {
                meet();
                if number == 0 {
                    log::log!("{form:?}, {el:?}: {name}");
                }
                test(&t, &mut b);
            }
        }
        b.host.translate(b.vcpu, &host::reset());
    }
    end(number)
}

impl Test {
    /// Every vCPU calls this at once.
    fn new(number: u32, form: Form) -> Test {
        static HIGH: AtomicU64 = AtomicU64::new(0);
        meet();
        if number == 0 {
            HIGH.store(make_high(form), SeqCst);
        }
        meet();
        Test {
            form,
            high: HIGH.load(SeqCst),
        }
    }

    /// Uses the tables `low`, for the address space `asid`.
    pub(super) fn space(&self, b: &mut Bench, asid: u64, low: u64) {
        b.host
            .translate(b.vcpu, &registers(self.form, asid, low, self.high));
    }

    /// An ASID of this vCPU's own.
    pub(super) fn asid(&self, b: &Bench, n: u64) -> u64 {
        1 + u64::from(b.number) * 256 + n
    }

    /// Writes a program into one of a few places of this vCPU's own memory. Gives where to run it.
    pub(super) fn program(&self, b: &Bench, place: u64, words: &[u32]) -> u64 {
        let pa = own(b.number) + place * cache::PAGE;
        load(pa, words);
        self.form.code(pa)
    }

    /// The entry for a page of the high half at `va`, beyond what the tests here map.
    pub(super) fn high_entry(&self, va: u64) -> u64 {
        let mut high = Tables {
            form: self.form,
            root: self.high,
            next: ram(73 * MIB) + MIB / 2,
        };
        high.entry(va, self.form.page)
    }

    /// Runs code of EL1.
    pub(super) fn kernel(&self, b: &mut Bench, words: &[u32], registers: &[(usize, u64)]) {
        let el = core::mem::replace(&mut b.el, El::El1);
        let pc = self.program(b, 2, words);
        // Every other one by the ways that come back into the unit, as a `TLBI` has one.
        b.is_short = !b.is_short;
        let way = &percpu::me().way;
        way.take_short(b.is_short);
        b.run(pc, registers);
        way.take_short(false);
        b.el = el;
    }
}

/// What a TLBI by address has in its register.
pub(super) fn by_address(asid: u64, va: u64) -> u64 {
    asid << 48 | va >> 12 & ((1 << 44) - 1)
}

/// The same for a range of two pages.
pub(super) fn by_range(form: Form, asid: u64, va: u64) -> u64 {
    let page = u64::from(form.page / 2 - 5);
    asid << 48 | page << 46 | va >> form.page & ((1 << 37) - 1)
}

/// What a mapping does not allow stops the program at that access, and is refused to the monitor's own.
fn refusals(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let mut low = Tables::new(form, own_tables(b.number));
    let size = form.size();
    for (n, pa, rights) in [
        (0, form.page(0), USER | NOT_GLOBAL),
        (1, form.page(1), USER | READ_ONLY | NOT_GLOBAL),
        (3, form.page(4), NOT_GLOBAL),
        (4, SERIAL, USER | READ_ONLY | NOT_GLOBAL | DEVICE),
        (5, form.page(1), USER | READ_ONLY | NOT_GLOBAL),
    ] {
        low.map(LOW + n * size, pa, size, form.page, rights);
    }
    t.space(b, asid, low.root);
    let kernel = form.all(form.page(3));
    let el1 = b.el == El::El1;
    if el1 {
        let new = t.asid(b, 4);
        t.kernel(b, &[TLBI_ASIDE1 | 5, svc(WELL)], &[(5, new << 48)]);
        // LDTR alone may read a page of a program, also as the first one ever to do so.
        b.vcpu.private.pan = 1;
        let pc = t.program(b, 0, &[ISB, ldtr(2, 0, 8), ldr(2, 0, 8), svc(WELL)]);
        assert_eq!(b.start(pc, &[(0, LOW + 5 * size)]), Stopped::Left);
        assert_eq!(b.vcpu.cpu.pc, pc + 8);
        // The kernel's own page is in new tables like any other, until LDTR comes, which never gets it.
        t.space(b, new, low.root);
        for (word, allowed, low_end) in [
            (ldr(2, 0, 8), true, 0),
            (str(2, 0, 8), true, 0),
            (ldtr(2, 0, 8), false, 0),
            (sttr(2, 0, 8), false, 1 << 47),
            (ldtr(2, 0, 8), false, 1 << 47),
            (ldr(2, 0, 8), true, 1 << 47),
        ] {
            let pc = t.program(b, 0, &[ISB, word, svc(WELL)]);
            let stopped = b.start(pc, &[(0, LOW + 3 * size), (2, 0)]);
            assert_eq!(stopped, Stopped::Left);
            let at = if allowed { 8 } else { 4 };
            let ended = (b.vcpu.cpu.pc, b.vcpu.private.low_end);
            assert_eq!(ended, (pc + at, low_end), "{word:#x}");
        }
        b.vcpu.private.pan = 0;
        t.space(b, asid, low.root);
    }
    // Whether each may be read, and written, and whether that goes for EL1 alone.
    for (va, read, write, kernels) in [
        (LOW, true, true, false),
        (LOW + size, true, false, false),
        (LOW + 2 * size, false, false, false),
        // The kernel's own in the low half: no x86 mapping stands for it, as LDTR has been used here.
        (LOW + 3 * size, true, true, true),
        (LOW + 4 * size, true, false, false),
        (kernel, true, true, true),
        (form.code(form.page(3)), true, false, false),
        // Between the halves, and in the high one where nothing is.
        (1 << 47, false, false, false),
        (1 << 63, false, false, false),
        (form.all(0), false, false, false),
    ] {
        // With EL0's rights, whatever PAN says.
        for (pan, word, allowed) in [
            (0, ldtr(2, 0, 8), read && !kernels),
            (1, ldtr(2, 0, 8), read && !kernels),
            (0, sttr(2, 0, 8), write && !kernels),
            (1, sttr(2, 0, 8), write && !kernels),
        ] {
            b.vcpu.private.pan = if el1 { pan } else { 0 };
            let pc = t.program(b, 0, &[ISB, word, svc(WELL)]);
            assert_eq!(b.start(pc, &[(0, va), (2, 0)]), Stopped::Left);
            let at = if allowed { 8 } else { 4 };
            assert_eq!(b.vcpu.cpu.pc, pc + at, "{word:#x} of {va:#x}, PAN {pan}");
        }
        b.vcpu.private.pan = 0;
        let (read, write) = (read && (el1 || !kernels), write && (el1 || !kernels));
        for (word, allowed) in [(ldr(2, 0, 8), read), (str(2, 0, 8), write)] {
            // The access is alone in its unit's row of three, so that it is clear where it stops.
            let pc = t.program(b, 0, &[ISB, word, svc(WELL)]);
            let stopped = b.start(pc, &[(0, va), (2, 0)]);
            assert_eq!(stopped, Stopped::Left);
            let at = if allowed { 8 } else { 4 };
            assert_eq!(b.vcpu.cpu.pc, pc + at, "{word:#x} of {va:#x}");
        }
        let mut bytes = [0; 8];
        let done = b.host.read(b.vcpu, va + 8, &mut bytes);
        assert_eq!(done, if read { Ok(()) } else { Err(va + 8) });
        // The translator may look at the same, but not at the device.
        let peeked = b.host.peek(b.vcpu, va + 8, &mut [0; 8]);
        assert_eq!(peeked, read && va != LOW + 4 * size, "{va:#x}");
        let done = b.host.write(b.vcpu, va + 8, &bytes);
        assert_eq!(done, if write { Ok(()) } else { Err(va + 8) });
        // It needs the right to write, though it may change nothing.
        let done = b.host.exchange(b.vcpu, va + 8, 8, 0, 0);
        let fault = Undone::Fault(Access {
            va: va + 8,
            write: true,
        });
        assert_eq!(done.err(), (!write).then_some(fault));
    }
    // A register of a device, and what the kernel wrote to its own page.
    // X17 is in the vCPU alone, so the instruction behind the load has it from where the load has left it.
    let program = [ldr_w(17, 0, FLAGS.0 as u32), add(5, 17, 1), svc(WELL)];
    let pc = t.program(b, 0, &program);
    b.run(pc, &[(0, LOW + 4 * size), (17, 0)]);
    let x = &b.vcpu.cpu.x;
    assert_eq!((x[17], x[5]), (FLAGS.1, FLAGS.1 + 1));
    if el1 {
        let place = 128 + b.number * 8;
        let pc = t.program(b, 0, &[str(2, 0, place), svc(WELL)]);
        b.run(pc, &[(0, LOW + 3 * size), (2, asid)]);
        let told = at(form.page(4) + u64::from(place));
        assert_eq!(told.load(SeqCst), asid);
        // An atomic and a pair of exclusives, beside those of other vCPUs. The store may fail, and does if the vCPU leaves its unit behind
        // the load. So it is asked again, as by any program.
        let program = [
            add(6, 0, place),
            ldadd(2, 3, 6),
            ldxr(4, 6),
            add(5, 4, 1),
            stxr(7, 5, 6),
            cbnz(7, -3),
            svc(WELL),
        ];
        let pc = t.program(b, 0, &program);
        b.run(pc, &[(0, LOW + 3 * size), (2, asid), (7, 1)]);
        let x = &b.vcpu.cpu.x;
        assert_eq!((x[3], x[4], x[7]), (asid, 2 * asid, 0));
        assert_eq!(told.load(SeqCst), 2 * asid + 1);
    }
    // Over the end of what may be read, and written.
    let mut bytes = [0; 16];
    let end = LOW + 2 * size;
    let done = b.host.read(b.vcpu, end - 8, &mut bytes);
    assert_eq!(done, Err(end));
    assert!(!b.host.peek(b.vcpu, end - 8, &mut bytes));
    let done = b.host.write(b.vcpu, LOW + size - 8, &bytes);
    assert_eq!(done, Err(LOW + size));
    let done = b.host.read(b.vcpu, LOW + size - 8, &mut bytes);
    assert_eq!(done, Ok(()));
    // From an odd address, of code, which nobody writes now; and over the end of a page.
    let code = form.code(form.page(3)) + 1;
    let (mut peeked, mut read) = ([0; 7], [0; 7]);
    assert!(b.host.peek(b.vcpu, code, &mut peeked));
    assert_eq!(b.host.read(b.vcpu, code, &mut read), Ok(()));
    assert_eq!(peeked, read);
    assert!(b.host.peek(b.vcpu, LOW + size - 3, &mut peeked));
    // The same tables, but the walks of the low half turned off (EPD0), and on again.
    let read = t.program(b, 0, &[ISB, ldr(2, 0, 8), svc(WELL)]);
    for off in [false, true, false] {
        let mut registers = registers(form, asid, low.root, t.high);
        registers.tcr |= u64::from(off) << 7;
        b.host.translate(b.vcpu, &registers);
        assert_eq!(b.start(read, &[(0, LOW)]), Stopped::Left);
        assert_eq!(b.vcpu.cpu.pc, read + if off { 4 } else { 8 });
    }
    if el1 {
        // PAN keeps EL1 from EL0's pages, and from no other.
        b.vcpu.private.pan = 1;
        for (va, at) in [(LOW, 4), (kernel, 8)] {
            let pc = t.program(b, 0, &[ISB, ldr(2, 0, 8), svc(WELL)]);
            assert_eq!(b.start(pc, &[(0, va)]), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + at);
        }
        b.vcpu.private.pan = 0;
    }
}

/// The same tables under the same ASID say something else as soon as TCR_EL1, MAIR_EL1 or SCTLR_EL1 does: nothing that was mapped stays. By
/// TTBR0_EL1 and TTBR1_EL1 alone it does, as those only choose among them.
fn other_registers(t: &Test, b: &mut Bench) {
    /// TCR_EL1.HPD0: the tables above the last one take nothing away.
    const FLAT: u64 = 1 << 41;
    /// An entry of theirs: nobody writes below it.
    const NO_WRITE_BELOW: u64 = 1 << 62;
    let (form, asid) = (t.form, t.asid(b, 0));
    let mut low = Tables::new(form, own_tables(b.number));
    let mine = own(b.number) + 4 * cache::PAGE;
    low.map(LOW, mine, form.size(), form.page, USER | NOT_GLOBAL);
    let above = low.entry(LOW, form.block());
    at(above).store(at(above).load(SeqCst) | NO_WRITE_BELOW, SeqCst);
    let first = registers(form, asid, low.root, t.high);
    let write = t.program(b, 0, &[ISB, str(2, 0, 8), svc(WELL)]);
    for flat in [true, false, true, false] {
        let tcr = first.tcr | if flat { FLAT } else { 0 };
        b.host.translate(b.vcpu, &Registers { tcr, ..first });
        assert_eq!(b.start(write, &[(0, LOW), (2, 0)]), Stopped::Left);
        let at = if flat { 8 } else { 4 };
        assert_eq!(b.vcpu.cpu.pc, write + at, "HPD0 {flat}");
    }
    let regime =
        |r: &Registers| Regime::new(r).unwrap_or_else(|why| log::crash(format_args!("{why:?}")));
    let keeps = |r: &Registers| host::keeps_mappings(&regime(&first), &regime(r));
    for (what, stays, other) in [
        (
            "TTBR0",
            true,
            Registers {
                ttbr0: first.ttbr0 ^ (1 << 48 | 1 << 20),
                ..first
            },
        ),
        (
            "TTBR1",
            true,
            Registers {
                ttbr1: first.ttbr1 ^ 1 << 20,
                ..first
            },
        ),
        (
            "the first size",
            false,
            Registers {
                tcr: first.tcr + 1,
                ..first
            },
        ),
        (
            "the second size",
            false,
            Registers {
                tcr: first.tcr + (1 << 16),
                ..first
            },
        ),
        (
            "no walks of the low half",
            false,
            Registers {
                tcr: first.tcr | 1 << 7,
                ..first
            },
        ),
        (
            "no walks of the high half",
            false,
            Registers {
                tcr: first.tcr | 1 << 23,
                ..first
            },
        ),
        (
            "another granule",
            false,
            Registers {
                tcr: first.tcr ^ 2 << 14,
                ..first
            },
        ),
        (
            "tags in the low half",
            false,
            Registers {
                tcr: first.tcr | 1 << 37,
                ..first
            },
        ),
        (
            "tags in the high half",
            false,
            Registers {
                tcr: first.tcr | 1 << 38,
                ..first
            },
        ),
        (
            "flat tables of the low half",
            false,
            Registers {
                tcr: first.tcr | FLAT,
                ..first
            },
        ),
        (
            "flat tables of the high half",
            false,
            Registers {
                tcr: first.tcr | 1 << 42,
                ..first
            },
        ),
        (
            "fewer physical addresses",
            false,
            Registers {
                tcr: first.tcr & !(7 << 32),
                ..first
            },
        ),
        (
            "MAIR",
            false,
            Registers {
                mair: first.mair ^ 0xff,
                ..first
            },
        ),
        (
            "another byte of MAIR",
            false,
            Registers {
                mair: first.mair ^ 0xff << 56,
                ..first
            },
        ),
        (
            "WXN",
            false,
            Registers {
                sctlr: first.sctlr | 1 << 19,
                ..first
            },
        ),
        ("the MMU off", false, Registers { sctlr: 0, ..first }),
    ] {
        assert_eq!(keeps(&other), stays, "{what}");
    }
}

/// DC does nothing, but only where there is something to do it to: it needs a mapping that EL1 may read, and
/// neither PAN nor a device is in its way.
fn cleaning(t: &Test, b: &mut Bench) {
    if b.el == El::El0 {
        return;
    }
    let (form, size) = (t.form, t.form.size());
    let mut low = Tables::new(form, own_tables(b.number));
    low.map(LOW, form.page(0), size, form.page, USER | NOT_GLOBAL);
    low.map(LOW + size, form.page(4), size, form.page, NOT_GLOBAL);
    low.map(LOW + 2 * size, SERIAL, size, form.page, NOT_GLOBAL | DEVICE);
    t.space(b, t.asid(b, 240), low.root);
    for pan in [0, 1] {
        for (va, there) in [
            (LOW, true),
            (LOW + size, true),
            (LOW + 2 * size, true),
            (LOW + 3 * size, false),
            (1 << 47, false),
            (form.all(form.page(3)), true),
            (form.all(0), false),
        ] {
            for word in [DC_CIVAC, DC_CVAC, DC_CVAU, DC_IVAC] {
                b.vcpu.private.pan = pan;
                let pc = t.program(b, 0, &[word, DC_CISW, word, svc(WELL)]);
                assert_eq!(b.start(pc, &[(0, va + 40)]), Stopped::Left);
                let at = if there { 12 } else { 0 };
                assert_eq!(b.vcpu.cpu.pc, pc + at, "{word:#x} of {va:#x}, PAN {pan}");
            }
        }
    }
    b.vcpu.private.pan = 0;
}

/// EL1 goes from tables to tables by TTBR0_EL1 or by the ASID in TTBR1_EL1 as well, through empty ones. Units
/// only note that, and whatever reaches the low half next finds the last ones there. Setting a key in between, as macOS
/// does at each switch, is no reason to change the tables: that reaches nothing.
fn switches(t: &Test, b: &mut Bench) {
    const ASID_IN_TTBR1: u64 = 1 << 22;
    if b.el == El::El0 {
        return;
    }
    let (form, size) = (t.form, t.form.size());
    let mut lows = Tables::new(form, own_tables(b.number));
    let mut roots = [0; 3];
    let data = own(b.number) + MIB / 2;
    for (n, root) in (0..).zip(&mut roots) {
        lows.root = lows.table();
        *root = lows.root;
        if n < 2 {
            lows.map(LOW, data + n * size, size, form.page, USER | NOT_GLOBAL);
            // One that is the kernel's own: PAN is not about that.
            lows.map(LOW + size, data + n * size, size, form.page, NOT_GLOBAL);
            // One where an access goes that has a small number for its address.
            lows.map(0, data + 2 * size, size, form.page, USER | NOT_GLOBAL);
        }
    }
    // The high half as it is for all, and a page there that is for one ASID alone.
    let high_root = lows.table();
    for word in (0..size).step_by(8) {
        at(high_root + word).store(at(t.high + word).load(SeqCst), SeqCst);
    }
    lows.root = high_root;
    let private = form.all(200 << 30);
    let entry = lows.entry(private, form.page);
    let regs = |b: &mut Bench, r: &Registers| {
        for (place, value) in [
            (el1::Place::Sctlr, r.sctlr),
            (el1::Place::Tcr, r.tcr),
            (el1::Place::Ttbr0, r.ttbr0),
            (el1::Place::Ttbr1, r.ttbr1),
            (el1::Place::Mair, r.mair),
        ] {
            b.vcpu.private.regs[place as usize] = value;
        }
    };
    let before = b.vcpu.private.regs;
    let way = &percpu::me().way;
    for in_ttbr1 in [false, true] {
        let [first, second] = [241, 242].map(|n| t.asid(b, n) << 48);
        let [low, high] = if in_ttbr1 {
            [[0, 0], [first, second]]
        } else {
            [[first, second], [0, 0]]
        };
        // X10 and X11 are the first's two registers, X12 and X13 the second's, X14 the empty tables.
        let registers_of = [
            (0, LOW),
            (10, low[0] | roots[0]),
            (11, high[0] | high_root),
            (12, low[1] | roots[1]),
            (13, high[1] | high_root),
            (14, roots[2]),
        ];
        let to = |n: u32| {
            [
                msr(SysReg::TTBR0_EL1, 14),
                msr(SysReg::TTBR1_EL1, 11 + 2 * n),
                ISB,
                msr(SysReg::TTBR0_EL1, 10 + 2 * n),
                add(15, 0, 0),
                movz(0, 0xc100, 16),
                add(0, 0, 3),
                HVC,
                add(0, 15, 0),
                ISB,
            ]
        };
        let mut used = registers(form, 0, low[0] | roots[0], high[0] | high_root);
        used.ttbr0 = low[0] | roots[0];
        used.tcr |= if in_ttbr1 { ASID_IN_TTBR1 } else { 0 };
        let program = [
            &to(1)[..],
            &[ldtr(1, 0, 0)],
            &to(0),
            &[sttr(1, 0, 8), ldtr(2, 0, 0)],
            &to(1),
            &[PAN_OFF, ldr(3, 0, 0)],
            // With PAN off this one is the host's.
            &to(0),
            &[ldr(4, 0, 0), PAN_ON],
            &to(1),
            // PAN forbids it, whichever tables there are.
            &[ldr(5, 0, 0), svc(WRONG)],
        ]
        .concat();
        // Before any LDTR the kernel's page is mapped, so the switch can't wait.
        let kernels = [
            &[ldr(1, 0, 0)][..],
            &to(1),
            &[ldr(2, 0, 0)],
            &to(0),
            &[ldr(3, 0, 0), svc(WELL)],
        ]
        .concat();
        b.host.translate(b.vcpu, &host::reset());
        load(data, &[1; 2]);
        load(data + size, &[2; 2]);
        let mut at_the_kernels = registers_of;
        at_the_kernels[0].1 = LOW + size;
        for _ in 0..4 {
            b.host.translate(b.vcpu, &used);
            regs(b, &used);
            b.vcpu.private.pan = 1;
            let pc = t.program(b, 0, &kernels);
            assert_eq!(b.start(pc, &at_the_kernels), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 4 * (kernels.len() as u64 - 1));
            assert_eq!(b.vcpu.cpu.x[1..4], [1, 2, 1].map(|n| n << 32 | n));
        }
        // Neither can it with a page of the high half that is for this ASID alone, and another one for the next.
        let privates = [
            &[TLBI_VMALLE1 | 31, DSB_ISH, ISB, ldr(1, 0, 0)][..],
            &[str(6, 5, 0), DSB_ISH, TLBI_ASIDE1 | 7, DSB_ISH],
            &to(1),
            &[ldr(2, 0, 0), svc(WELL)],
        ]
        .concat();
        let value = |n| form.value(data + n * size, form.page, NOT_GLOBAL);
        let mut at_the_private = registers_of.to_vec();
        at_the_private[0].1 = private;
        at_the_private.extend([(5, form.all(entry)), (6, value(1)), (7, second)]);
        for _ in 0..4 {
            at(entry).store(value(0), SeqCst);
            b.host.translate(b.vcpu, &used);
            regs(b, &used);
            b.vcpu.private.pan = 1;
            let pc = t.program(b, 0, &privates);
            assert_eq!(b.start(pc, &at_the_private), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 4 * (privates.len() as u64 - 1));
            assert_eq!(b.vcpu.cpu.x[1..3], [1, 2].map(|n| n << 32 | n));
        }
        at(entry).store(0, SeqCst);
        b.host.translate(b.vcpu, &host::reset());
        // An IC of an address that means another page after the switch than before it.
        let recall = [&[ic_ivau(0)][..], &to(1), &[ic_ivau(0), svc(WELL)]].concat();
        // Code of EL1 that is for one ASID alone.
        let codes = [
            &[TLBI_VMALLE1 | 31, DSB_ISH, ISB],
            // Often enough for the vCPU to have it at hand.
            &[blr(0); 4][..],
            // The next ASID has not seen the old entry, so there is nothing to tell it.
            &[add(3, 1, 0), str(6, 5, 0), DSB_ISH],
            &to(1),
            &[blr(0), svc(WELL)],
        ]
        .concat();
        load(data, &[movz(1, 1, 0), RET]);
        load(data + size, &[movz(1, 2, 0), RET]);
        for _ in 0..4 {
            at(entry).store(value(0), SeqCst);
            b.host.translate(b.vcpu, &used);
            regs(b, &used);
            b.vcpu.private.pan = 1;
            let pc = t.program(b, 0, &codes);
            assert_eq!(b.start(pc, &at_the_private), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 4 * (codes.len() as u64 - 1));
            assert_eq!([3, 1].map(|n| b.vcpu.cpu.x[n]), [1, 2]);
        }
        at(entry).store(0, SeqCst);
        b.host.translate(b.vcpu, &host::reset());
        for round in 0..rounds(200) {
            load(data, &[0; 4]);
            load(data + size, &[0; 4]);
            at(data).store(round, SeqCst);
            at(data + size).store(!round, SeqCst);
            b.host.translate(b.vcpu, &used);
            regs(b, &used);
            b.vcpu.private.pan = 1;
            let pc = t.program(b, 0, &program);
            // By the way out and without it.
            way.take_short(round % 2 == 0);
            // Between any two of a unit's instructions.
            apic::deadline(x86::rdtsc() + round * 100);
            assert_eq!(b.start(pc, &registers_of), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 4 * (program.len() as u64 - 2));
            assert_eq!(b.vcpu.cpu.x[1..5], [!round, round, !round, round]);
            let stored = [data, data + size].map(|page| at(page + 8).load(SeqCst));
            assert_eq!(stored, [!round, 0], "stored in the first's page alone");
            way.take_short(false);
            // Both have been read by LDTR, so the units may note it by now.
            let noted = b.vcpu.private.may_switch;
            assert!(round < 2 || noted == 1, "{round}");

            b.host.translate(b.vcpu, &used);
            regs(b, &used);
            let pc = t.program(b, 1, &recall);
            assert_eq!(b.start(pc, &registers_of), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 4 * (recall.len() as u64 - 1));
            // The second one is new to the host.
            assert_eq!(b.vcpu.private.recalled, LOW);
        }
        if in_ttbr1 {
            continue;
        }
        // The first copy behind a switch, whose address was just computed: a register of the host's may have it, and the way that follows the
        // page tables comes back to that instruction with something else there. Linux's first write to a new thread's memory went to address 1
        // so. There is no HVC in between, at which the host would see to the tables, and with so few instructions X5 and X17 stay in the vCPU.
        for base in [5, 17] {
            for copy in [sttr(1, base, 0), ldtr(1, base, 0)] {
                let first = [
                    msr(SysReg::TTBR0_EL1, 12),
                    ISB,
                    add(base, 0, 8),
                    copy,
                    svc(WELL),
                ];
                for round in 0..16 {
                    let stores = copy == sttr(1, base, 0);
                    let [there, here] = if stores { [0, round] } else { [round, 0] };
                    at(data + size + 8).store(there, SeqCst);
                    b.host.translate(b.vcpu, &used);
                    regs(b, &used);
                    b.vcpu.private.pan = 1;
                    let pc = t.program(b, 0, &first);
                    way.take_short(round % 2 == 0);
                    let registers = [&registers_of[..], &[(1, here)]].concat();
                    assert_eq!(b.start(pc, &registers), Stopped::Left);
                    way.take_short(false);
                    assert_eq!(b.vcpu.cpu.pc, pc + 4 * (first.len() as u64 - 1));
                    let came = [at(data + size + 8).load(SeqCst), b.vcpu.cpu.x[1]];
                    assert_eq!(came, [round; 2], "{copy:#x}, {round}");
                }
            }
        }
    }
    b.host.translate(b.vcpu, &host::reset());
    b.vcpu.private.regs = before;
    b.vcpu.private.pan = 0;
}

/// EL1 copies to and from programs by STTR and LDTR while the timer interrupts it, and between two of them
/// its other accesses go where PAN lets them and nowhere else.
fn copies(t: &Test, b: &mut Bench) {
    if b.el == El::El0 {
        return;
    }
    let (form, size) = (t.form, t.form.size());
    let mut low = Tables::new(form, own_tables(b.number));
    let programs = own(b.number) + MIB / 2;
    let kernels = programs + 2 * size;
    for (n, rights) in [(0, USER), (1, USER), (2, 0), (3, USER | READ_ONLY)] {
        let pa = programs + n * size;
        low.map(LOW + n * size, pa, size, form.page, rights | NOT_GLOBAL);
    }
    low.map(0, programs, size, form.page, USER | NOT_GLOBAL);
    let fill = |pa: u64, seed: u64| {
        for n in 0..2 * size / 8 {
            at(pa + n * 8).store(seed + n, SeqCst);
        }
    };
    let holds =
        |pa: u64, seed: u64| (0..2 * size / 8).all(|n| at(pa + n * 8).load(SeqCst) == seed + n);
    // Each ends with an access that PAN forbids. `x0` goes through the program's memory, `x1` the kernel's.
    let round = [add(0, 0, 16), sub(2, 2, 1), cbnz_back(2, 5), ldr(5, 6, 0)];
    let to = [ldp_16(3, 4, 1), sttr(3, 0, 0), sttr(4, 0, 8)];
    let from = [ldtr(3, 0, 0), ldtr(4, 0, 8), stp_16(3, 4, 1)];
    b.vcpu.private.pan = 1;
    apic::ticks(true);
    for (place, body, source, target) in [(0, to, kernels, programs), (1, from, programs, kernels)]
    {
        let mut program = [0; 7];
        program[..3].copy_from_slice(&body);
        program[3..].copy_from_slice(&round);
        let pc = t.program(b, place, &program);
        t.space(b, t.asid(b, 128 + place), low.root);
        for seed in 0..rounds(400) {
            // Now and then with other values, as this takes longer than the copy.
            let seed = (seed / 50) << 32 | place << 16;
            if !holds(source, seed) {
                fill(source, seed);
            }
            let registers = [
                (0, LOW),
                (1, form.all(kernels)),
                (2, 2 * size / 16),
                (6, LOW),
            ];
            assert_eq!(b.start(pc, &registers), Stopped::Left);
            assert_eq!(b.vcpu.cpu.pc, pc + 6 * 4, "PAN holds behind the copy");
            assert_eq!(b.vcpu.cpu.x[2], 0);
        }
        assert!(
            holds(target, ((rounds(400) - 1) / 50) << 32 | place << 16),
            "{place}"
        );
    }
    apic::ticks(false);
    at(kernels + 64).store(LOW, SeqCst);
    // Which instruction the program stops at, with PAN off and on. The pages of programs are open up to the
    // last LDTR or STTR alone.
    let tables = &mut (130..);
    for (words, x1, off, on) in [
        // A plain access to the program's page.
        (
            [ldtr(2, 0, 0), ldr(3, 0, 0), ldtr(4, 0, 0), ldr(5, 0, 0)],
            0,
            4,
            1,
        ),
        (
            [ldtr(2, 0, 0), str(3, 0, 0), sttr(4, 0, 0), str(5, 0, 0)],
            0,
            4,
            1,
        ),
        (
            [sttr(2, 0, 0), stp_16(3, 4, 0), sttr(4, 0, 0), NOP],
            0,
            4,
            1,
        ),
        (
            [sttr(2, 0, 0), ldp_16(3, 4, 0), sttr(4, 0, 0), NOP],
            0,
            4,
            1,
        ),
        // One to the kernel's, in either half.
        (
            [ldtr(2, 0, 0), ldr(3, 1, 0), ldtr(4, 0, 0), ldr(5, 0, 0)],
            form.all(kernels),
            4,
            3,
        ),
        (
            [ldtr(2, 0, 0), str(3, 1, 0), ldtr(4, 0, 0), ldr(5, 0, 0)],
            LOW + 2 * size,
            4,
            3,
        ),
        // One with EL0's rights that lacks them.
        (
            [ldtr(2, 0, 0), ldtr(3, 1, 0), ldtr(4, 0, 0), NOP],
            LOW + 2 * size,
            1,
            1,
        ),
        (
            [ldtr(2, 0, 0), ldtr(3, 1, 0), ldtr(4, 0, 0), NOP],
            form.all(kernels),
            1,
            1,
        ),
        (
            [sttr(2, 0, 0), sttr(3, 1, 0), sttr(4, 0, 0), NOP],
            LOW + 3 * size,
            1,
            1,
        ),
        (
            [ldtr(2, 0, 0), ldtr(3, 1, 0), ldtr(4, 0, 0), NOP],
            LOW + 4 * size,
            1,
            1,
        ),
        // The base of an access that was in order becomes another one, with EL0's rights and without.
        (
            [ldtr(2, 0, 0), add(0, 1, 0), ldtr(4, 0, 0), NOP],
            form.all(kernels),
            2,
            2,
        ),
        (
            [ldtr(2, 0, 0), ldr(1, 1, 0), ldr(5, 1, 0), ldtr(4, 0, 0)],
            form.all(kernels) + 64,
            4,
            2,
        ),
        // From the high half round to the low one, whose first page the unit has reached before.
        (
            [ldtr(2, 3, 0), ldr(4, 1, 0), ldr(5, 1, 8), ldtr(2, 3, 0)],
            8u64.wrapping_neg(),
            4,
            2,
        ),
        // A stretch that MSR ends.
        (
            [ldtr(2, 0, 0), PAN_ON, ldtr(4, 0, 0), ldr(5, 0, 0)],
            0,
            3,
            3,
        ),
        (
            [ldtr(2, 0, 0), PAN_OFF, ldtr(4, 0, 0), ldr(5, 0, 0)],
            0,
            4,
            4,
        ),
    ] {
        for (pan, stops) in [(0, off), (1, on)] {
            // The first LDTR or STTR in new tables is done by hand.
            tables
                .take(1)
                .for_each(|n| t.space(b, t.asid(b, n), low.root));
            for again in 0..2 {
                b.vcpu.private.pan = pan;
                let pc = t.program(b, 0, &[&words[..], &[svc(WRONG)]].concat());
                let registers = [(0, LOW), (1, x1), (3, 3), (4, 4)];
                assert_eq!(b.start(pc, &registers), Stopped::Left);
                let stopped = (b.vcpu.cpu.pc - pc) / 4;
                assert_eq!(stopped, stops, "{words:x?}, PAN {pan}, {again}");
                // Whatever was open then, it is not elsewhere.
                b.vcpu.private.pan = 1;
                let pc = t.program(b, 1, &[ldr(2, 0, 0), svc(WRONG)]);
                assert_eq!(b.start(pc, &[(0, LOW)]), Stopped::Left);
                assert_eq!(b.vcpu.cpu.pc, pc);
            }
        }
    }
    b.vcpu.private.pan = 0;
}

/// Where the top byte of an address is a tag, a pointer with one leads to the same data and code, in
/// either half, also over the end of a page. Elsewhere it leads nowhere.
fn tags(t: &Test, b: &mut Bench) {
    const TAGGED: u64 = 3 << 37;
    let (form, asid) = (t.form, t.asid(b, 0));
    let mut low = Tables::new(form, own_tables(b.number));
    let size = form.size();
    let mine = own(b.number) + 4 * cache::PAGE;
    low.map(LOW, mine, 2 * size, form.page, USER | NOT_GLOBAL);
    let tag = |va: u64, tag: u64| va & !(0xff << 56) | tag << 56;
    let mut registers = registers(form, asid, low.root, t.high);
    for (tcr, stops) in [(registers.tcr, true), (registers.tcr | TAGGED, false)] {
        registers.tcr = tcr;
        b.host.translate(b.vcpu, &registers);
        for (va, pa) in [
            (LOW, mine),
            (LOW + size - 4, mine + size - 4),
            (form.free(mine, b.el), mine),
        ] {
            for [store, fetch] in [[str(1, 0, 0), ldr(2, 0, 0)], [sttr(1, 0, 0), ldtr(2, 0, 0)]] {
                let is_low = va < LOW + size;
                let user = store == sttr(1, 0, 0);
                if user && !is_low {
                    // The rest of the high half is not a program's.
                    continue;
                }
                let pc = t.program(b, 0, &[store, fetch, svc(WELL)]);
                // By hand at first; then the unit takes the tag out of an address of the low half.
                for round in 1..=4 {
                    let value = 0x0123_4567_89ab_cdef * round;
                    load(pa, &[0, 0]);
                    let registers = [(0, tag(va, 0xa5)), (1, value), (2, 0)];
                    b.tags = !stops;
                    if stops {
                        assert_eq!(b.start(pc, &registers), Stopped::Left);
                        assert_eq!(b.vcpu.cpu.pc, pc);
                        continue;
                    }
                    b.run(pc, &registers);
                    b.tags = false;
                    assert_eq!(b.vcpu.cpu.x[2], value, "at {va:#x}, {round}");
                    let mut bytes = [0; 8];
                    assert_eq!(b.host.read(b.vcpu, va, &mut bytes), Ok(()));
                    assert_eq!(u64::from_le_bytes(bytes), value);
                }
                if !stops {
                    let mut words = Vec::new();
                    let frame = cache::frame(own(b.number), size as usize / 4);
                    host::cache().tagged(frame, &mut words);
                    assert_eq!(!words.is_empty(), is_low, "at {va:#x}: {words:?}");
                }
            }
        }
        if !stops {
            // Between two of these a plain access of EL1 to the low half is done by hand in any unit.
            let pc = t.program(
                b,
                0,
                &[ldtr(2, 0, 0), ldr(3, 0, 0), ldtr(4, 0, 0), svc(WELL)],
            );
            load(mine, &[7, 0]);
            b.tags = true;
            for _ in 0..4 {
                b.run(pc, &[(0, tag(LOW, 0x25)), (2, 0), (3, 0), (4, 0)]);
                assert_eq!(b.vcpu.cpu.x[2..5], [7; 3]);
            }
            b.tags = false;
            // The PC has no tag, and so neither has a return address.
            let pc = t.program(b, 0, &[blr(10), svc(WELL)]);
            let function = form.code(form.page(3));
            b.run(tag(pc, 0x5a), &[(10, tag(function, 0xa5)), (1, 0)]);
            assert_eq!((b.vcpu.cpu.x[1], b.vcpu.cpu.x[30]), (3, pc + 4));
            assert_eq!(b.vcpu.cpu.pc, pc + 4);
        }
    }
}

/// Changes an entry of the tables, says so with a TLBI, and waits for it.
pub(super) const fn change(tlbi: u32) -> [u32; 6] {
    [str(2, 4, 0), DSB_ISH, tlbi | 5, DSB_ISH, ISB, svc(WELL)]
}

/// What the page at X10 has for code and data, in X1 and X2.
pub(super) const LOOK: [u32; 3] = [blr(10), ldr(2, 10, DATA), svc(WELL)];

/// Checks that the page at `va` is page `n`.
pub(super) fn look(b: &mut Bench, program: u64, va: u64, n: u64) {
    b.run(program, &[(10, va), (1, !0), (2, !0)]);
    assert_eq!((b.vcpu.cpu.x[1], b.vcpu.cpu.x[2]), (n, n), "at {va:#x}");
}

/// More address spaces than a vCPU keeps tables for, with other code and data at one address in each. A
/// space whose tables have changed says so by its number, or for all spaces at once.
fn spaces(t: &Test, b: &mut Bench) {
    const SPACES: u64 = 70;
    let form = t.form;
    let looks = t.program(b, 1, &LOOK);
    let mut lows = [(0, 0); SPACES as usize];
    let mut next = own_tables(b.number);
    for low in &mut lows {
        let mut tables = Tables::new(form, next);
        *low = (tables.root, tables.entry(LOW, form.page));
        next = tables.next;
    }
    assert!(
        next <= own_tables(b.number + 1),
        "the tables run into others"
    );
    for (round, tlbi) in [0, TLBI_ASIDE1, TLBI_ASIDE1IS, TLBI_VMALLE1, TLBI_VMALLE1IS]
        .into_iter()
        .enumerate()
    {
        for turn in 0..2 {
            for (n, &(root, entry)) in (0..).zip(&lows) {
                let asid = t.asid(b, n);
                t.space(b, asid, root);
                let page = n + round as u64;
                if turn == 0 {
                    let value =
                        form.value(form.page(page), form.page, USER | READ_ONLY | NOT_GLOBAL);
                    let tlbi = if tlbi == 0 { NOP } else { tlbi };
                    t.kernel(
                        b,
                        &change(tlbi),
                        &[(2, value), (4, form.all(entry)), (5, asid << 48)],
                    );
                }
                look(b, looks, LOW, page);
            }
        }
    }
}

/// Of two address spaces, each changed while the vCPU is in the other, by each TLBI that can name it.
/// Both have the same page of code at one address, which goes on in a page that they don't share.
fn two_spaces(t: &Test, b: &mut Bench) {
    let form = t.form;
    let size = form.size();
    let look = [blr(10), ldr(2, 11, DATA), svc(WELL)];
    let look = t.program(b, 1, &look);
    let first = own(b.number) + 3 * cache::PAGE;
    load(first, &[branch((size / 4) as i32)]);
    let rights = USER | READ_ONLY | NOT_GLOBAL;
    let mut next = own_tables(b.number);
    let spaces = [4, 5].map(|n| {
        let mut low = Tables::new(form, next);
        low.map(LOW, first, size, form.page, rights);
        let entry = low.entry(LOW + size, form.page);
        next = low.next;
        (t.asid(b, n), low.root, entry)
    });
    let mut pages = [0, 0];
    for (round, tlbi) in (1..).zip([
        TLBI_VMALLE1IS,
        TLBI_ASIDE1IS,
        TLBI_VAE1IS,
        TLBI_VAAE1IS,
        TLBI_RVAE1IS,
        TLBI_VMALLE1,
        TLBI_ASIDE1,
        TLBI_VAE1,
        TLBI_VAAE1,
        TLBI_RVAE1,
    ]) {
        for time in 0..rounds(8) {
            let here = time as usize % 2;
            let other = spaces[1 - here];
            t.space(b, spaces[here].0, spaces[here].1);
            let page = (round * 8 + time) % PAGES;
            pages[1 - here] = page;
            let value = form.value(form.page(page), form.page, rights);
            let operand = match tlbi {
                TLBI_ASIDE1IS | TLBI_ASIDE1 => other.0 << 48,
                TLBI_RVAE1IS | TLBI_RVAE1 => by_range(form, other.0, LOW + size),
                _ => by_address(other.0, LOW + size),
            };
            let registers = [(2, value), (4, form.all(other.2)), (5, operand)];
            t.kernel(b, &change(tlbi), &registers);
            for (space, page) in spaces.iter().zip(pages).cycle().skip(1 - here).take(2) {
                if round * 8 + time == 8 && space.0 == spaces[here].0 {
                    // It has no page yet.
                    continue;
                }
                t.space(b, space.0, space.1);
                b.run(look, &[(10, LOW), (11, LOW + size)]);
                let seen = (b.vcpu.cpu.x[1], b.vcpu.cpu.x[2]);
                assert_eq!(seen, (page, page), "ASID {}", space.0);
            }
        }
    }
}

/// Mappings that this vCPU alone uses and changes, with each TLBI for itself.
fn own_mappings(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let looks = t.program(b, 1, &LOOK);
    let mut low = Tables::new(form, own_tables(b.number));
    let entry = low.entry(LOW, form.page);
    t.space(b, asid, low.root);
    let mut page = 0;
    for (tlbi, operand) in [
        (TLBI_VMALLE1, 0),
        (TLBI_VAE1, by_address(asid, LOW)),
        (TLBI_VAAE1, by_address(0, LOW)),
        (TLBI_VALE1, by_address(asid, LOW)),
        (TLBI_ASIDE1, asid << 48),
        (TLBI_RVAE1, by_range(form, asid, LOW)),
        (TLBI_RVAE1, by_range(form, asid, LOW - form.size())),
    ] {
        for _ in 0..rounds(20) {
            page += 1;
            let value = form.value(form.page(page), form.page, USER | READ_ONLY | NOT_GLOBAL);
            t.kernel(
                b,
                &change(tlbi),
                &[(2, value), (4, form.all(entry)), (5, operand)],
            );
            look(b, looks, LOW, page);
        }
    }
}

/// A mapping of 2 MiB or 32 MiB goes as a whole, whichever of its addresses a TLBI names.
fn blocks(t: &Test, b: &mut Bench) {
    let (form, asid) = (t.form, t.asid(b, 0));
    let looks = t.program(b, 1, &LOOK);
    let size = 1 << form.block();
    let last = size - form.size();
    let mut low = Tables::new(form, own_tables(b.number));
    let start = LOW & !(size - 1);
    let entry = low.entry(start, form.block());
    t.space(b, asid, low.root);
    for (n, named) in (0..).zip([0, 0, last, last, form.size() * 7, 0]) {
        let rights = USER | READ_ONLY | NOT_GLOBAL;
        let value = form.value(block(n % 2), form.block(), rights);
        t.kernel(
            b,
            &change(TLBI_VAE1IS),
            &[
                (2, value),
                (4, form.all(entry)),
                (5, by_address(asid, start + named)),
            ],
        );
        for part in [form.size() * 5, last, 0] {
            look(b, looks, start + part, n % 2);
        }
    }
}

/// One of two blocks to map in turn, whose first, sixth and last page are alike.
pub(super) fn block(n: u64) -> u64 {
    ram((128 + 32 * n) * MIB)
}

/// More pages, far from each other, than a vCPU has tables for when there are many vCPUs.
fn many_tables(t: &Test, b: &mut Bench) {
    const FAR: u64 = 2 * MIB;
    const COUNT: u64 = 600;
    let form = t.form;
    let mut low = Tables::new(form, own_tables(b.number));
    for n in 0..COUNT {
        let rights = USER | READ_ONLY | NOT_GLOBAL;
        low.map(
            LOW + n * FAR,
            form.page(n % PAGES),
            form.size(),
            form.page,
            rights,
        );
    }
    assert!(
        low.next <= own_tables(b.number + 1),
        "the tables run into others"
    );
    t.space(b, t.asid(b, 1), low.root);
    let program = [
        ldr(2, 10, DATA),
        add_reg(1, 1, 2),
        add_high(10, 10, (FAR >> 12) as u32),
        sub(0, 0, 1),
        cbnz(0, -4),
        svc(WELL),
    ];
    let pc = t.program(b, 0, &program);
    let sum: u64 = (0..COUNT).map(|n| n % PAGES).sum();
    for _ in 0..3 {
        b.run(pc, &[(0, COUNT), (1, 0), (10, LOW)]);
        assert_eq!(b.vcpu.cpu.x[1], sum);
    }
}

/// One vCPU maps page after page at an address that all others run code and read data at, and tells
/// which one it is once the DSB is done. Nobody may see an older one after that. The others leave
/// translated code only when asked. Some sleep first.
fn shared_mappings(t: &Test, b: &mut Bench) {
    const ASID: u64 = 0xfff0;
    /// The word of the reader that is its `svc(WELL)`.
    const WELL_AT: u64 = 12;
    let last = rounds(60);
    let form = t.form;
    let told = shared();
    let high_va = form.all(48 << 30);
    let low_root = ram(74 * MIB);
    let page = |rights| form.value(form.page(0), form.page, rights);
    let mut high = Tables {
        form,
        root: t.high,
        next: ram(73 * MIB),
    };
    for (tlbi, high_half, operand) in [
        (TLBI_VAE1IS, false, by_address(ASID, LOW)),
        (TLBI_VAAE1IS, false, by_address(0, LOW)),
        (TLBI_ASIDE1IS, false, ASID << 48),
        (TLBI_VMALLE1IS, false, 0),
        (TLBI_RVAE1IS, false, by_range(form, ASID, LOW)),
        (TLBI_VAE1IS, true, by_address(0, high_va)),
        (TLBI_VAAE1IS, true, by_address(0, high_va)),
        (TLBI_VMALLE1IS, true, 0),
        (TLBI_RVAE1IS, true, by_range(form, 0, high_va)),
    ] {
        meet();
        let first = b.number == 0;
        let (va, entry, value);
        if high_half {
            // Everyone in a space of its own.
            (va, value) = (high_va, page(USER | READ_ONLY));
            entry = if first { high.entry(va, form.page) } else { 0 };
            t.space(b, t.asid(b, 2), low_root);
        } else {
            let mut low = Tables {
                form,
                root: low_root,
                next: low_root,
            };
            (va, value) = (LOW, page(USER | READ_ONLY | NOT_GLOBAL));
            entry = if first {
                low.table();
                low.entry(va, form.page)
            } else {
                0
            };
            t.space(b, ASID, low_root);
        }
        if first {
            at(told).store(0, SeqCst);
            t.kernel(
                b,
                &change(TLBI_VMALLE1IS),
                &[(2, value), (4, form.all(entry))],
            );
        }
        meet();
        if first {
            let writer = [
                add(1, 1, 1),
                add_reg(2, 2, 3),
                str(2, 4, 0),
                DSB_ISH,
                tlbi | 5,
                DSB_ISH,
                ISB,
                str(1, 6, 0),
                sub(0, 0, 1),
                cbnz(0, -9),
                svc(WELL),
            ];
            t.kernel(
                b,
                &writer,
                &[
                    (0, last),
                    (1, 0),
                    (2, value),
                    (3, form.size()),
                    (4, form.all(entry)),
                    (5, operand),
                    (6, form.all(told)),
                ],
            );
        } else {
            let sleeps = b.number % 2 == 1;
            let reader = [
                if sleeps { WFI } else { NOP },
                ldr(7, 6, 0), // from here on, again and again
                blr(10),
                ldr(2, 10, DATA),
                sub_reg(8, 1, 7),
                sign(8, 8),
                cbnz(8, 7),
                sub_reg(8, 2, 7),
                sign(8, 8),
                cbnz(8, 4),
                sub_reg(8, 7, 9),
                cbnz(8, -10),
                svc(WELL),
                svc(WRONG),
            ];
            let pc = t.program(b, 0, &reader);
            if sleeps {
                apic::ticks(true);
            }
            let registers = [(6, form.code(told)), (9, last), (10, va)];
            assert_eq!(b.start(pc, &registers), Stopped::Left);
            let cpu = &b.vcpu.cpu;
            let ended = cpu.pc.wrapping_sub(pc) / 4;
            if ended != WELL_AT {
                let [told, code, data] = [7, 1, 2].map(|n| cpu.x[n]);
                // The code is looked at first. If it is old, the data is still from the round before.
                log::crash(format_args!(
                    "a reader ended at its word {ended}: page {told} of {last} was told behind the TLBI {tlbi:#x}, high half: {high_half}, and there is the code of {code}, the data of {data}"
                ));
            }
            if sleeps {
                apic::ticks(false);
            }
        }
    }
}

/// The programs that need no page tables of their own, by addresses that are not physical ones.
fn the_programs(t: &Test, b: &mut Bench) {
    let low = Tables::new(t.form, own_tables(b.number));
    t.space(b, t.asid(b, 3), low.root);
    b.base = t.form.free(0, b.el);
    programs::all(b);
    b.base = 0;
}
