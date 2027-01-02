//! Into translated code and out of it, in both rings.
//!
//! [`enter`] loads the CPU from a frame and goes to code: to ring 3 by `sysretq`, and in ring 0 by a jump, as `iretq` takes
//! longer than either. The same goes for the vectors. There are three ways back, which all end at [`way_out`]:
//! - a stub. EL0's ends in `syscall`, which overwrites two ARM registers, so the stub saves them in
//!   a part of the `Cpu` page that no field has. EL1's is in ring 0 already.
//! - an exception or an interrupt, from the vectors in [`traps`](crate::traps): it copies the
//!   registers into the frame and returns to `way_out` instead.
//!
//! `SVC` and `ERET` mostly need none of that: `short` goes from a unit of one level to one of the other,
//! with every register but the few that change where it is. Nor does an access that faults: `short_fault` maps what it
//! is for, or goes to the unit of the ARM system's vector, and returns from the exception there. Nor does an interrupt, by
//! `short_interrupt`, nor the `ERET` back to the middle of a unit where either stopped the vCPU, by `to_stop`. Rust code of the
//! monitor has no vector registers, so these stay as they are.
//!
//! An interrupt that arrives while the vCPU is in the monitor, or on one of these ways, is noted, and
//! the next [`enter`] comes back at once to report it. [`enter`] is a hot path.
use core::arch::naked_asm;
use core::cell::Cell;
use core::hint::cold_path;
use core::mem::{offset_of, size_of};
use core::sync::atomic::Ordering::Relaxed;

use a64::SysOp;
use cache::Addresses;
use el1::Trap;
use runtime::{Access, AfterFault, Frame, Left, Next};
use state::host::{ADDED, ADDED_FOR_USERS, RETURNS, STATE};
use state::{BIAS, Cpu, Private, Shown, Vcpu};
use unit::{Ctx, Home, Stub};

use crate::counts::{self, What};
use crate::host::{Monitor, Slot};
use crate::percpu::{self, KERNEL_CODE, KERNEL_DATA, USER_CODE, USER_DATA, WAY_AT};
use crate::vcpus::{self, El};
use crate::x86::*;
use crate::{alone, code, host, layout, log, minute, start, traps};

/// What a vCPU keeps for its way back. Assembly finds it by its own address, as in [`percpu::me`].
#[repr(C)]
pub(crate) struct Way {
    frame: Cell<*mut Frame>,
    /// `rsp` in [`go`], where the registers that Rust wants back are.
    host_rsp: Cell<u64>,
    /// Translated code's `rsp`, when it called a stub.
    rsp: Cell<u64>,
    /// Where `syscall` was: it says which of EL0's stubs.
    from: Cell<u64>,
    /// The address behind the `syscall` of EL0's `Stub::Svc`, or 0 if it goes no other way than the others.
    svc: Cell<u64>,
    /// Where EL0's [`land`] is, once this vCPU has been in translated code, and the words that it loads.
    land: Cell<u64>,
    landing: Cell<u64>,
    /// Where [`short`] goes on, and with which `rsp` and `rbp`; in EL1, whether AC is to be set.
    to: Cell<u64>,
    to_rsp: Cell<u64>,
    to_rbp: Cell<u64>,
    to_open: Cell<u64>,
    /// The five words of [`go_general`], for [`to_stop`].
    words: Cell<[u64; 5]>,
    /// The CPU has the vector registers from 16 on.
    wide: Cell<u64>,
    vcpu: Cell<*mut Vcpu>,
    /// Whoever called [`enter`], if there is an ARM system with a kernel. Null: nothing goes a short way.
    host: Cell<*mut Monitor>,
    /// The level whose code runs, from [`enter`] until it is back.
    inside: Cell<Option<El>>,
    /// Nothing goes a short way in this [`enter`]: one instruction is to run, of x86's or of ARM's.
    alone: Cell<bool>,
    /// Why code left, if not by a stub.
    left: Cell<Option<Left>>,
    /// An interrupt came that nobody has been told of.
    noted: Cell<bool>,
}

const FRAME: isize = WAY_AT + offset_of!(Way, frame) as isize;
const HOST_RSP: isize = WAY_AT + offset_of!(Way, host_rsp) as isize;
const RSP: isize = WAY_AT + offset_of!(Way, rsp) as isize;
const FROM: isize = WAY_AT + offset_of!(Way, from) as isize;

/// From [`STATE`] in EL1: what its stubs note, and [`Private::goes_to`], by these kinds. They are too far from the monitor's text for a direct jump.
const BEHIND: usize = offset_of!(Vcpu, private) + offset_of!(Private, stub_behind) - BIAS;
const NUMBER: usize = offset_of!(Vcpu, private) + offset_of!(Private, stub) - BIAS;
const GOES_TO: usize = offset_of!(Vcpu, private) + offset_of!(Private, goes_to) - BIAS;
const LEAVE: usize = 0;
const ERET: usize = 1;
const TABLES: usize = 2;
const QUICK: usize = 3;
const WIDE: isize = WAY_AT + offset_of!(Way, wide) as isize;
const SVC: isize = WAY_AT + offset_of!(Way, svc) as isize;
const LAND: isize = WAY_AT + offset_of!(Way, land) as isize;
const TO: isize = WAY_AT + offset_of!(Way, to) as isize;
const TO_RSP: isize = WAY_AT + offset_of!(Way, to_rsp) as isize;
const TO_RBP: isize = WAY_AT + offset_of!(Way, to_rbp) as isize;
const TO_OPEN: isize = WAY_AT + offset_of!(Way, to_open) as isize;
const VCPU: isize = WAY_AT + offset_of!(Way, vcpu) as isize;
const LANDING_AT: isize = WAY_AT + offset_of!(Way, landing) as isize;

/// What EL0's stubs save at the end of the `Cpu` page, from its start: `rcx`, `r11`, and the address
/// after the call.
const SAVED: usize = size_of::<Cpu>() - 32;
/// Where [`land`] finds the same three. An interrupt may have come in the middle of a stub, so they are not the stub's.
const LANDING: usize = SAVED - 32;
const _: () = assert!(offset_of!(Cpu, dit) + size_of::<u64>() <= LANDING);

/// EFLAGS: those that code may have at a stub or a fault, and that go back in. [`ACCESS`] does so too at
/// EL1 (docs/interfaces/monitor.md, section 8).
const FLAGS: u64 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 11;
const ALWAYS: u64 = 1 << 1;
const TRAP: u64 = Frame::TRAP;
const INTERRUPTS: u64 = 1 << 9;
const DIRECTION: u64 = 1 << 10;
const NESTED: u64 = 1 << 14;
const ACCESS: u64 = Frame::OPEN;

/// Has EL1's stubs of vCPU `number`, which is this one, go to the short ways where there are some, or all to the long one.
pub(crate) fn lead(number: u32, short: bool) {
    let mut goes_to = [leave_el1 as *const () as u64; 4];
    if short {
        goes_to[ERET] = short_eret as *const () as u64;
        goes_to[TABLES] = short_tables as *const () as u64;
        goes_to[QUICK] = short_quick as *const () as u64;
    }
    let vcpu = vcpus::vcpu(number, El::El1);
    // SAFETY: this vCPU's own, which no unit of its runs now, and which nobody else reads.
    unsafe { (*vcpu).private.goes_to = goes_to };
}

impl Way {
    /// Code of this level runs next, or the vCPU comes out first.
    #[inline(always)]
    fn goes_inside(&self, el: El) {
        self.inside.set(Some(el));
        percpu::me().tops.enter(el);
    }

    /// The level whose code runs, or has come to a fault or an interrupt that is dealt with.
    pub(crate) fn level(&self) -> Option<El> {
        self.inside.get()
    }

    /// This vCPU's, once it is on its own memory.
    ///
    /// # Safety
    /// The gates and descriptors are loaded, and `wide` is what the CPU has.
    pub(crate) unsafe fn init(&self, wide: bool) {
        // The memory is zeroed, which is not every type's way to say "none".
        self.inside.set(None);
        self.left.set(None);
        self.wide.set(u64::from(wide));
        // `syscall` loads the kernel's selectors; `sysret` this one plus 8 and 16, for ring 3's.
        const { assert!(USER_DATA == (KERNEL_DATA + 8) | 3 && USER_CODE == (KERNEL_DATA + 16) | 3) };
        // AMD's takes the ring from there as well, and Intel's is always 3.
        let star = u64::from(KERNEL_CODE) << 32 | u64::from(KERNEL_DATA | 3) << 48;
        let mask = TRAP | INTERRUPTS | DIRECTION | NESTED | ACCESS;
        for (register, value) in [
            (MSR_STAR, star),
            (MSR_LSTAR, leave_el0 as *const () as u64),
            (MSR_FMASK, mask),
        ] {
            // SAFETY: the CPU has `syscall`; the start checked it. It ends in this module.
            unsafe { wrmsr(register, value) };
        }
        // SAFETY: as above.
        let efer = unsafe { rdmsr(MSR_EFER) };
        // SAFETY: as above.
        unsafe { wrmsr(MSR_EFER, efer | EFER_SCE) };
    }

