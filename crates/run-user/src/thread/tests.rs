//! Hand-written x86 code, entered and left.

use std::arch::asm;
use std::cell::UnsafeCell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;

use cache::{Cache, ExitId, Found, Image, Key};
use unit::{Ctx, EntryPoint, Exit, FlagsAt, JMP, MapId, Reloc, Row, Unit};

use runtime::Access;

use super::*;
use crate::guest::tests::{data as mapped, nowhere};

/// Flags that programs can set: CF, PF, AF, ZF, SF, DF and OF.
const FLAGS: [u32; 7] = [0, 2, 4, 6, 7, 10, 11];
const ZF: u64 = 1 << 6;

const NOP: u8 = 0x90;
/// `mov eax, 7`
const MOV_EAX_7: [u8; 5] = [0xb8, 7, 0, 0, 0];
/// `mov rax, [rdi]`
const LOAD: [u8; 3] = [0x48, 0x8b, 0x07];

struct Bench {
    thread: Thread,
    code: Code,
    cache: Cache,
    vcpu: Box<Vcpu>,
    /// The frame, as an ARM physical address, of the next unit.
    next: u64,
}

/// With 32 vector registers where this process has them: then every test is about them too.
fn plan() -> Plan {
    Plan::new(if upper_vectors().is_some() {
        Features::AVX512
    } else {
        Features::default()
    })
}

/// A unit's code, piece by piece.
#[derive(Default)]
struct Bytes(Unit);

impl Bytes {
    fn of(bytes: &[u8]) -> Bytes {
        Bytes::default().then(bytes)
    }

    fn then(mut self, bytes: &[u8]) -> Bytes {
        self.0.code.extend(bytes);
        self
    }

    fn call(self, stub: Stub) -> Bytes {
        self.stub(0xe8, stub)
    }

    fn jump(self, stub: Stub) -> Bytes {
        self.stub(JMP, stub)
    }

    fn stub(self, instruction: u8, id: Stub) -> Bytes {
        let mut this = self.then(&[instruction]);
        let at = this.0.code.len() as u32;
        this.0.relocs.push(Reloc::Stub { at, id });
        this.then(&[0; 4])
    }

    /// A jump to the first word of the page `pages` after this one.
    fn exit(mut self, pages: i64) -> Bytes {
        while self.0.code.len() % 4 != 3 {
            self.0.code.push(NOP);
        }
        self.0.exits.push(Exit {
            host: self.0.code.len() as u32,
            target: pages * cache::PAGE as i64,
        });
        self.then(&[JMP, 0, 0, 0, 0])
    }
}

impl Bench {
    fn new() -> Bench {
        let (code, [user, kernel]) = Code::new(1 << 16, 1 << 16).unwrap();
        Bench {
            thread: Thread::new(code, &plan()).unwrap(),
            code,
            cache: Cache::new(user, kernel, 1, 16),
            vcpu: Box::new(Vcpu::RESET),
            next: 0,
        }
    }

    /// Each unit is of a page of its own, one after the other.
    fn place(&mut self, bytes: Bytes) -> Found {
        let mut unit = bytes.0;
        unit.entries.push(EntryPoint { word: 0, host: 0 });
        unit.used.push(0..1);
        unit.side.push(Row {
            host: 0,
            word: 0,
            len: 1,
            flags: FlagsAt::Saved,
            map: MapId::PLAN,
            commit: 0,
            enter: false,
        });
        let key = Key {
            frame: self.next,
            va_page: self.next,
            ctx: Ctx(0),
        };
        self.next += cache::PAGE;
        let since = self.cache.now();
        self.cache
            .place(
                key,
                since,
                None,
                &Image::new(&unit, &[0]).unwrap(),
                &self.code,
            )
            .unwrap();
        self.cache.find(0, &key, 0, since, |_| {}).unwrap()
    }

