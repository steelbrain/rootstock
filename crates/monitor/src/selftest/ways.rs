//! Into translated code and out of it: hand-written x86 code of both rings, on every vCPU at once.
use alloc::boxed::Box;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::*};

use by_hand::Translator;
use cache::{Found, PAGE as ARM_PAGE, SiteId};
use runtime::{Access, Frame, Hints, Left, Translate};
use state::{BIAS, Features, Plan, Vcpu};
use unit::{Ctx, Home, SpaceId, Stub};

use super::units::{Bytes, LOAD, MOV_EAX_7, NOP, STORE, cache, find, make_cache, place};
use super::{end, meet};
use crate::layout::PAGE;
use crate::paging::{USER_DATA, map};
use crate::percpu::{elsewhere, features, me, taken};
use crate::vcpus::{self, El};
use crate::{apic, code, guest, heap, layout, log, start, way, x86};

/// The flags that a frame has: CF, PF, AF, ZF, SF and OF.
const FLAGS: [u32; 6] = [0, 2, 4, 6, 7, 11];
const ZF: u64 = 1 << 6;
/// Nothing is there while the ARM MMU is off.
const NOWHERE: u64 = 0x10000;

struct Bench {
    el: El,
    vcpu: &'static mut Vcpu,
    /// The next unit's ARM page.
    next: u64,
    /// Where its lookup table is, in the RAM.
    table: u64,
}

fn flags(set: u32) -> u64 {
    (0..)
        .zip(FLAGS)
        .filter(|(at, _)| set >> at & 1 != 0)
        .fold(1 << 1, |flags, (_, bit)| flags | 1 << bit)
}

fn same(now: &Frame, before: &Frame) {
    assert_eq!(now.gpr, before.gpr, "general registers");
    assert_eq!(now.v, before.v, "vector registers");
    assert_eq!(now.eflags, before.eflags, "EFLAGS");
    assert_eq!(now.mxcsr, before.mxcsr, "MXCSR");
    assert_eq!(now.rip, before.rip, "rip");
}

const fn fault(va: u64, write: bool) -> Left {
    Left::Fault(Some(Access { va, write }))
}

impl Bench {
    /// A frame with a value of its own in every register, for the unit made of `bytes`.
    fn frame(&mut self, bytes: Bytes) -> Box<Frame> {
        let mut frame = Box::new(Frame::RESET);
        let vectors = if features().has(Features::AVX512) {
            32
        } else {
            16
        };
        for (at, v) in (0..vectors).zip(&mut frame.v) {
            *v = [0x1111_0000_1111_0000 + at, 0xfedc_ba98_7654_3210 ^ at << 32];
        }
        for (at, gpr) in (0..).zip(&mut frame.gpr) {
            *gpr = 0x8000_7fff_0000_0100 + at;
        }
        frame.gpr[4] = self.empty();
        frame.gpr[5] = vcpus::vcpu(self.number(), self.el) as u64 + BIAS as u64;
        frame.eflags = flags(0b1_1010);
        // Towards zero, flushing, with all exceptions noted.
        frame.mxcsr = 0xffff;
        frame.rip = place(self.el, self.next, bytes).host;
        have_waited();
        self.next += ARM_PAGE;
        frame
    }

    fn number(&self) -> u32 {
        me().number
    }

    fn empty(&self) -> u64 {
        vcpus::empty(self.number(), self.el)
    }

    /// 1 MiB of the RAM is this vCPU's.
    fn ram(&self) -> u64 {
        start::boot().ram.at + (u64::from(self.number()) << 20)
    }

    /// Has its lookup table be one with this mask.
    fn show(&mut self, mask: u64) {
        let (shown, private) = (&mut self.vcpu.shown, &mut self.vcpu.private);
        (shown.lookup, shown.lookup_mask) = (self.table, mask);
        (shown.second, shown.second_mask) = (self.table, 0);
        (private.lookup, private.lookup_mask) = (self.table, mask);
    }

    /// Writes its two entries.
    fn write_table(&self, entries: [[u64; 2]; 2]) {
        let Some(at) = guest::ram(self.table) else {
            log::crash(format_args!("{:#x} is no RAM", self.table))
        };
        // SAFETY: the test's own part of the RAM.
        unsafe { at.cast::<[[u64; 2]; 2]>().write(entries) };
    }

    fn no_table(&mut self) {
        self.write_table([[0; 2]; 2]);
        self.show(0);
    }

    /// How many instructions it is from there to `unit`, with an interruption after each.
    fn steps_to(&mut self, frame: &mut Frame, unit: u64) -> u32 {
        let mut steps = 0;
        while frame.rip != unit {
            frame.eflags |= Frame::TRAP;
            assert_eq!(self.enter(frame), Left::Interrupted);
            steps += 1;
            assert!(steps < 64, "it goes elsewhere");
        }
        steps
    }

    fn enter(&mut self, frame: &mut Frame) -> Left {
        let left = self.enter_with(frame, true);
        // Only [`access`] is about it.
        frame.eflags &= !Frame::OPEN;
        left
    }

    fn enter_with(&mut self, frame: &mut Frame, open: bool) -> Left {
        // SAFETY: the unit is a test's, with the memory it uses.
        unsafe { way::enter(self.vcpu, frame, open) }
    }
}

/// Page tables that have the RAM as pages of ring 3, for all vCPUs, and nothing else but the monitor: a top-level one for each vCPU, one behind
/// the other.
fn make_tables() {
    let (boot, slot) = (start::boot(), layout::get().slot as u64 * 8);
    let order = boot.cpus.next_power_of_two().ilog2() as usize;
    let Some(root) = heap::zeroed(order) else {
        log::crash(format_args!("no memory"))
    };
    for (at, len) in guest::parts(boot) {
        // SAFETY: the tables are new, and this memory is the ARM system's to use.
        let done = unsafe { map(root, at, boot.guest_physical(at), len, USER_DATA) };
        assert!(done.is_ok(), "{done:?}");
    }
    for number in (0..boot.cpus).rev() {
        let own = root + u64::from(number) * PAGE;
        // SAFETY: the first one has all but the slot by now, and is done last itself.
        unsafe { heap::reach(own).copy_from(heap::reach(root), PAGE as usize) };
        // SAFETY: the table that the vCPU came on.
        let its = unsafe { heap::reach(start::own(number) + slot).cast::<u64>().read() };
        // SAFETY: the new table's own entry.
        unsafe { heap::reach(own + slot).cast::<u64>().write(its) };
    }
    ROOT.store(root, Release);
}

static ROOT: AtomicU64 = AtomicU64::new(0);