    /// What the vector registers have, `xmm0` to `xmm15`, and on to 31 where the CPU has them: all are the ARM program's, as the
    /// monitor uses none.
    pub(crate) fn vectors(&self) -> [[u64; 2]; 32] {
        let mut now = [[0; 2]; 32];
        // SAFETY: there is room for 16 of 16 bytes each, and nothing else changes.
        unsafe {
            core::arch::asm!(
                ".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
                "vmovups [{to} + \\n * 16], xmm\\n",
                ".endr",
                to = in(reg) &raw mut now,
                options(nostack, preserves_flags),
            );
        }
        if self.wide.get() != 0 {
            // SAFETY: the same for the other 16, which this CPU has.
            unsafe {
                core::arch::asm!(
                    ".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31",
                    "vmovdqu64 [{to} + \\n * 16], xmm\\n",
                    ".endr",
                    to = in(reg) &raw mut now,
                    options(nostack, preserves_flags),
                );
            }
        }
        now
    }

    /// Whether `SVC` and `ERET` take the short way. That is for an ARM system with a kernel, whose
    /// exceptions go to its vectors.
    pub(crate) fn take_short(&self, on: bool) {
        let stub = code::get().stub(Stub::Svc, Ctx(0)).filter(|_| on);
        let behind = el0_stub(true).len as u64;
        self.svc.set(stub.map_or(0, |at| at + behind));
        lead(percpu::me().number, on);
    }

    /// Whom the short ways ask, from now on until the next [`enter`] is over: it is its caller's caller.
    pub(crate) fn serve(&self, host: Option<*mut Monitor>) {
        self.host.set(host.unwrap_or(core::ptr::null_mut()));
    }

    /// The vCPU and the host of the [`enter`] that code runs in, for a way that needs no more than these. `None`: that is
    /// the wrong way now, as one instruction is to run, or an interrupt has not been told of.
    ///
    /// # Safety
    /// It is asked between translated code of this vCPU and more of it, and nobody else has either of them.
    unsafe fn short<'a>(&self) -> Option<(&'a mut Vcpu, &'a mut Monitor)> {
        // SAFETY: the caller's word.
        let (vcpu, host) = unsafe { self.asks()? };
        host.catch_up(vcpu);
        Some((vcpu, host))
    }

    /// The same for what has nothing to do with the page tables.
    ///
    /// # Safety
    /// That of [`Way::short`].
    unsafe fn asks<'a>(&self) -> Option<(&'a mut Vcpu, &'a mut Monitor)> {
        // SAFETY: the `enter` that this is in does nothing with it until it is back.
        let vcpu = unsafe { &mut *self.vcpu.get() };
        if self.alone.get() || self.noted.get() {
            return None;
        }
        // SAFETY: as above, and so for the caller of `enter`, which had it to itself.
        let host = unsafe { self.host.get().as_mut() }?;
        Some((vcpu, host))
    }

    /// Has the next [`enter`] come back at once, as if an interrupt had come.
    pub(crate) fn note(&self) {
        self.noted.set(true);
    }

    /// Whether an interrupt came that [`enter`] has not told of.
    pub(crate) fn is_noted(&self) -> bool {
        self.noted.get()
    }

    /// The same. Now it need not.
    pub(crate) fn take_noted(&self) -> bool {
        self.noted.replace(false)
    }
}

/// The code of an EL0 stub.
pub(crate) fn stub_el0(_: u32, called: bool) -> [u8; 32] {
    el0_stub(called).bytes
}

fn el0_stub(called: bool) -> Bytes<32> {
    let at = |field: usize| (SAVED + field * 8 - BIAS) as u32;
    let mut code = Bytes::new();
    if called {
        code.put(&[0x8f, 0x85]).word(at(2)); // pop [rbp + at]
    }
    code.put(&[0x48, 0x89, 0x8d]).word(at(0)); // mov [rbp + at], rcx
    code.put(&[0x4c, 0x89, 0x9d]).word(at(1)); // mov [rbp + at], r11
    code.put(&[0x0f, 0x05]); // syscall
    code
}

/// Where `sysret` goes, which leaves its own values in `rcx` and `r11`: loads SP, whose home `r11` is, and
/// goes to the unit in `rdx`. Or, from [`LAND_ALL`] on, loads both from [`LANDING`], and goes to the address that is
/// behind them. It changes no flag.
pub(crate) fn land() -> [u8; 32] {
    let landing = |field: usize| (LANDING + field * 8 - BIAS) as u32;
    let mut code = Bytes::new();
    code.put(&[0x4c, 0x8b, 0x9d])
        .word((offset_of!(Cpu, sp) - BIAS) as u32); // mov r11, [rbp + at]
    code.put(&[0xff, 0xe2]); // jmp rdx
    code.len = LAND_ALL;
    code.put(&[0x48, 0x8b, 0x8d]).word(landing(0)); // mov rcx, [rbp + at]
    code.put(&[0x4c, 0x8b, 0x9d]).word(landing(1)); // mov r11, [rbp + at]
    code.put(&[0xff, 0xa5]).word(landing(2)); // jmp [rbp + at]
    code.bytes
}

const LAND_ALL: usize = 12;

/// The code of an EL1 stub. It changes no flag.
pub(crate) fn stub_el1(number: u32, called: bool) -> [u8; 32] {
    let mut code = Bytes::new();
    if called {
        code.put(&[0x8f, 0x85]).word(BEHIND as u32); // pop [rbp + at]
    }
    // mov qword [rbp + at], number
    code.put(&[0x48, 0xc7, 0x85]);
    code.word(NUMBER as u32).word(number);
    let kind = match code::stub(number) {
        Some(Stub::Eret) => ERET,
        Some(Stub::Tables) => TABLES,
        Some(Stub::Quick) => QUICK,
        _ => LEAVE,
    };
    code.put(&[0xff, 0xa5]).word((GOES_TO + 8 * kind) as u32); // jmp [rbp + at]
    code.bytes
}

/// Where a level has its lookup table and the mask for it, from `rbp`.
fn table_of(el: El) -> [u32; 2] {
    match el {
        El::El0 => [offset_of!(Shown, lookup), offset_of!(Shown, lookup_mask)]
            .map(|field| offset_of!(Vcpu, shown) + field),
        El::El1 => [
            offset_of!(Private, lookup),
            offset_of!(Private, lookup_mask),
        ]
        .map(|field| offset_of!(Vcpu, private) + field),
    }
    .map(|at| (at - BIAS) as u32)
}

/// The bytes of [`look_up_code`].
pub(crate) const LOOK_UP_LEN: usize = 128;