    /// A frame with a value of its own in every register, for the unit made of `bytes`.
    fn frame(&mut self, bytes: Bytes) -> Frame {
        let mut frame = Frame::RESET;
        let vectors = if upper_vectors().is_some() { 32 } else { 16 };
        for (at, v) in (0..vectors).zip(&mut frame.v) {
            *v = [0x1111_0000_1111_0000 + at, 0xfedc_ba98_7654_3210 ^ at << 32];
        }
        for (at, gpr) in (0..).zip(&mut frame.gpr) {
            *gpr = 0x8000_7fff_0000_0100 + at;
        }
        frame.gpr[4] = self.thread.empty_returns();
        frame.gpr[5] = way::state(&mut self.vcpu) as u64;
        frame.eflags = flags(0b10_1010);
        // Towards zero, flushing, with all exceptions noted.
        frame.mxcsr = 0xffff;
        frame.rip = self.place(bytes).host;
        frame
    }

    fn enter(&mut self, frame: &mut Frame) -> Left {
        // SAFETY: the unit is a test's, with the memory it uses.
        unsafe { self.thread.enter(&mut self.vcpu, frame) }
    }
}

/// EFLAGS with those of [`FLAGS`] whose bits are set, and what a process always has: IF and bit 1.
fn flags(set: u32) -> u64 {
    (0..)
        .zip(FLAGS)
        .filter(|(at, _)| set >> at & 1 != 0)
        .fold(1 << 9 | 1 << 1, |flags, (_, bit)| flags | 1 << bit)
}

#[track_caller]
fn same(now: &Frame, before: &Frame) {
    assert_eq!(now.gpr, before.gpr, "general registers");
    assert_eq!(now.v, before.v, "vector registers");
    assert_eq!(now.eflags, before.eflags, "EFLAGS");
    assert_eq!(now.mxcsr, before.mxcsr, "MXCSR");
    assert_eq!(now.rip, before.rip, "rip");
}

fn mxcsr() -> u32 {
    let mut value = 0;
    // SAFETY: it stores 4 bytes to `value`.
    unsafe { asm!("stmxcsr [{}]", in(reg) &raw mut value, options(nostack)) };
    value
}

#[test]
fn every_register_and_flag_goes_in_and_comes_out_of_a_call() {
    let mut b = Bench::new();
    let host = mxcsr();
    let mut frame = b.frame(Bytes::default().call(Stub::Svc));
    for set in 0..1 << FLAGS.len() {
        for control in [0x1f80, 0x3f80, 0x5fbf, 0xffff] {
            (frame.eflags, frame.mxcsr) = (flags(set), control);
            let mut after = frame.clone();
            assert_eq!(b.enter(&mut after), Left::Stub(Stub::Svc));
            assert_eq!(after.rip, frame.rip + 5, "behind the call");
            after.rip = frame.rip;
            same(&after, &frame);
            assert_eq!(mxcsr(), host);
        }
    }
}

#[test]
fn a_lookup_goes_to_the_unit_that_the_table_has_and_leaves_with_every_register_otherwise() {
    /// It is the second of the two.
    const PC: u64 = 0x1_0000_4564;

    let mut b = Bench::new();
    let unit = b.place(Bytes::default().call(Stub::Brk)).host;
    // The ARM address is the lower half of an entry, and the unit's the upper one.
    let table = [1, u128::from(unit) << 64 | u128::from(PC)];
    b.vcpu.shown.lookup = table.as_ptr() as u64;
    b.vcpu.shown.lookup_mask = 16;
    let mut frame = b.frame(Bytes::default().jump(Stub::Lookup));
    let others = [PC + 4, PC + 8].map(|pc| (pc, Stub::Lookup));
    for (pc, left) in others.into_iter().chain([(PC, Stub::Brk)]) {
        frame.gpr[0] = pc;
        let mut after = frame.clone();
        assert_eq!(b.enter(&mut after), Left::Stub(left), "{pc:#x}");
        // All but what is scratch between two instructions.
        after.rip = frame.rip;
        after.gpr[1..=2].copy_from_slice(&frame.gpr[1..=2]);
        (after.v[0], after.eflags) = (frame.v[0], frame.eflags);
        same(&after, &frame);
    }
    // An interruption on the way is one like in a unit: whoever let it pass would run the unit and not hear of it.
    let steps = (1..20).find(|_| {
        frame.eflags |= Frame::TRAP;
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        frame.rip == unit
    });
    assert_eq!(steps, Some(13));
}

