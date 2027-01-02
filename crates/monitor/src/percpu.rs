//! What each vCPU has to itself: data, descriptor tables, and stacks with an unmapped page before
//! each.
#![expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "loading descriptor tables is one step made of several instructions"
)]
use crate::layout::{LARGE, PAGE};
use crate::paging::{self, DATA};
use crate::tables::Tops;
use crate::way::Way;
use crate::x86::*;
use crate::{apic, heap, layout, start};
use core::arch::asm;
use core::cell::Cell;
use core::fmt;
use core::mem::offset_of;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use state::Features;

/// Between one vCPU's area and the next.
pub(crate) const STRIDE: u64 = 0x44000;
const DATA_AT: (u64, u64) = (0x1000, 0x4000);
/// Where the vCPU's start and its waiting run; ARM code runs on none of these.
const RUN: (u64, u64) = (0x6000, 0x10000);
/// Every exception while ARM code runs.
const MAIN: (u64, u64) = (0x17000, 0x10000);
const INTERRUPT: (u64, u64) = (0x28000, 0x8000);
/// Every exception while an exception or interrupt is handled, which is a fault of the monitor.
const CRASH: (u64, u64) = (0x31000, 0x4000);
const NMI: (u64, u64) = (0x36000, 0x2000);
const DOUBLE: (u64, u64) = (0x39000, 0x2000);
const MACHINE: (u64, u64) = (0x3c000, 0x2000);
/// Ring 3 can have a step held back until the first instruction of another way into ring 0, with `mov ss`. Where that is a vector, its frame is at
/// the top of [`MAIN`] then, so this one is not to begin there too.
const DEBUG: (u64, u64) = (0x3f000, 0x2000);
const PARTS: [(u64, u64); 9] = [
    DATA_AT, RUN, MAIN, INTERRUPT, CRASH, NMI, DOUBLE, MACHINE, DEBUG,
];

/// What the stacks are full of at the start in a build with the self-tests, so that [`stacks`] sees how much was used.
pub(crate) const UNUSED: u64 = if cfg!(feature = "selftest") {
    0x5a17_ed57_ac4b_07e5
} else {
    0
};

/// One page that shows whatever the vCPU last asked [`window`] for.
const WINDOW: u64 = 0x42000;

/// The gates' numbers for the stacks; 0 would mean none of its own.
pub(crate) const IST_MAIN: u8 = 1;
pub(crate) const IST_INTERRUPT: u8 = 2;
pub(crate) const IST_NMI: u8 = 3;
pub(crate) const IST_DOUBLE: u8 = 4;
pub(crate) const IST_MACHINE: u8 = 5;
pub(crate) const IST_DEBUG: u8 = 6;

pub(crate) const KERNEL_CODE: u16 = 0x08;
pub(crate) const KERNEL_DATA: u16 = 0x10;
/// Ring 3's, with its number in the low bits.
pub(crate) const USER_DATA: u16 = 0x18 | 3;
pub(crate) const USER_CODE: u16 = 0x20 | 3;
const TASK: u16 = 0x28;

/// x86's task-state segment, of which only the stacks matter.
#[repr(C, packed(4))]
struct Task {
    _zero: u32,
    rsp: [u64; 3],
    _zero2: u64,
    ist: [u64; 7],
    _zero3: u64,
    _zero4: u16,
    io_map: u16,
}

/// Whether it has dealt with the exception.
#[cfg(feature = "selftest")]
pub(crate) type Hook = fn(&mut crate::traps::Frame) -> bool;