/// What all code of a level does with an ARM address in `rax` that it has no link for: goes to the unit that the lookup table
/// has for it, or `leave` bytes on from the start of this. A BR has the same in its unit, and the end of the return stack
/// leads here. An entry is read as one, as another vCPU may be writing it; the address of the code by a load of its own before,
/// from which the jump has it sooner, and which counts only if the entry says the same. `rcx`, `rdx`, `xmm0` and the flags are
/// nobody's here (docs/interfaces/state.md, section 3).
///
/// EL0's looks into the second table too (`cache::second_offset`), which has units that nobody has gone to, and those that others have
/// pushed out of the first. Ring 3 can't write either, so now and then such an address leaves as well, and the runtime writes it to the
/// first.
pub(crate) fn look_up_code(el: El, leave: i32) -> [u8; LOOK_UP_LEN] {
    let [at, mask] = table_of(el);
    let mut code = Bytes::new();
    code.put(&[0x48, 0x8d, 0x0c, 0x85]).word(0); // lea rcx, [rax * 4]
    code.put(&[0x48, 0x23, 0x8d]).word(mask); // and rcx, [rbp + mask]
    code.put(&[0x48, 0x03, 0x8d]).word(at); // add rcx, [rbp + at]
    code.put(&[0x48, 0x8b, 0x51, 8]); // mov rdx, [rcx + 8]
    code.put(&[0xc5, 0xf9, 0x6f, 0x01]); // vmovdqa xmm0, [rcx]
    code.put(&[0xc4, 0xe1, 0xf9, 0x7e, 0xc1]); // vmovq rcx, xmm0
    code.put(&[0x48, 0x39, 0xc1]); // cmp rcx, rax
    code.put(&[0x75, 13]); // jne behind this
    code.put(&[0xc4, 0xe3, 0xf9, 0x16, 0xc1, 1]); // vpextrq rcx, xmm0, 1
    code.put(&[0x48, 0x39, 0xd1]); // cmp rcx, rdx
    code.put(&[0x75, 2]); // jne behind this
    code.put(&[0xff, 0xe2]); // jmp rdx
    if let El::El0 = el {
        let field = |field: usize| (offset_of!(Vcpu, shown) + field - BIAS) as u32;
        let left = (offset_of!(Vcpu, cpu) + offset_of!(Cpu, seconds) - BIAS) as u32;
        code.put(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        code.put(&[0x48, 0xc1, 0xe9, 18]); // shr rcx, 18
        code.put(&[0x48, 0x31, 0xc1]); // xor rcx, rax
        code.put(&[0x48, 0xc1, 0xe1, 2]); // shl rcx, 2
        code.put(&[0x48, 0x23, 0x8d]); // and rcx, [rbp + mask]
        code.word(field(offset_of!(Shown, second_mask)));
        code.put(&[0x48, 0x03, 0x8d]); // add rcx, [rbp + at]
        code.word(field(offset_of!(Shown, second)));
        code.put(&[0x48, 0x8b, 0x51, 8]); // mov rdx, [rcx + 8]
        code.put(&[0xc5, 0xf9, 0x6f, 0x01]); // vmovdqa xmm0, [rcx]
        code.put(&[0xc4, 0xe1, 0xf9, 0x7e, 0xc1]); // vmovq rcx, xmm0
        code.put(&[0x48, 0x39, 0xc1]); // cmp rcx, rax
        code.put(&[0x75, 22]); // jne behind this
        code.put(&[0x83, 0xad]).word(left).put(&[1]); // sub dword [rbp + left], 1
        code.put(&[0x72, 13]); // jb behind this
        code.put(&[0xc4, 0xe3, 0xf9, 0x16, 0xc1, 1]); // vpextrq rcx, xmm0, 1
        code.put(&[0x48, 0x39, 0xd1]); // cmp rcx, rdx
        code.put(&[0x75, 2]); // jne behind this
        code.put(&[0xff, 0xe2]); // jmp rdx
    }
    let next = code.len as i32 + 5;
    code.put(&[0xe9]).word((leave - next) as u32); // jmp leave
    code.bytes
}

/// The bytes of [`shut`].
pub(crate) const SHUT_LEN: usize = 96;

/// Where the gate of a unit leads that this vCPU has not walked to, with the unit's ARM address in `rax`. The vCPU's program may have
/// another page at that address: a link has led here that was made for another program, or before the kernel moved the page to another
/// frame. The runtime leaves the lookup table with what it finds, so if the entry there is of a unit whose gate is open, this goes to
/// that; and otherwise `leave` bytes on from the start of this. As in [`look_up_code`], `rcx`, `xmm0` and the flags are nobody's.
pub(crate) fn shut(el: El, leave: i32) -> [u8; SHUT_LEN] {
    let [at, mask] = table_of(el);
    let mut code = Bytes::new();
    code.put(&[0x48, 0x8d, 0x0c, 0x85]).word(0); // lea rcx, [rax * 4]
    code.put(&[0x48, 0x23, 0x8d]).word(mask); // and rcx, [rbp + mask]
    code.put(&[0x48, 0x03, 0x8d]).word(at); // add rcx, [rbp + at]
    code.put(&[0xc5, 0xf9, 0x6f, 0x01]); // vmovdqa xmm0, [rcx]
    code.put(&[0xc4, 0xe1, 0xf9, 0x7e, 0xc1]); // vmovq rcx, xmm0
    code.put(&[0x48, 0x39, 0xc1]); // cmp rcx, rax
    code.put(&[0x75, 31]); // jne to the end
    code.put(&[0xc4, 0xe3, 0xf9, 0x16, 0xc1, 1]); // vpextrq rcx, xmm0, 1
    // A gate begins with `cmp byte ptr [rbp + its mark], 0`. Whatever else begins so reads a byte beside the state too, and
    // may be gone to as well.
    code.put(&[0x66, 0x81, 0x39, 0x80, 0xbd]); // cmp word ptr [rcx], 0xbd80
    code.put(&[0x75, 18]); // jne to the end
    code.put(&[0x48, 0x63, 0x41, 2]); // movsxd rax, dword ptr [rcx + 2]
    code.put(&[0x80, 0x7c, 0x05, 0, 0]); // cmp byte ptr [rbp + rax], 0
    code.put(&[0xc4, 0xe1, 0xf9, 0x7e, 0xc0]); // vmovq rax, xmm0
    code.put(&[0x74, 2]); // je to the end
    code.put(&[0xff, 0xe1]); // jmp rcx
    let next = code.len as i32 + 5;
    code.put(&[0xe9]).word((leave - next) as u32); // jmp leave
    code.bytes
}

/// Machine code, one piece after the other; `int3` where there is none.
struct Bytes<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Bytes<N> {
    fn new() -> Bytes<N> {
        Bytes {
            bytes: [0xcc; N],
            len: 0,
        }
    }

    fn put(&mut self, bytes: &[u8]) -> &mut Bytes<N> {
        self.bytes[self.len..][..bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        self
    }

    fn word(&mut self, word: u32) -> &mut Bytes<N> {
        self.put(&word.to_le_bytes())
    }
}

/// [`runtime::Host::enter`] for this vCPU, on the page tables that are loaded. `open`: code of EL1 may
/// touch ring 3's pages.
///
/// # Safety
/// That of [`runtime::Host::enter`], and `vcpu` is this vCPU's.
#[inline(always)]
pub(crate) unsafe fn enter(vcpu: &mut Vcpu, frame: &mut Frame, open: bool) -> Left {
    let me = percpu::me();
    let way = &me.way;
    let trap = frame.eflags & TRAP != 0;
    let alone = frame.eflags & (TRAP | Frame::ALONE) != 0;
    frame.eflags &= !(TRAP | Frame::ALONE);
    if way.noted.replace(false) {
        return Left::Interrupted;
    }
    let el = El::of(vcpu.private.ctx);
    frame.gpr[usize::from(STATE)] = vcpus::vcpu(me.number, el) as u64 + BIAS as u64;
    let (cs, ss) = segments(el);
    let access = match el {
        El::El0 => 0,
        El::El1 if open => ACCESS,
        El::El1 => frame.eflags & ACCESS,
    };
    // Ring 3 can go nowhere that matters, but ring 0 could. And where a program has brought itself by what it can write, `iretq` may refuse to go.
    if !code::range(el).contains(&frame.rip) {
        cold_path();
        assert!(el == El::El0, "EL1 has no code at {:#x}", frame.rip);
        return Left::Astray;
    }
    let trap_flag = if trap { TRAP } else { 0 };
    let eflags = frame.eflags & FLAGS | ALWAYS | INTERRUPTS | access | trap_flag;
    if start::boot().is_wide() {
        frame.gpr[usize::from(ADDED)] = host::added(el == El::El0);
        // It goes on between the start of a stretch, where the unit loads this itself, and the end.
        if access != 0 {
            frame.gpr[usize::from(ADDED_FOR_USERS)] = host::added(true);
        }
    }
    let interrupted = [frame.rip, cs, eflags, frame.gpr[usize::from(RETURNS)], ss];
    if way.land.get() == 0 {
        way.land.set(code::land());
        way.landing.set(vcpu as *mut Vcpu as u64 + LANDING as u64);
    }
    way.alone.set(alone);
    way.vcpu.set(vcpu);
    way.goes_inside(el);
    // Entered by a jump and left by one, all the way from the loop that calls this: translated code calls and returns by
    // itself, and a return of ours in between would take the CPU's guess for one of its returns, and spoil those after.
    // SAFETY: the caller's word, and `go` is called by hand: it comes back behind the jump with the stack and the registers
    // as a function leaves them. `vcpu` goes along because the code changes it, by an address that the compiler does not
    // know is one of it.
    unsafe {
        core::arch::asm!(
            "lea rax, [rip + 2f]",
            "push rax",
            "jmp {go}",
            "2:",
            go = sym go,
            in("rdi") frame,
            in("rsi") &raw const interrupted,
            in("rdx") &raw mut *vcpu,
            clobber_abi("sysv64"),
        )
    };
    // Not always the level it was entered at: `short` goes from one to the other.
    let el = way.inside.replace(None).unwrap_or(el);
    let left = way.left.take().unwrap_or_else(|| {
        let stub = match el {
            El::El0 => {
                // SAFETY: the stub has just written them.
                let [rcx, r11, behind] = unsafe { saved(vcpu).read() };
                (frame.gpr[1], frame.gpr[11], frame.rip) = (rcx, r11, behind);
                let from = way.from.get();
                let stub = code::stub_at(from);
                // Ring 3 can write these words too, and can come from anywhere.
                let is_right = match stub {
                    Some(Stub::Lookup | Stub::Walk) => true,
                    Some(_) => code::range(El::El0).contains(&behind),
                    None => false,
                };
                if !is_right {
                    frame.rip = from;
                    return Left::Astray;
                }
                stub
            }
            El::El1 => {
                frame.rip = vcpu.private.stub_behind;
                code::stub(vcpu.private.stub as u32)
            }
        };
        let Some(stub) = stub else {
            log::crash(format_args!("{el:?} left by no stub, at {frame:x?}"))
        };
        Left::Stub(stub)
    });
    // These are no calls, or came from a stub's own work, so what stands there is where the vCPU was some time before. That unit may
    // be gone, and nobody is to ask for it.
    #[cfg(feature = "checks")]
    if matches!(left, Left::Back | Left::Stub(Stub::Lookup | Stub::Walk)) {
        frame.rip = 0;
    }
    let kept = match el {
        El::El0 => FLAGS,
        El::El1 => FLAGS | ACCESS,
    };
    frame.eflags = frame.eflags & kept | ALWAYS;
    left
}

/// Is jumped to, with the address to go back to on the stack. Loads the frame, and goes to translated code by the
/// five words that `iretq` takes. That is slow, and only for one instruction alone. To ring 3 it is `sysretq`
/// otherwise, which leaves its own values in `rcx` and `r11`: what these are to be, and where to go, [`land`] has
/// from the `Cpu` page. In ring 0 no interrupt can come between `sti` and what follows the jump, where it finds a
/// unit.
///
/// Behind each `sysretq` is an `int3`: the CPU has begun what follows before it knows that it is to go elsewhere, and that stops it.
///
/// What `sysretq` is known for can't happen: it faults in ring 0 for an address that is not canonical, but ours is
/// always `land`'s; it does not load `rsp`, so an interrupt or fault before it is over finds translated code's, but
/// interrupts are off and all vectors have stacks of their own; and AMD's leaves the attributes of `ss` as they are, of which
/// 64-bit code uses none.
#[unsafe(naked)]
unsafe extern "sysv64" fn go(frame: *mut Frame, interrupted: &[u64; 5], vcpu: *mut Vcpu) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rip + {IMAGE} + {FRAME}], rdi",
        "mov [rip + {IMAGE} + {HOST_RSP}], rsp",
        "ldmxcsr [rdi + {MXCSR}]",
        ".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
        "vmovaps xmm\\n, [rdi + {V} + \\n * 16]",
        ".endr",
        "cmp qword ptr [rip + {IMAGE} + {WIDE}], 0",
        "je 2f",
        ".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31",
        "vmovdqa64 xmm\\n, [rdi + {V} + \\n * 16]",
        ".endr",
        "2:",
        "jmp {go_general}",
        IMAGE = sym start::IMAGE,
        FRAME = const FRAME,
        HOST_RSP = const HOST_RSP,
        WIDE = const WIDE,
        MXCSR = const offset_of!(Frame, mxcsr),
        V = const offset_of!(Frame, v),
        go_general = sym go_general,
    )
}