/// The address of a unit comes by another load than the one that says whose it is.
#[test]
fn a_lookup_goes_to_no_other_unit_while_the_entry_changes() {
    const PC: [u64; 2] = [0x1_0000_4564, 0x1_0002_4564];
    #[repr(align(16))]
    struct Entry(UnsafeCell<[u64; 2]>);
    // SAFETY: only ever reached by single instructions, here and in the code under test.
    unsafe impl Sync for Entry {}
    impl Entry {
        fn at(&self) -> *mut [u64; 2] {
            self.0.get()
        }
    }

    let mut b = Bench::new();
    let units = [Stub::Brk, Stub::Svc].map(|stub| b.place(Bytes::default().call(stub)).host);
    let entry = Entry(UnsafeCell::new([PC[0], units[0]]));
    b.vcpu.shown.lookup = entry.at() as u64;
    b.vcpu.shown.lookup_mask = 0;
    let mut frame = b.frame(Bytes::default().jump(Stub::Lookup));
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !is_over.load(Ordering::Relaxed) {
                for (pc, unit) in PC.into_iter().zip(units) {
                    // SAFETY: the entry is there until the end of the scope, and aligned.
                    unsafe {
                        asm!(
                            "vmovq xmm0, {pc}", "vpinsrq xmm0, xmm0, {unit}, 1", "vmovdqa [{at}], xmm0",
                            pc = in(reg) pc, unit = in(reg) unit, at = in(reg) entry.at(),
                            out("xmm0") _, options(nostack, preserves_flags),
                        );
                    }
                }
            }
        });
        let mut found = [0; 2];
        for turn in 0..1_000_000 {
            let which = turn % 2;
            frame.gpr[0] = PC[which];
            let left = b.enter(&mut frame.clone());
            if left != Left::Stub(Stub::Lookup) {
                found[which] += 1;
                let its = [Stub::Brk, Stub::Svc][which];
                assert!(left == Left::Stub(its), "{left:?} in turn {turn}");
            }
        }
        is_over.store(true, Ordering::Relaxed);
        assert!(found.iter().all(|&found| found > 1000), "{found:?}");
    });
}

#[test]
fn each_register_is_the_one_its_number_says() {
    let mut b = Bench::new();
    // xchg rax, rcx; add rdx, rbx; mov r8, r15; movaps xmm1, xmm9
    let mut frame = b.frame(
        Bytes::of(&[0x48, 0x91])
            .then(&[0x48, 0x01, 0xda])
            .then(&[0x4d, 0x89, 0xf8])
            .then(&[0x41, 0x0f, 0x28, 0xc9])
            .call(Stub::Brk),
    );
    let before = frame.clone();
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Brk));
    assert_eq!(frame.gpr[..2], [before.gpr[1], before.gpr[0]]);
    assert_eq!(frame.gpr[2], before.gpr[2].wrapping_add(before.gpr[3]));
    assert_eq!(frame.gpr[8], before.gpr[15]);
    assert_eq!(frame.v[1], before.v[9]);
}

#[test]
fn rust_gets_back_the_registers_it_was_promised() {
    let mut b = Bench::new();
    let mut frame = b.frame(Bytes::default().call(Stub::Svc));
    let state = way::state(&mut b.vcpu);
    // SAFETY: the vCPU is not used otherwise until the end of the test.
    let _way = unsafe { Way::prepare(state, &mut frame, way::selectors(), false) };
    let mut kept: [u64; 5] = [1, 2, 3, 4, 5];
    // SAFETY: `prepare` was called. The registers Rust keeps for itself are put back by hand.
    unsafe {
        asm!(
            "push rbx", "push rbp",
            "mov rbx, [rsi]", "mov r12, [rsi + 8]", "mov r13, [rsi + 16]", "mov r14, [rsi + 24]",
            "mov r15, [rsi + 32]",
            "push rsi", "mov rbp, rsp", "sub rsp, 8", "and rsp, -16",
            "call {enter}",
            "mov rsp, rbp", "pop rsi",
            "add [rsi], rbx", "add [rsi + 8], r12", "add [rsi + 16], r13", "add [rsi + 24], r14",
            "add [rsi + 32], r15",
            "pop rbp", "pop rbx",
            enter = sym way::enter,
            in("rdi") state,
            inout("rsi") kept.as_mut_ptr() => _,
            out("r12") _, out("r13") _, out("r14") _, out("r15") _,
            clobber_abi("sysv64"),
        );
    }
    assert_eq!(kept, [2, 4, 6, 8, 10]);
}

