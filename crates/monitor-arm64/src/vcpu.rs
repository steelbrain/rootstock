//! One vCPU: runs guest code, and does what it stopped for.
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering::*, fence};

use a64::{BarrierOp, ExcOp, HintOp, Inst, Reg, SysOp, decode};
use el1::psci::{self, Call};
use el1::{Effect, Trap};
use gic::Numbering;
use inplace::{
    Fate, Guest, Kernel, OTHER, Place, Restore, Tags, Thread, Way, load_through, save, vet,
};
use mmu::{Access, Fault, Leaf, Refused, Regime};
use runtime::{Reach, Undone};
use state::{Cpu, Flags, Vcpu};
use unit::Ctx;

use crate::copies::{Code, ERET, Needed, Stubs, TRAP, Words};
use crate::memory::{self, ByHand, PAGE, Rights, at_el0, instruction, ram, walk};
use crate::regions::{self, Inside, Owner};
use crate::start::CPUS;
use crate::system::{self, Said, System};
use crate::tables::{self, Key, Mapped, Tables};
use crate::way::{self, Allowed, Stop};
use crate::{copies, log, start};

/// ESR_EL1: the class of an exception, and of a data abort whether it was a write.
mod class {
    pub(super) const UNKNOWN: u64 = 0x00;
    pub(super) const WAIT: u64 = 0x01;
    pub(super) const FP: u64 = 0x07;
    pub(super) const SVC: u64 = 0x15;
    pub(super) const SYSTEM: u64 = 0x18;
    pub(super) const FETCH: u64 = 0x20;
    pub(super) const MISALIGNED_PC: u64 = 0x22;
    pub(super) const DATA: u64 = 0x24;
    pub(super) const MISALIGNED_SP: u64 = 0x26;
    pub(super) const BRK: u64 = 0x3c;
}
const WRITE: u64 = 1 << 6;
/// The status of an abort: the address is not aligned.
const UNALIGNED: u64 = 0x21;
/// Zeroes a block, as a store does.
const ZVA: SysOp = SysOp::new(3, 7, 4, 1);
/// ARM's code for an external abort: nothing answers at the physical address.
const NOTHING_THERE: u8 = 0b01_0000;

/// Odd while the vCPU of this number runs guest code, or is in a stub or on its way out of one.
static INSIDE: [AtomicU64; CPUS] = [const { AtomicU64::new(0) }; CPUS];

/// Waits until each vCPU has been out of guest code, and out of its stubs, at least for a moment. The caller is in
/// neither.
#[expect(
    clippy::disallowed_methods,
    reason = "each has been sent an interrupt, and nobody here tells whether the host runs it"
)]
pub(crate) fn all_have_left() {
    for (cpu, inside) in INSIDE.iter().enumerate() {
        let before = inside.load(Acquire);
        if before % 2 == 0 {
            continue;
        }
        system::wake(cpu);
        while inside.load(Acquire) == before {
            core::hint::spin_loop();
        }
    }
}

/// A vCPU and all that is its own.
struct Runner {
    /// Its part `private` is mapped for the kernel's stubs.
    vcpu: Box<Vcpu>,
    system: System,
    regime: Regime,
    /// What copies of a program's code depend on.
    guest: Guest,
    /// What the CPU was told last.
    allowed: Allowed,
    /// The save areas of stubs, for EL1 and for EL0, which must not see the other's.
    saves: [Box<Words>; 2],
    /// Room to finish a stub in.
    finish: Box<Words>,
}

/// Runs the system on this vCPU, for good.
pub(crate) fn boot(number: usize) -> ! {
    let boot = start::boot();
    if number == 0 {
        system::make();
    }
    tables::begin(number);
    let system = System::new();
    let mut runner = Runner {
        vcpu: Box::new(Vcpu::RESET),
        regime: regime_of(&mmu::Registers::default()),
        guest: guest_of(0),
        allowed: Allowed::of(0, false),
        saves: [(); 2].map(|()| Box::new(Words([TRAP; PAGE as usize / 4]))),
        finish: Box::new(Words([TRAP; PAGE as usize / 4])),
        system,
    };
    if number == 0 {
        for cpu in 1..boot.cpus {
            const CPU_ON: u64 = 0xc400_0003;
            let entry = start::physical(start::other_start as *const u8);
            let answer = way::firmware(CPU_ON, [cpu, entry, cpu]);
            assert!(answer == 0, "vCPU {cpu} does not start: {answer:#x}");
        }
        runner.start(boot.entry, boot.x0);
    } else {
        let (pc, x0) = runner.wait_for_orders();
        runner.start(pc, x0);
    }
    runner.run()
}

fn regime_of(registers: &mmu::Registers) -> Regime {
    // No fault of the monitor's, so it isn't a crash.
    Regime::new(registers).unwrap_or_else(|refused: Refused| {
        log::say(format_args!("{refused}"));
        way::off()
    })
}

/// Where the kernel's registers are for its stubs.
const KERNEL: Kernel = Kernel {
    register: system::register,
    pstate: system::PSTATE,
    pending: system::INTERRUPTS,
};