fn use_tables(number: u32) {
    // SAFETY: the monitor's slot is the same in all tables of a vCPU.
    unsafe { x86::write_cr3(ROOT.load(Acquire) + u64::from(number) * PAGE) };
}

pub(super) fn run(number: u32) -> ! {
    if number == 0 {
        make_cache();
        make_tables();
    }
    meet();
    use_tables(number);
    // SAFETY: this vCPU's own, and the only reference to it.
    let vcpu = unsafe { &mut *vcpus::vcpu(number, El::El1) };
    let mut b = Bench {
        el: El::El0,
        vcpu,
        next: u64::from(number) << 32,
        table: start::boot().ram.at + (u64::from(number) << 20) + (1 << 19),
    };
    b.show(0);
    for el in [El::El0, El::El1] {
        b.el = el;
        b.vcpu.private.ctx = if el == El::El1 { Ctx::EL1 } else { Ctx(0) };
        for (name, test) in [
            ("registers", registers as fn(&mut Bench)),
            ("end of the return stack", unreturned),
            ("second lookup table", second_table),
            ("jump by register", jump_by_register),
            ("gates", |b| in_turn(b, gates)),
            ("shut gates", |b| in_turn(b, shut_gates)),
            ("stubs", stubs),
            ("faults", faults),
            ("floating point", float),
            ("steps", steps),
            ("scratch registers", scratch),
            ("vector registers", |_| vectors()),
            ("return stack", return_stack),
            ("full stack", full_stack),
            ("interruptions at once", interruptions_at_once),
            ("interruptions", interruptions),
            ("interruptions everywhere", interruptions_everywhere),
        ] {
            meet();
            if number == 0 {
                log::log!("{el:?}: {name}");
            }
            test(&mut b);
        }
    }
    access(&mut b);
    b.el = El::El0;
    b.vcpu.private.ctx = Ctx(0);
    out_of_bounds(&mut b);
    spoiled(&mut b);
    end(number)
}

/// Every register and flag goes in and comes out, by a stub that is called and one that is jumped to.
fn registers(b: &mut Bench) {
    let mut call = b.frame(Bytes::default().call(Stub::Svc));
    let mut jump = b.frame(Bytes::default().jump(Stub::Lookup));
    for set in 0..1 << FLAGS.len() {
        for control in [0x1f80, 0x3f80, 0x5fbf, 0xffff] {
            (call.eflags, call.mxcsr) = (flags(set), control);
            (jump.eflags, jump.mxcsr) = (flags(set), control);
            let mut after = call.clone();
            assert_eq!(b.enter(&mut after), Left::Stub(Stub::Svc));
            assert_eq!(after.rip, call.rip + 5, "behind the call");
            after.rip = call.rip;
            same(&after, &call);
            after = jump.clone();
            assert_eq!(b.enter(&mut after), Left::Stub(Stub::Lookup));
            if cfg!(feature = "checks") {
                assert_eq!(after.rip, 0, "the last call's place is handed on");
            }
            after.rip = jump.rip;
            // These are nobody's there: the table is looked into first.
            after.gpr[1..=2].copy_from_slice(&jump.gpr[1..=2]);
            (after.v[0], after.eflags) = (jump.v[0], jump.eflags);
            same(&after, &jump);
        }
    }
    // Each register is the one its number says. xchg rax, rcx; add rdx, rbx; mov r8, r15; mov r11, r12;
    // movaps xmm1, xmm9
    let mut frame = b.frame(
        Bytes::of(&[0x48, 0x91])
            .then(&[0x48, 0x01, 0xda])
            .then(&[0x4d, 0x89, 0xf8])
            .then(&[0x4d, 0x89, 0xe3])
            .then(&[0x41, 0x0f, 0x28, 0xc9])
            .call(Stub::Brk),
    );
    let before = frame.clone();
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Brk));
    assert_eq!(frame.gpr[..2], [before.gpr[1], before.gpr[0]]);
    assert_eq!(frame.gpr[2], before.gpr[2].wrapping_add(before.gpr[3]));
    assert_eq!(frame.gpr[8], before.gpr[15]);
    assert_eq!(frame.gpr[11], before.gpr[12]);
    assert_eq!(frame.v[1], before.v[9]);
}

/// A lookup table with two entries, of which one has [`PC`]. The unit there is this.
fn two_entries(b: &mut Bench) -> u64 {
    let unit = b.frame(Bytes::default().call(Stub::Brk)).rip;
    b.write_table([[PC, 0], [PC, unit]]);
    b.show(16);
    unit
}

/// It is the second in a table with two entries.
const PC: u64 = 0xffff_fe00_0123_4564;
/// Others that would be in the first, and in the second.
const NEITHER: [u64; 2] = [PC + 4, PC + 8];

/// [`code::look_up`] goes on where the table has the ARM address, and leaves with the address where it has another.
fn unreturned(b: &mut Bench) {
    let unit = two_entries(b);
    let mut frame = b.frame(Bytes::of(&[NOP]));
    frame.rip = code::look_up(b.el);
    let lookup = NEITHER.map(|pc| (pc, Stub::Lookup));
    for (pc, left) in lookup.into_iter().chain([(PC, Stub::Brk)]) {
        frame.gpr[0] = pc;
        let mut after = frame.clone();
        assert_eq!(b.enter(&mut after), Left::Stub(left), "{pc:#x}");
        // All but what is scratch between two instructions.
        after.rip = frame.rip;
        after.gpr[1..=2].copy_from_slice(&frame.gpr[1..=2]);
        (after.v[0], after.eflags) = (frame.v[0], frame.eflags);
        same(&after, &frame);
    }
    // One instruction at a time.
    assert!(b.steps_to(&mut frame, unit) < 16, "a stub is not that long");
    b.no_table();
}

/// EL0's goes on where only the second table has the address, but now and then it leaves, for the first one to be written.
fn second_table(b: &mut Bench) {
    if b.el == El::El1 {
        return;
    }
    let unit = two_entries(b);
    assert_eq!(cache::second_offset(PC, 16), 16);
    // Its first entry stands for the whole first table.
    b.write_table([[0; 2], [PC, unit]]);
    (b.vcpu.shown.lookup_mask, b.vcpu.shown.second_mask) = (0, 16);
    b.vcpu.cpu.seconds = 2;
    let mut frame = b.frame(Bytes::of(&[NOP]));
    frame.rip = code::look_up(b.el);
    let neither = [(PC + 8, Stub::Lookup, 2), (PC + 4, Stub::Lookup, 2)];
    let it = [(Stub::Brk, 1), (Stub::Brk, 0), (Stub::Lookup, u32::MAX)];
    let it = it.map(|(left, seconds)| (PC, left, seconds));
    for (pc, left, seconds) in neither.into_iter().chain(it) {
        frame.gpr[0] = pc;
        let mut after = frame.clone();
        assert_eq!(b.enter(&mut after), Left::Stub(left), "{pc:#x}");
        assert_eq!(b.vcpu.cpu.seconds, seconds);
        after.rip = frame.rip;
        after.gpr[1..=2].copy_from_slice(&frame.gpr[1..=2]);
        (after.v[0], after.eflags) = (frame.v[0], frame.eflags);
        same(&after, &frame);
    }
    frame.gpr[0] = PC;
    assert!(b.steps_to(&mut frame, unit) < 30, "a stub is not that long");
    b.vcpu.cpu.seconds = 0;
    b.no_table();
}

