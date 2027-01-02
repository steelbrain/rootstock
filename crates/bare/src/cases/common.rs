//! What cases have in common that run programs: tables and an ASID for each, code for EL0 from its words, and numbers that
//! vCPUs tell each other.
use core::arch::asm;
use core::fmt;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::now;
use crate::cpu::{DONE, SVC, enter, forget, seen, user};
use crate::mmu::{
    Granule, MEMORY, NOT_GLOBAL, PXN, READ_ONLY, Tables, USER, UXN, fresh, reach, use_low,
};

pub(crate) const PAGE: u64 = 1 << 14;
/// What a table of the last level is for, which is what the monitor calls a run of code.
pub(crate) const RUN: u64 = 1 << 25;
/// Where programs have their code.
pub(crate) const TEXT: u64 = 0x10_0000_0000;
/// Where programs have what they read, and nothing to run.
pub(crate) const DATA: u64 = 0x20_0000_0000;

/// Starts the other vCPUs, so that there are `cpus`.
pub(crate) fn together(cpus: u64) {
    (1..cpus).for_each(crate::psci::start);
}

/// A program: tables of the low half and an ASID. All its pages but those of [libraries](Program::library) are not global.
#[derive(Clone, Copy)]
pub(crate) struct Program {
    tables: Tables,
    asid: u64,
}

impl Program {
    /// One without a page. The ASID is from 1 to 255.
    pub(crate) fn new(asid: u64) -> Program {
        Program {
            tables: Tables::new(Granule::K16),
            asid,
        }
    }

    /// Has it run what is in a frame, at a page's address.
    pub(crate) fn code(&self, va: u64, frame: u64) {
        let bits = MEMORY | USER | NOT_GLOBAL | READ_ONLY;
        self.tables.map(va, 3, frame, bits);
    }

    /// The same for a library that all programs have there.
    pub(crate) fn library(&self, va: u64, frame: u64) {
        self.tables.map(va, 3, frame, MEMORY | USER | READ_ONLY);
    }

    /// Has it read and write a frame.
    pub(crate) fn data(&self, va: u64, frame: u64) {
        let bits = MEMORY | USER | NOT_GLOBAL | UXN;
        self.tables.map(va, 3, frame, bits);
    }

    /// Has it read, write and run a frame.
    pub(crate) fn both(&self, va: u64, frame: u64) {
        self.tables.map(va, 3, frame, MEMORY | USER | NOT_GLOBAL);
    }

    /// Has it read and write 32 MiB of memory by one entry.
    pub(crate) fn block(&self, va: u64, memory: u64) {
        let bits = MEMORY | USER | NOT_GLOBAL | UXN;
        self.tables.map(va, 2, memory, bits);
    }

    /// Has its kernel read and write 32 MiB of memory by one entry, at an address of the low half.
    pub(crate) fn kernels(&self, va: u64, memory: u64) {
        let bits = MEMORY | NOT_GLOBAL | PXN | UXN;
        self.tables.map(va, 2, memory, bits);
    }

    /// The entry of a page, to be written anew.
    pub(crate) fn entry(&self, va: u64) -> *mut u64 {
        self.tables.place(va, 3)
    }

    /// Has it use another one's table of the last level for these 32 MiB, as programs do whose libraries are the same.
    pub(crate) fn share(&self, va: u64, of: &Program) {
        // SAFETY: an entry of a table of the case's own, which has that of the last level since a page came into it.
        let table = unsafe { of.tables.place(va, 2).read_volatile() };
        self.tables.set(va, 2, table);
    }

    /// Has this vCPU use its tables. What it knows of another program's stays.
    pub(crate) fn go(&self) {
        set!("ttbr0_el1", self.root());
    }

    /// The same for the first time: it forgets everything it knows of the low half. From then on EL1 has PAN, as every kernel has it
    /// that runs programs: also after an exception, as without SPAN that sets it.
    pub(crate) fn go_first(&self) {
        first(self.root());
    }

    /// What `TTBR0_EL1` gets.
    pub(crate) const fn root(&self) -> u64 {
        self.tables.root | self.asid << 48
    }

    /// What a `TLBI` for one of its pages by address takes.
    pub(crate) const fn operand(&self, va: u64) -> u64 {
        self.asid << 48 | va >> 12 & ((1 << 44) - 1)
    }
}

/// What [`Program::go_first`] does, for the tables of another vCPU's program: its [`Program::root`].
pub(crate) fn first(root: u64) {
    const SPAN: u64 = 1 << 23;
    use_low(root);
    set!("sctlr_el1", read!("sctlr_el1") & !SPAN);
    // SAFETY: no access of the case's EL1 is by the low half.
    unsafe { asm!(".inst 0xd500419f") }; // msr pan, #1
}