#[repr(C, align(4096))]
pub(crate) struct PerCpu {
    /// Where all vCPUs have it. [`me`] is another address of it.
    me: *const PerCpu,
    pub(crate) number: u32,
    _zero: u32,
    pub(crate) crash_top: u64,
    /// In and out of translated code.
    pub(crate) way: Way,
    task: Task,
    descriptors: [u64; 7],
    /// The interrupts that came since [`System::attend`](crate::system::System::attend) last looked, a
    /// bit each from vector 0xe0 on.
    pub(crate) marks: Cell<u32>,
    /// When the timer's interrupt was last asked for, in the time-stamp counter's value, or 0 if it has come since or
    /// isn't to come.
    pub(crate) timer: Cell<u64>,
    /// The turns of its waiting loops so far.
    pub(crate) turns: Cell<u32>,
    /// Of a wide machine's program that has a top table of its own.
    pub(crate) tops: Tops,
    /// The guest-physical page that [`window`] shows, and 1; or 0 before it has been asked for any.
    shown: Cell<u64>,
    /// The interrupts this vCPU has taken, by vector from 0xe0 on.
    pub(crate) taken: [AtomicU64; 32],
    /// Who gets exceptions in place of the crash that they are otherwise.
    #[cfg(feature = "selftest")]
    pub(crate) hook: Cell<Option<Hook>>,
}

impl PerCpu {
    /// Interrupts are off, so this is not itself interrupted.
    pub(crate) fn mark(&self, vector: u8) {
        self.marks.set(self.marks.get() | 1 << (vector - 0xe0));
    }

    /// Whether an interrupt is being handled where the stack is at `rsp`. The next one would start at the top of the same stack, and
    /// write over the registers that this one's vector goes back with: so its handler lets none in.
    pub(crate) fn handles_interrupt(&self, rsp: u64) -> bool {
        let area = self.me as u64 - DATA_AT.0;
        rsp.wrapping_sub(area + INTERRUPT.0) < INTERRUPT.1
    }
}

/// How far from the image's first byte assembly finds a field of this vCPU's: `[rip + {IMAGE} + {field}]`.
const fn from_image(field: usize) -> isize {
    field as isize - ALIAS as isize
}
pub(crate) const IST_MAIN_AT: isize = from_image(offset_of!(PerCpu, task) + offset_of!(Task, ist));
pub(crate) const WAY_AT: isize = from_image(offset_of!(PerCpu, way));
pub(crate) const CRASH_TOP_AT: isize = from_image(offset_of!(PerCpu, crash_top));
const _: () = assert!(size_of::<PerCpu>() as u64 <= DATA_AT.1 && size_of::<Task>() == 104);

/// The address of this vCPU's that is another one on each.
#[cfg(feature = "selftest")]
pub(crate) fn elsewhere() -> u64 {
    me().me as u64
}

/// Where this vCPU's stack for interrupts begins.
#[cfg(feature = "selftest")]
pub(crate) fn interrupts_top() -> u64 {
    elsewhere() - DATA_AT.0 + INTERRUPT.0 + INTERRUPT.1
}

/// This vCPU's. The address is the same on each, for its own code alone: nobody gives it to another vCPU.
#[inline(always)]
pub(crate) fn me() -> &'static PerCpu {
    let me = (start::image() - ALIAS) as *const PerCpu;
    // SAFETY: each vCPU is on tables that have its own there before anything asks (`alias`).
    unsafe { &*me }
}

/// Whether this vCPU has its own area yet.
pub(crate) fn is_there() -> bool {
    let task: u16;
    // SAFETY: reads a register, which is another one until `load`.
    unsafe { asm!("str {:x}", out(reg) task, options(nomem, nostack, preserves_flags)) };
    task == TASK
}

/// This vCPU's number, also before it has its own area.
pub(crate) fn number() -> u32 {
    if is_there() {
        me().number
    } else {
        cpuid(1, 0).ebx >> 24
    }
}

/// So many of those who called are told.
pub(crate) const CALLERS: usize = 8;

/// Who called, the last one first, by what is on this vCPU's stack: how far behind the monitor's first byte each goes on. What an earlier call left
/// there may be among them.
pub(crate) fn callers() -> [u64; CALLERS] {
    let mut all = [0; CALLERS];
    if !is_there() {
        return all;
    }
    let here: u64;
    // SAFETY: reads a register.
    unsafe { asm!("mov {}, rsp", out(reg) here, options(nomem, nostack, preserves_flags)) };
    let text = start::instructions();
    let calls = on_stack(here, u64::MAX).iter().filter_map(|word| {
        let at = word.load(Relaxed);
        // Behind `call rel32`.
        let call = at.checked_sub(5).filter(|call| text.contains(call))?;
        // SAFETY: in the monitor's code, which is mapped for good and which nobody writes to.
        (unsafe { *(call as *const u8) } == 0xe8).then_some(at - text.start)
    });
    all.iter_mut().zip(calls).for_each(|(to, at)| *to = at);
    all
}