/// How a vCPU's guest code has stopped, once it is out of any stub.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    /// It isn't: it only lacked a page of the region, and can go on in the stub.
    Inside,
    /// Before an instruction, for the reason that the CPU gives.
    Stopped,
    /// The same, and if that is a fault, it was one of a load through the other view.
    Through,
    /// Before an instruction, and the reason was the stub's own.
    Ready,
}

fn guest_of(tcr: u64) -> Guest {
    let bit = |bit: u32| tcr >> bit & 1 != 0;
    let (low, high) = (bit(37), bit(38));
    Guest {
        thread: Thread::ReadOnly,
        code_tags: Tags {
            low: low && !bit(51),
            high: high && !bit(52),
        },
        data_tags: Tags { low, high },
        // Of all vCPUs together, so `copies` says.
        same_fpcr: false,
        sees_clrex: false,
        // The regime says.
        has_other_view: false,
        whole_stores: system::stores_whole(),
        kernel: None,
    }
}

impl Runner {
    fn start(&mut self, pc: u64, x0: u64) {
        self.system.start(&mut self.vcpu, pc, x0);
        way::load_vectors(&self.vcpu.cpu);
        self.translate();
    }

    fn run(&mut self) -> ! {
        let mut in_stub = false;
        loop {
            // In a stub the registers are not the guest's.
            if !in_stub {
                self.system.interrupt(&mut self.vcpu);
                if !self.can_be_run_from() {
                    // The CPU would leave out the tag.
                    self.fetch();
                    continue;
                }
                self.prepare();
            }
            let inside = &INSIDE[self.system.number];
            if !in_stub {
                inside.fetch_add(1, AcqRel);
                // Whoever has cleared a table and then finds this vCPU outside may count on it.
                fence(SeqCst);
            }
            // SAFETY: `prepare` has made the CPU the guest's.
            let stop = unsafe { way::enter(&mut self.vcpu) };
            let left = self.leave_stub(stop);
            in_stub = left == Left::Inside;
            // One that goes on in its stub has not left it, and whoever waits for that may give the stub away.
            if !in_stub {
                inside.fetch_add(1, AcqRel);
            }
            match stop {
                _ if matches!(left, Left::Inside | Left::Ready) => {}
                Stop::Interrupt => self.system.attend(&mut self.vcpu),
                Stop::Exception { esr, far } if left == Left::Through => {
                    self.data(esr, far ^ OTHER, true);
                }
                Stop::Exception { esr, far } => self.exception(esr, far),
            }
        }
    }

    /// Brings the vCPU out of a stub, if that is where it stopped, to the state before the word that the stub is for or
    /// behind it.
    fn leave_stub(&mut self, stop: Stop) -> Left {
        let pc = self.vcpu.cpu.pc;
        let el0 = at_el0(&self.vcpu);
        let Some(owner) = Owner::of(&self.regime, pc, el0) else {
            return Left::Stopped;
        };
        let Some(inside) = regions::stub_at(owner, pc) else {
            return Left::Stopped;
        };
        let lacks_page =
            matches!(stop, Stop::Exception { esr, far } if lacks(esr, far, inside.region));
        // Whoever takes all mappings away counts on it that a loop is left then: its code may be gone.
        if lacks_page
            && inside.open
            && self.map_stubs(owner, pc, inside.region)
            && !inside.stub.is_loop()
        {
            return Left::Inside;
        }
        let left = if lacks_page {
            Left::Ready
        } else if inside.stub.goes_through(inside.index) {
            Left::Through
        } else {
            Left::Stopped
        };
        let mut index = inside.index;
        if let Some(Way::Finish) = self.way(&inside, index) {
            index = self.finish_stub(owner, &inside);
        }
        match self.way(&inside, index) {
            Some(Way::Back(restore, words)) => {
                self.restore(&restore, el0);
                self.vcpu.cpu.pc = inside.of.wrapping_add_signed(4 * words);
            }
            Some(Way::Asks) => {
                self.vcpu.cpu.pc = inside.of + 4;
                return Left::Ready;
            }
            // What was to be done is done, or it is no word of the stub.
            Some(Way::Finish) | None => {}
        }
        left
    }

    /// The way out of a stub for this vCPU, before its word `index`.
    fn way(&self, inside: &Inside, index: usize) -> Option<Way> {
        inside.stub.leave(index, |register| self.value(register))
    }

    /// Maps the vCPU's own data in the region at `region`, for its stubs.
    fn map_data(&self, tables: &mut Tables, region: u64) {
        let el0 = at_el0(&self.vcpu);
        let save = self.saves[usize::from(el0)].physical();
        tables.map_own(region + regions::SAVE, save, false);
        if !el0 {
            let registers = (&raw const self.vcpu.private).addr() as u64 - start::HERE;
            tables.map_own(region + regions::REGISTERS, registers, false);
        }
    }

    /// Maps the page of stubs at `pc`, and the vCPU's data in its region, the one at `region`. False: there is none any more.
    fn map_stubs(&mut self, owner: Owner, pc: u64, region: u64) -> bool {
        tables::of(self.system.number, |tables| {
            let Some(page) = regions::page(owner, pc) else {
                return false;
            };
            self.map_data(tables, region);
            tables.map_own(pc & !(PAGE - 1), page, true);
            true
        })
    }

