//! What a vCPU does besides running translated code, how often, and how long it takes: with the feature
//! `counts`, for whoever looks for what to make faster. Without it, nothing here is any code.
//!
//! All of a vCPU's time belongs to something. From [`left`] to the next [`enter`], it is that of the reason why
//! code was left, which [`about`] can say better than [`Left`] does, but for the parts that [`part`] was given.
//! From `enter` to `left` it is translated code's own, with the way in and out.
//!
//! So a line of the log for a reason, such as `TLBI VMALLE1`, is without its parts, such as `- a TLBI's work on the
//! units`, and all lines together are all of the time. What those reasons take that had parts, with these, is told in
//! lines that say so. A part may have parts of its own, and its line is without them too.
//!
//! Counting takes time itself, which is in the lines that it is for: one line says how long one change of the reason
//! takes and how long one part, and how many instructions were timed besides. `cargo xtask budget` makes of a log what
//! share each thing has, and what of it is counting at most.
//!
//! The log gets the sum of all vCPUs when the ARM system switches itself off, and when a program asks for it
//! by the instruction `hlt #0x7a12`; `hlt #0x7a11` begins again from nothing, and `hlt #0x7a13` only marks the time in the `timeline`.
//! What stands still just now is told by `hlt #0x7a14`: `quiet`. For a system whose programs don't,
//! it gets the sum since the start every 10 seconds, and with it the ARM instructions that Rust did the most for.
/// What the monitor leaves the virtual machine for by itself.
#[derive(Clone, Copy)]
pub(crate) enum Exit {
    Timer,
    End,
    Send,
    Device,
}

#[cfg(not(feature = "counts"))]
pub(crate) use off::*;
#[cfg(feature = "counts")]
pub(crate) use on::*;

use runtime::Part;

/// What time went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(not(feature = "counts"), expect(dead_code, reason = "only counted"))]
pub(crate) enum What {
    /// Translated code of EL0, or of EL1.
    Units(bool),
    /// A jump to an address that the unit does not know, and one that it can be linked to.
    Lookup,
    Link,
    /// A gate that was shut.
    Shut,
    Svc,
    Eret,
    Hvc,
    /// By their number.
    Read(u16),
    Write(u16),
    /// `TLBI`, `IC`, `DC` or `AT`, by its number.
    Maintain(u16),
    Dsb,
    Wfi,
    Pause,
    /// A kernel's wait for a [kick](el1::psci::Call::AwaitKick).
    AwaitKick,
    /// Asking the host to run whoever was kicked.
    RunNext,
    /// Having the host throw a vCPU out of the guest that doesn't answer.
    ThrowsOut,
    /// An instruction, or a part of it, that Rust does: on registers, and with memory. The first is also what
    /// an exception counts as that has no name here.
    Operate,
    Memory,
    /// A fault that a page was mapped for, one where the access is done by hand, and one that ARM has too.
    Filled,
    ByHand(Target),
    DataAbort,
    FloatFault,
    Interrupted,
    /// Parts of any of the above: watching for work, and asleep; finding a page of ARM code; copying it; translating; the
    /// waits for what the translation file has; what a `TLBI` does to the mappings, and to the units.
    Watches,
    Asleep,
    /// What can wait, done before a sleep.
    Spare,
    /// Other page tables that a unit went on with.
    Switch,
    CodePage,
    CopyCode,
    Translate,
    Stored,
    Unmap,
    Uncache,
    /// Sending an interrupt to another vCPU because the ARM system has something for it, and to one or all for an
    /// answer.
    Call(Them),
    Ask(Them),
    /// Waiting, in any of the above: for a lock, and for other vCPUs to answer. See [`waits`].
    Locked,
    Others(Them),
    /// The runtime's own.
    Of(Part),
}

/// What another vCPU was at when it was sent an interrupt, or of several the last of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(not(feature = "counts"), expect(dead_code, reason = "only counted"))]
pub(crate) enum Them {
    #[default]
    Runs,
    /// The host has given its CPU to somebody else.
    PutOff,
    /// It has nothing to do, so the host has to start it.
    Asleep,
}

/// Where an access that is done by hand goes. Below 1 GiB, where the machine's own devices are, it is the 64 KiB, with the
/// top bit set. From there on it is the GiB, and above that the kind of memory that ARM's tables say it is. The devices
/// are below 4 GiB. What a device shares with ARM lies past the RAM, and is to be mapped: by
/// hand each access takes some 10 us.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target(u16);

impl Target {
    const OWN: u16 = 1 << 15;

    pub(crate) fn new(pa: u64, memory: u8) -> Target {
        if pa < 1 << 30 {
            return Target((pa >> 16) as u16 | Target::OWN);
        }
        let kind = if memory & 0xf0 == 0 { memory >> 2 } else { 4 };
        Target((pa >> 30) as u16 & 0xfff | u16::from(kind) << 12)
    }
}

#[cfg(not(feature = "counts"))]
mod off {
    use super::{Exit, Them, What};
    use a64::SysReg;
    use runtime::Left;
    use state::Vcpu;

    pub(crate) fn begin() {}
    pub(crate) fn enter() {}
    pub(crate) fn left(_: bool, _: &Left) {}
    pub(crate) fn looked_up(_: &Vcpu, _: &Left) {}
    pub(crate) fn short(_: bool, _: What) {}
    pub(crate) fn tlbi(_: bool) {}
    pub(crate) fn about(_: What) {}
    pub(crate) fn part<T>(_: What, run: impl FnOnce() -> T) -> T {
        run()
    }
    pub(crate) fn listens(_: What) {}
    pub(crate) fn listens_and_goes_on() {}
    pub(crate) fn exit<T>(_: Exit, run: impl FnOnce() -> T) -> T {
        run()
    }
    pub(crate) fn device(_: u64, _: Option<u64>) {}
    pub(crate) fn calls(_: u64) {}
    pub(crate) fn heard() {}
    pub(crate) fn timer(_: u64) {}
    pub(crate) fn interrupts() {}
    pub(crate) fn reads(_: SysReg, _: Option<u64>) {}
    pub(crate) fn tables(_: u64) {}
    pub(crate) fn waits(_: u32, turn: impl FnOnce()) {
        turn();
    }
    pub(crate) fn waits_for(_: impl Fn(u32) -> bool, turn: impl FnOnce()) {
        turn();
    }
    pub(crate) fn sends(_: fn(Them) -> What, _: impl Fn(u32) -> bool, send: impl FnOnce()) {
        send();
    }
    pub(crate) fn asked(_: u32) -> bool {
        false
    }
    pub(crate) fn tell() {}
    #[cfg(feature = "selftest")]
    pub(crate) fn make_due() {}
    #[cfg(feature = "selftest")]
    pub(crate) fn told() -> u64 {
        0
    }
    #[cfg(feature = "selftest")]
    pub(crate) fn deaf_to(_: What) -> Option<u64> {
        None
    }
}