/// Runs EL0 code of the program that this vCPU is in, from `pc` to its [`END`], and returns its `x0`.
pub(crate) fn run_el0(pc: u64, x0: u64, x1: u64) -> u64 {
    let mut frame = user(pc, x0, x1);
    enter(&mut frame);
    if frame.class() != SVC || frame.esr & 0xffff != DONE {
        say!(
            "EL0 stopped at {:#x}: esr {:#x}, far {:#x}",
            frame.elr,
            frame.esr,
            frame.far
        );
        crate::psci::off();
    }
    frame.x[0]
}

/// What EL0 code of a case ends with.
pub(crate) const END: u32 = 0xd401_ffe1;
pub(crate) const RET: u32 = 0xd65f_03c0;

/// `b` or `bl` by so many bytes.
pub(crate) const fn branch(link: bool, bytes: i64) -> u32 {
    let to = (bytes / 4) as u32 & 0x3ff_ffff;
    (if link { 0x9400_0000 } else { 0x1400_0000 }) | to
}

/// A frame with these words from `at` on. No vCPU has run any of its bytes yet.
pub(crate) fn frame_of(at: u64, words: &[u32]) -> u64 {
    let frame = fresh(1);
    write(frame + at, words);
    maintain!("dc cvau", reach::<u8>(frame + at) as u64);
    maintain!("ic ialluis");
    frame
}

/// Writes words to physical memory.
pub(crate) fn write(at: u64, words: &[u32]) {
    let to = reach::<u32>(at);
    for (n, &word) in words.iter().enumerate() {
        // SAFETY: a frame of the case's own, which no compiled code counts on.
        let place = unsafe { to.add(n) };
        // SAFETY: as above.
        unsafe { place.write_volatile(word) };
    }
}

/// A number that vCPUs tell each other, on cache lines of its own.
#[repr(align(128))]
pub(crate) struct Line(AtomicU64);
impl Line {
    pub(crate) const fn new() -> Line {
        Line(AtomicU64::new(0))
    }
    /// For instructions of a case's own.
    pub(crate) fn at(&self) -> *mut u64 {
        self.0.as_ptr()
    }
    pub(crate) fn get(&self) -> u64 {
        self.0.load(SeqCst)
    }
    pub(crate) fn set(&self, value: u64) {
        self.0.store(value, SeqCst);
    }
    pub(crate) fn add(&self, value: u64) {
        self.0.fetch_add(value, SeqCst);
    }
    pub(crate) fn most(&self, value: u64) {
        self.0.fetch_max(value, SeqCst);
    }
    /// One more, and how many that are.
    pub(crate) fn add_one(&self) -> u64 {
        self.0.fetch_add(1, SeqCst) + 1
    }
    /// One less, if there is any. Whether there was.
    pub(crate) fn take_one(&self) -> bool {
        (self.0)
            .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
            .is_ok()
    }
    pub(crate) fn wait_for(&self, is_it: impl Fn(u64) -> bool) -> u64 {
        loop {
            let value = self.get();
            if is_it(value) {
                return value;
            }
            spin_loop();
        }
    }
}

/// How often this vCPU has left translated code until now, if the monitor tells it.
fn left() -> Option<u64> {
    forget();
    let left: u64;
    // SAFETY: it changes this register alone, or raises an exception, whose handler keeps all.
    unsafe {
        asm!(".inst {ask}", ask = const bare::ASK_LEFT, inout("x0") 0_u64 => left, options(nomem, nostack))
    };
    seen().is_none().then_some(left)
}

/// What something cost that was done many times.
pub(crate) struct Cost {
    /// The fastest round's.
    pub(crate) picoseconds: u64,
    /// How often the vCPU left translated code for a thousand of them, over all rounds but the first.
    pub(crate) left: Option<u64>,
}

impl Cost {
    /// Says it of `times` in each of some rounds.
    pub(crate) fn of(times: u64, mut round: impl FnMut(u64)) -> Cost {
        const ROUNDS: u64 = 8;
        round(0);
        let (mut least, before) = (u64::MAX, left());
        for n in 1..=ROUNDS {
            let since = now();
            round(n);
            least = least.min(now() - since);
        }
        let went = left().zip(before).map(|(after, before)| after - before);
        let all = u128::from(least) * 1_000_000_000_000;
        Cost {
            picoseconds: (all / u128::from(read!("cntfrq_el0") * times)) as u64,
            left: went.map(|went| went * 1000 / (ROUNDS * times)),
        }
    }

    pub(crate) fn say(&self, what: fmt::Arguments<'_>) {
        let ps = self.picoseconds;
        match self.left {
            Some(left) => say!("{what}: {ps} ps, and {left} times out of 1000 by the monitor"),
            None => say!("{what}: {ps} ps"),
        }
    }
}