/// The end of [`go`], for whoever has the vector registers in the CPU already, and `rsp` where that left it.
#[unsafe(naked)]
unsafe extern "sysv64" fn go_general(frame: *mut Frame, interrupted: &[u64; 5], vcpu: *mut Vcpu) {
    naked_asm!(
        "mov rax, [rdi + {GPR}]",
        "mov rbx, [rdi + {GPR} + 24]",
        "mov rbp, [rdi + {GPR} + 40]",
        "mov r8, [rdi + {GPR} + 64]",
        "mov r9, [rdi + {GPR} + 72]",
        "mov r10, [rdi + {GPR} + 80]",
        "mov r12, [rdi + {GPR} + 96]",
        "mov r13, [rdi + {GPR} + 104]",
        "mov r14, [rdi + {GPR} + 112]",
        "mov r15, [rdi + {GPR} + 120]",
        "test dword ptr [rsi + 16], {TRAP}",
        "jnz 3f",
        "test byte ptr [rsi + 8], 3",
        "jz 4f",
        // To EL0.
        "mov rcx, [rdi + {GPR} + 8]",
        "mov [rdx + {LANDING}], rcx",
        "mov rcx, [rdi + {GPR} + 88]",
        "mov [rdx + {LANDING} + 8], rcx",
        "mov rcx, [rsi]",
        "mov [rdx + {LANDING} + 16], rcx",
        "mov rcx, [rip + {IMAGE} + {LAND}]",
        "add rcx, {LAND_ALL}",
        "mov r11, [rsi + 16]",
        "mov rsp, [rsi + 24]",
        "mov rdx, [rdi + {GPR} + 16]",
        "mov rsi, [rdi + {GPR} + 48]",
        "mov rdi, [rdi + {GPR} + 56]",
        "sysretq",
        "int3",
        // One instruction.
        "3:",
        "push qword ptr [rsi + 32]",
        "push qword ptr [rsi + 24]",
        "push qword ptr [rsi + 16]",
        "push qword ptr [rsi + 8]",
        "push qword ptr [rsi]",
        "mov rcx, [rdi + {GPR} + 8]",
        "mov rdx, [rdi + {GPR} + 16]",
        "mov rsi, [rdi + {GPR} + 48]",
        "mov r11, [rdi + {GPR} + 88]",
        "mov rdi, [rdi + {GPR} + 56]",
        "iretq",
        // To EL1.
        "4:",
        "mov rcx, [rsi]",
        "mov [rip + {IMAGE} + {TO}], rcx",
        "mov rcx, [rsi + 24]",
        "mov [rip + {IMAGE} + {TO_RSP}], rcx",
        "mov rcx, [rsi + 16]",
        "btr rcx, {INTERRUPTS_BIT}",
        "push rcx",
        "mov rcx, [rdi + {GPR} + 8]",
        "mov rdx, [rdi + {GPR} + 16]",
        "mov rsi, [rdi + {GPR} + 48]",
        "mov r11, [rdi + {GPR} + 88]",
        "mov rdi, [rdi + {GPR} + 56]",
        "popfq",
        "mov rsp, [rip + {IMAGE} + {TO_RSP}]",
        "sti",
        "jmp qword ptr [rip + {IMAGE} + {TO}]",
        IMAGE = sym start::IMAGE,
        GPR = const offset_of!(Frame, gpr),
        TRAP = const TRAP,
        INTERRUPTS_BIT = const INTERRUPTS.trailing_zeros(),
        LANDING = const LANDING,
        LAND = const LAND,
        LAND_ALL = const LAND_ALL,
        TO = const TO,
        TO_RSP = const TO_RSP,
    )
}

/// Where `syscall` goes: `rcx` is the address behind it, `r11` the flags. Interrupts are off. All else is what ring 3 left, and that may be
/// anything: a program that writes to its own return stack can have the CPU run what it likes there.
#[unsafe(naked)]
unsafe extern "sysv64" fn leave_el0() {
    naked_asm!(
        "mov [rip + {IMAGE} + {RSP}], rsp",
        "mov [rip + {IMAGE} + {FROM}], rcx",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "cmp rcx, [rip + {IMAGE} + {SVC}]",
        "je {short_svc}",
        "push r11",
        "jmp {save}",
        IMAGE = sym start::IMAGE,
        RSP = const RSP,
        FROM = const FROM,
        HOST_RSP = const HOST_RSP,
        SVC = const SVC,
        short_svc = sym short_svc,
        save = sym save,
    )
}

/// EL0's `SVC`: `rax` is the ARM address behind it, `edx` its immediate. What `r11` was, the stub has saved.
#[unsafe(naked)]
unsafe extern "sysv64" fn short_svc() {
    naked_asm!(
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r11",
        "mov rdi, rsp",
        "mov rsi, rax",
        "call {svc}",
        "jmp {short}",
        svc = sym svc,
        short = sym short,
    )
}

/// EL1's `ERET`. Here and on EL1's other short ways DF is 0 already, and CLD would take a Zen 4 six cycles to say so: nothing in ring 0 sets it, and it
/// is cleared on each way from ring 3, by [`Way::init`]'s mask for `syscall` and by the vectors' own code. AC can be set, and the flags are the ARM kernel's.
#[unsafe(naked)]
unsafe extern "sysv64" fn short_eret() {
    naked_asm!(
        "cli",
        "mov [rip + {IMAGE} + {RSP}], rsp",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "pushfq",
        "clac",
        "mov rdi, rsp",
        "call {eret}",
        "jmp {short}",
        IMAGE = sym start::IMAGE,
        RSP = const RSP,
        HOST_RSP = const HOST_RSP,
        eret = sym eret,
        short = sym short,
    )
}

/// [`Stub::Tables`] of EL1. It goes back to the unit, with all but the scratch registers as they were.
#[unsafe(naked)]
unsafe extern "sysv64" fn short_tables() {
    naked_asm!(
        "cli",
        "mov [rip + {IMAGE} + {RSP}], rsp",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "pushfq",
        "clac",
        "call {tables}",
        "movzx eax, al",
        "test eax, eax",
        "jz {short}",
        "popfq",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "mov rsp, [rip + {IMAGE} + {RSP}]",
        // By the return that the CPU expects. The word is where the call had it.
        "push qword ptr [rbp + {BEHIND}]",
        "sti",
        "ret",
        IMAGE = sym start::IMAGE,
        RSP = const RSP,
        HOST_RSP = const HOST_RSP,
        BEHIND = const BEHIND,
        tables = sym tables,
        short = sym short,
    )
}

/// [`Stub::Quick`] of EL1, which goes back like that too, with what was read in `rax`. If it is not done, the long way has the
/// registers as they came.
#[unsafe(naked)]
unsafe extern "sysv64" fn short_quick() {
    naked_asm!(
        "cli",
        "mov [rip + {IMAGE} + {RSP}], rsp",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "pushfq",
        "clac",
        "mov rdi, rax",
        "mov esi, ecx",
        "call {quick}",
        "test edx, edx",
        "pop rcx",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "push rcx",
        "jz {save}",
        "popfq",
        "mov rsp, [rip + {IMAGE} + {RSP}]",
        // By the return that the CPU expects. The word is where the call had it.
        "push qword ptr [rbp + {BEHIND}]",
        "sti",
        "ret",
        IMAGE = sym start::IMAGE,
        RSP = const RSP,
        HOST_RSP = const HOST_RSP,
        BEHIND = const BEHIND,
        quick = sym quick,
        save = sym save,
    )
}

/// The registers that a Rust function may change, but for the scratch ones, as [`short_svc`] and
/// [`short_eret`] push them.
#[repr(C)]
struct Pushed {
    /// Only the long way is told these.
    eflags: u64,
    /// SP's home.
    r11: u64,
    others: [u64; 5],
}

/// What [`short`] is to do.
#[repr(u32)]
enum Short {
    /// Nothing has happened: it is [`enter`]'s caller's to do.
    Leave = 0,
    /// To a unit.
    ToEl1 = 1,
    ToEl0 = 2,
    /// The exception is done, but where it leads there is no unit yet.
    Lookup = 3,
    /// It leads to where the vCPU was stopped in the middle of a unit: [`to_stop`].
    ToStop = 4,
}