#[cfg(feature = "counts")]
mod on {
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;
    use core::cell::{Cell, UnsafeCell};
    use core::sync::atomic::{
        AtomicBool, AtomicPtr, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    };
    use core::{ptr, slice};

    use a64::{SysOp, SysReg};
    use runtime::{Hints, Host, Left, Part, Peek, Reach, Translate, Undone};
    use state::{Cpu, Vcpu};
    use unit::{Ctx, Stub, Unit};

    use super::{Target, Them, What};
    use crate::deaf::{Deaf, Wait};
    pub(crate) use crate::exits::timed as exit;
    use crate::frames::FRAME;
    use crate::lock::Lock;
    use crate::{
        apic, exits, heap, hearing, host, late, log, patience, percpu, quiet, samples, start,
        timeline, x86,
    };

    /// Places for different things, more than there are.
    const SLOTS: usize = 512;
    /// Places for instructions that Rust does, or has a part in. Those that come when all are taken are not told.
    const WORDS: usize = 2048;
    /// What a [`Target`] says of the memory, a device's first.
    const KINDS: [&str; 5] = ["nGnRnE", "nGnRE", "nGRE", "GRE", "normal memory"];
    /// So many of them the log gets.
    const TOLD: usize = 30;
    /// And so many of those that the longest work without an ear was.
    const BUSIEST: usize = 5;
    /// No interrupt is to wait for so many microseconds for anything that this program does in one piece.
    const DEAF: u64 = 200;
    const SECONDS: u64 = 10;

    /// What it is for, how often that came, and its cycles.
    type Slot = (AtomicU64, AtomicU64, AtomicU64);