#[test]
fn a_stub_says_which_one_it_is() {
    let mut b = Bench::new();
    for stub in [
        Stub::Svc,
        Stub::Yield,
        Stub::Op(0),
        Stub::Op(u16::MAX),
        Stub::Mem(0),
        Stub::Mem(300),
        Stub::Mem(u16::MAX),
    ] {
        let mut frame = b.frame(Bytes::default().call(stub));
        let start = frame.rip;
        for _ in 0..2 {
            frame.rip = start;
            assert_eq!(b.enter(&mut frame), Left::Stub(stub));
        }
    }
}

#[test]
fn a_fault_has_the_state_from_before_its_instruction_and_can_go_on_from_there() {
    let data = nowhere();
    let mut b = Bench::new();
    // cmp rcx, rcx; mov eax, 7; mov rax, [rdi]; mov ecx, 7
    let mut frame = b.frame(
        Bytes::of(&[0x48, 0x39, 0xc9])
            .then(&MOV_EAX_7)
            .then(&LOAD)
            .then(&[0xb9, 7, 0, 0, 0])
            .call(Stub::DsbIsh),
    );
    frame.gpr[7] = data + 8;
    let mut expected = frame.clone();
    expected.gpr[0] = 7;
    // The comparison of equal numbers: ZF and PF. DF stays.
    expected.eflags = flags(0b101010 & 1 << 5 | 0b1010);
    expected.rip += 8;
    let host = mxcsr();
    let fault = Left::Fault(Some(Access {
        va: data + 8,
        write: false,
    }));
    for _ in 0..3 {
        assert_eq!(b.enter(&mut frame), fault);
        same(&frame, &expected);
        assert_eq!(mxcsr(), host);
    }
    let mut region = mapped(data, 4096);
    region.write(data + 8, &99u64.to_le_bytes()).unwrap();
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::DsbIsh));
    assert_eq!(frame.gpr[..2], [99, 7]);
}

#[test]
fn a_fault_says_where_it_was_and_whether_it_was_a_write() {
    let data = nowhere();
    let mut b = Bench::new();
    let mut region = mapped(data, 4096);
    region.write(data + 4095, &[5]).unwrap();
    // Load, store and `lock xadd [rdi], rax`; `movups` from and to xmm3.
    let accesses: [(&[u8], bool); 5] = [
        (&LOAD, false),
        (&[0x48, 0x89, 0x07], true),
        (&[0xf0, 0x48, 0x0f, 0xc1, 0x07], true),
        (&[0x0f, 0x10, 0x1f], false),
        (&[0x0f, 0x11, 0x1f], true),
    ];
    for (bytes, write) in accesses {
        // Rosetta takes an atomic for a load, and has the address wrong.
        if cfg!(target_os = "macos") && bytes[0] == 0xf0 {
            continue;
        }
        let mut frame = b.frame(Bytes::of(&[NOP]).then(bytes));
        let start = frame.rip;
        // Outside, and across both ends: the first byte that is not there.
        for (at, va) in [
            (data + 4096, data + 4096),
            (data + 4095, data + 4096),
            (data - 1, data - 1),
        ] {
            (frame.gpr[7], frame.rip) = (at, start);
            let mut expected = frame.clone();
            expected.rip += 1;
            assert_eq!(b.enter(&mut frame), Left::Fault(Some(Access { va, write })));
            same(&frame, &expected);
        }
    }
}