/// Goes on as `eax`, a [`Short`], says.
#[unsafe(naked)]
unsafe extern "sysv64" fn short() {
    naked_asm!(
        "pop rcx",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "cmp eax, 1",
        "jb 4f",
        "je 1f",
        "cmp eax, 3",
        "je 3f",
        "ja 5f",
        // To EL0.
        "mov rcx, [rip + {IMAGE} + {LAND}]",
        "mov rdx, [rip + {IMAGE} + {TO}]",
        "mov rbp, [rip + {IMAGE} + {TO_RBP}]",
        "mov rsp, [rip + {IMAGE} + {TO_RSP}]",
        "mov r11d, {FLAGS}",
        "sysretq",
        "int3",
        // To EL1. An interrupt can come behind the jump, not before.
        "1:",
        "cmp qword ptr [rip + {IMAGE} + {TO_OPEN}], 0",
        "je 2f",
        "stac",
        "2:",
        "mov rbp, [rip + {IMAGE} + {TO_RBP}]",
        "mov rsp, [rip + {IMAGE} + {TO_RSP}]",
        "sti",
        "jmp qword ptr [rip + {IMAGE} + {TO}]",
        "3:",
        "mov rax, [rip + {IMAGE} + {TO}]",
        "4:",
        "push rcx",
        "jmp {save}",
        // The registers of where units meet, and all that Rust may change.
        "5:",
        "mov rax, [rip + {IMAGE} + {FRAME}]",
        "mov [rax + {GPR} + 24], rbx",
        "mov [rax + {GPR} + 48], rsi",
        "mov [rax + {GPR} + 56], rdi",
        "mov [rax + {GPR} + 88], r11",
        "mov [rax + {GPR} + 96], r12",
        "mov [rax + {GPR} + 104], r13",
        "mov [rax + {GPR} + 112], r14",
        "mov [rax + {GPR} + 120], r15",
        "push rcx",
        "push r8",
        "push r9",
        "push r10",
        "push rax",
        "call {to_stop}",
        "pop rdi",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rcx",
        "test rax, rax",
        "jz 6f",
        "mov rsi, rax",
        "mov rdx, [rip + {IMAGE} + {VCPU}]",
        "jmp {go_general}",
        // Not there after all: as where no unit is.
        "6:",
        "mov rsi, [rdi + {GPR} + 48]",
        "mov r11, [rdi + {GPR} + 88]",
        "mov rdi, [rdi + {GPR} + 56]",
        "jmp 3b",
        IMAGE = sym start::IMAGE,
        FRAME = const FRAME,
        GPR = const offset_of!(Frame, gpr),
        VCPU = const VCPU,
        to_stop = sym to_stop,
        go_general = sym go_general,
        LAND = const LAND,
        TO = const TO,
        TO_RBP = const TO_RBP,
        TO_RSP = const TO_RSP,
        TO_OPEN = const TO_OPEN,
        FLAGS = const ALWAYS | INTERRUPTS,
        save = sym save,
    )
}

/// `SVC` with the immediate `immediate`, whose next instruction is at `behind`.
unsafe extern "sysv64" fn svc(pushed: &mut Pushed, behind: u64, immediate: u64) -> Short {
    let way = &percpu::me().way;
    // SAFETY: that of the `enter` that this is in, which does nothing until it is back.
    let vcpu = unsafe { &mut *way.vcpu.get() };
    if way.alone.get() {
        return Short::Leave;
    }
    // SAFETY: as in `enter`: the stub has just written it.
    pushed.r11 = unsafe { saved(vcpu).read() }[1];
    vcpu.cpu.pc = behind.wrapping_sub(4);
    go_on(way, vcpu, pushed, What::Svc, |vcpu| {
        el1::raise(vcpu, Trap::Svc(immediate as u16))
    })
}

/// Whether the host has followed the tables, and the unit may go on. If not, the long way finds what is left to do.
unsafe extern "sysv64" fn tables() -> bool {
    let way = &percpu::me().way;
    counts::short(true, What::Operate);
    // SAFETY: as in `eret`.
    let done = unsafe { way.short() }.is_some();
    counts::enter();
    done && !way.noted.get()
}

/// What was read, and whether it is done. If not, the value as it came.
#[repr(C)]
struct Quick {
    value: u64,
    done: u64,
}

unsafe extern "sysv64" fn quick(value: u64, register: u32) -> Quick {
    let way = &percpu::me().way;
    if register >> 14 == u32::from(unit::QUICK_SYS >> 14) {
        let done = tlbi(way, SysOp(register as u16 & (unit::QUICK_SYS - 1)), value);
        return Quick {
            value,
            done: done.into(),
        };
    }
    // SAFETY: as in `eret`.
    let read = unsafe { way.asks() }.and_then(|(vcpu, host)| {
        let read = host.quick(vcpu, register as u16, value)?;
        // The unit goes on at once, so it has to be told of all that came. Nothing on this way waits, which alone lets some in.
        assert!(!way.noted.get(), "a wait on the way of a register");
        counts::short(true, What::Read(register as u16));
        counts::enter();
        Some(read)
    });
    Quick {
        value: read.unwrap_or(value),
        done: read.is_some().into(),
    }
}

/// Whether the `TLBI` is done, and the unit may go on. If not, the long way does all of it.
///
/// The unit's registers are where they were, and nothing knows that the vCPU stands here: its state in `Vcpu` is an older one, as it is
/// while a unit runs. That is enough as nobody reads it. Another vCPU's `TLBI` or `dsb` asks for what [`mmu`] has shared, and waits if it
/// has to, as for a unit that runs. What the unit has asked of `Private` stays as it was too: a `TLBI` only drops what this vCPU has in
/// its tables, and `low_end` and a wide machine's `parts` change as something is mapped or other tables come into use. A suspend stops a
/// vCPU where it takes an interrupt, which is behind this. And nothing here reads the ARM system's memory but through the monitor's own
/// mapping, which has no faults.
fn tlbi(way: &Way, op: SysOp, value: u64) -> bool {
    // SAFETY: as in `eret`.
    let Some((vcpu, host)) = (unsafe { way.short() }) else {
        return false;
    };
    // Where it waited for another vCPU to write its part of the log, an interrupt may have come.
    let done = host.unmap_at_once(vcpu, op, value) && !way.noted.get();
    counts::tlbi(done);
    if done {
        counts::short(true, What::Maintain(op.0));
        counts::enter();
    }
    done
}

unsafe extern "sysv64" fn eret(pushed: &mut Pushed) -> Short {
    let way = &percpu::me().way;
    #[cfg(feature = "checks")]
    assert!(!goes_backwards(), "DF is set in EL1's code");
    // An interrupt of the host's may have come between the stub and its `cli`. One that comes from here on waits until
    // the unit runs.
    // SAFETY: the stub is EL1's, and what comes next is a unit or the end of `enter`.
    let Some((vcpu, host)) = (unsafe { way.short() }) else {
        return Short::Leave;
    };
    // Only the long way can try a fetch.
    if !el1::returns(vcpu) {
        return Short::Leave;
    }
    let short = go_on(way, vcpu, pushed, What::Eret, |vcpu| host.go_back(vcpu));
    let pc = way.to.get();
    if matches!(short, Short::Lookup)
        && !way.noted.get()
        && way.rsp.get() != 0
        && host.stopped_at(vcpu, pc)
    {
        vcpu.cpu.pc = pc;
        return Short::ToStop;
    }
    short
}

/// Has the frame lead to where the vCPU was stopped, for [`go_general`], whose five words are the answer. The frame has the registers
/// that units have where they meet. Null: what the unit has asked there isn't so of the registers that the vCPU has now.
unsafe extern "sysv64" fn to_stop() -> *const [u64; 5] {
    let way = &percpu::me().way;
    // SAFETY: as in `eret`, which has just let go of it.
    let vcpu = unsafe { &mut *way.vcpu.get() };
    // SAFETY: the same, which found that there is one.
    let host = unsafe { &*way.host.get() };
    // SAFETY: that of the same `enter`, which does nothing until it is back.
    let frame = unsafe { &mut *way.frame.get() };
    let gpr = &mut frame.gpr;
    // Only now all of the ARM CPU's registers are there to be looked at.
    runtime::take(&mut vcpu.cpu, gpr, host::plan());
    let is_el1 = El::of(vcpu.private.ctx) == El::El1;
    if start::boot().is_wide() && !runtime::have_been_asked(&vcpu.cpu, is_el1) {
        return core::ptr::null();
    }
    way.left.set(None);
    let Some((rip, eflags)) = host.to_stop(vcpu, gpr) else {
        log::crash(format_args!("no way back to {:#x}", vcpu.cpu.pc))
    };
    let el = El::of(vcpu.private.ctx);
    gpr[usize::from(STATE)] = state(el);
    way.goes_inside(el);
    if start::boot().is_wide() {
        gpr[usize::from(ADDED)] = host::added(el == El::El0);
    }
    let open = el == El::El1 && !host::closed(vcpu);
    let access = if open { ACCESS } else { 0 };
    let (cs, ss) = segments(el);
    way.words.set([
        rip,
        cs,
        eflags & FLAGS | ALWAYS | INTERRUPTS | access,
        way.rsp.get(),
        ss,
    ]);
    way.words.as_ptr()
}

/// The code and stack segments of a level's code.
fn segments(el: El) -> (u64, u64) {
    let (cs, ss) = match el {
        El::El0 => (USER_CODE, USER_DATA),
        El::El1 => (KERNEL_CODE, KERNEL_DATA),
    };
    (cs.into(), ss.into())
}

/// Whether an `ERET` here goes the long way, `alone` if it is the one instruction to run. If not, it is done.
#[cfg(feature = "selftest")]
pub(crate) fn eret_leaves(vcpu: &mut Vcpu, host: &mut Monitor, alone: bool) -> bool {
    let way = &percpu::me().way;
    way.alone.set(alone);
    way.vcpu.set(vcpu);
    way.serve(Some(host));
    let mut pushed = Pushed {
        eflags: ALWAYS,
        r11: 0,
        others: [0; 5],
    };
    // SAFETY: the vCPU and the host are the caller's, who does nothing with them meanwhile.
    let short = unsafe { eret(&mut pushed) };
    // These are for the `enter` around it, which there is none of here.
    way.alone.set(false);
    way.left.set(None);
    matches!(short, Short::Leave)
}