    /// Gives back the registers that a stub had borrowed.
    fn restore(&mut self, restore: &Restore, el0: bool) {
        let (words, _) = self.saves[usize::from(el0)].0.as_chunks::<2>();
        let saved = |at: usize| {
            let [low, high] = words[at / 8];
            u64::from(high) << 32 | u64::from(low)
        };
        let cpu = &mut self.vcpu.cpu;
        if let Some(flags) = restore.flags() {
            cpu.flags = Flags::from_arm(cpu.x[usize::from(flags.0)] as u32);
        }
        if let Some(turned) = restore.turned() {
            cpu.x[usize::from(turned.0)] ^= OTHER;
        }
        if let Some(first) = restore.first() {
            cpu.x[usize::from(first.0)] = way::lent(cpu);
        }
        for (register, n) in restore.others().iter().zip(0..) {
            cpu.x[usize::from(register.0)] = saved(save::GENERAL + 8 * n);
        }
        if !restore.vectors().is_empty() {
            way::store_vectors(cpu);
            for (register, n) in restore.vectors().iter().zip(0..) {
                let at = save::VECTOR + 16 * n;
                cpu.v[usize::from(register.0)] = [saved(at), saved(at + 8)];
            }
            way::load_vectors(cpu);
        }
    }

    /// Runs the rest of an instruction in a stub, which has had its effect, apart from the others. Gives the number of the
    /// word behind it.
    fn finish_stub(&mut self, owner: Owner, inside: &Inside) -> usize {
        let page = self.finish.physical();
        let at = inside.region + regions::FINISH;
        let place = Place {
            at,
            of: inside.of,
            save: inside.region,
        };
        let words = self.finish.0.iter_mut().take(inside.stub.len());
        for (index, to) in words.enumerate() {
            let ends = inside.stub.ends(inside.index, index);
            let word = inside.stub.word(index, &place).filter(|_| !ends);
            *to = word.unwrap_or(TRAP);
        }
        // SAFETY: the monitor's own memory.
        unsafe { way::fetch_again(self.finish.0.as_ptr().cast(), 4 * inside.stub.len()) };
        self.vcpu.cpu.pc = at + 4 * inside.index as u64;
        loop {
            tables::of(self.system.number, |tables| {
                self.map_data(tables, inside.region);
                tables.map_own(at, page, true);
            });
            // SAFETY: the CPU is the guest's still. The words are the stub's own, and end in one that traps.
            let stop = unsafe { way::enter_masked(&mut self.vcpu, true) };
            // Another vCPU may have cleared these tables meanwhile. Else that was the end.
            if !matches!(stop, Stop::Exception { esr, far } if lacks(esr, far, inside.region)) {
                break;
            }
        }
        let index = (self.vcpu.cpu.pc - at) as usize / 4;
        // The place may be the system's soon.
        tables::of(self.system.number, |tables| {
            tables.drop_page(at);
            if !regions::is_open(owner, inside.region) {
                tables.drop_page(inside.region + regions::SAVE);
                tables.drop_page(inside.region + regions::REGISTERS);
            }
        });
        index
    }

    /// Those of the vCPU's level.
    fn rights(&self) -> Rights {
        Rights::of(&self.regime, &self.vcpu)
    }

    /// Whether the PC is without a tag, or has one that counts for nothing (`TBID`).
    fn can_be_run_from(&self) -> bool {
        let pc = self.vcpu.cpu.pc;
        let high = pc >> 55 & 1 != 0;
        let of = |tags: Tags| if high { tags.high } else { tags.low };
        !of(self.guest.data_tags) || of(self.guest.code_tags) || (pc << 8) as i64 >> 8 == pc as i64
    }

    /// The registers of the CPU that depend on the guest's level, and on its own registers.
    fn prepare(&mut self) {
        let key = Key::new(&self.regime, self.rights());
        tables::of(self.system.number, |tables| tables.enter(key));
        let sctlr = self.vcpu.private.regs[el1::Place::Sctlr as usize];
        let allowed = Allowed::of(sctlr, at_el0(&self.vcpu));
        if self.allowed != allowed {
            self.allowed = allowed;
            allowed.set();
        }
        let trapped = self.vcpu.private.ctx.has(Ctx::FP_TRAPPED);
        let fpen = if trapped { 0b01 } else { 0b11 };
        // SAFETY: the monitor itself may use the vector registers either way.
        unsafe { way::write!("cpacr_el1", fpen << 20) };
        // SAFETY: only the guest's code reads it.
        unsafe { way::write!("tpidrro_el0", self.vcpu.cpu.tpidr_el0) };
        let counter = self.counter();
        // SAFETY: the counter is the guest's as well.
        unsafe { way::write!("cntkctl_el1", counter) };
    }

    /// CNTKCTL_EL1: whether the virtual counter can be read. Everything else of the timers traps.
    fn counter(&mut self) -> u64 {
        const VIRTUAL: u64 = 1 << 1;
        let allowed = !at_el0(&self.vcpu)
            || self.vcpu.private.regs[el1::Place::Cntkctl as usize] & VIRTUAL != 0;
        if allowed && system::has_the_counter() {
            VIRTUAL
        } else {
            0
        }
    }