    const fn empty() -> Slot {
        (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0))
    }

    /// One vCPU's. Only it writes, and any may read.
    struct Table {
        slots: [Slot; SLOTS],
        /// What it had no ear for interrupts for, longer than [`DEAF`], and the longest of these in place of the sum.
        deaf: [Slot; SLOTS],
        /// The same without the waits for other vCPUs.
        busy: [Slot; SLOTS],
        ear: Cell<Deaf>,
        /// The same as `slots` with the parts, for what had any.
        whole: [Slot; SLOTS],
        words: [Slot; WORDS],
        /// The same for what is done on registers alone, by what it [`met`] as well.
        numbers: [Slot; WORDS],
        now: Cell<Now>,
        /// When the last turn of a wait was over, and what it was for.
        waited: Cell<(u64, What)>,
        /// The last wait for other vCPUs.
        wait: Cell<Wait>,
        /// The longest of those: when it began, how long it was, and of the others the one that had been at one thing for longest: its number,
        /// at what, and for how long.
        stood: [AtomicU64; 5],
        /// What it is at, and since when, for the others.
        at: [AtomicU64; 2],
        /// What each vCPU was at when this one last sent it an interrupt, for the same reason that is on now.
        sent: [Cell<Them>; abi::MAX_CPUS as usize],
        /// The same as `now` for whoever asks when it was.
        line: UnsafeCell<timeline::Line>,
        #[cfg(feature = "selftest")]
        told: Cell<u64>,
    }

    // SAFETY: `now`, `ear`, `waited`, `wait`, `sent`, `line` and `told` are its own vCPU's alone.
    unsafe impl Sync for Table {}

    #[derive(Clone, Copy)]
    struct Now {
        what: What,
        since: u64,
        /// Cycles since then that went to parts.
        parts: u64,
    }

    impl Table {
        #[expect(
            clippy::declare_interior_mutable_const,
            reason = "only statics begin with it"
        )]
        const EMPTY: Table = Table {
            slots: [const { empty() }; SLOTS],
            deaf: [const { empty() }; SLOTS],
            busy: [const { empty() }; SLOTS],
            ear: Cell::new(Deaf::NEW),
            whole: [const { empty() }; SLOTS],
            words: [const { empty() }; WORDS],
            numbers: [const { empty() }; WORDS],
            now: Cell::new(Now {
                what: What::Interrupted,
                since: 0,
                parts: 0,
            }),
            waited: Cell::new((0, What::Locked)),
            wait: Cell::new(Wait::NEW),
            stood: [const { AtomicU64::new(0) }; 5],
            at: [const { AtomicU64::new(0) }; 2],
            sent: [const { Cell::new(Them::Runs) }; abi::MAX_CPUS as usize],
            line: UnsafeCell::new(timeline::Line::NEW),
            #[cfg(feature = "selftest")]
            told: Cell::new(0),
        };
    }

    /// The first of [`each`], once there are some.
    static TABLES: AtomicPtr<Table> = AtomicPtr::new(ptr::null_mut());
    /// Nobody's, for [`cost`]. It is of whoever holds [`TELLING`].
    static TRIED: Table = Table::EMPTY;
    /// One vCPU tells at a time.
    static TELLING: Lock<()> = Lock::new(());

    /// When the log gets the next sum, in cycles, or 0 before the first is due.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    /// Whether a program has asked for sums, so that they are its own.
    static ASKED: AtomicBool = AtomicBool::new(false);

    /// How many vCPUs there are, the monitor's own among them.
    fn vcpus() -> usize {
        start::boot().cpus as usize + 1
    }

    /// Gets a table for each vCPU. For the first one, before another is let on. They are no statics, as the image has to fit where the
    /// VMM puts it, and sixty-four of them were most of that.
    pub(crate) fn begin() {
        let len = (vcpus() * size_of::<Table>()) as u64;
        let Some(at) = heap::zeroed_row(len.div_ceil(FRAME)) else {
            log::crash(format_args!("the heap is too small for the counts"))
        };
        let first = heap::reach(at).cast::<Table>();
        for n in 0..vcpus() {
            // SAFETY: so many tables fit into the frames.
            let table = unsafe { first.add(n) };
            // SAFETY: the frames are ours alone and aligned for any type. `TRIED` is as it began: nobody tells before there are tables.
            unsafe { ptr::copy_nonoverlapping(&raw const TRIED, table, 1) };
        }
        TABLES.store(first, Release);
    }

    /// Each vCPU's, by its number.
    fn each() -> &'static [Table] {
        let first = TABLES.load(Acquire);
        assert!(!first.is_null(), "counted before there are tables");
        // SAFETY: `begin` has made so many there, for good.
        unsafe { slice::from_raw_parts(first, vcpus()) }
    }

    fn mine() -> &'static Table {
        &each()[percpu::me().number as usize]
    }

    /// A number other than 0 for each, and back.
    fn number(what: What) -> u64 {
        let (kind, detail) = match what {
            What::Units(el1) => (1, el1.into()),
            What::Lookup => (2, 0),
            What::Link => (3, 0),
            What::Shut => (11, 0),
            What::Svc => (4, 0),
            What::Eret => (5, 0),
            What::Hvc => (6, 0),
            What::Read(register) => (7, register),
            What::Write(register) => (8, register),
            What::Maintain(op) => (9, op),
            What::Dsb => (10, 0),
            What::Wfi => (12, 0),
            What::Pause => (13, 0),
            What::AwaitKick => (40, 0),
            What::RunNext => (41, 0),
            What::ThrowsOut => (42, 0),
            What::Operate => (14, 0),
            What::Memory => (15, 0),
            What::Filled => (16, 0),
            What::ByHand(target) => (17, target.0),
            What::DataAbort => (18, 0),
            What::FloatFault => (19, 0),
            What::Interrupted => (20, 0),
            What::Asleep => (21, 0),
            What::Watches => (35, 0),
            What::Spare => (36, 0),
            What::CodePage => (22, 0),
            What::CopyCode => (23, 0),
            What::Translate => (24, 0),
            What::Stored => (26, 0),
            What::Unmap => (27, 0),
            What::Uncache => (28, 0),
            What::Switch => (30, 0),
            What::Locked => (25, 0),
            What::Others(them) => (31, them as u16),
            What::Call(them) => (32, them as u16),
            What::Ask(them) => (33, them as u16),
            What::Of(part) => (34, part as u16),
        };
        kind << 16 | u64::from(detail)
    }

    const FIND: u16 = Part::Find as u16;
    const PLACE: u16 = Part::Place as u16;

    /// The field of PSTATE that an `MSR` of an immediate writes.
    fn field(register: u16) -> Option<&'static str> {
        let (op0, op1, op2) = (register >> 14, register >> 11 & 7, register & 7);
        match (op0, op1, op2) {
            (0, 0, 3) => Some("UAO"),
            (0, 0, 4) => Some("PAN"),
            (0, 0, 5) => Some("SPSel"),
            (0, 3, 1) => Some("SSBS"),
            (0, 3, 2) => Some("DIT"),
            (0, 3, 6) => Some("DAIFSet"),
            (0, 3, 7) => Some("DAIFClr"),
            _ => None,
        }
    }

    /// What a [`Them`] says.
    fn at(them: u16) -> &'static str {
        const PUT_OFF: u16 = Them::PutOff as u16;
        const ASLEEP: u16 = Them::Asleep as u16;
        match them {
            PUT_OFF => ", one without a CPU",
            ASLEEP => ", one asleep",
            _ => "",
        }
    }

    fn name(number: u64) -> alloc::string::String {
        use alloc::{format, string::String};
        let detail = number as u16;
        let register = |write| {
            let register = SysReg(detail);
            register
                .name(write)
                .map_or_else(|| format!("{register:?}"), String::from)
        };
        match number >> 16 {
            1 => format!("translated code of EL{detail}"),
            2 => "lookup".into(),
            3 => "link".into(),
            4 => "svc".into(),
            5 => "eret".into(),
            6 => "hvc".into(),
            7 => format!("mrs {}", register(false)),
            8 => match field(detail) {
                Some(field) => format!("msr {field}, #{}", detail >> 3 & 15),
                None => format!("msr {}", register(true)),
            },
            9 => {
                let op = SysOp(detail);
                op.name().map_or_else(|| format!("{op:?}"), String::from)
            }
            10 => "dsb".into(),
            11 => "shut gate".into(),
            12 => "wfi".into(),
            13 => "wfe, sev or yield".into(),
            40 => "a wait for the kick of a lock".into(),
            41 => "- having the host run who was kicked".into(),
            42 => "- having the host throw out who doesn't answer".into(),
            14 => "an instruction's work on registers".into(),
            15 => "an instruction's accesses".into(),
            16 => "fault: mapped".into(),
            17 if detail & Target::OWN != 0 => {
                format!(
                    "fault: by hand, at {:#x}",
                    u32::from(detail & !Target::OWN) << 16
                )
            }
            17 => format!(
                "fault: by hand, at {} GiB, {}",
                detail & 0xfff,
                KINDS[detail as usize >> 12]
            ),
            18 => "fault: the ARM system's".into(),
            19 => "fault of floating point".into(),
            20 => "interrupt".into(),
            21 => "- asleep".into(),
            35 => "- watching for work".into(),
            36 => "- what can wait".into(),
            22 => "- finding a page of code".into(),
            23 => "- copying a page of code".into(),
            24 => "- translating".into(),
            25 => "- waiting for a lock".into(),
            26 => "- reading the translation file".into(),
            27 => "- a TLBI's work on the mappings".into(),
            28 => "- a TLBI's work on the units".into(),
            29 => "- comparing the code programs share".into(),
            31 => format!("- waiting for other vCPUs{}", at(detail)),
            32 => format!("- an ARM interrupt to another vCPU{}", at(detail)),
            33 => format!("- asking other vCPUs{}", at(detail)),
            30 => "- changing the page tables behind a unit".into(),
            _ => match detail {
                FIND => "- looking for a unit at hand".into(),
                PLACE => "- putting a unit in the cache".into(),
                _ => "- keeping a new unit".into(),
            },
        }
    }

    /// The place of `number`, or a free one.
    fn slot(slots: &[Slot], number: u64) -> Option<&Slot> {
        let first = (number ^ number >> 7 ^ number >> 14) as usize;
        let mut at = (first..first + slots.len()).map(|at| &slots[at % slots.len()]);
        let slot = at.find(|slot| [0, number].contains(&slot.0.load(Relaxed)))?;
        slot.0.store(number, Relaxed);
        Some(slot)
    }

    fn add(slots: &[Slot], number: u64, cycles: u64, times: u64) {
        let Some(slot) = slot(slots, number) else {
            return;
        };
        slot.1.store(slot.1.load(Relaxed) + times, Relaxed);
        slot.2.store(slot.2.load(Relaxed) + cycles, Relaxed);
    }

    impl Table {
        fn add(&self, what: What, cycles: u64) {
            add(&self.slots, number(what), cycles, 1);
        }

        fn line<T>(&self, with: impl FnOnce(&mut timeline::Line) -> T) -> T {
            // SAFETY: a table is one vCPU's, and what is done with its line counts nothing, so there is no other reference.
            with(unsafe { &mut *self.line.get() })
        }

        fn changes(&self, now: u64, to: u32) {
            let is_tried = ptr::eq(self, &TRIED);
            self.at[0].store(to.into(), Relaxed);
            self.at[1].store(now, Relaxed);
            self.line(|line| timeline::change(line, now, to, !is_tried));
        }

        /// A part is over that began in the state `before`, when all this was about `what`: this goes on, which may be a part
        /// itself. Unless it is known now what all this is about.
        fn goes_back(&self, now: u64, before: u32, what: What) {
            let is = number(self.now.get().what);
            let is_same = is == number(what);
            self.changes(now, if is_same { before } else { is as u32 });
        }

        /// From here on it has no ear for an interrupt.
        fn grows_deaf(&self, now: u64) {
            let mut ear = self.ear.get();
            ear.begins(now, patience::stolen());
            self.ear.set(ear);
        }

        /// Of what it has no ear for now, a part has taken so many cycles without its own parts.
        fn had(&self, what: What, cycles: u64) {
            let mut ear = self.ear.get();
            ear.had(number(what), cycles);
            self.ear.set(ear);
        }

        /// One more turn of a wait for `cpus` is over, which began at `from` and was for `what`. If none was longer, it is noted who of them
        /// stood for longest meanwhile, and at what: whoever waits is often told of, and says nothing of why.
        fn waits(&self, from: u64, what: What, cpus: u64) {
            let (now, mut wait) = (x86::rdtsc(), self.wait.get());
            let (began, length) = wait.turn(from, now);
            self.wait.set(wait);
            // It is one part of what this vCPU has no ear for, however many turns it takes.
            self.had(what, length);
            let [is_of, longest, who, at, long] = &self.stood;
            if length <= longest.load(Relaxed) || length < start::boot().tsc_hz / 1000 {
                return;
            }
            let its = (0..).zip(each()).filter(|&(cpu, _)| cpus >> cpu & 1 != 0);
            let its = its.map(|(cpu, table)| {
                let [at, since] = table.at.each_ref().map(|its| its.load(Relaxed));
                (now.saturating_sub(since), cpu, at)
            });
            if let Some((stands, cpu, what)) = its.max()
                && (is_of.load(Relaxed) != began || stands > long.load(Relaxed))
            {
                who.store(cpu, Relaxed);
                at.store(what, Relaxed);
                long.store(stands, Relaxed);
            }
            is_of.store(began, Relaxed);
            longest.store(length, Relaxed);
        }

        /// It listens again, after it was about `what`.
        fn hears(&self, now: u64, what: What) {
            let hz = start::boot().tsc_hz;
            let mut ear = self.ear.get();
            let was = ear.ends(now, patience::stolen(), number(what), hz);
            self.ear.set(ear);
            let Some(its) = was else {
                return;
            };
            for (slots, length) in [(&self.deaf, its.length), (&self.busy, its.busy)] {
                if length > hz / 1_000_000 * DEAF
                    && let Some(slot) = slot(slots, its.what)
                {
                    slot.1.store(slot.1.load(Relaxed) + 1, Relaxed);
                    slot.2.fetch_max(length, Relaxed);
                }
            }
        }

        /// What is going on is this.
        fn about(&self, what: What) {
            self.now.set(Now {
                what,
                ..self.now.get()
            });
            self.line(|line| line.rename(number(what) as u32));
        }

        /// What was going on is over, and `next` begins, at the time that this gives.
        fn turn(&self, next: What) -> u64 {
            let now = x86::rdtsc();
            let before = self.now.replace(Now {
                what: next,
                since: now,
                parts: 0,
            });
            if before.since != 0 {
                let whole = now - before.since;
                self.add(before.what, whole - before.parts);
                if before.parts != 0 {
                    add(&self.whole, number(before.what), whole, 1);
                }
            }
            if matches!(next, What::Units(_)) {
                self.hears(now, before.what);
            } else if matches!(before.what, What::Units(_)) {
                self.grows_deaf(now);
            }
            self.sent.iter().for_each(|them| them.set(Them::Runs));
            self.changes(now, number(next) as u32);
            now
        }

        /// Runs a part of what is going on, whose time is not to count as that.
        fn part<T>(&self, what: What, run: impl FnOnce() -> T) -> T {
            let (around, state) = (self.now.get(), self.line(|line| line.state()));
            self.now.set(Now { parts: 0, ..around });
            let is_rest = matches!(what, What::Asleep | What::Watches);
            let taken = || is_rest.then(|| (percpu::taken_all(), percpu::taken(apic::TIMER)));
            let (from, before) = (x86::rdtsc(), taken());
            if is_rest {
                self.hears(from, around.what);
            }
            self.changes(from, number(what) as u32);
            let result = run();
            let to = x86::rdtsc();
            let cycles = to - from;
            if is_rest {
                self.grows_deaf(to);
                let (called, after) = (timeline::heard(), taken());
                let timers = |taken: Option<(u64, u64)>| taken.map(|(_, timers)| timers);
                let cause = if called != 0 {
                    called
                } else if timers(after) != timers(before) {
                    timeline::TIMER
                } else if after != before {
                    timeline::OTHER
                } else {
                    0
                };
                self.line(|line| line.because(cause));
            }
            let now = self.now.get();
            self.goes_back(to, state, around.what);
            self.add(what, cycles - now.parts);
            if !is_rest {
                self.had(what, cycles - now.parts);
            }
            self.now.set(Now {
                parts: around.parts + cycles,
                ..now
            });
            result
        }
    }

    /// Tells the sum if it is time to.
    fn tell_if_due(now: u64) {
        let due = NEXT.load(Relaxed);
        if now >= due && !ASKED.load(Relaxed) {
            let next = now + SECONDS * start::boot().tsc_hz;
            if NEXT.compare_exchange(due, next, Relaxed, Relaxed).is_ok() && due != 0 {
                #[cfg(feature = "selftest")]
                mine().told.update(|told| told + 1);
                tell();
                // That took milliseconds, which are nobody's but this build's.
                mine().grows_deaf(x86::rdtsc());
            }
        }
    }

    pub(crate) fn enter() {
        // `left` says which level's.
        mine().turn(What::Units(false));
    }

    /// Only this tells the sum. That takes locks and milliseconds, and the others of these are also called from vectors, where nobody
    /// [may wait](patience::may_wait).
    pub(crate) fn left(el1: bool, left: &Left) {
        about(What::Units(el1));
        tell_if_due(mine().turn(match left {
            Left::Back | Left::Stub(Stub::Lookup) => What::Lookup,
            Left::Stub(Stub::Link | Stub::Site) => What::Link,
            Left::Stub(Stub::Walk) => What::Shut,
            Left::Stub(Stub::Mem(_)) => What::Memory,
            // The last of these is an undefined instruction for the program.
            Left::Stub(_) | Left::Astray => What::Operate,
            Left::Fault(_) => What::Filled,
            Left::Float => What::FloatFault,
            Left::Interrupted => What::Interrupted,
        }));
    }

    /// The same where code goes on without an end of [`Host::enter`].
    pub(crate) fn short(el1: bool, what: What) {
        about(What::Units(el1));
        mine().turn(what);
    }

    /// The `TLBI`s that units have asked for by [`unit::Stub::Quick`]: how many were done there, and how many went the long way.
    static TLBIS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

    pub(crate) fn tlbi(done: bool) {
        TLBIS[usize::from(!done)].fetch_add(1, Relaxed);
    }

    /// Has the next sum be due.
    #[cfg(feature = "selftest")]
    pub(crate) fn make_due() {
        NEXT.store(1, Relaxed);
    }

    /// How often this vCPU was deaf for long, and that was `what`.
    #[cfg(feature = "selftest")]
    pub(crate) fn deaf_to(what: What) -> Option<u64> {
        slot(&mine().deaf, number(what)).map(|slot| slot.1.load(Relaxed))
    }

    /// How many sums this vCPU has told.
    #[cfg(feature = "selftest")]
    pub(crate) fn told() -> u64 {
        mine().told.get()
    }

    /// What is going on is this.
    pub(crate) fn about(what: What) {
        mine().about(what);
    }

    /// Runs a part of what is going on, whose time is not to count as that.
    pub(crate) fn part<T>(what: What, run: impl FnOnce() -> T) -> T {
        mine().part(what, run)
    }

    /// In the middle of `what` the vCPU looks whether an interrupt has come, and would go to it.
    pub(crate) fn listens(what: What) {
        let (mine, now) = (mine(), x86::rdtsc());
        mine.hears(now, what);
        mine.grows_deaf(now);
    }

    /// The same in the middle of what is going on, whatever that is.
    pub(crate) fn listens_and_goes_on() {
        listens(mine().now.get().what);
    }

    /// Sends an interrupt to those of the vCPUs that are `wanted`.
    pub(crate) fn sends(what: fn(Them) -> What, wanted: impl Fn(u32) -> bool, send: impl FnOnce()) {
        let sent = &mine().sent;
        let them = patience::others()
            .filter(|&(cpu, _)| wanted(cpu))
            .map(|(cpu, seen)| {
                let them = seen.them();
                sent[cpu as usize].set(them);
                them
            });
        let last = them.max().unwrap_or_default();
        if let What::Ask(_) = what(last) {
            timeline::instant(number(what(last)) as u32, bits(wanted));
        }
        part(what(last), send);
    }

    /// An access to a device by hand, and the value if it is a write.
    pub(crate) fn device(pa: u64, written: Option<u64>) {
        let values = pa & 0xffff_ffff | written.unwrap_or(0) << 32;
        timeline::instant(42 << 16 | u32::from(written.is_some()), values);
        quiet::device(pa, written);
    }

    /// The timer interrupt of the ARM system is due at `at` by the time-stamp counter, or never, which is 0.
    pub(crate) fn timer(at: u64) {
        timeline::instant(43 << 16, at);
    }

    /// The ARM system takes an interrupt.
    pub(crate) fn interrupts() {
        timeline::instant(44 << 16, timeline::last_heard());
    }

    /// The ARM system has read a register, by which it may ask which interrupt that is.
    pub(crate) fn reads(register: SysReg, value: Option<u64>) {
        if register == SysReg::ICC_IAR1_EL1 {
            timeline::instant(46 << 16 | value.unwrap_or(0) as u32 & 0xffff, 0);
        }
    }

    /// The vCPU goes on with these tables for the low half, by which one knows the program. Units write the register themselves, so
    /// this is as late as they were left for the first time since.
    pub(crate) fn tables(ttbr0: u64) {
        timeline::instant(45 << 16, ttbr0);
    }

    /// The other vCPUs that are `wanted`, a bit for each by number.
    fn bits(wanted: impl Fn(u32) -> bool) -> u64 {
        let others = patience::others().filter(|&(cpu, _)| wanted(cpu));
        others.fold(0, |all, (cpu, _)| all | 1 << cpu)
    }

    /// This vCPU is about to call `cpus`, a bit each by number, as there is something for them.
    pub(crate) fn calls(cpus: u64) {
        late::calls(cpus);
        timeline::instant(number(What::Call(Them::Runs)) as u32, cpus);
        timeline::calls(cpus);
    }

    /// This vCPU is about to look for what it was called for.
    pub(crate) fn heard() {
        late::heard();
        timeline::heard();
    }

    /// One turn of a wait for a lock, whose holder has that name, or 0.
    pub(crate) fn waits(holder: u32, turn: impl FnOnce()) {
        waits_as(|| What::Locked, || holder.into(), turn);
    }

    /// One turn of a wait for those of the other vCPUs that are `wanted`.
    pub(crate) fn waits_for(wanted: impl Fn(u32) -> bool, turn: impl FnOnce()) {
        let them = || {
            let sent = (0..).zip(&mine().sent);
            let them = sent
                .filter(|&(cpu, _)| wanted(cpu))
                .map(|(_, them)| them.get());
            What::Others(them.max().unwrap_or_default())
        };
        let from = x86::rdtsc();
        waits_as(them, || bits(&wanted), turn);
        let mine = mine();
        mine.waits(from, mine.waited.get().1, bits(&wanted));
    }

    /// Runs one turn of a wait. What lies between two turns is waiting too, if it is short enough to be no more than
    /// the look at what is waited for, and both are one wait.
    fn waits_as(what: impl FnOnce() -> What, cause: impl FnOnce() -> u64, turn: impl FnOnce()) {
        const SHORT: u64 = 500;
        let mine = mine();
        let (from, (last, before)) = (x86::rdtsc(), mine.waited.get());
        let goes_on = from - last < SHORT;
        let what = if goes_on { before } else { what() };
        let (around, state) = (mine.now.get().what, mine.line(|line| line.state()));
        mine.changes(from, number(what) as u32);
        turn();
        let to = x86::rdtsc();
        mine.line(|line| line.because(cause()));
        mine.goes_back(to, state, around);
        let cycles = to - if goes_on { last } else { from };
        mine.waited.set((to, what));
        add(&mine.slots, number(what), cycles, (!goes_on).into());
        mine.had(what, cycles);
        let mut ear = mine.ear.get();
        ear.waited(cycles);
        mine.ear.set(ear);
        let now = mine.now.get();
        mine.now.set(Now {
            parts: now.parts + cycles,
            ..now
        });
    }

    /// What it takes to count, in cycles for each: a change of the reason, and a part.
    fn cost() -> [u64; 2] {
        const TIMES: u64 = 1000;
        let each = |one: &dyn Fn()| {
            let from = x86::rdtsc();
            (0..TIMES).for_each(|_| one());
            (x86::rdtsc() - from) / TIMES
        };
        // So that both find a line that is there, as they do later.
        TRIED.turn(What::Lookup);
        let turn = each(&|| {
            TRIED.turn(What::Lookup);
        });
        let part = each(&|| TRIED.part(What::Translate, || ()));
        [turn, part]
    }

    /// Whether the instruction `word`, which the ARM system does not know, was a program's wish for this.
    pub(crate) fn asked(word: u32) -> bool {
        const HLT: u32 = 0xd440_0000;
        const MARK: u32 = 41 << 16;
        let wish = (word ^ HLT) >> 5;
        if word & 0x1f != 0 || !(0x7a11..=0x7a14).contains(&wish) {
            return false;
        }
        timeline::instant(MARK | wish & 0xf, 0);
        match wish {
            0x7a11 => {}
            0x7a12 => tell(),
            0x7a14 => {
                quiet::asked();
                return true;
            }
            _ => return true,
        }
        ASKED.store(true, Relaxed);
        // Another vCPU may be adding to its own meanwhile, and then keeps a count that was to go.
        for table in each() {
            let of_reasons = table.slots.iter().chain(&table.whole).chain(&table.deaf);
            for slot in of_reasons.chain(&table.busy).chain(&table.words) {
                slot.1.store(0, Relaxed);
                slot.2.store(0, Relaxed);
            }
        }
        regret::clear();
        fills(&host::cache_tally());
        true
    }

    /// When the notes about units were looked at last, and how many bytes they were.
    static FILLED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

    /// How many bytes the notes have grown by in a second since this was asked last, and in how many seconds they are to 7/8 of what
    /// they may be, from where on pages have to go: `None` if they don't grow. Nothing if it was never asked before.
    fn fills(cache: &cache::Tally) -> Option<(u64, Option<u64>)> {
        let now = x86::rdtsc();
        let [at, before] = [(&FILLED[0], now), (&FILLED[1], cache.notes)]
            .map(|(place, now)| place.swap(now, Relaxed));
        let took = now.saturating_sub(at) / (start::boot().tsc_hz / 1000).max(1);
        if at == 0 || took == 0 {
            return None;
        }
        let each = cache.notes.saturating_sub(before) * 1000 / took;
        let left = (cache.most_notes / 8 * 7).saturating_sub(cache.notes);
        Some((each, left.checked_div(each)))
    }

    /// Over all vCPUs, what took the most time first.
    fn summed(slots: impl Iterator<Item = &'static Slot>) -> Vec<(u64, (u64, u64))> {
        together(slots, |sum, one| sum + one)
    }

    /// The same where a slot has the longest time and not the sum.
    fn longest(slots: impl Iterator<Item = &'static Slot>) -> Vec<(u64, (u64, u64))> {
        together(slots, u64::max)
    }

    fn together(
        slots: impl Iterator<Item = &'static Slot>,
        with: fn(u64, u64) -> u64,
    ) -> Vec<(u64, (u64, u64))> {
        let mut all = BTreeMap::new();
        for slot in slots {
            let [number, times, cycles] = [&slot.0, &slot.1, &slot.2].map(|n| n.load(Relaxed));
            if times != 0 {
                let sum = all.entry(number).or_insert((0, 0));
                *sum = (sum.0 + times, with(sum.1, cycles));
            }
        }
        let mut all: Vec<_> = all.into_iter().collect();
        all.sort_by_key(|&(_, (_, cycles))| core::cmp::Reverse(cycles));
        all
    }

    /// Jumps of EL0 that the first lookup table had nothing for: those that went by the second one, one of which in so many left to
    /// have the first one written, and those that neither had.
    static LOOKED_UP: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    /// Before the runtime begins to count anew.
    pub(crate) fn looked_up(vcpu: &Vcpu, left: &Left) {
        if !matches!(left, Left::Stub(Stub::Lookup)) {
            return;
        }
        let ([second, written, neither], seconds) = (&LOOKED_UP, vcpu.cpu.seconds);
        let is_for_first = seconds > runtime::SECONDS;
        let by_second = if is_for_first { 0 } else { seconds };
        second.fetch_add((runtime::SECONDS - by_second).into(), Relaxed);
        if is_for_first {
            written.fetch_add(1, Relaxed);
        } else if !vcpu.private.ctx.has(Ctx::EL1) {
            neither.fetch_add(1, Relaxed);
        }
    }

    /// Writes all counts to the log.
    pub(crate) fn tell() {
        let _telling = TELLING.lock();
        let all = summed(each().iter().flat_map(|table| &table.slots));
        let total: u64 = all.iter().map(|&(_, (_, cycles))| cycles).sum();
        let mhz = start::boot().tsc_hz / 1_000_000;
        log::log!(
            "counts: {} ms on all vCPUs together, {} MiB of heap left",
            total / mhz.max(1) / 1000,
            heap::left() >> 8
        );
        for (number, (times, cycles)) in all {
            log::log!(
                "counts: {:6.2} % {times:>10} times {:>8} ns  {}",
                cycles as f64 * 100.0 / total as f64,
                cycles * 1000 / times / mhz.max(1),
                name(number)
            );
        }
        let words = summed(each().iter().flat_map(|table| &table.words));
        let timed: u64 = words.iter().map(|&(_, (times, _))| times).sum();
        let picoseconds = cost().map(|cycles| cycles * 1_000_000 / mhz.max(1));
        log::log!(
            "counts: counting takes {} ps for each change of the reason and {} ps for each part, {timed} instructions timed, {} vCPUs",
            picoseconds[0],
            picoseconds[1],
            start::boot().cpus
        );
        // The lines above are without their parts, which have lines of their own, one for all that they were parts of.
        let whole = summed(each().iter().flat_map(|table| &table.whole));
        for (number, (times, cycles)) in whole.into_iter().take(TOLD) {
            log::log!(
                "counts: with its parts {:6.2} % {times:>10} times {:>8} ns  {}",
                cycles as f64 * 100.0 / total as f64,
                cycles * 1000 / times / mhz.max(1),
                name(number)
            );
        }
        // The longest first.
        let deaf = longest(each().iter().flat_map(|table| &table.deaf));
        for (number, (times, cycles)) in deaf.into_iter().take(TOLD) {
            log::log!(
                "counts: deaf for over {DEAF} us {times:>6} times, {:>6} us at most: {}",
                cycles / mhz.max(1),
                name(number)
            );
        }
        let busy = longest(each().iter().flat_map(|table| &table.busy));
        for (number, (times, cycles)) in busy.into_iter().take(BUSIEST) {
            log::log!(
                "counts: busy without an ear for over {DEAF} us {times:>6} times, {:>6} us at most: {}",
                cycles / mhz.max(1),
                name(number)
            );
        }
        let waited = (0..).zip(each()).map(|(cpu, table)| {
            let [began, length, who, at, long] =
                table.stood.each_ref().map(|its| its.load(Relaxed));
            (length, cpu, began + length, who, at, long)
        });
        if let Some((length, cpu, until, who, at, long)) = waited.max()
            && length != 0
        {
            let since = x86::rdtsc().saturating_sub(until) / 1000 / mhz.max(1);
            log::log!(
                "counts: the longest wait for other vCPUs: {} us of vCPU {cpu:?}, until {} ms after the start, for vCPU {who}, which had been at one thing for {} us: {}",
                length / mhz.max(1),
                hearing::since_start().saturating_sub(since),
                long / mhz.max(1),
                name(at)
            );
        }
        let [second, written, neither] = LOOKED_UP.each_ref().map(|count| count.load(Relaxed));
        log::log!(
            "counts: EL0's jumps past the first lookup table: {second} by the second, {written} to have the first one written, {neither} in neither"
        );
        late::tell();
        exits::tell();
        samples::tell();
        regret::told(|name, told| log::log!("counts: regret {name} {told}"));
        tell_locks(mhz);
        let [at_once, others] = [0, 1].map(|n| TLBIS[n].load(Relaxed));
        log::log!("counts: TLBIs of pages: in_the_unit: {at_once}, by_the_long_way: {others}");
        log::log!("counts: units {:?}", host::kept().tally());
        log::log!(
            "counts: of the translation file {:?}",
            crate::store::counts()
        );
        log::log!(
            "counts: EL1 has run code of one ASID in the high half: {}",
            host::has_kernels_own()
        );
        let cache = host::cache_tally();
        log::log!("counts: cache {cache:?}");
        // How often and for how many pages: runs that are new to a vCPU, after a TLBI of a whole space, after one by
        // address, after another page came.
        log::log!(
            "counts: asks {:?}, marked {}, unmarked {}, split {:?}, aged {:?}, moved {}, asleep {}",
            cache.asks,
            cache.marked,
            cache.unmarked,
            cache.split,
            cache.aged,
            cache.taken_over,
            cache.slept
        );
        for (name, bytes) in host::cache().notes_by_part() {
            log::log!(
                "counts: notes: {bytes:>11} bytes, {:>5} for each unit, {name}",
                bytes / cache.units.max(1)
            );
        }
        match fills(&cache) {
            Some((each, Some(left))) => log::log!(
                "counts: notes: {} KiB more a second, 7/8 of all in {left} s at this rate",
                each >> 10
            ),
            Some((_, None)) => log::log!("counts: notes: no more than when this was asked last"),
            None => {}
        }
        let [locked, nothing] = cache.named;
        log::log!(
            "counts: TLBIs for few pages that took the cache's lock: {locked}, with no code there {nothing}"
        );
        let [whole, runs, vcpus] = cache.waited;
        log::log!(
            "counts: waits for the cache's lock {whole}, for a run's {runs}, for a vCPU's {vcpus}"
        );
        let [lost, kept] = cache.looked;
        log::log!(
            "counts: whose TLBI named few pages of a run that it had the mark of: kept it {kept}, was led elsewhere {lost}"
        );
        let [looks, back, not, passed, cycles] = cache.given_back;
        log::log!(
            "counts: after a TLBI of a vCPU's own for a range: {looks} looks gave {back} marks back, {not} not, and passed {passed} by that nobody uses, in {cycles} cycles"
        );
        let [linked, gone, asleep, full, busy] = cache.links;
        log::log!(
            "counts: exits linked {linked}; not linked: unit gone {gone}, page asleep {asleep}, no room {full}, lock taken {busy}"
        );
        let [inside, again, none, behind] = cache.returns;
        log::log!(
            "counts: returns to where no unit begins: {inside} into the middle of one, {behind} to a word behind a later one, {again} to the same place again, {none} to words that none has in a row to enter"
        );
        let [asked, one, two, three, four, ended] = cache.guesses;
        log::log!(
            "counts: {asked} branches to an address in a register asked, {one} remember one, {two} two, {three} three, {four} four; {ended} gave up"
        );
        // By instruction, what was done on registers.
        let numbers = summed(each().iter().flat_map(|table| &table.numbers));
        for (number, (times, cycles)) in numbers.into_iter().take(TOLD) {
            let met: Vec<_> = (0..MET.len())
                .filter(|bit| number >> 32 >> bit & 1 != 0)
                .map(|bit| MET[bit])
                .collect();
            log::log!(
                "counts: on registers {times:>10} times {:>8} ns  {:08x} {met:?} {:?}",
                cycles * 1000 / times / mhz.max(1),
                number as u32,
                a64::decode(number as u32)
            );
        }
        // These are parts of the above, and of what is their own time: walks and pages found on the way too.
        for (word, (times, cycles)) in words.into_iter().take(TOLD) {
            log::log!(
                "counts: of it {:6.2} % {times:>10} times {:>8} ns  {word:08x} {:?}",
                cycles as f64 * 100.0 / total as f64,
                cycles * 1000 / times / mhz.max(1),
                a64::decode(word as u32)
            );
        }
    }

    /// The pairs of places that waited for longest for each other's locks. What a line says is a part of what vCPUs waited for a lock.
    fn tell_locks(mhz: u64) {
        type Place = Option<&'static core::panic::Location<'static>>;
        let mut all: Vec<_> = regret::locks::told().collect();
        all.sort_unstable_by_key(|its| core::cmp::Reverse(its.cycles));
        let (times, cycles) = all.iter().fold((0, 0), |(times, cycles), its| {
            (times + its.times, cycles + its.cycles)
        });
        let mhz = mhz.max(1);
        log::log!(
            "counts: locks: {times} waits, {} us, {} pairs of places",
            cycles / mhz,
            all.len()
        );
        let line = |at: Place| at.map_or(("nobody", 0), |at| (at.file(), at.line()));
        for its in all.iter().take(TOLD) {
            let ((here, its_line), (holder, of_holder)) = (line(its.here), line(its.holder));
            log::log!(
                "counts: locks: {:>10} us, {:>10} times, {:>7} us at most: {here}:{its_line} for {holder}:{of_holder}",
                its.cycles / mhz,
                its.times,
                its.longest / mhz
            );
        }
        // Of 1,749 pairs those of one holder may all be too small to be told.
        let holders = all.iter().map(|its| line(its.holder));
        let mut holders: Vec<_> = holders.collect();
        holders.sort_unstable();
        holders.dedup();
        let sum = |holder| {
            let its = all.iter().filter(|its| line(its.holder) == holder);
            its.fold((0, 0), |(cycles, times), its| {
                (cycles + its.cycles, times + its.times)
            })
        };
        let mut sums: Vec<_> = holders
            .into_iter()
            .map(|holder| (sum(holder), holder))
            .collect();
        sums.sort_unstable_by(|one, other| other.cmp(one));
        for ((cycles, times), (file, its_line)) in sums.into_iter().take(TOLD) {
            log::log!(
                "counts: waited for: {:>10} us, {times:>10} times: {file}:{its_line}",
                cycles / mhz
            );
        }
        let mut holds: Vec<_> = regret::locks::holds().collect();
        holds.sort_unstable_by_key(|had| core::cmp::Reverse((had.long, had.longest)));
        for had in holds.iter().take(TOLD) {
            let (file, its_line) = line(had.place);
            log::log!(
                "counts: held: {:>8} of {:>10} times over {} us, {:>7} us at most, {:>10} us in all, in spare work {} of {}: {file}:{its_line}",
                had.long,
                had.times,
                regret::locks::LONG / 1000,
                had.longest / 1000,
                had.ns / 1000,
                had.spare[1],
                had.spare[0]
            );
        }
    }

    /// What an instruction finds in the vector registers that it reads, for which it may be here: bits of [`MET`], for S or D by the
    /// bit that says so in most of the instructions with floating point. The others are not of interest.
    fn met(cpu: &Cpu, word: u32) -> u8 {
        let is_double = word & 1 << 22 != 0;
        let is_scalar = word & 1 << 28 != 0;
        let of = |bits: u64, exponent: u32| {
            let top = (1 << exponent) - 1;
            let digits = if exponent == 11 { 52 } else { 23 };
            let (its, rest) = (bits >> digits & top, bits & ((1 << digits) - 1));
            let is = [
                its == 0 && rest != 0,
                its == 1 && rest == 0,
                its == top && rest == 0,
                its == top && rest != 0,
            ];
            is.iter().rev().fold(0, |all, &is| all << 1 | u8::from(is))
        };
        let read = a64::decode(word).uses().v;
        let numbers = (0..32).filter(|v| read >> v & 1 != 0).map(|v| {
            let [low, high] = cpu.v[v];
            match (is_double, is_scalar) {
                (true, true) => of(low, 11),
                (true, false) => of(low, 11) | of(high, 11),
                (false, true) => of(low & 0xffff_ffff, 8),
                (false, false) => [low, low >> 32, high, high >> 32]
                    .iter()
                    .fold(0, |all, &bits| all | of(bits & 0xffff_ffff, 8)),
            }
        });
        let numbers = numbers.fold(0, |all, one| all | one);
        // FZ and DN.
        let modes = (cpu.fpcr >> 24 & 3) as u8;
        let by_exception = matches!(mine().now.get().what, What::FloatFault);
        // FZ16 and AHP, with either of which Rust does everything on halves.
        let is_half_otherwise = cpu.fpcr & (1 << 19 | 1 << 26) != 0;
        numbers | modes << 4 | u8::from(by_exception) << 6 | u8::from(is_half_otherwise) << 7
    }

    const MET: [&str; 8] = [
        "denormal",
        "smallest",
        "infinity",
        "NaN",
        "FZ",
        "DN",
        "by exception",
        "FZ16 or AHP",
    ];

    /// Runs what Rust does for the instruction `word`.
    fn for_word<T>(word: u32, run: impl FnOnce() -> T) -> T {
        let from = x86::rdtsc();
        let result = run();
        add(&mine().words, word.into(), x86::rdtsc() - from, 1);
        result
    }

    /// A translator whose time counts as [`What::Translate`].
    pub(crate) struct Timed<'a, T>(pub(crate) &'a mut T);

    impl<T: Translate> Translate for Timed<'_, T> {
        fn translate(
            &mut self,
            words: &[u32],
            entry: u32,
            ctx: Ctx,
            hints: &Hints<'_>,
            peek: &mut dyn Peek,
            out: &mut Unit,
        ) -> bool {
            part(What::Translate, || {
                self.0.translate(words, entry, ctx, hints, peek, out)
            })
        }

        fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
            self.0.goes_on(word, ctx)
        }

        fn learns(&self, word: u32) -> bool {
            self.0.learns(word)
        }

        fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
            let from = x86::rdtsc();
            let met = u64::from(met(cpu, word)) << 32 | u64::from(word);
            self.0.operate(number, cpu, word);
            add(&mine().numbers, met, x86::rdtsc() - from, 1);
        }

        fn access(
            &mut self,
            number: u16,
            vcpu: &mut Vcpu,
            word: u32,
            host: &mut dyn Host,
        ) -> Result<(), Undone> {
            for_word(word, || self.0.access(number, vcpu, word, host))
        }

        fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
            self.0.reach(vcpu, word)
        }
    }
}