/// A jump through a register goes by itself to a unit that the lookup table has. At EL1 it asks for a guess first, and no more once
/// it went elsewhere each time.
fn jump_by_register(b: &mut Bench) {
    const BR_X0: u32 = 0xd61f_0000;
    let plan = Plan::new(features());
    let Home::Reg(x0) = plan.map.x[0] else {
        log::crash(format_args!("X0 is in memory"))
    };
    let mut translator = Translator::new(plan);
    let unit = two_entries(b);
    let mut jump = Bytes::default();
    let mut peek = |_, _: &mut [u8]| false;
    let ctx = b.vcpu.private.ctx;
    let made = translator.translate(&[BR_X0], 0, ctx, &Hints::NONE, &mut peek, &mut jump.0);
    assert!(made, "a unit");
    let mut frame = b.frame(jump);
    let mut asked = 0;
    let mut site = |b: &mut Bench, pc| {
        frame.gpr[usize::from(x0)] = pc;
        let mut after = frame.clone();
        let asks = b.enter(&mut after) == Left::Stub(Stub::Site);
        asks.then(|| (after.gpr[0], SiteId(after.rip)))
    };
    // More often than it asks, as the cache puts it off while another has the lock.
    while let Some((pc, site)) = site(b, PC + asked * 4) {
        assert_eq!(pc, PC + asked * 4);
        assert_eq!(
            cache().guess(site, pc, code::get()),
            None,
            "it was never there"
        );
        have_waited();
        asked += 1;
        assert!(asked < 1_000_000, "it asks for ever");
    }
    assert_eq!(asked != 0, b.el == El::El1);
    for pc in NEITHER {
        frame.gpr[usize::from(x0)] = pc;
        let left = b.enter(&mut frame.clone());
        assert_eq!(left, Left::Stub(Stub::Lookup), "{pc:#x}");
    }
    frame.gpr[usize::from(x0)] = PC;
    assert_eq!(b.enter(&mut frame.clone()), Left::Stub(Stub::Brk));
    // From the site to the lookup for all, through that with its two comparisons, and the gate.
    let steps = b.steps_to(&mut frame, unit);
    // With `work` the unit counts its instructions and its stretches too, each by a load, a sum and a store.
    let most = 15 + if cfg!(feature = "work") { 6 } else { 0 };
    assert!(steps <= most, "{steps} steps");
    b.no_table();
}

/// Forgets the timer that ended a nap of this vCPU, if it has just waited for one of the cache's locks. That is not what a test looks for,
/// but `enter` would tell of it and go nowhere.
fn have_waited() {
    me().way.take_noted();
}

/// The way into a unit from elsewhere.
fn gate_of(b: &Bench, found: Found) -> u64 {
    let gate = cache().table(b.vcpu.private.ctx).and_then(|table| {
        // The vCPUs have one table, where the first word of each page has the same place: another one's may be there by now. And
        // the cache puts it off while another has the lock.
        (0..1_000_000).find_map(|_| {
            let entered = cache().enter(table, found);
            entered.then(|| cache().look_up(table, found.pc))?
        })
    });
    let Some(gate) = gate else {
        log::crash(format_args!("a unit has no gate"))
    };
    assert_ne!(gate, found.host);
    have_waited();
    gate
}

/// The vCPU has walked to nothing any more. It is in no program, so it has found all where all have the same.
fn forget(b: &Bench) {
    cache().forget(
        Some(b.number() as usize),
        SpaceId::GLOBAL..=SpaceId::GLOBAL,
        0..=u64::MAX,
    );
}

/// One vCPU after the other. EL1's pages are of one run, so each that one of them places takes the others' marks.
fn in_turn(b: &mut Bench, test: fn(&mut Bench)) {
    for turn in 0..start::boot().cpus {
        meet();
        if turn == b.number() {
            test(b);
        }
    }
}

/// The gate of a unit lets the vCPU in that has walked to its page, and has it walk otherwise.
fn gates(b: &mut Bench) {
    let at = b.next;
    let found = place(b.el, at, Bytes::default().call(Stub::Brk));
    b.next = at + ARM_PAGE;
    let gate = gate_of(b, found);
    let mut frame = b.frame(Bytes::of(&[NOP]));
    frame.rip = gate;
    for has in [true, false, true] {
        if has {
            assert_eq!(find(b.el, at), Some(found));
        } else {
            forget(b);
        }
        let mut after = frame.clone();
        let left = if has { Stub::Brk } else { Stub::Walk };
        assert_eq!(b.enter(&mut after), Left::Stub(left));
        if !has {
            assert_eq!(after.gpr[0], at);
        }
        after.rip = frame.rip;
        (after.gpr[0], after.eflags) = (frame.gpr[0], frame.eflags);
        (after.gpr[1], after.v[0]) = (frame.gpr[1], frame.v[0]);
        same(&after, &frame);
    }
    assert_eq!(b.steps_to(&mut frame, found.host), 2);
}

/// A shut gate leads to the unit that the lookup table has for the address, if the gate there is open: the vCPU's program has
/// another page there than the one that a link was made for.
fn shut_gates(b: &mut Bench) {
    let at = b.next;
    // In the other half of all addresses, so that no mark is for both.
    let other = at + (1 << 63);
    let not_ours = place(b.el, at, Bytes::default().call(Stub::Brk));
    let ours = place(b.el, other, Bytes::default().call(Stub::Yield));
    b.next = at + ARM_PAGE;
    let [gate, open] = [not_ours, ours].map(|found| gate_of(b, found));
    let mut frame = b.frame(Bytes::of(&[NOP]));
    frame.rip = gate;
    for (table, has, left) in [
        ([at, open], true, Stub::Yield),
        ([at, open], false, Stub::Walk),
        ([at, gate], false, Stub::Walk),
        // What is no gate is for the runtime.
        ([at, ours.host], true, Stub::Walk),
        ([at + 32, open], true, Stub::Walk),
    ] {
        b.write_table([table; 2]);
        b.show(16);
        forget(b);
        if has {
            assert_eq!(find(b.el, other), Some(ours));
        }
        let mut after = frame.clone();
        assert_eq!(b.enter(&mut after), Left::Stub(left));
        if left == Stub::Walk {
            assert_eq!(after.gpr[0], at);
        }
        after.rip = frame.rip;
        (after.gpr[0], after.eflags) = (frame.gpr[0], frame.eflags);
        (after.gpr[1], after.v[0]) = (frame.gpr[1], frame.v[0]);
        same(&after, &frame);
    }
    b.write_table([[at, open]; 2]);
    assert_eq!(find(b.el, other), Some(ours));
    let steps = b.steps_to(&mut frame, ours.host);
    assert!(steps < 24, "{steps} steps");
    b.no_table();
}