    /// The registers that say how addresses are translated have changed.
    fn translate(&mut self) {
        let registers = system::paging(&self.vcpu);
        let regime = regime_of(&registers);
        let before = core::mem::replace(&mut self.regime, regime);
        let mut drop = common(&before) != common(&regime);
        let had_other_view = self.guest.has_other_view;
        self.guest = guest_of(registers.tcr);
        let halves = [regime.low, regime.high];
        let is_narrow = halves.iter().flatten().all(|half| 1 << half.bits <= OTHER);
        self.guest.has_other_view = regime.on && is_narrow;
        drop |= self.guest.has_other_view != had_other_view;
        let tags =
            u64::from(self.guest.data_tags.low) << 37 | u64::from(self.guest.data_tags.high) << 38;
        let tcr = start::TCR | tags;
        let other_tags = way::read!("tcr_el1") != tcr;
        drop |= other_tags;
        if drop {
            tables::of(self.system.number, Tables::drop_all);
        }
        if other_tags {
            // SAFETY: the tables in use have the monitor alone, whose addresses have no tag.
            unsafe { way::write!("tcr_el1", tcr) };
            way::synchronize();
            way::forget_all();
        }
    }

    fn exception(&mut self, esr: u64, far: u64) {
        match esr >> 26 & 63 {
            class::SVC => {
                // The CPU's address is the one behind it.
                self.vcpu.cpu.pc = self.vcpu.cpu.pc.wrapping_sub(4);
                self.raise(Trap::Svc(esr as u16));
            }
            class::BRK => self.raise(Trap::Brk(esr as u16)),
            class::MISALIGNED_PC => self.raise(Trap::MisalignedPc),
            class::MISALIGNED_SP => self.raise(Trap::MisalignedSp),
            class::FETCH => self.fetch(),
            class::DATA => self.data(esr, far, false),
            // Every way out of the kernel, so nothing else is asked first.
            class::UNKNOWN
                if !at_el0(&self.vcpu) && way::fetched(self.vcpu.cpu.pc) == Some(ERET) =>
            {
                self.eret();
            }
            class::UNKNOWN | class::WAIT | class::FP | class::SYSTEM => {
                match instruction(&self.regime, &self.vcpu) {
                    Some(word) if self.wants_copy(word) => self.fetch(),
                    Some(word) => self.instruct(word),
                    // It is gone meanwhile, or nothing was ever there and this is among the monitor's own words.
                    None => self.fetch(),
                }
            }
            other => log::crash(format_args!(
                "the guest stopped at {:#x} for {other:#x}: ESR {esr:#x}, FAR {far:#x}",
                self.vcpu.cpu.pc
            )),
        }
    }

    fn raise(&mut self, trap: Trap) {
        // The address is in `cpu.pc` as well.
        let _ = el1::raise(&mut self.vcpu, trap);
    }

    /// Whether the page at the PC ran itself, and is to have a copy as another word can do what `word` does.
    fn wants_copy(&self, word: u32) -> bool {
        let pc = self.regime.untag(self.vcpu.cpu.pc, true);
        let guest = self.guest();
        let can_wait = match vet(word, &guest) {
            // What another word does as well, nothing here does by hand.
            Fate::Word(_) => false,
            Fate::Stub(_) => true,
            Fate::Same | Fate::Trap => return false,
        };
        let frame = tables::of(self.system.number, |tables| {
            let leaf = walk(&self.regime, pc, Access::Fetch, self.rights()).ok()?;
            (tables.mapped(pc) == Mapped::Code).then(|| leaf.at(pc) & !(PAGE - 1))
        });
        let Some(frame) = frame else { return false };
        copies::want(frame, pc & !(PAGE - 1), &guest, can_wait)
    }

    /// What the copies of the code that runs depend on.
    fn guest(&self) -> Guest {
        Guest {
            kernel: (!at_el0(&self.vcpu)).then_some(KERNEL),
            ..self.guest
        }
    }

    /// Whether EL1's code must not have the page of this mapping at `at` as its own.
    fn is_others(&self, leaf: &Leaf, at: u64) -> bool {
        let is_high = at >> 63 != 0;
        let kernels_low = !is_high && self.regime.on && !leaf.allows.user;
        // The high half of EL1's tables is the same with PAN.
        !at_el0(&self.vcpu)
            && (is_high && leaf.allows.user || kernels_low && tables::is_kernel_kept_out())
    }