pub(crate) struct Callers(pub(crate) [u64; CALLERS]);

impl fmt::Display for Callers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = self.0.iter().take_while(|at| **at != 0);
        all.enumerate().try_for_each(|(n, at)| {
            let before = if n == 0 { "by" } else { "," };
            write!(f, "{before} +{at:#x}")
        })
    }
}

/// The top of the stack a vCPU starts on, from its area's start.
pub(crate) const RUN_TOP: u64 = RUN.0 + RUN.1;

/// Makes vCPU `number`'s area at `area`, under the table `root`.
pub(crate) fn make(root: u64, area: u64, number: u32) -> Result<(), paging::Error> {
    for (at, len) in PARTS {
        for page in (0..len).step_by(PAGE as usize) {
            let frame = heap::zeroed(0).ok_or(paging::Error::Memory)?;
            // SAFETY: a fresh frame at an address of its own.
            unsafe { paging::map(root, area + at + page, frame, PAGE, DATA)? };
            if cfg!(feature = "selftest") && at != DATA_AT.0 {
                // SAFETY: the frame is ours, zeroed, and as large as that.
                let words = unsafe { &mut *heap::reach(frame).cast::<[u64; 512]>() };
                words.fill(UNUSED);
            }
            if (at, page) == (DATA_AT.0, 0) {
                let data = heap::reach(frame).cast::<PerCpu>();
                // SAFETY: the frame is ours, zeroed, and large enough for the fields written here,
                // which are all in the first page.
                unsafe {
                    (&raw mut (*data).me).write((area + at) as *const PerCpu);
                    (&raw mut (*data).number).write(number);
                }
            }
        }
    }
    // SAFETY: nothing can be reached by it yet. It makes the tables above.
    unsafe { paging::map(root, area + WINDOW, 0, PAGE, 0) }
}

/// So far below the image each vCPU has its own [`PerCpu`] a second time, in its own tables, and finds it by the address of its code. Nothing goes by
/// `gs`: ring 3 may change its base.
pub(crate) const ALIAS: u64 = LARGE;

/// Maps that for vCPU `number`, under the top-level table `own` alone, which has all else of `shared`. Or under that, for the one that uses it.
pub(crate) fn alias(
    (shared, own): (u64, u64),
    l: &layout::Layout,
    number: u32,
) -> Result<(), paging::Error> {
    let data = l.percpu + u64::from(number) * STRIDE + DATA_AT.0;
    for at in (0..DATA_AT.1).step_by(PAGE as usize) {
        // SAFETY: only the start changes these tables, before anybody is on them.
        let frame = unsafe { paging::physical(shared, data + at) };
        let frame = frame.ok_or(paging::Error::Memory)?;
        let va = l.image - ALIAS + at;
        if shared == own {
            // SAFETY: as above, and the data is that vCPU's.
            unsafe { paging::map(own, va, frame, PAGE, DATA)? };
        } else {
            // SAFETY: as above.
            unsafe { paging::map_own((shared, own), va, frame, PAGE, DATA)? };
        }
    }
    Ok(())
}

/// Where this vCPU has the byte at guest-physical `at`, until the next call.
pub(crate) fn window(at: u64) -> *mut u8 {
    let me = me();
    let (page, shown) = (window_of(me.number), at & paging::ADDRESS | 1);
    if me.shown.replace(shown) == shown {
        // Many accesses in a row are of one device.
        return (page + at % PAGE) as *mut u8;
    }
    show(page, at);
    invlpg(page);
    (page + at % PAGE) as *mut u8
}