fn stubs(b: &mut Bench) {
    for stub in [
        Stub::Link,
        Stub::Svc,
        Stub::Yield,
        Stub::Op(0),
        Stub::Op(1023),
        Stub::Mem(0),
        Stub::Mem(1023),
    ] {
        let mut frame = b.frame(Bytes::default().call(stub));
        let start = frame.rip;
        for _ in 0..2 {
            frame.rip = start;
            assert_eq!(b.enter(&mut frame), Left::Stub(stub));
        }
    }
}

/// A fault has the state from before its instruction, says where it was and whether it was a write,
/// and can go on from there.
fn faults(b: &mut Bench) {
    // cmp rcx, rcx; mov eax, 7; mov rax, [rdi]; mov ecx, 7
    let mut frame = b.frame(
        Bytes::of(&[0x48, 0x39, 0xc9])
            .then(&MOV_EAX_7)
            .then(&LOAD)
            .then(&[0xb9, 7, 0, 0, 0])
            .call(Stub::DsbIsh),
    );
    frame.gpr[7] = NOWHERE + 8;
    let mut expected = frame.clone();
    expected.gpr[0] = 7;
    // The comparison of equal numbers: ZF and PF.
    expected.eflags = flags(0b1010);
    expected.rip += 8;
    for _ in 0..3 {
        assert_eq!(b.enter(&mut frame), fault(NOWHERE + 8, false));
        same(&frame, &expected);
    }
    frame.gpr[7] = b.ram();
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::DsbIsh));
    assert_eq!(frame.gpr[1], 7);

    let ram = start::boot().ram;
    // Load, store and `lock xadd [rdi], rax`; `movups` from and to xmm3.
    let accesses: [(&[u8], bool); 5] = [
        (&LOAD, false),
        (&STORE, true),
        (&[0xf0, 0x48, 0x0f, 0xc1, 0x07], true),
        (&[0x0f, 0x10, 0x1f], false),
        (&[0x0f, 0x11, 0x1f], true),
    ];
    for (bytes, write) in accesses {
        let mut frame = b.frame(Bytes::of(&[NOP]).then(bytes).call(Stub::Dc));
        let start = frame.rip;
        let end = ram.at + ram.len;
        // Outside, and across both ends: the first byte that is not there.
        for (at, va) in [(end, end), (end - 1, end), (ram.at - 1, ram.at - 1)] {
            (frame.gpr[7], frame.rip) = (at, start);
            let mut expected = frame.clone();
            expected.rip += 1;
            assert_eq!(b.enter(&mut frame), fault(va, write));
            same(&frame, &expected);
        }
        frame.gpr[7] = b.ram() + 8;
        assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Dc));
    }
    // An address that is not canonical, and `movaps xmm3, [rdi]` from one that is not aligned.
    let accesses: [(&[u8], u64); 2] = [
        (&LOAD, 0x8000_0000_0000_1234),
        (&[0x0f, 0x28, 0x1f], b.ram() + 8),
    ];
    for (bytes, at) in accesses {
        let mut frame = b.frame(Bytes::of(bytes));
        frame.gpr[7] = at;
        let expected = frame.clone();
        assert_eq!(b.enter(&mut frame), Left::Fault(None));
        same(&frame, &expected);
    }
}

/// An instruction whose floating-point exception is not masked is not done, and MXCSR says why.
fn float(b: &mut Bench) {
    const INVALID: u64 = 1;
    // divsd xmm0, xmm1, of zeros
    let mut frame = b.frame(
        Bytes::of(&[NOP])
            .then(&[0xf2, 0x0f, 0x5e, 0xc1])
            .call(Stub::Op(0)),
    );
    (frame.v[0], frame.v[1]) = ([0, 5], [0, 6]);
    frame.mxcsr = Frame::RESET.mxcsr & !(INVALID << 7);
    let mut expected = frame.clone();
    expected.rip += 1;
    expected.mxcsr |= INVALID;
    for _ in 0..2 {
        assert_eq!(b.enter(&mut frame), Left::Float);
        same(&frame, &expected);
    }
    frame.mxcsr = Frame::RESET.mxcsr;
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Op(0)));
    assert_eq!(frame.v[0], [0xfff8 << 48, 5], "x86's own answer");
}

/// Code may leave something in a scratch register for an instruction further on, so a stop between the two
/// has to give it back, whatever runs meanwhile. Only the upper halves are zero after each.
fn scratch(b: &mut Bench) {
    let spoil = || {
        // SAFETY: the monitor's own code uses no vector registers, and says here that it loses the others.
        unsafe {
            asm!("vpcmpeqd ymm0, ymm0, ymm0", "vpcmpeqd ymm14, ymm14, ymm14", "vpcmpeqd ymm15, ymm15, ymm15",
                out("rax") _, out("rcx") _, out("rdx") _, options(nomem, nostack));
        }
    };
    // mov rax, [rdi]; movaps xmm1, xmm14; movaps xmm2, xmm15; movaps xmm3, xmm0; call
    let mut frame = b.frame(
        Bytes::of(&LOAD)
            // vextracti128 of xmm0, xmm14 and xmm15 to xmm4, xmm5 and xmm6
            .then(&[0xc4, 0xe3, 0x7d, 0x39, 0xc4, 0x01])
            .then(&[0xc4, 0x63, 0x7d, 0x39, 0xf5, 0x01])
            .then(&[0xc4, 0x63, 0x7d, 0x39, 0xfe, 0x01])
            .then(&[0x41, 0x0f, 0x28, 0xce])
            .then(&[0x41, 0x0f, 0x28, 0xd7])
            .then(&[0x0f, 0x28, 0xd8])
            .call(Stub::DsbIsh),
    );
    frame.gpr[7] = NOWHERE;
    let mut expected = frame.v;
    for (to, from) in [(1, 14), (2, 15), (3, 0)] {
        expected[to] = frame.v[from];
    }
    expected[4..7].fill(Default::default());
    assert_eq!(b.enter(&mut frame), fault(NOWHERE, false));
    spoil();
    frame.gpr[7] = b.ram();
    for _ in 0..7 {
        frame.eflags |= Frame::TRAP;
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        spoil();
    }
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::DsbIsh));
    assert_eq!(frame.v, expected);
}