    /// There is no code at the PC yet.
    fn fetch(&mut self) {
        let (el0, rights) = (at_el0(&self.vcpu), self.rights());
        let pc = self.regime.untag(self.vcpu.cpu.pc, true);
        let va = pc & !(PAGE - 1);
        copies::make_room();
        let owner = Owner::of(&self.regime, pc, el0);
        let known = owner.and_then(|owner| regions::known(owner, va));
        let mut stubs = known.map_or(Stubs::Unasked, Stubs::At);
        let guest = self.guest();
        loop {
            let done = tables::of(self.system.number, |tables| {
                let leaf = walk(&self.regime, pc, Access::Fetch, rights).map_err(|f| f.status())?;
                let frame = leaf.at(pc) & !(PAGE - 1);
                ram(frame).ok_or(NOTHING_THERE)?;
                if let (Stubs::At(at), Some(owner)) = (stubs, owner)
                    && !regions::is_open(owner, at)
                {
                    return Ok(Err(Needed::Stubs));
                }
                Ok(
                    copies::get(frame, va, &guest, stubs, owner).map(|code| match code {
                        Code::Copy(copy) => tables.map_copy(va, &leaf, copy),
                        Code::Itself => {
                            let loads = !leaf.allows.device
                                && !self.is_others(&leaf, pc)
                                && !(guest.has_other_view && tables::is_edge(pc))
                                && leaf.check(Access::Read, rights.user, rights.pan).is_ok();
                            tables.map_code(va, &leaf, el0, loads);
                        }
                    }),
                )
            });
            match done {
                Ok(Ok(())) => return,
                Ok(Err(Needed::ProgramsAlone)) => tables::keep_kernel_out(),
                Ok(Err(Needed::Stubs)) => {
                    let near = owner.and_then(|owner| regions::near(&self.regime, owner, va));
                    stubs = near.map_or(Stubs::Nowhere, Stubs::At);
                }
                Err(status) => return self.raise(Trap::Fetch(status)),
            }
        }
    }

    /// The word at `pc`, a load, was done by hand as it has hit a copy of code. If it does so often it gets a stub.
    fn has_hit_a_copy(&mut self, pc: u64, word: u32) {
        let guest = self.guest();
        let pc = self.regime.untag(pc, true);
        if load_through(word, &guest, pc).is_none() {
            return;
        }
        let rights = self.rights();
        let leaf = tables::of(self.system.number, |_| {
            walk(&self.regime, pc, Access::Fetch, rights)
        });
        if let Ok(leaf) = leaf {
            let n = (pc % PAGE / 4) as usize;
            copies::load(leaf.at(pc) & !(PAGE - 1), pc & !(PAGE - 1), &guest, n);
        }
    }

    /// A load or a store did not go through. `in_other_view`: it was one of a stub that goes through the other view.
    fn data(&mut self, esr: u64, far: u64, in_other_view: bool) {
        let Some(word) = instruction(&self.regime, &self.vcpu) else {
            // The system has taken the code away without a `TLBI` so far, as when it clears an access flag, and the CPU still has it. The
            // system hears of that first. Without it, the same access would fault for ever.
            return self.fetch();
        };
        let rights = Rights::of_word(&self.regime, &self.vcpu, word);
        // To the CPU, maintenance of a cache is a write.
        let maintains = matches!(decode(word), Inst::Sys { op, .. } if op != ZVA);
        // The stub of a store may begin with a load.
        let stores = decode(word)
            .access()
            .is_some_and(|access| access.store && !access.load);
        let write = (esr & WRITE != 0 || stores) && !maintains;
        let access = if write { Access::Write } else { Access::Read };
        let at = self.regime.untag(far, false);
        let el0 = at_el0(&self.vcpu);
        let own = self.rights();
        let is_edge = self.guest.has_other_view && tables::is_edge(at);
        let mut has_hit_a_copy = false;
        let found = tables::of(self.system.number, |tables| {
            let leaf = walk(&self.regime, at, access, rights)?;
            let is_others =
                self.is_others(&leaf, at) || leaf.check(access, own.user, own.pan).is_err();
            if is_others || esr & 0x3f == UNALIGNED || is_edge {
                return Ok((leaf, false));
            }
            let to = leaf.at(at);
            if in_other_view {
                let other = tables::other_view(at)
                    .filter(|_| !leaf.allows.device && ram(to).is_some())
                    .map(|other| tables.map_other(at, other, &leaf));
                return Ok((leaf, other.is_some()));
            }
            has_hit_a_copy = tables.mapped(at) == Mapped::Copy;
            if has_hit_a_copy {
                return Ok((leaf, false));
            }
            // The machine can't tell the system's exclusive pair at a device what it was: by hand they are plain stores.
            if memory::device(to).is_some() && !self.guest.whole_stores {
                tables.map_device(at, &leaf, el0);
                return Ok((leaf, true));
            }
            let map =
                !leaf.allows.device && ram(to).is_some() && !(write && regions::is_watched(to));
            if map {
                tables.map(at, &leaf, el0);
            }
            Ok((leaf, map))
        });
        let unaligned = esr & 0x3f == UNALIGNED;
        // What the CPU alone would not do: an ordered access that is not aligned. The rest is the guest's wish.
        let strict = self.is_strict();
        match found {
            Err(_) if maintains => self.instruct(word),
            Err(_) if unaligned && strict => self.raise(Trap::Unaligned { va: far, write }),
            // The system's own load may fault elsewhere: see `inplace::EDGE`.
            Err(_) if in_other_view => self.access(word),
            Err(fault) => self.refuse(word, far, write, Some(fault)),
            Ok((_, true)) => {}
            Ok(_) if maintains => self.instruct(word),
            Ok((leaf, false))
                if unaligned && strict
                    || leaf.allows.device && !at.is_multiple_of(alignment(word)) =>
            {
                self.raise(Trap::Unaligned { va: far, write });
            }
            Ok((leaf, false)) if memory::answers(leaf.at(at)) => {
                let pc = self.vcpu.cpu.pc;
                self.access(word);
                if has_hit_a_copy {
                    self.has_hit_a_copy(pc, word);
                }
            }
            Ok(_) => self.raise(Trap::External { va: far, write }),
        }
    }