fn window_of(number: u32) -> u64 {
    layout::get().percpu + u64::from(number) * STRIDE + WINDOW
}

/// Has the entry for a vCPU's window lead to guest-physical `at`.
fn show(page: u64, at: u64) {
    let mut table = start::bare();
    for level in (2..=4).rev() {
        // SAFETY: a table of the monitor's own, which `make` has made for this address.
        table = unsafe { paging::entry(table, page, level).read() } & paging::ADDRESS;
    }
    // SAFETY: the entry is that vCPU's alone.
    unsafe { paging::entry(table, page, 1).write(at & paging::ADDRESS | DATA | paging::UNCACHED) };
}

/// Changes what the window of vCPU `cpu` shows behind its back, whose TLB still has what it showed before.
#[cfg(feature = "selftest")]
pub(crate) fn shows(cpu: u32, at: u64) {
    show(window_of(cpu), at);
}

/// Logs how much of each stack was used since the start, by the vCPU that used the most, and crashes where that leaves
/// less than a quarter.
#[cfg(feature = "selftest")]
pub(crate) fn stacks() {
    const NAMES: [&str; 8] = [
        "run",
        "main",
        "interrupt",
        "crash",
        "nmi",
        "double fault",
        "machine check",
        "debug",
    ];
    let used = |at: u64, len: u64| {
        // SAFETY: a stack, mapped for good. Its owner may write to it meanwhile, a word at a time.
        let words =
            unsafe { core::slice::from_raw_parts(at as *const AtomicU64, len as usize / 8) };
        let untouched = words.iter().take_while(|word| word.load(Relaxed) == UNUSED);
        len - untouched.count() as u64 * 8
    };
    let tell = |name: &str, used: u64, len: u64| {
        crate::log::log!("stacks: {used} of {len} bytes: {name}");
        if used > len / 4 * 3 {
            crate::log::crash(format_args!(
                "less than a quarter of a stack is left: {name}"
            ));
        }
    };
    let (at, len) = start::first_stack();
    tell("the first vCPU's start", used(at, len), len);
    for (name, (from, len)) in NAMES.into_iter().zip(PARTS.into_iter().skip(1)) {
        let areas =
            (0..crate::own::all()).map(|cpu| layout::get().percpu + u64::from(cpu) * STRIDE);
        let most = areas.map(|area| used(area + from, len)).max();
        tell(name, most.unwrap_or(0), len);
    }
}

/// Crashes unless this is the vCPU's own stack, and what is on it so far has taken no more than a quarter. For whoever is about to
/// ask the translator, which needs much, and never comes from a vector.
#[cfg(feature = "checks")]
pub(crate) fn check_room() {
    let here = stack();
    let top = layout::get().percpu + u64::from(me().number) * STRIDE + RUN_TOP;
    let taken = top.wrapping_sub(here);
    assert!(
        taken <= RUN.1 / 4,
        "the translator on another stack, or on one with {taken} bytes taken"
    );
}

/// Up to `most` words from `at` on, if that is on a stack of this vCPU.
pub(crate) fn on_stack(at: u64, most: u64) -> &'static [AtomicU64] {
    let area = layout::get().percpu + u64::from(me().number) * STRIDE;
    let offset = at.wrapping_sub(area);
    let stacks = PARTS.iter().skip(1);
    let left = stacks.map(|&(from, len)| (from..from + len, from + len - offset.min(from + len)));
    let Some((_, left)) = left.into_iter().find(|(stack, _)| stack.contains(&offset)) else {
        return &[];
    };
    // SAFETY: `make` mapped the stacks for good, and this is from an address in one up to its end at most.
    unsafe { core::slice::from_raw_parts(at as *const AtomicU64, (left / 8).min(most) as usize) }
}