/// Whoever takes a vCPU to the middle of a unit looks at what is in the CPU, as no code of the monitor's changes it.
fn vectors() {
    let of = |register: u64| [register << 32 | 1, !register];
    let mut values: [[u64; 2]; 32] = core::array::from_fn(|register| of(register as u64));
    let wide = features().has(Features::AVX512);
    // SAFETY: the monitor's own code uses no vector registers, and all of `values` can be read.
    unsafe {
        asm!(".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15", "vmovups xmm\\n, [{from} + \\n * 16]", ".endr",
            from = in(reg) &raw const values, options(readonly, nostack, preserves_flags));
    }
    if wide {
        // SAFETY: the same, and this CPU has them.
        unsafe {
            asm!(".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31", "vmovdqu64 xmm\\n, [{from} + \\n * 16]", ".endr",
                from = in(reg) &raw const values, options(readonly, nostack, preserves_flags));
        }
    } else {
        values[16..].fill([0; 2]);
    }
    assert_eq!(me().way.vectors(), values);
}

/// The trap flag lets one instruction run, in a unit and in a stub.
fn steps(b: &mut Bench) {
    // mov eax, 7; test eax, eax; jmp +1; nop; mov rax, [rdi]; call
    let mut frame = b.frame(
        Bytes::of(&MOV_EAX_7)
            .then(&[0x85, 0xc0])
            .then(&[0xeb, 1, NOP])
            .then(&LOAD)
            .call(Stub::Op(3)),
    );
    frame.gpr[7] = NOWHERE;
    let start = frame.rip;
    let ram = b.ram();
    let mut step = |frame: &mut Frame| {
        frame.eflags |= Frame::TRAP;
        let left = b.enter(frame);
        assert_eq!(frame.eflags & Frame::TRAP, 0);
        (left, frame.rip.wrapping_sub(start))
    };
    let mut expected = frame.clone();
    expected.gpr[0] = 7;
    assert_eq!(step(&mut frame), (Left::Interrupted, 5));
    expected.rip += 5;
    same(&frame, &expected);
    assert_eq!(step(&mut frame), (Left::Interrupted, 7));
    assert_eq!(frame.eflags & ZF, 0);
    assert_eq!(step(&mut frame), (Left::Interrupted, 10));
    assert_eq!(step(&mut frame), (fault(NOWHERE, false), 10));
    frame.gpr[7] = ram;
    assert_eq!(step(&mut frame), (Left::Interrupted, 13));
    let mut expected = frame.clone();
    let mut steps = 0;
    while step(&mut frame).0 == Left::Interrupted {
        steps += 1;
        assert!(steps < 8, "a stub is not that long");
    }
    assert!(steps > 0, "a stub is more than one instruction");
    expected.rip += 5;
    same(&frame, &expected);
}

/// An empty stack has a pair that leads to `Lookup`, and one that is full is emptied.
fn return_stack(b: &mut Bench) {
    // pop rax; ret
    let mut frame = b.frame(Bytes::of(&[0x58, 0xc3]));
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Lookup));
    assert_eq!(frame.gpr[0], 1, "no instruction is there");
    // pop rax; pop rcx; pop rdx; pop rbx: the second pair is the first one again.
    frame = b.frame(Bytes::of(&[0x58, 0x59, 0x5a, 0x5b]).call(Stub::Wfi));
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Wfi));
    assert_eq!((frame.gpr[0], frame.gpr[2]), (1, 1));
    assert_eq!(frame.gpr[1], frame.gpr[3]);
    assert!(code::range(b.el).contains(&frame.gpr[1]));

    // push rsi; push rdi; dec rcx; jnz back
    let mut frame = b.frame(
        Bytes::of(&[0x56, 0x57])
            .then(&[0x48, 0xff, 0xc9])
            .then(&[0x75, 0xf9])
            .call(Stub::Dc),
    );
    let start = frame.rip;
    let stack = vcpus::returns(b.number(), b.el);
    let pairs = (stack.end - stack.start) / 16;
    // The sentinel takes the room of one. The stub's own call, too, may find the stack full.
    for (count, left) in [(1, 1), (pairs - 1, 0), (pairs, 1), (2 * pairs, 2)] {
        (frame.gpr[1], frame.rip, frame.gpr[4]) = (count, start, b.empty());
        assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Dc));
        assert_eq!(b.empty() - frame.gpr[4], left * 16, "after {count}");
    }
    // Any other access next to the stack is a fault, of a program's code.
    if b.el == El::El0 {
        let mut frame = b.frame(Bytes::of(&LOAD));
        frame.gpr[7] = stack.start - 8;
        assert_eq!(b.enter(&mut frame), fault(stack.start - 8, false));
    }
}

/// A push that finds no room goes on in an empty stack, also if it is the one instruction to run, and interrupts come as
/// before.
fn full_stack(b: &mut Bench) {
    // push rsi; inc r8; jmp back
    let endless = Bytes::of(&[0x56])
        .then(&[0x49, 0xff, 0xc0])
        .then(&[0xeb, 0xfb]);
    let mut frame = b.frame(endless);
    (frame.gpr[4], frame.gpr[8]) = (vcpus::returns(b.number(), b.el).start, 0);
    let full = frame.clone();
    let mut expected = frame.clone();
    (expected.rip, expected.gpr[4]) = (full.rip + 1, b.empty() - 8);
    frame.eflags |= Frame::TRAP;
    assert_eq!(b.enter(&mut frame), Left::Interrupted);
    same(&frame, &expected);
    while frame.gpr[8] == 0 {
        frame = full.clone();
        apic::deadline(x86::rdtsc() + 100_000);
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
    }
}

/// This vCPU's of some rounds that all share: each waits for an interrupt, which takes long where the host
/// has more vCPUs than CPUs.
fn mine(b: &Bench, rounds: u64) -> impl Iterator<Item = u64> + use<> {
    (b.number().into()..rounds).step_by(start::boot().cpus as usize)
}