    /// Does a load or store by hand.
    fn access(&mut self, word: u32) {
        let vectors = decode(word).uses().v | decode(word).defs().v != 0;
        if vectors {
            way::store_vectors(&mut self.vcpu.cpu);
        }
        let rights = Rights::of_word(&self.regime, &self.vcpu, word);
        let mut memory = ByHand {
            regime: &self.regime,
            rights,
            held_up: None,
        };
        let done = loop {
            // No other vCPU gets past a `TLBI` between a walk of this and its access.
            let done = tables::of(self.system.number, |_| {
                by_hand::access(&mut self.vcpu, word, &mut memory)
            });
            let Some((pa, len)) = memory.held_up.take() else {
                break done;
            };
            regions::before_write(pa, len);
        };
        if vectors {
            way::load_vectors(&self.vcpu.cpu);
        }
        // The interrupt controller may have been written.
        self.vcpu.private.pending |= el1::LOOK;
        match done {
            Ok(()) => {
                self.go_on();
                if self.vcpu.cpu.excl_addr != Cpu::RESET.excl_addr {
                    copies::see_clrex();
                }
            }
            Err(Undone::Fault(runtime::Access { va, write })) => {
                let access = if write { Access::Write } else { Access::Read };
                let at = self.regime.untag(va, false);
                match walk(&self.regime, at, access, rights) {
                    // Another vCPU has mapped it since the access looked: the instruction runs again.
                    Ok(leaf) if memory::answers(leaf.at(at)) => {}
                    found => self.refuse(word, va, write, found.err()),
                }
            }
            Err(Undone::Unaligned(runtime::Access { va, write })) => {
                self.raise(Trap::Unaligned { va, write });
            }
            Err(Undone::Unknown) => self.unknown(word),
        }
    }

    /// `word` cannot access `va`. Without a `fault`, nothing answers there.
    fn refuse(&mut self, word: u32, va: u64, write: bool, fault: Option<Fault>) {
        let Some(fault) = fault else {
            return self.raise(Trap::External { va, write });
        };
        // An atomic that could not even read fails as a load.
        let first = decode(word)
            .access()
            .filter(|asked| write && asked.load)
            .and_then(|_| {
                let at = self.regime.untag(va, false);
                let rights = Rights::of_word(&self.regime, &self.vcpu, word);
                walk(&self.regime, at, Access::Read, rights).err()
            });
        self.raise(Trap::Data {
            va,
            write: write && first.is_none(),
            fault: first.unwrap_or(fault),
        });
    }

    /// On behind the instruction.
    fn go_on(&mut self) {
        self.vcpu.cpu.pc = self.vcpu.cpu.pc.wrapping_add(4);
    }

    fn eret(&mut self) {
        let regime = &self.regime;
        let _ = el1::eret(&mut self.vcpu, |vcpu, pc| {
            let pc = regime.untag(pc, true);
            let found = walk(regime, pc, Access::Fetch, Rights::of(regime, vcpu));
            found.map(|_| ()).map_err(|fault| fault.status())
        });
    }

    fn unknown(&mut self, word: u32) {
        let (inst, pc) = (decode(word), self.vcpu.cpu.pc);
        if !matches!(inst, Inst::Undefined(_)) {
            system::once(
                Said::Word(word),
                format_args!("{inst:?} is not known, at {pc:#x}"),
            );
        }
        self.raise(Trap::Undefined(word));
    }

    /// Does the instruction `word`, which the CPU did not.
    fn instruct(&mut self, word: u32) {
        let inst = decode(word);
        let float = match inst {
            Inst::Mrs { reg, .. } | Inst::Msr { reg, .. } => {
                matches!(reg, a64::SysReg::FPCR | a64::SysReg::FPSR)
            }
            _ => inst.uses().v | inst.defs().v != 0,
        };
        if float && self.vcpu.private.ctx.has(Ctx::FP_TRAPPED) {
            return self.raise(Trap::FloatTrapped);
        }
        match inst {
            Inst::Undefined(_) => self.raise(Trap::Undefined(word)),
            _ if !system::identity().offers(inst.need()) => self.raise(Trap::Undefined(word)),
            Inst::Exc {
                op: ExcOp::Hvc,
                imm,
            } => self.hvc(imm),
            Inst::Exc { .. } => self.raise(Trap::Undefined(word)),
            Inst::Eret { .. } => self.eret(),
            Inst::Mrs { rt, reg } if !in_the_cpu(reg) => {
                match self.system.read(&mut self.vcpu, reg) {
                    Some(value) => {
                        if let Some(x) = self.vcpu.cpu.x.get_mut(usize::from(rt.0)) {
                            *x = value;
                        }
                        self.go_on();
                    }
                    None => self.raise(Trap::Undefined(word)),
                }
            }
            Inst::Msr { reg, rt } if !in_the_cpu(reg) => self.write(word, reg, self.value(rt)),
            Inst::MsrImm { .. } => self.write(word, a64::SysReg((word >> 5) as u16), 0),
            Inst::Hint {
                op: HintOp::Wfi, ..
            } => {
                if el1::allows(&self.vcpu, word) {
                    self.go_on();
                    self.sleep(|system, vcpu| system.wakes(vcpu).then_some(()));
                } else {
                    self.raise(Trap::Undefined(word));
                }
            }
            Inst::Hint {
                op: HintOp::Wfe, ..
            } => {
                if el1::allows(&self.vcpu, word) {
                    self.go_on();
                } else {
                    self.raise(Trap::Undefined(word));
                }
            }
            Inst::Sys { op, rt } => self.operate(word, op, self.value(rt)),
            // For what it does itself, the CPU has looked at the stack pointer.
            _ if inst.access().is_some() && self.has_bad_stack(&inst) => {
                self.raise(Trap::MisalignedSp);
            }
            _ if inst.access().is_some() => match self.misplaced(word) {
                Some(Reach { va, write, .. }) => self.raise(Trap::Unaligned { va, write }),
                None => self.access(word),
            },
            Inst::Barrier {
                op: BarrierOp::Clrex,
                ..
            } => {
                self.vcpu.cpu.excl_addr = Cpu::RESET.excl_addr;
                self.go_on();
            }
            _ => {
                way::store_vectors(&mut self.vcpu.cpu);
                let tags = self.guest.data_tags.low;
                if inplace::operate(&mut self.vcpu.cpu, tags, word) {
                    if self.vcpu.cpu.fpcr & !way::FPCR != 0 {
                        copies::distrust_fpcr();
                    }
                    way::load_vectors(&self.vcpu.cpu);
                    self.go_on();
                } else {
                    self.unknown(word);
                }
            }
        }
    }