/// Takes the area at `area` for the vCPU that calls, with every control register as the monitor
/// wants it.
///
/// # Safety
/// `make` made the area, no other vCPU has it, and `traps::init` has run.
pub(crate) unsafe fn load(area: u64) {
    let data = (area + DATA_AT.0) as *mut PerCpu;
    let top = |s: (u64, u64)| area + s.0 + s.1;
    let task = data as u64 + offset_of!(PerCpu, task) as u64;
    let limit = size_of::<Task>() as u64 - 1;
    // A task descriptor: the base in four pieces, the limit, type 9, present.
    let low = limit | (task & 0xff_ffff) << 16 | 0x89 << 40 | (task >> 24 & 0xff) << 56;
    // SAFETY: the area is this vCPU's alone and nothing refers to it yet. The selectors are those
    // of the table loaded here, whose first entries are the flat code and data segments.
    unsafe {
        (&raw mut (*data).crash_top).write(top(CRASH));
        (&raw mut (*data).task.ist).write_unaligned([
            top(MAIN),
            top(INTERRUPT),
            top(NMI),
            top(DOUBLE),
            top(MACHINE),
            top(DEBUG),
            0,
        ]);
        (&raw mut (*data).task.io_map).write_unaligned(size_of::<Task>() as u16);
        (&raw mut (*data).descriptors).write([
            0,
            0x00af_9b00_0000_ffff,
            0x00cf_9300_0000_ffff,
            0x00cf_f300_0000_ffff,
            0x00af_fb00_0000_ffff,
            low,
            task >> 32,
        ]);
        let table = Pointer {
            limit: 7 * 8 - 1,
            base: &raw const (*data).descriptors as u64,
        };
        asm!(
            "lgdt [{table}]",
            "push {code}",
            "lea {t}, [rip + 2f]",
            "push {t}",
            "retfq",
            "2:",
            "mov ds, {data:e}",
            "mov es, {data:e}",
            "mov ss, {data:e}",
            "mov fs, {zero:e}",
            "mov gs, {zero:e}",
            "ltr {task:x}",
            table = in(reg) &raw const table,
            code = in(reg) u64::from(KERNEL_CODE),
            data = in(reg) u64::from(KERNEL_DATA),
            zero = in(reg) 0u64,
            task = in(reg) u64::from(TASK),
            t = out(reg) _,
        );
    }
    crate::traps::load();
    control();
    apic::init();
    // SAFETY: all it needs has just been loaded.
    unsafe { me().way.init(features().has(Features::AVX512)) };
}

/// What `lgdt` and `lidt` read.
#[repr(C, packed(2))]
pub(crate) struct Pointer {
    pub(crate) limit: u16,
    pub(crate) base: u64,
}

/// The control registers. The CPU has all of this: the start checked it.
fn control() {
    let sets = cpuid(0xd, 0).eax & 0xe7;
    let tags = cpuid(1, 0).ecx & 1 << 17 != 0;
    // SAFETY: the monitor's pages keep their meaning under each of these: its text is supervisor
    // memory and mapped executable, and it writes no page that is mapped read-only.
    unsafe {
        write_cr0(read_cr0() & !(1 << 2 | 1 << 3 | 1 << 29 | 1 << 30) | CR0_WP | 1 << 1 | 1 << 5);
        let more = CR4_PGE | CR4_FSGSBASE | CR4_OSXSAVE | CR4_SMEP | CR4_SMAP;
        write_cr4(read_cr4() | more | if tags { CR4_PCIDE } else { 0 });
        write_xcr0(u64::from(sets));
    }
}

/// What the CPU has beyond the least that the start checked, for the register plan.
pub(crate) fn features() -> Features {
    // A subleaf that the CPU doesn't know is all zeros.
    let [first, second] = [0, 1].map(|subleaf| cpuid(7, subleaf));
    // What the VMM lets be turned on of the registers.
    Features::of(
        [first.ebx, first.ecx],
        [second.eax, second.edx],
        cpuid(0xd, 0).eax,
    )
}

/// How often this vCPU has taken `vector`.
pub(crate) fn taken(vector: u8) -> u64 {
    me().taken[usize::from(vector - 0xe0)].load(Relaxed)
}

/// How often it has taken any of them.
pub(crate) fn taken_all() -> u64 {
    let taken = me().taken.iter();
    taken.map(|taken| taken.load(Relaxed)).sum()
}