/// Has a load at `rip` in a unit of EL0's, with this `rsp`, fault for `va`. Whether that goes the short way.
#[cfg(feature = "selftest")]
pub(crate) fn fault_is_short(
    vcpu: &mut Vcpu,
    host: &mut Monitor,
    (rip, rsp): (u64, u64),
    va: u64,
) -> bool {
    let way = &percpu::me().way;
    way.vcpu.set(vcpu);
    way.serve(Some(host));
    let mut left = Frame::RESET;
    way.frame.set(&mut left);
    let mut f = traps::Frame::EMPTY;
    (f.rip, f.rsp) = (rip, rsp);
    let short = short_fault(way, &mut f, El::El0, Access { va, write: false }).is_some();
    way.left.set(None);
    way.inside.set(None);
    short
}

/// Has an `SVC` lead to `pc` of a program's, where the vCPU has just been, and an interrupt be `noted` on the way. Whether it goes
/// right there.
#[cfg(feature = "selftest")]
pub(crate) fn goes_there(vcpu: &mut Vcpu, pc: u64, noted: bool) -> bool {
    let me = percpu::me();
    let way = &me.way;
    vcpu.private.ctx = Ctx(0);
    let ctx = host::ctx(vcpu);
    vcpu.private.ready[El::El0 as usize].ctx = ctx;
    way.rsp.set(vcpus::empty(me.number, El::El0));
    let Some(table) = host::cache().table(ctx) else {
        log::crash(format_args!("a program has no lookup table"))
    };
    (vcpu.shown.lookup, vcpu.shown.lookup_mask) = (table.at, table.mask);
    let mut pushed = Pushed {
        eflags: ALWAYS,
        r11: vcpu.cpu.sp,
        others: [0; 5],
    };
    let short = go_on(way, vcpu, &mut pushed, What::Svc, |_| {
        way.noted.set(noted);
        pc
    });
    way.noted.set(false);
    way.left.set(None);
    way.inside.set(None);
    matches!(short, Short::ToEl0)
}

/// Whether the vCPU goes on in a unit after a fault, with an interrupt `noted` meanwhile. One may come by itself too.
#[cfg(feature = "selftest")]
pub(crate) fn resumes(noted: bool) -> bool {
    let way = &percpu::me().way;
    let mut left = Frame::RESET;
    way.frame.set(&mut left);
    way.noted.set(noted);
    let mut f = traps::Frame::EMPTY;
    let back = resume(way, &mut f, El::El0);
    way.noted.set(false);
    way.frame.set(core::ptr::null_mut());
    let told = way.left.take();
    let goes = back == Back::El0;
    assert_eq!(told, (!goes).then_some(Left::Interrupted));
    goes
}

/// Has an interrupt that asks for a look at the interrupt controller come at `rip` in a unit of EL1's. Where the vCPU goes on
/// then. `None`: it goes the long way.
#[cfg(feature = "selftest")]
pub(crate) fn interrupt_goes_on(vcpu: &mut Vcpu, host: &mut Monitor, rip: u64) -> Option<u64> {
    let me = percpu::me();
    me.way.vcpu.set(vcpu);
    me.way.serve(Some(host));
    me.mark(crate::apic::LOOK);
    let mut f = traps::Frame::EMPTY;
    f.rip = rip;
    short_interrupt(&me.way, &mut f, El::El1).map(|_| f.rip)
}

/// Has the ARM CPU `take` an exception or come back from one, and looks for the unit where that leads.
fn go_on(
    way: &Way,
    vcpu: &mut Vcpu,
    pushed: &mut Pushed,
    what: What,
    take: impl FnOnce(&mut Vcpu) -> u64,
) -> Short {
    let el = El::of(vcpu.private.ctx);
    counts::short(el == El::El1, what);
    vcpu.private.ready[el as usize].returns = way.rsp.get();
    vcpu.cpu.sp = pushed.r11;
    let pc = take(vcpu);
    pushed.r11 = vcpu.cpu.sp;
    let To { el, unit, returns } = look_up(vcpu, pc);
    counts::enter();
    let Some(unit) = unit else {
        way.left.set(Some(match what {
            What::Eret => Left::Back,
            _ => Left::Stub(Stub::Lookup),
        }));
        way.to.set(pc);
        way.rsp.set(returns);
        return Short::Lookup;
    };
    if start::boot().is_wide() {
        let [r10, ..] = &mut pushed.others;
        const { assert!(ADDED == 10) };
        *r10 = host::added(el == El::El0);
    }
    way.goes_inside(el);
    way.to.set(unit);
    way.to_rsp.set(returns);
    way.to_rbp.set(state(el));
    way.to_open.set(u64::from(!host::closed(vcpu)));
    match el {
        El::El0 => Short::ToEl0,
        El::El1 => Short::ToEl1,
    }
}

/// Where a vCPU goes on that was sent to an ARM address.
struct To {
    el: El,
    /// `None`: the lookup tables don't have it.
    unit: Option<u64>,
    /// The level's return stack, or 0 if what is on it is of no use.
    returns: u64,
}

/// In place at each of its three uses: a call with its answer in memory costs a system call of the ARM system's 10 ns.
#[inline(always)]
fn look_up(vcpu: &Vcpu, pc: u64) -> To {
    let el = El::of(vcpu.private.ctx);
    let ctx = host::ctx(vcpu);
    let ready = vcpu.private.ready[el as usize];
    let good = ready.ctx == ctx && ready.returns != 0;
    let (at, mask) = match el {
        El::El0 => (vcpu.shown.lookup, vcpu.shown.lookup_mask),
        El::El1 => (vcpu.private.lookup, vcpu.private.lookup_mask),
    };
    // A wait on the way here may have let an interrupt in, which was only noted. The code there may run for long without leaving,
    // so it is for `enter` to go there, which tells of the interrupt first.
    let good_now = good && !percpu::me().way.noted.get();
    let unit = good_now.then(|| host::cache().look_up_at(ctx, at, mask, pc));
    let returns = if good { ready.returns } else { 0 };
    let unit = unit.flatten();
    To { el, unit, returns }
}

/// What [`STATE`] is in code of a level.
fn state(el: El) -> u64 {
    vcpus::vcpu(percpu::me().number, el) as u64 + BIAS as u64
}

/// `rcx`, `r11` and the address after the call, where EL0's stubs save them: the last words of the `Cpu`
/// page, which are no field's.
fn saved(vcpu: &mut Vcpu) -> *const [u64; 3] {
    (&raw mut *vcpu).cast::<u8>().wrapping_add(SAVED).cast()
}

/// Where EL1's stubs go. `cli` leaves the flags that matter as they are.
#[unsafe(naked)]
unsafe extern "sysv64" fn leave_el1() {
    naked_asm!(
        "cli",
        "mov [rip + {IMAGE} + {RSP}], rsp",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "pushfq",
        "jmp {save}",
        IMAGE = sym start::IMAGE,
        RSP = const RSP,
        HOST_RSP = const HOST_RSP,
        save = sym save,
    )
}

/// Saves the general registers in the frame. The flags are on the stack.
#[unsafe(naked)]
unsafe extern "sysv64" fn save() {
    naked_asm!(
        "clac",
        "cld",
        "push rax",
        "mov rax, [rip + {IMAGE} + {FRAME}]",
        "pop qword ptr [rax + {GPR}]",
        "pop qword ptr [rax + {EFLAGS}]",
        "mov [rax + {GPR} + 8], rcx",
        "mov rcx, [rip + {IMAGE} + {RSP}]",
        "mov [rax + {GPR} + 32], rcx",
        "mov [rax + {GPR} + 16], rdx",
        "mov [rax + {GPR} + 24], rbx",
        "mov [rax + {GPR} + 40], rbp",
        "mov [rax + {GPR} + 48], rsi",
        "mov [rax + {GPR} + 56], rdi",
        "mov [rax + {GPR} + 64], r8",
        "mov [rax + {GPR} + 72], r9",
        "mov [rax + {GPR} + 80], r10",
        "mov [rax + {GPR} + 88], r11",
        "mov [rax + {GPR} + 96], r12",
        "mov [rax + {GPR} + 104], r13",
        "mov [rax + {GPR} + 112], r14",
        "mov [rax + {GPR} + 120], r15",
        "jmp {way_out}",
        IMAGE = sym start::IMAGE,
        FRAME = const FRAME,
        RSP = const RSP,
        GPR = const offset_of!(Frame, gpr),
        EFLAGS = const offset_of!(Frame, eflags),
        way_out = sym way_out,
    )
}

/// Saves the vector registers in the frame, which nothing of the monitor's has touched, and goes back to
/// where [`go`] was entered from, by a jump. `rsp` is what `go` left in `host_rsp`.
#[unsafe(naked)]
unsafe extern "sysv64" fn way_out() {
    naked_asm!(
        "mov rax, [rip + {IMAGE} + {FRAME}]",
        "stmxcsr [rax + {MXCSR}]",
        ".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
        "vmovaps [rax + {V} + \\n * 16], xmm\\n",
        ".endr",
        "cmp qword ptr [rip + {IMAGE} + {WIDE}], 0",
        "je 2f",
        ".irp n, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31",
        "vmovdqa64 [rax + {V} + \\n * 16], xmm\\n",
        ".endr",
        "2:",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "pop rcx",
        "jmp rcx",
        IMAGE = sym start::IMAGE,
        FRAME = const FRAME,
        WIDE = const WIDE,
        MXCSR = const offset_of!(Frame, mxcsr),
        V = const offset_of!(Frame, v),
    )
}