    /// Whether every access has to be aligned: by the system's wish, or as all memory is a device's.
    fn is_strict(&self) -> bool {
        let sctlr = self.vcpu.private.regs[el1::Place::Sctlr as usize];
        sctlr & 2 != 0 || !self.regime.on
    }

    /// What `word` reaches, a load or a store that the CPU has not tried, if it is not aligned and has to be.
    fn misplaced(&self, word: u32) -> Option<Reach> {
        let reach = by_hand::reach(&self.vcpu, &decode(word))?;
        if reach.va.is_multiple_of(alignment(word)) {
            return None;
        }
        let access = if reach.write {
            Access::Write
        } else {
            Access::Read
        };
        let is_devices = || {
            let rights = Rights::of_word(&self.regime, &self.vcpu, word);
            let at = self.regime.untag(reach.va, false);
            tables::of(self.system.number, |_| {
                walk(&self.regime, at, access, rights).is_ok_and(|leaf| leaf.allows.device)
            })
        };
        (self.is_strict() || is_devices()).then_some(reach)
    }

    /// Whether the address of this access is the stack pointer's, which has to be a multiple of 16 and isn't.
    fn has_bad_stack(&self, inst: &Inst) -> bool {
        const SA: u64 = 1 << 3;
        const SA0: u64 = 1 << 4;
        let sctlr = self.vcpu.private.regs[el1::Place::Sctlr as usize];
        let looks = sctlr & if at_el0(&self.vcpu) { SA0 } else { SA } != 0;
        looks && inst.uses().x >> Reg::SP.0 & 1 != 0 && self.vcpu.cpu.sp & 15 != 0
    }

    fn value(&self, register: Reg) -> u64 {
        let x = self.vcpu.cpu.x.get(usize::from(register.0));
        x.copied().unwrap_or(0)
    }

    fn write(&mut self, word: u32, register: a64::SysReg, value: u64) {
        match self.system.write(&mut self.vcpu, register, value) {
            Some(effect) => {
                if effect == Effect::Paging {
                    self.translate();
                }
                self.go_on();
            }
            None => self.raise(Trap::Undefined(word)),
        }
    }

    /// `TLBI`, `IC`, `DC` and `AT`.
    fn operate(&mut self, word: u32, op: SysOp, value: u64) {
        const CACHES: u16 = 7;
        const TLBI: u16 = 8;
        const TLBI_NXS: u16 = 9;
        if !el1::allows(&self.vcpu, word) {
            return self.raise(Trap::Undefined(word));
        }
        if let Some((access, user, pan)) = el1::at(&self.vcpu, op) {
            let at = self.regime.untag(value, false);
            let rights = Rights {
                user,
                pan: pan && self.regime.on,
            };
            let found = walk(&self.regime, at, access, rights);
            el1::set_par(&mut self.vcpu, at, found);
            return self.go_on();
        }
        match (op.op1(), op.crn(), op.crm(), op.op2()) {
            // IC IVAU
            (3, CACHES, 5, 1) => {
                let Some(pa) = self.maintained(value) else {
                    return;
                };
                if copies::forget(pa & !(PAGE - 1)) {
                    all_have_left();
                }
            }
            // IC IALLUIS, IC IALLU
            (0, CACHES, 1 | 5, 0) => {
                copies::forget_all();
                all_have_left();
            }
            // DC ZVA, which goes through where it is allowed and the memory is there.
            (3, CACHES, 4, 1) if self.regime.on => return self.access(word),
            (3, CACHES, 4, 1) => {
                return self.raise(Trap::Unaligned {
                    va: value,
                    write: true,
                });
            }
            // DC by address, and by set and way: the machine's caches are one with those of its devices.
            (0, CACHES, 6, 1) | (3, CACHES, 10..=14, 1) => {
                if self.maintained(value).is_none() {
                    return;
                }
            }
            (0, CACHES, 6 | 10 | 14, 2) => {}
            (0, TLBI | TLBI_NXS, crm, op2) => {
                let Some((op, all)) = mmu::tlbi(crm, op2, value, &self.regime) else {
                    return self.unknown(word);
                };
                if all {
                    let mut code = false;
                    tables::all(|tables| code |= tables.invalidate(op));
                    // Another vCPU may be in a stub with a loop of that code, and stay there for long.
                    if code && copies::has_loops() {
                        all_have_left();
                    }
                } else {
                    tables::of(self.system.number, |tables| {
                        tables.invalidate(op);
                    });
                }
            }
            _ => return self.unknown(word),
        }
        self.go_on();
    }