/// An interrupt that waits already is taken right behind the instruction that lets them in, on the way to code and on the way back
/// from a fault there: before the code's first instruction, with the registers and flags that this was to have. To EL0 that is
/// between `sysret`, which leaves its own values in two of them, and what loads these.
fn interruptions_at_once(b: &mut Bench) {
    const PAGE_FAULT: u64 = 14;
    // push rsi; inc r8; jmp back
    let endless = Bytes::of(&[0x56])
        .then(&[0x49, 0xff, 0xc0])
        .then(&[0xeb, 0xfb]);
    let expected = b.frame(endless);
    for faults in [false, true] {
        let mut frame = expected.clone();
        if faults {
            // The push finds no room, and starts again in an empty stack.
            frame.gpr[4] = vcpus::returns(b.number(), b.el).start;
            me().hook.set(Some(|f| {
                if f.vector == PAGE_FAULT {
                    apic::timer_waits();
                }
                false
            }));
        } else {
            apic::timer_waits();
        }
        let before = taken(apic::TIMER);
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        me().hook.set(None);
        assert_eq!(taken(apic::TIMER) - before, 1);
        same(&frame, &expected);
    }
}

/// An interrupt finds an exact state wherever it comes.
fn interruptions(b: &mut Bench) {
    // inc r8; inc r9; jmp back
    let endless = Bytes::of(&[0x49, 0xff, 0xc0])
        .then(&[0x49, 0xff, 0xc1])
        .then(&[0xeb, 0xf8]);
    let mut frame = b.frame(endless);
    (frame.gpr[8], frame.gpr[9]) = (0, 0);
    let start = frame.rip;
    for time in mine(b, 2000) {
        let before = frame.clone();
        // Setting the timer takes some microseconds, and so does the way in.
        apic::deadline(x86::rdtsc() + time % 40 * 2000);
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        let steps = frame.gpr[8] - u64::from(frame.rip == start + 3);
        assert_eq!(frame.gpr[9], steps, "at {}", frame.rip - start);
        assert!(frame.gpr[8] >= before.gpr[8]);
        assert_eq!(frame.gpr[10..], before.gpr[10..]);
        assert_eq!(frame.gpr[..8], before.gpr[..8]);
        assert_eq!((frame.v, frame.mxcsr), (before.v, before.mxcsr));
    }
    // At least one came to the code itself.
    while frame.gpr[8] == 0 {
        apic::deadline(x86::rdtsc() + 100_000);
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
    }
}

/// An interrupt that comes on the way in or out, in a stub or in the monitor is told of once, and
/// nothing is done twice or left out.
fn interruptions_everywhere(b: &mut Bench) {
    // inc r8
    let mut frame = b.frame(Bytes::of(&[0x49, 0xff, 0xc0]).call(Stub::Sev));
    frame.gpr[8] = 0;
    let start = frame.rip;
    let (mut passes, mut in_stub, mut noted) = (0, 0, 0);
    for time in mine(b, 3000) {
        let before = taken(apic::TIMER);
        apic::deadline(x86::rdtsc() + 500 + time % 97 * 600);
        let mut told = 0;
        while told == 0 {
            let at = frame.rip;
            match b.enter(&mut frame) {
                Left::Interrupted => {
                    told += 1;
                    in_stub += u64::from(!(start..=start + 8).contains(&frame.rip));
                    noted += u64::from(frame.rip == at);
                }
                Left::Stub(Stub::Sev) => {
                    passes += 1;
                    assert_eq!((frame.gpr[8], frame.rip), (passes, start + 8));
                    frame.rip = start;
                    // Let one arrive here, too.
                    if time % 8 == 0 {
                        x86::interrupts_for_a_moment();
                    }
                }
                other => log::crash(format_args!("{other:?} at {frame:x?}")),
            }
        }
        assert_eq!(taken(apic::TIMER) - before, told);
    }
    // To the end of the last pass.
    while b.enter(&mut frame) != Left::Stub(Stub::Sev) {}
    passes += 1;
    assert_eq!(frame.gpr[8], passes);
    log::log!(
        "vCPU {}: {passes} passes, {in_stub} interruptions in the stub, {noted} before the entry",
        b.number()
    );
}

/// AC is set at an entry into EL1 if the caller says so or the frame has it, and the frame tells it afterwards.
fn access(b: &mut Bench) {
    let ram = b.ram();
    for (bytes, write) in [(LOAD, false), (STORE, true)] {
        let mut frame = b.frame(Bytes::of(&bytes).call(Stub::At));
        frame.gpr[7] = ram;
        let start = frame.rip;
        for round in 0..6 {
            let (open, had) = (round % 2 == 0, round / 2 % 2 == 1);
            frame.eflags &= !Frame::OPEN;
            frame.eflags |= if had { Frame::OPEN } else { 0 };
            frame.rip = start;
            let left = b.enter_with(&mut frame, open);
            assert_eq!(frame.eflags & Frame::OPEN != 0, open || had);
            if open || had {
                assert_eq!(left, Left::Stub(Stub::At));
            } else {
                assert_eq!(left, fault(ram, write));
            }
        }
    }
}

/// A program that goes to the monitor's memory gets a fault, and nothing else happens.
fn out_of_bounds(b: &mut Bench) {
    let number = b.number();
    let [user, kernel] = [El::El0, El::El1].map(|el| vcpus::vcpu(number, el) as u64);
    let own = code::range(El::El0).start;
    for (at, write) in [
        (kernel, false),
        (kernel + 8192, true),
        (user + 4096, true),
        (user + 8192, false),
        (own, true),
        (code::range(El::El1).start, false),
        (start::image(), false),
        (me() as *const _ as u64, true),
        (elsewhere(), true),
    ] {
        let bytes = if write { &STORE } else { &LOAD };
        let mut frame = b.frame(Bytes::of(bytes));
        frame.gpr[7] = at;
        assert_eq!(b.enter(&mut frame), fault(at, write));
    }
    // What another vCPU's programs may reach, and may write for the most part.
    for other in (0..start::boot().cpus).filter(|&other| other != number) {
        let its = vcpus::vcpu(other, El::El0) as u64;
        let stack = vcpus::returns(other, El::El0);
        for at in [its, its + 4096, stack.start, stack.end - 16] {
            for (bytes, write) in [(&LOAD[..], false), (&STORE[..], true)] {
                let mut frame = b.frame(Bytes::of(bytes));
                frame.gpr[7] = at;
                assert_eq!(b.enter(&mut frame), fault(at, write));
            }
        }
    }
    // jmp rdi, to where nothing is, to its own data, to EL1's code
    for at in [NOWHERE, user, b.ram(), code::range(El::El1).start] {
        let mut frame = b.frame(Bytes::of(&[0xff, 0xe7]));
        frame.gpr[7] = at;
        assert_eq!(b.enter(&mut frame), fault(at, false));
        assert_eq!(frame.rip, at);
    }
    // mov [rsp], rdi: it spoils the pair of its empty stack. The next program finds a good one.
    let mut spoil = b.frame(Bytes::of(&[0x48, 0x89, 0x3c, 0x24]).call(Stub::Svc));
    assert_eq!(b.enter(&mut spoil), Left::Stub(Stub::Svc));
    // pop rax; ret
    let mut next = b.frame(Bytes::of(&[0x58, 0xc3]));
    assert_eq!(b.enter(&mut next), Left::Stub(Stub::Lookup));
    assert_eq!(next.gpr[0], 1);
}