/// How a vector goes on. `iretq` is slow, and does for all of them.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Back {
    /// By `iretq`.
    Any = 0,
    /// To code of EL0, with the registers and flags of the frame.
    El0 = 1,
    /// The same of EL1, to [`Way::to`]. The frame's flags have interrupts off.
    El1 = 2,
    /// To a unit of EL1 as [`short`] does it, but with the registers of the frame.
    El1Unit = 3,
    /// To [`way_out`].
    Out = 4,
}

/// An interrupt arrived, and its vector has dealt with the interrupt controller.
pub(crate) fn interrupted(f: &mut traps::Frame) -> Back {
    let way = &percpu::me().way;
    if let Some(el) = in_code(way, f) {
        landed(way, f);
        return short_interrupt(way, f, el).unwrap_or_else(|| leave(way, f, Left::Interrupted));
    }
    way.noted.set(true);
    Back::Any
}

/// If the interrupt came between `sysretq` and the code that this was for, has the frame say what [`land`] was about to do:
/// the next way in writes these words again.
fn landed(way: &Way, f: &mut traps::Frame) {
    let from = way.land.get() + LAND_ALL as u64;
    if (from..way.land.get() + 32).contains(&f.rip) {
        // SAFETY: code of EL0 runs, so `enter` has set it to this vCPU's own words, which only ways in write.
        [f.rcx, f.r11, f.rip] = unsafe { (way.landing.get() as *const [u64; 3]).read() };
    }
}

/// Has an interrupt come in the second part of [`land`], where a program has gone by itself, with `to` for where that goes. How that one leaves.
#[cfg(feature = "selftest")]
pub(crate) fn lands_astray(vcpu: &mut Vcpu, to: u64) -> Left {
    let way = &percpu::me().way;
    let mut frame = Frame::RESET;
    way.frame.set(&mut frame);
    way.vcpu.set(vcpu);
    way.inside.set(Some(El::El0));
    // SAFETY: the vCPU's own words, and no code runs that needs them.
    unsafe { (way.landing.get() as *mut [u64; 3]).write([1, 2, to]) };
    let mut f = traps::Frame::EMPTY;
    (f.cs, f.rip) = (u64::from(USER_CODE), way.land.get() + LAND_ALL as u64 + 7);
    let back = interrupted(&mut f);
    way.inside.set(None);
    way.frame.set(core::ptr::null_mut());
    way.noted.set(false);
    assert!(back == Back::Out && frame.rip == to, "{:#x}", frame.rip);
    way.left.take().unwrap_or(Left::Astray)
}

/// Goes on in code of `el` where it was interrupted, or where the frame says now.
fn resume(way: &Way, f: &mut traps::Frame, el: El) -> Back {
    if way.noted.get() {
        // As in `look_up`.
        return leave(way, f, Left::Interrupted);
    }
    if f.flags & TRAP != 0 {
        return Back::Any;
    }
    match el {
        El::El0 => Back::El0,
        El::El1 => {
            way.to.set(f.rip);
            f.flags &= !INTERRUPTS;
            Back::El1
        }
    }
}

/// The vector of `int3`, which the cache's checks put into units for a while.
pub(crate) const BREAK: u64 = 3;

/// Deals with an exception, if it was translated code's or came on a way out of it.
pub(crate) fn exception(f: &mut traps::Frame) -> Option<Back> {
    const DEBUG: u64 = 1;
    const PROTECTION: u64 = 13;
    const PAGE_FAULT: u64 = 14;
    const FLOAT: u64 = 19;
    let me = percpu::me();
    let way = &me.way;
    let inside = in_code(way, f);
    Some(match (f.vector, inside) {
        (DEBUG, Some(_)) if way.alone.get() => leave(way, f, Left::Interrupted),
        // The one instruction went to a stub, whose way out needs no more of it.
        (DEBUG, None) if way.alone.get() && !f.is_ring_3() && f.flags & TRAP != 0 => {
            f.flags &= !TRAP;
            Back::Any
        }
        #[cfg(feature = "checks")]
        (BREAK, Some(_)) => {
            let at = f.rip - 1;
            // SAFETY: the vCPU was in the unit, and has let go of nothing since.
            if !unsafe { host::cache().pass_jump(at) } {
                return f.is_ring_3().then(|| leave(way, f, Left::Astray));
            }
            f.rip = at;
            leave(way, f, Left::Interrupted)
        }
        (PROTECTION, Some(_)) => leave(way, f, Left::Fault(None)),
        (FLOAT, Some(_)) => {
            minute::FLOATS.fetch_add(1, Relaxed);
            leave(way, f, Left::Float)
        }
        (PAGE_FAULT, Some(el)) => page_fault(me.number, way, f, el),
        // A program broke its own return stack, and went to where nothing is.
        (PAGE_FAULT, None) if f.is_ring_3() => {
            let (va, write) = (f.rip, false);
            leave(way, f, Left::Fault(Some(Access { va, write })))
        }
        // No code of ours does any of this in ring 3. An NMI, a double fault and a machine check are nobody's doing there.
        (0..32, _) if f.is_ring_3() && ![2, 8, 18].contains(&f.vector) => {
            leave(way, f, Left::Astray)
        }
        // A step that ring 3 has asked for itself may be told of on its way out, in front of our first instruction. The flag is clear by now.
        (DEBUG, None) if f.rip == leave_el0 as *const () as u64 || traps::begins(f.rip) => {
            Back::Any
        }
        _ => return None,
    })
}

fn page_fault(number: u32, way: &Way, f: &mut traps::Frame, el: El) -> Back {
    const WRITE: u64 = 1 << 1;
    const RESERVED: u64 = 1 << 3;
    let va = read_cr2();
    if f.error & RESERVED != 0 {
        log::crash(format_args!("the page tables are broken at {va:#x}"));
    }
    if let Some(rsp) = vcpus::emptied(number, el, va, f.rsp) {
        f.rsp = rsp;
        return resume(way, f, el);
    }
    // A program that goes there gets what it would from real ARM. The kernel has a wild pointer, and
    // its next one may hit something.
    if el == El::El1 && layout::get().holds(va) {
        let rip = f.rip;
        log::crash(format_args!(
            "EL1 went to the monitor's memory, {va:#x}, from {rip:#x}\n{f:#x?}"
        ));
    }
    let write = f.error & WRITE != 0;
    // SAFETY: the `enter` that this is in does nothing with it until it is back.
    let host = unsafe { way.host.get().as_ref() };
    let va = host.map_or(va, |host| host.arm_address(va, el, f.flags & ACCESS != 0));
    let access = Access { va, write };
    short_fault(way, f, el, access).unwrap_or_else(|| leave(way, f, Left::Fault(Some(access))))
}

/// Does what an interrupt in code of `el` came for, and says how to get to where the vCPU goes on: mostly where it was. `None`: it is
/// [`enter`]'s caller's to do.
///
/// Nothing here may take a lock or wait for another vCPU: a wait may let interrupts in, and the next one would write over the frame
/// of this one ([`patience::may_wait`](crate::patience::may_wait)).
fn short_interrupt(way: &Way, f: &mut traps::Frame, el: El) -> Option<Back> {
    // SAFETY: the interrupt came in translated code, and what comes next is a unit or the end of `enter`.
    let (vcpu, host) = unsafe { way.asks() }?;
    // Whoever is kept out of ARM code comes out here.
    if host.is_behind(vcpu) || alone::is_anothers(host.number()) {
        return None;
    }
    let due = host.attend(vcpu)?;
    // SAFETY: the vCPU was in the unit, and has let go of nothing since.
    let origin = unsafe { host::cache().origin(f.rip) }?;
    let done = f.rip - origin.start;
    if done >= origin.row.commit.into() {
        return None;
    }
    counts::short(el == El::El1, What::Interrupted);
    if due {
        let homes = Monitor::homes_at(&origin)?;
        let gpr = registers(f);
        homes.take(&mut vcpu.cpu, &gpr, f.flags);
        vcpu.cpu.pc = origin.pc;
        // SAFETY: as above.
        host.stops_at(vcpu, unsafe { host::cache().left_at(&origin) }, homes);
        if let Some(pc) = host.interrupt(vcpu) {
            vcpu.private.ready[el as usize].returns = f.rsp;
            return Some(to_vector(way, f, vcpu, gpr, pc));
        }
    }
    if done != 0 && !origin.row.enter {
        // It may count on what an earlier instruction has left for it.
        return None;
    }
    // It may have asked for something that is otherwise now, as whether an interrupt waits, and be about to go by that.
    f.rip = origin.start;
    counts::enter();
    Some(resume(way, f, el))
}