    /// Where the memory at `va` is, for the maintenance of a cache, which needs the right to read it. `None`:
    /// the vCPU has an exception instead.
    fn maintained(&mut self, va: u64) -> Option<u64> {
        let at = self.regime.untag(va, false);
        match walk(&self.regime, at, Access::Read, self.rights()) {
            Ok(leaf) => Some(leaf.at(at)),
            Err(fault) => {
                self.raise(Trap::Maintenance { va, fault });
                None
            }
        }
    }

    /// Sleeps until `found` has something: it is asked now, and after every interrupt.
    fn sleep<T>(&mut self, found: impl Fn(&System, &mut Vcpu) -> Option<T>) -> T {
        loop {
            self.system.attend(&mut self.vcpu);
            if let Some(found) = found(&self.system, &mut self.vcpu) {
                return found;
            }
            way::sleep();
        }
    }

    fn wait_for_orders(&mut self) -> (u64, u64) {
        let power = &system::power()[self.system.number];
        self.sleep(|_, _| power.orders())
    }

    fn hvc(&mut self, immediate: u16) {
        const SYSTEM_RESET: u64 = 0x8400_0009;
        let power = system::power();
        match psci::hvc(&mut self.vcpu, immediate, Numbering::By16, power) {
            Call::Done => {}
            Call::Goto(_) => return,
            Call::Wake(cpu) => system::wake(cpu),
            Call::Suspend => self.sleep(|system, vcpu| system.wakes(vcpu).then_some(())),
            // The kernel spins on.
            Call::AwaitKick | Call::Kick(_) => {}
            Call::Off => {
                power[self.system.number].set_off();
                let (pc, x0) = self.wait_for_orders();
                return self.start(pc, x0);
            }
            Call::SystemSuspend { entry, context } => {
                self.sleep(|system, vcpu| system.wakes(vcpu).then_some(()));
                return self.start(entry, context);
            }
            Call::NoCpu(cpu) => system::once(
                Said::NoCpu(cpu),
                format_args!(
                    "the ARM system starts a CPU that it calls {cpu:#x}, and there is none: this machine has {}, and the last one is {:#x}",
                    power.len(),
                    Numbering::By16.affinity(power.len() - 1)
                ),
            ),
            Call::NotOffered(function) => system::once(
                Said::Call(function),
                format_args!(
                    "a hypervisor's function {function:#x} is asked for, which is not offered"
                ),
            ),
            Call::Unknown(function) => system::once(
                Said::Call(function),
                format_args!("hvc with function {function:#x}, which there is none of"),
            ),
            Call::SystemOff => way::off(),
            Call::SystemReset => {
                way::firmware(SYSTEM_RESET, [0; 3]);
            }
        }
        self.go_on();
    }
}

/// Whether an exception with this ESR and FAR is a page that a stub of the region at `region` lacks, and not one that the
/// guest's instruction asked for.
fn lacks(esr: u64, far: u64, region: u64) -> bool {
    match esr >> 26 & 63 {
        class::FETCH => true,
        class::DATA => far.wrapping_sub(region) < regions::OWN_PAGES * PAGE,
        _ => false,
    }
}

/// What the address of `word` has to be a multiple of in a device's memory. A block can't be zeroed there.
fn alignment(word: u32) -> u64 {
    let inst = decode(word);
    let bytes = inst.access().map_or(1, |access| u64::from(access.bytes));
    match inst {
        Inst::LoadPair { .. }
        | Inst::StorePair { .. }
        | Inst::VLoadPair { .. }
        | Inst::VStorePair { .. } => bytes / 2,
        Inst::VMulti { esz, .. } | Inst::VLane { esz, .. } | Inst::VLoadDup { esz, .. } => {
            esz.bytes().into()
        }
        Inst::Sys { .. } if bytes != 0 => u64::MAX,
        _ => bytes.max(1),
    }
}

/// The registers that the CPU has the truth of, or [`inplace::operate`].
fn in_the_cpu(register: a64::SysReg) -> bool {
    use a64::SysReg;
    matches!(register, SysReg::FPCR | SysReg::FPSR | SysReg::NZCV)
}

/// What must not change under the mappings that a vCPU keeps. For a table's address, ARM asks for a new ASID
/// or a TLBI.
fn common(regime: &Regime) -> Regime {
    let of = |half: Option<mmu::Half>| half.map(|half| mmu::Half { table: 0, ..half });
    Regime {
        asid: 0,
        low: of(regime.low),
        high: of(regime.high),
        ..*regime
    }
}