/// Rosetta knows the first address, and does the second access.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_fault_without_an_address_says_so() {
    let mut b = Bench::new();
    let data = nowhere();
    let _region = mapped(data, 4096);
    // An address that is not canonical, and `movaps xmm3, [rdi]` from one that is not aligned.
    let accesses: [(&[u8], u64); 2] = [
        (&LOAD, 0x8000_0000_0000_1234),
        (&[0x0f, 0x28, 0x1f], data + 8),
    ];
    for (bytes, at) in accesses {
        let mut frame = b.frame(Bytes::of(bytes));
        frame.gpr[7] = at;
        let expected = frame.clone();
        let fault = Left::Fault(None);
        assert_eq!(b.enter(&mut frame), fault);
        same(&frame, &expected);
    }
}

/// Rosetta masks all of them.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_floating_point_exception_leaves_the_instruction_undone() {
    const ONE: u64 = 0x3ff0_0000_0000_0000;
    const INVALID: u64 = 1 << 0;
    const DIVISION_BY_ZERO: u64 = 1 << 2;
    let mut b = Bench::new();
    // divsd xmm1, xmm2
    let mut frame = b.frame(Bytes::of(&[NOP, 0xf2, 0x0f, 0x5e, 0xca]).call(Stub::DsbIsh));
    let start = frame.rip;
    for (mask, flag, x) in [
        (INVALID, INVALID, 0),
        (DIVISION_BY_ZERO, DIVISION_BY_ZERO, ONE),
    ] {
        (frame.v[1], frame.v[2], frame.rip) = ([x, 5], [0, 6], start);
        frame.mxcsr = 0x1f80 & !(mask << 7);
        let mut expected = frame.clone();
        expected.rip += 1;
        expected.mxcsr |= flag;
        let host = mxcsr();
        assert_eq!(b.enter(&mut frame), Left::Float);
        same(&frame, &expected);
        assert_eq!(mxcsr(), host);
    }
    // Masked, it goes on.
    frame.mxcsr = 0x1f80;
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::DsbIsh));
    assert_eq!(
        (frame.v[1], frame.mxcsr),
        ([f64::INFINITY.to_bits(), 5], 0x1f84)
    );
}

#[test]
fn the_trap_flag_lets_one_instruction_run() {
    let data = nowhere();
    let mut b = Bench::new();
    // mov eax, 7; test eax, eax; jmp +1; nop; mov rax, [rdi]; call
    let mut frame = b.frame(
        Bytes::of(&MOV_EAX_7)
            .then(&[0x85, 0xc0])
            .then(&[0xeb, 1, NOP])
            .then(&LOAD)
            .call(Stub::Op(3)),
    );
    frame.gpr[7] = data;
    let start = frame.rip;
    let mut step = |frame: &mut Frame| {
        frame.eflags |= Frame::TRAP;
        let left = b.enter(frame);
        assert_eq!(frame.eflags & Frame::TRAP, 0);
        (left, frame.rip - start)
    };
    let mut expected = frame.clone();
    expected.gpr[0] = 7;
    assert_eq!(step(&mut frame), (Left::Interrupted, 5));
    expected.rip += 5;
    same(&frame, &expected);
    assert_eq!(step(&mut frame), (Left::Interrupted, 7));
    assert_eq!(frame.eflags & ZF, 0);
    assert_eq!(step(&mut frame), (Left::Interrupted, 10));
    let fault = Left::Fault(Some(Access {
        va: data,
        write: false,
    }));
    assert_eq!(step(&mut frame), (fault, 10));
    let _region = mapped(data, 4096);
    assert_eq!(step(&mut frame), (Left::Interrupted, 13));
    assert_eq!(step(&mut frame), (Left::Stub(Stub::Op(3)), 18));
}