/// What nobody asks for and nothing holds back, an NMI above all, may come where ring 3 has just been left: with its `gs`, and its stack. The monitor
/// goes by neither, and leaves the base of `gs` as it is.
fn beside_gs() {
    static CAME: AtomicU64 = AtomicU64::new(0);
    macro_rules! comes {
        ($how:literal, $bad:ident) => {{
            let before = CAME.load(SeqCst);
            let after: u64;
            // SAFETY: the vector's stack is its own, its hook returns, and then all is as it was.
            unsafe {
                asm!(
                    "pushfq",
                    "cli",
                    "mov rsi, rsp",
                    "rdgsbase r8",
                    "wrgsbase {bad}",
                    "mov rsp, {bad}",
                    $how,
                    "mov edi, 1000000",
                    "2:",
                    "pause",
                    "sub edi, 1",
                    "jz 3f",
                    "cmp [{came}], {before}",
                    "je 2b",
                    "3:",
                    "rdgsbase r9",
                    "mov rsp, rsi",
                    "wrgsbase r8",
                    "popfq",
                    bad = in(reg) $bad,
                    came = in(reg) CAME.as_ptr(),
                    before = in(reg) before,
                    inout("rax") 1_u64 << 14 | 4 << 8 => _,
                    inout("rdx") u64::from(me().number) => _,
                    inout("rcx") 0x830_u64 => _,
                    out("rsi") _,
                    out("rdi") _,
                    out("r8") _,
                    out("r9") after,
                )
            };
            assert_eq!(CAME.load(SeqCst), before + 1, $how);
            assert_eq!(after, $bad, $how);
        }};
    }
    if me().number != 0 {
        return;
    }
    me().hook.set(Some(|f| {
        let is_it = [1, 2, 18].contains(&f.vector);
        if is_it {
            CAME.fetch_add(1, SeqCst);
        }
        is_it
    }));
    for bad in [0_u64, 1 << 46, u64::MAX >> 20, u64::MAX << 47, u64::MAX] {
        comes!("int 1", bad);
        comes!("int 2", bad);
        comes!("int 18", bad);
        comes!("wrmsr", bad);
    }
    me().hook.set(None);
}