/// Does what an access of code of `el` faulted for, and says how to get to where the vCPU goes on. `None`: it is
/// [`enter`]'s caller's to do, from its start.
fn short_fault(way: &Way, f: &mut traps::Frame, el: El, access: Access) -> Option<Back> {
    // SAFETY: the fault came from translated code, and what comes next is a unit or the end of `enter`.
    let (vcpu, host) = unsafe { way.short() }?;
    counts::short(el == El::El1, What::Filled);
    if host.has_device(access.va)
        && let Some(back) = device(way, f, el, access, (vcpu, host))
    {
        return Some(back);
    }
    let first = host.fill(vcpu, access.va, access.write);
    if first != Ok(false) {
        // SAFETY: the vCPU was in the unit, and has let go of nothing since.
        unsafe { host.tries(vcpu, (f.rip, access.va), || registers(f)) };
    }
    if first == Ok(true) {
        // To the same instruction: no register has been touched.
        counts::enter();
        return Some(resume(way, f, el));
    }
    if host.is_alone() {
        return None;
    }
    // SAFETY: the vCPU was in the unit, and has let go of nothing since.
    let (known, pc) = unsafe { host.known(vcpu, f.rip) }?;
    let gpr = registers(f);
    known.homes.take(&mut vcpu.cpu, &gpr, f.flags);
    vcpu.cpu.pc = pc;
    let (inst, mended) = (known.inst, known.mended);
    let reach = by_hand::reach(vcpu, &inst);
    if !known.is_units && !reach.is_some_and(|reach| reach.explains(access)) {
        cold_path();
        return None;
    }
    let (place, homes) = (known.place, known.homes);
    host.stops_at(vcpu, place, homes);
    vcpu.private.ready[el as usize].returns = f.rsp;
    let Access { va, write } = runtime::as_arm_has_it(access, reach);
    let after = host.refused(
        vcpu,
        || inst,
        va,
        write,
        first.err().map(|failed| (access, failed)),
    );
    host.tell_units(vcpu);
    let pc = match after {
        AfterFault::Next(Next::Resume) => {
            counts::enter();
            f.rip = mended;
            return Some(resume(way, f, el));
        }
        AfterFault::Next(Next::Goto(pc)) => pc,
        // Nothing has been done.
        AfterFault::Next(Next::Leave) | AfterFault::ByHand => return None,
    };
    Some(to_vector(way, f, vcpu, gpr, pc))
}

/// Goes on at the ARM address `pc` of EL1, where an exception has led the vCPU from code with the registers `gpr`.
fn to_vector(
    way: &Way,
    f: &mut traps::Frame,
    vcpu: &mut Vcpu,
    mut gpr: [u64; 16],
    pc: u64,
) -> Back {
    let To { el, unit, returns } = look_up(vcpu, pc);
    counts::enter();
    runtime::give(&mut gpr, &mut vcpu.cpu, host::plan());
    gpr[usize::from(RETURNS)] = returns;
    let Some(unit) = unit else {
        gpr[0] = pc;
        set_registers(f, gpr);
        return leave(way, f, Left::Stub(Stub::Lookup));
    };
    gpr[usize::from(STATE)] = state(el);
    if start::boot().is_wide() {
        gpr[usize::from(ADDED)] = host::added(false);
    }
    set_registers(f, gpr);
    assert!(el == El::El1, "an exception leads to EL1");
    way.goes_inside(el);
    way.to.set(unit);
    way.to_rsp.set(returns);
    way.to_open.set(u64::from(!host::closed(vcpu)));
    Back::El1Unit
}

/// Does an access of a device that is a plain load or store, and says how to get behind it. `None`: nothing has been done.
///
/// Most drivers' accesses come here, and the CPU is slow behind each exit of the VM, as its caches of code and its guesses are the
/// host's then. So the way through this is straight.
fn device(
    way: &Way,
    f: &mut traps::Frame,
    el: El,
    Access { va, write }: Access,
    (vcpu, host): (&mut Vcpu, &mut Monitor),
) -> Option<Back> {
    // SAFETY: the vCPU was in the unit, and has let go of nothing since.
    let site = *unsafe { host.site(vcpu, f.rip) }?;
    let mut value = |slot| match slot {
        Slot::Host(n) => *f.general(n),
        Slot::X(n) => vcpu.cpu.x[usize::from(n)],
        Slot::Sp => vcpu.cpu.sp,
        Slot::Zero => 0,
    };
    let bytes = site.plain.bytes();
    // The fault may be of the second page of one that is not aligned, and the address may have had a tag.
    let whole = site.plain.address(value(site.base), value(site.index)) == va;
    if !whole || va & (bytes as u64 - 1) != 0 || site.plain.writes() != write {
        return None;
    }
    let stored = write.then(|| value(site.from));
    let read = host.device(vcpu, va, bytes, stored)?;
    if !write {
        let read = site.plain.loaded(read);
        match site.to {
            Slot::Host(n) => *f.general(n) = read,
            Slot::X(n) => vcpu.cpu.x[usize::from(n)] = read,
            // No load is into one of these.
            Slot::Sp | Slot::Zero => {}
        }
    }
    counts::enter();
    f.rip = site.behind;
    Some(resume(way, f, el))
}

/// The level, if translated code or a stub of it was interrupted.
#[cfg(feature = "counts")]
pub(crate) fn running(f: &traps::Frame) -> Option<El> {
    in_code(&percpu::me().way, f)
}

/// The same.
fn in_code(way: &Way, f: &traps::Frame) -> Option<El> {
    let el = way.inside.get()?;
    let cs = match el {
        El::El0 => USER_CODE,
        El::El1 => KERNEL_CODE,
    };
    (f.cs == u64::from(cs) && code::range(el).contains(&f.rip)).then_some(el)
}

/// Copies the registers into the frame, for [`way_out`].
fn leave(way: &Way, f: &traps::Frame, left: Left) -> Back {
    // SAFETY: it is the frame of the `enter` that this interrupted, which does nothing until it is
    // back.
    let frame = unsafe { &mut *way.frame.get() };
    frame.gpr = registers(f);
    (frame.rip, frame.eflags) = (f.rip, f.flags);
    way.left.set(Some(left));
    Back::Out
}

/// Leaves code of EL0 where a program has gone out of it.
#[cold]
pub(crate) fn strays(f: &traps::Frame) -> Back {
    leave(&percpu::me().way, f, Left::Astray)
}

/// What a vector does last, with a [`Back`] in `eax` and the stack as [`traps::Frame`] has it from `r15` on. Interrupts are
/// off, and no other vector is at work.
#[unsafe(naked)]
pub(crate) unsafe extern "sysv64" fn back() {
    naked_asm!(
        "cmp eax, {EL1}",
        "je 2f",
        "ja 3f",
        "test eax, eax",
        "jz 6f",
        // To EL0. `sysretq` leaves its own values in `rcx` and `r11`: `land` loads them.
        "mov rax, [rip + {IMAGE} + {LANDING_AT}]",
        "mov rcx, [rsp + {RCX}]",
        "mov [rax], rcx",
        "mov rcx, [rsp + {R11}]",
        "mov [rax + 8], rcx",
        "mov rcx, [rsp + {RIP}]",
        "mov [rax + 16], rcx",
        ".irp r, r15, r14, r13, r12, r11, r10, r9, r8, rdi, rsi, rbp, rbx, rdx, rcx, rax",
        "pop \\r",
        ".endr",
        "mov rcx, [rip + {IMAGE} + {LAND}]",
        "add rcx, {LAND_ALL}",
        "mov r11, [rsp + 32]",
        "mov rsp, [rsp + 40]",
        "sysretq",
        "int3",
        // To code of EL1 that needs its flags.
        "2:",
        ".irp r, r15, r14, r13, r12, r11, r10, r9, r8, rdi, rsi, rbp, rbx, rdx, rcx, rax",
        "pop \\r",
        ".endr",
        "add rsp, 32",
        "popfq",
        "mov rsp, [rsp]",
        "sti",
        "jmp qword ptr [rip + {IMAGE} + {TO}]",
        "3:",
        "cmp eax, {OUT}",
        "je 5f",
        ".irp r, r15, r14, r13, r12, r11, r10, r9, r8, rdi, rsi, rbp, rbx, rdx, rcx, rax",
        "pop \\r",
        ".endr",
        "cmp qword ptr [rip + {IMAGE} + {TO_OPEN}], 0",
        "je 4f",
        "stac",
        "4:",
        "mov rsp, [rip + {IMAGE} + {TO_RSP}]",
        "sti",
        "jmp qword ptr [rip + {IMAGE} + {TO}]",
        "5:",
        "mov rsp, [rip + {IMAGE} + {HOST_RSP}]",
        "jmp {way_out}",
        "6:",
        ".irp r, r15, r14, r13, r12, r11, r10, r9, r8, rdi, rsi, rbp, rbx, rdx, rcx, rax",
        "pop \\r",
        ".endr",
        "add rsp, 16",
        "iretq",
        IMAGE = sym start::IMAGE,
        EL1 = const Back::El1 as u32,
        OUT = const Back::Out as u32,
        LANDING_AT = const LANDING_AT,
        LAND = const LAND,
        LAND_ALL = const LAND_ALL,
        TO = const TO,
        TO_RSP = const TO_RSP,
        TO_OPEN = const TO_OPEN,
        HOST_RSP = const HOST_RSP,
        RCX = const offset_of!(traps::Frame, rcx) - offset_of!(traps::Frame, r15),
        R11 = const offset_of!(traps::Frame, r11) - offset_of!(traps::Frame, r15),
        RIP = const offset_of!(traps::Frame, rip) - offset_of!(traps::Frame, r15),
        way_out = sym way_out,
    )
}

/// By their numbers.
const fn registers(f: &traps::Frame) -> [u64; 16] {
    [
        f.rax, f.rcx, f.rdx, f.rbx, f.rsp, f.rbp, f.rsi, f.rdi, f.r8, f.r9, f.r10, f.r11, f.r12,
        f.r13, f.r14, f.r15,
    ]
}

const fn set_registers(f: &mut traps::Frame, gpr: [u64; 16]) {
    [
        f.rax, f.rcx, f.rdx, f.rbx, f.rsp, f.rbp, f.rsi, f.rdi, f.r8, f.r9, f.r10, f.r11, f.r12,
        f.r13, f.r14, f.r15,
    ] = gpr;
}

/// As [`Pushed`] and [`land`] have it.
pub(crate) const SP_HOME: Home = Home::Reg(11);
const _: () = assert!(STATE == 5 && RETURNS == 4, "the assembly says rbp and rsp");
const _: () = assert!(offset_of!(Frame, v) == 0, "vmovaps needs it aligned");