/// Overwrites the registers that translated code has for itself, as anything that runs while it is stopped
/// may.
fn spoil_scratch() {
    // SAFETY: it writes the registers it names.
    unsafe {
        asm!("vpcmpeqd ymm0, ymm0, ymm0", "vpcmpeqd ymm14, ymm14, ymm14", "vpcmpeqd ymm15, ymm15, ymm15",
            out("rax") _, out("rcx") _, out("rdx") _, out("ymm0") _, out("ymm14") _, out("ymm15") _,
            options(nomem, nostack));
    }
}

/// Code may leave something in a scratch register for an instruction further on, so a stop between the two
/// has to give it back. Only the upper halves are zero after each.
#[test]
fn a_stop_keeps_the_scratch_registers_whatever_runs_meanwhile() {
    let data = nowhere();
    let mut b = Bench::new();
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
    frame.gpr[7] = data;
    let mut expected = frame.v;
    for (to, from) in [(1, 14), (2, 15), (3, 0)] {
        expected[to] = frame.v[from];
    }
    expected[4..7].fill(Default::default());
    assert!(matches!(b.enter(&mut frame), Left::Fault(_)));
    spoil_scratch();
    let _region = mapped(data, 4096);
    for _ in 0..7 {
        frame.eflags |= Frame::TRAP;
        assert_eq!(b.enter(&mut frame), Left::Interrupted);
        spoil_scratch();
    }
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::DsbIsh));
    assert_eq!(frame.v, expected);
}

/// Two counters, one after the other, for ever.
fn endless() -> Bytes {
    // inc r8; inc r9; jmp back
    Bytes::of(&[0x49, 0xff, 0xc0])
        .then(&[0x49, 0xff, 0xc1])
        .then(&[0xeb, 0xf8])
}

#[test]
fn an_interruption_from_another_thread_is_never_lost_and_finds_an_exact_state() {
    const TIMES: u32 = 5000;
    let mut b = Bench::new();
    let mut frame = b.frame(endless());
    (frame.gpr[8], frame.gpr[9]) = (0, 0);
    let start = frame.rip;
    let interrupter = b.thread.interrupter();
    let seen = AtomicU32::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            for time in 0..TIMES {
                // At once, or a little later, so that it comes on the way in and out as well.
                (0..time % 64).for_each(|_| std::hint::spin_loop());
                interrupter.interrupt();
                while seen.load(Ordering::Acquire) == time {
                    std::hint::spin_loop();
                }
            }
        });
        for time in 0..TIMES {
            let (other, mut steps) = (frame.clone(), frame.gpr[8]);
            assert_eq!(b.enter(&mut frame), Left::Interrupted);
            assert!(frame.gpr[8] >= steps);
            steps = frame.gpr[8] - u64::from(frame.rip == start + 3);
            assert_eq!(frame.gpr[9], steps, "at {}", frame.rip - start);
            assert_eq!(frame.gpr[10..], other.gpr[10..]);
            assert_eq!((frame.v, frame.mxcsr), (other.v, other.mxcsr));
            seen.store(time + 1, Ordering::Release);
        }
    });
}

#[test]
fn an_interruption_before_the_entry_lets_nothing_run() {
    let mut b = Bench::new();
    let mut frame = b.frame(Bytes::of(&MOV_EAX_7).call(Stub::Sev));
    let before = frame.clone();
    let interrupter = b.thread.interrupter();
    interrupter.interrupt();
    interrupter.interrupt();
    assert_eq!(b.enter(&mut frame), Left::Interrupted);
    same(&frame, &before);
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Sev));
}

#[test]
fn a_thread_that_is_gone_is_not_interrupted() {
    let interrupter = thread::spawn(|| Bench::new().thread.interrupter())
        .join()
        .unwrap();
    interrupter.interrupt();
}

#[test]
fn a_way_in_that_is_turned_back_changes_nothing() {
    let mut b = Bench::new();
    let mut frame = b.frame(Bytes::of(&MOV_EAX_7).call(Stub::Sev));
    let before = frame.clone();
    let state = way::state(&mut b.vcpu);
    // SAFETY: the vCPU is not used otherwise until the end of the test.
    let way = unsafe { Way::prepare(state, &mut frame, way::selectors(), false) };
    // SAFETY: it is this entry's.
    unsafe { Way::turn_back(way) };
    // SAFETY: `prepare` was called.
    unsafe { way::enter(state) };
    same(&frame, &before);
    // SAFETY: `prepare` filled it.
    assert_eq!(code::stub(unsafe { (*way).left } as u32), None);
}