/// A program that has written to its own return stack can have the CPU run any code in ring 3. Whatever that leaves in the CPU, each way out of it ends
/// in the monitor as ever, and the next program has the CPU as it should be.
fn spoiled(b: &mut Bench) {
    beside_gs();

    /// `xor eax, eax; not rax; shr rax, 20; wrgsbase rax`
    const HIGHEST: &[u8] = &[
        0x31, 0xc0, 0x48, 0xf7, 0xd0, 0x48, 0xc1, 0xe8, 20, 0xf3, 0x48, 0x0f, 0xae, 0xd8,
    ];
    /// `xor eax, eax; wrgsbase rax`
    const LOWEST: &[u8] = &[0x31, 0xc0, 0xf3, 0x48, 0x0f, 0xae, 0xd8];
    /// `xor eax, eax; mov gs, eax`, and the same with the selector of its data: `mov eax, 0x1b; mov gs, eax`
    const NO_SEGMENT: &[u8] = &[0x31, 0xc0, 0x8e, 0xe8];
    const SEGMENT: &[u8] = &[0xb8, 0x1b, 0, 0, 0, 0x8e, 0xe8];
    /// `wrgsbase rbp`: where its own registers are, which it can write.
    const OWN: &[u8] = &[0xf3, 0x48, 0x0f, 0xae, 0xdd];
    /// `mov ds, eax; mov es, eax; mov fs, eax`, all of them none.
    const OTHERS: &[u8] = &[0x31, 0xc0, 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xe0];
    /// `std`; and `pushfq; or qword ptr [rsp], ..; popfq` with DF, NT, AC and ID.
    const BACKWARDS: &[u8] = &[0xfd];
    const ALL_FLAGS: &[u8] = &[0x9c, 0x48, 0x81, 0x0c, 0x24, 0x00, 0x44, 0x24, 0x00, 0x9d];
    const SPOILS: [&[u8]; 8] = [
        HIGHEST, LOWEST, NO_SEGMENT, SEGMENT, OWN, OTHERS, BACKWARDS, ALL_FLAGS,
    ];
    /// `pushfq; or qword ptr [rsp], 0x100; popfq`: a step behind each instruction from the next one on.
    const STEPS: &[u8] = &[0x9c, 0x48, 0x81, 0x0c, 0x24, 0x00, 0x01, 0x00, 0x00, 0x9d];
    /// `mov eax, ss; mov ss, eax`: nothing is told of before the instruction behind it is done.
    const HELD_BACK: &[u8] = &[0x8c, 0xd0, 0x8e, 0xd0];
    const SYSCALL: &[u8] = &[0x0f, 0x05];
    /// `mov eax, 1`: an address that the bench's table, which is all zeros, has no entry for.
    const ELSEWHERE: &[u8] = &[0xb8, 1, 0, 0, 0];
    const ASTRAY: Left = Left::Astray;
    // With the checks the vector of `int3` asks the cache of the whole system, as they put some into units, and here is none.
    let may_break =
        |way: &[u8]| !cfg!(feature = "checks") || ![&[0xcc][..], &[0xcd, 3]].contains(&way);

    let as_ever = |b: &mut Bench| {
        let mut next = b.frame(Bytes::default().call(Stub::Brk));
        let before = next.clone();
        assert_eq!(b.enter(&mut next), Left::Stub(Stub::Brk));
        next.rip = before.rip;
        same(&next, &before);
    };
    for spoils in SPOILS {
        let mut leaves = |bytes: Bytes, left: Left| {
            let mut frame = b.frame(bytes);
            frame.gpr[7] = NOWHERE;
            assert_eq!(b.enter(&mut frame), left, "{spoils:x?}");
            as_ever(b);
        };
        leaves(Bytes::of(spoils).call(Stub::Svc), Left::Stub(Stub::Svc));
        leaves(
            Bytes::of(spoils).then(ELSEWHERE).jump(Stub::Lookup),
            Left::Stub(Stub::Lookup),
        );
        let ways: [(&[u8], Left); 8] = [
            (&LOAD, fault(NOWHERE, false)),
            // ud2
            (&[0x0f, 0x0b], ASTRAY),
            // int3; int1; int 0x80
            (&[0xcc], ASTRAY),
            (&[0xf1], ASTRAY),
            (&[0xcd, 0x80], Left::Fault(None)),
            // xor ecx, ecx; div ecx
            (&[0x31, 0xc9, 0xf7, 0xf1], ASTRAY),
            // hlt
            (&[0xf4], Left::Fault(None)),
            (SYSCALL, ASTRAY),
        ];
        for (way, left) in ways.into_iter().filter(|(way, _)| may_break(way)) {
            leaves(Bytes::of(spoils).then(way), left);
        }
    }
    // Steps of its own, which may be told of in ring 0.
    let ways: [(&[u8], &[u8]); 6] = [
        (HELD_BACK, &[0xcc]),
        (HELD_BACK, &[0xcd, 3]),
        (HELD_BACK, &[0x0f, 0x0b]),
        (HELD_BACK, SYSCALL),
        (&[], SYSCALL),
        (&[], &[NOP]),
    ];
    for spoils in [&[NOP][..], LOWEST] {
        for (held_back, way) in ways.into_iter().filter(|(_, way)| may_break(way)) {
            let steps = Bytes::of(spoils).then(STEPS).then(held_back).then(way);
            let mut frame = b.frame(steps);
            let left = b.enter(&mut frame);
            assert!(matches!(left, ASTRAY | Left::Fault(None)), "{left:?}");
            as_ever(b);
        }
    }
    // The stub takes what it was called with from its stack: an address that is in no code of a program's.
    for behind in [0, 1 << 47, u64::MAX, code::range(El::El1).start + 64] {
        // push rdi, and the stub
        let mut frame = b.frame(Bytes::of(&[0x57]).jump(Stub::Eret));
        frame.gpr[7] = behind;
        assert_eq!(b.enter(&mut frame), ASTRAY, "{behind:#x}");
        as_ever(b);
    }
    // No stack at all: mov rsp, rdi
    for stack in [
        0,
        8,
        1 << 47,
        u64::MAX - 7,
        start::image(),
        me() as *const _ as u64,
        elsewhere(),
    ] {
        let bytes = || Bytes::of(&[0x48, 0x89, 0xfc]);
        let mut jump = b.frame(bytes().jump(Stub::Lookup));
        let mut call = b.frame(bytes().call(Stub::Svc));
        for frame in [&mut jump, &mut call] {
            frame.gpr[7] = stack;
        }
        assert_eq!(b.enter(&mut jump), Left::Stub(Stub::Lookup));
        let left = b.enter(&mut call);
        assert!(matches!(left, ASTRAY | Left::Fault(_)), "{left:?}");
        as_ever(b);
    }
    // Where it goes on by one instruction, and by what it has made of its own stack and of the words that `land` takes.
    for stack in [0, 1 << 47, u64::MAX - 7] {
        let mut frame = b.frame(Bytes::of(&[NOP, NOP]));
        (frame.gpr[4], frame.eflags) = (stack, frame.eflags | Frame::TRAP);
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        as_ever(b);
    }
    for to in [0, 1 << 47, u64::MAX, code::range(El::El1).start] {
        for trap in [0, Frame::TRAP] {
            let mut frame = b.frame(Bytes::of(&[NOP]));
            (frame.rip, frame.eflags) = (to, frame.eflags | trap);
            assert_eq!(b.enter(&mut frame), ASTRAY);
            as_ever(b);
        }
        assert_eq!(way::lands_astray(b.vcpu, to), Left::Interrupted);
    }
    // Its return leads to where no address can be, done alone and not, and with an interrupt at any moment.
    for to in [0, 1 << 47, 1 << 63] {
        // push rdi; ret
        let mut frame = b.frame(Bytes::of(&[0x57, 0xc3]));
        frame.gpr[7] = to;
        let start = frame.clone();
        frame.eflags |= Frame::TRAP;
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        frame.eflags |= Frame::TRAP;
        let left = b.enter(&mut frame);
        assert!(matches!(left, ASTRAY | Left::Fault(_)), "{left:?}");
        as_ever(b);
        for turn in 0..2_000 {
            let mut frame = start.clone();
            let since = taken(apic::TIMER);
            apic::deadline(x86::rdtsc() + 2 * turn);
            let left = loop {
                match b.enter(&mut frame) {
                    Left::Interrupted => (),
                    left => break left,
                }
            };
            assert!(matches!(left, ASTRAY | Left::Fault(_)), "{left:?}");
            while taken(apic::TIMER) == since {
                x86::interrupts_for_a_moment();
            }
        }
        as_ever(b);
    }
    // Interrupts, at any moment of it: a base for `gs`, and again, for some time.
    // 2: wrgsbase rax; wrgsbase rbp; sub edi, 1; jne 2b
    const AGAIN: &[u8] = &[
        0xf3, 0x48, 0x0f, 0xae, 0xd8, 0xf3, 0x48, 0x0f, 0xae, 0xdd, 0x83, 0xef, 1, 0x75, 0xf1,
    ];
    let mut frame = b.frame(Bytes::of(AGAIN).call(Stub::Svc));
    let start = frame.rip;
    let mut told = 0;
    for _ in 0..200 {
        (frame.gpr[0], frame.gpr[7], frame.rip) = (0, 20_000, start);
        let since = taken(apic::TIMER);
        apic::deadline(x86::rdtsc() + 100_000);
        loop {
            match b.enter(&mut frame) {
                Left::Interrupted => told += 1,
                left => break assert_eq!(left, Left::Stub(Stub::Svc)),
            }
        }
        while taken(apic::TIMER) == since {
            x86::interrupts_for_a_moment();
        }
    }
    assert!(told > 0, "no interrupt came while it ran");
    as_ever(b);
}

/// The ARM kernel goes to the monitor's memory: the machine ends with a message.
pub(super) fn wild_kernel(number: u32) -> ! {
    if number == 0 {
        make_cache();
        make_tables();
        use_tables(number);
        // SAFETY: this vCPU's own, and the only reference to it.
        let vcpu = unsafe { &mut *vcpus::vcpu(number, El::El1) };
        vcpu.private.ctx = Ctx::EL1;
        let mut b = Bench {
            el: El::El1,
            vcpu,
            next: 0,
            table: 0,
        };
        let mut frame = b.frame(Bytes::of(&STORE));
        frame.gpr[7] = start::image();
        let left = b.enter(&mut frame);
        log::log!("it came back: {left:?}");
    }
    x86::halt()
}