#[test]
fn an_empty_return_stack_has_a_pair_that_leads_to_lookup() {
    let mut b = Bench::new();
    // pop rax; ret
    let mut frame = b.frame(Bytes::of(&[0x58, 0xc3]));
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Lookup));
    assert_eq!(frame.gpr[0], 1, "no instruction is there");

    // pop rax; pop rcx; nop; pop rdx; pop rbx: the second pair is the first one again. Rosetta makes one
    // of pops in a row, and gives up on a fault in its middle.
    frame = b.frame(Bytes::of(&[0x58, 0x59, NOP, 0x5a, 0x5b]).call(Stub::Wfi));
    assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Wfi));
    let lookup = b.code.address(Stub::Lookup).unwrap();
    assert_eq!(frame.gpr[..4], [1, lookup, 1, lookup]);
}

#[test]
fn a_full_return_stack_is_emptied_and_the_push_done_again() {
    let mut b = Bench::new();
    // Each pushes the pair (rdi, rsi).
    let pushes: [&[u8]; 2] = [
        // push rsi; push rdi
        &[0x56, 0x57],
        // sub rsp, 16; mov [rsp], rdi; mov [rsp + 8], rsi
        &[
            0x48, 0x83, 0xec, 16, 0x48, 0x89, 0x3c, 0x24, 0x48, 0x89, 0x74, 0x24, 8,
        ],
    ];
    let pairs = RETURNS as u64 / 16;
    for push in pushes {
        // dec rcx; jnz back; pop rax; pop rdx
        let back = -(push.len() as i8 + 5);
        let mut frame = b.frame(
            Bytes::of(push)
                .then(&[0x48, 0xff, 0xc9])
                .then(&[0x75, back.cast_unsigned()])
                .call(Stub::Dc),
        );
        let start = frame.rip;
        // The sentinel takes the room of one.
        for (count, left) in [(1, 1), (pairs - 1, pairs - 1), (pairs, 1), (2 * pairs, 2)] {
            (frame.gpr[1], frame.rip) = (count, start);
            frame.gpr[4] = b.thread.empty_returns();
            let (rdi, rsi) = (frame.gpr[7], frame.gpr[6]);
            // The stub's own call, too, may find the stack full.
            assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Dc));
            if count == pairs - 1 {
                assert_eq!(
                    frame.gpr[4],
                    b.thread.empty_returns(),
                    "emptied for the call"
                );
                continue;
            }
            assert_eq!(b.thread.empty_returns() - frame.gpr[4], left * 16);
            // SAFETY: the last pair pushed, in the return stack.
            let pair = unsafe { (frame.gpr[4] as *const [u64; 2]).read() };
            assert_eq!(pair, [rdi, rsi]);
        }
    }
}

#[test]
fn a_wild_access_next_to_the_return_stack_is_a_fault() {
    let mut b = Bench::new();
    let mut frame = b.frame(Bytes::of(&LOAD));
    let below = b.thread.returns.inside().start - 8;
    frame.gpr[7] = below;
    let fault = Left::Fault(Some(Access {
        va: below,
        write: false,
    }));
    assert_eq!(b.enter(&mut frame), fault);
}

#[test]
fn code_that_is_written_over_or_linked_runs_as_it_is_now() {
    let mut b = Bench::new();
    let mut starts = BTreeSet::new();
    for number in 0..20 {
        let mut frame = b.frame(Bytes::default().exit(1));
        let (page, start) = (b.next - cache::PAGE, frame.rip);
        assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Link));
        let exit = ExitId(frame.rip);
        let to = b.place(Bytes::default().call(Stub::Op(number)));
        assert!(b.cache.link(exit, to));
        frame.rip = start;
        assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Op(number)));

        b.cache.drop_frame(page + cache::PAGE);
        frame.rip = start;
        assert_eq!(b.enter(&mut frame), Left::Stub(Stub::Link), "cut again");
        b.cache.drop_frame(page);
        // Whoever comes there next sees that they did change.
        for page in [page, page + cache::PAGE] {
            b.cache.compare(page, b.cache.now(), &[]);
        }
        b.cache.quiet(0);
        starts.insert(start);
    }
    // The cache frees a page's units at a time.
    assert!(starts.len() < 5, "the memory is used again: {starts:x?}");
}

#[test]
fn threads_run_the_same_code_side_by_side() {
    let data = nowhere();
    let (code, _) = Code::new(4096, 4096).unwrap();
    let mut b = Bench::new();
    let found = b.place(Bytes::of(&LOAD).call(Stub::At));
    b.thread = Thread::new(code, &plan()).unwrap();
    let units = b.code;
    thread::scope(|scope| {
        for number in 1..5 {
            scope.spawn(move || {
                let mut thread = Thread::new(units, &plan()).unwrap();
                let mut vcpu = Box::new(Vcpu::RESET);
                let mut frame = Frame::RESET;
                frame.gpr[5] = way::state(&mut vcpu) as u64;
                let at = data + number * (1 << 20);
                for _ in 0..200 {
                    frame.rip = found.host;
                    (frame.gpr[4], frame.gpr[7]) = (thread.empty_returns(), at);
                    // SAFETY: the unit reads one address.
                    let left = unsafe { thread.enter(&mut vcpu, &mut frame) };
                    let fault = Left::Fault(Some(Access {
                        va: at,
                        write: false,
                    }));
                    assert_eq!(left, fault);
                }
            });
        }
    });
}

/// Whether `run` in a child process ends it as such a signal does without this crate: by the handler
/// from before, or by the signal itself if this process had a [`Thread`] first, and so its own
/// handlers when the child was made.
fn ends_as_before(run: fn(&mut Bench)) -> bool {
    unsafe extern "C" fn seen(_: libc::c_int) {
        // SAFETY: it ends the process at once.
        unsafe { libc::_exit(42) };
    }
    // SAFETY: the child uses only what it makes itself.
    let child = unsafe { libc::fork() };
    if child == 0 {
        for signal in [libc::SIGSEGV, libc::SIGBUS, libc::SIGTRAP, libc::SIGFPE] {
            let handler: unsafe extern "C" fn(libc::c_int) = seen;
            // SAFETY: `seen` does what a handler may.
            unsafe { libc::signal(signal, handler as libc::sighandler_t) };
        }
        run(&mut Bench::new());
        // SAFETY: as above.
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    // SAFETY: the child just made.
    assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
    libc::WIFSIGNALED(status) || libc::WEXITSTATUS(status) == 42
}

fn load_from_nowhere() {
    // SAFETY: none; that is the test. It ends the process.
    unsafe { asm!("mov {0}, [{0}]", inout(reg) 8u64 => _) };
}

fn divide_by_zero() {
    // SAFETY: none here either.
    unsafe { asm!("div ecx", inout("rax") 1 => _, in("rcx") 0, inout("rdx") 0 => _) };
}

#[test]
fn a_fault_or_a_trap_elsewhere_ends_as_it_always_did() {
    assert!(ends_as_before(|_| load_from_nowhere()));
    // SAFETY: the signal ends the process.
    assert!(ends_as_before(|_| unsafe { asm!("int3") }));
    assert!(ends_as_before(|_| divide_by_zero()));
    assert!(ends_as_before(|b| {
        // The same in a unit is no floating-point exception.
        let mut frame = b.frame(Bytes::of(&[0xf7, 0xf1]));
        frame.gpr[1] = 0;
        b.enter(&mut frame);
    }));
    assert!(ends_as_before(|b| {
        let mut frame = b.frame(Bytes::of(&LOAD));
        frame.gpr[7] = nowhere();
        assert!(matches!(b.enter(&mut frame), Left::Fault(_)));
        load_from_nowhere();
    }));
    assert!(!ends_as_before(|_| {}));
}
