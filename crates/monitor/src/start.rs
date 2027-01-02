//! From the VMM's first instruction to every vCPU on the monitor's own page tables.
//!
//! All vCPUs come in at once, on tables of the VMM that map memory at its own addresses. The first
//! puts the monitor together there: its relocations, its memory, its page tables with the image at
//! a random high address, each vCPU's area. Then the image is relocated for that address, and
//! everyone crosses over.
#![expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "the image's own bounds and relocations are read as one table"
)]
use crate::layout::{GIB, LARGE, Layout, PAGE, RAM_END};
use crate::paging::{self, CONSTANTS, DATA, TEXT, map};
use crate::{
    aes, apart, apic, code, counts, guest, heap, host, layout, log, own, patience, percpu, shares,
    store, traps, vcpus, waits, x86,
};
use abi::Boot;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

// `rdi`: the boot block. `rsi`: the vCPU's number. No stack.
global_asm!(
    ".section .text.start, \"ax\"",
    ".globl _start",
    "_start:",
    "jmp 2f",
    ".balign 8, 0xcc",
    // The rest of `abi::ImageHeader`. The file's maker fills in all but the version and the number of vCPUs that this has work for
    // beside the ARM machine's.
    ".skip 8, 0",
    ".long {version}",
    ".long {own}",
    ".skip 8, 0",
    "2:",
    "cli",
    "cld",
    "xor ebp, ebp",
    "mov r12, rsi",
    "test rsi, rsi",
    "jnz 3f",
    "lea rsp, [rip + {stack} + {stack_size}]",
    "mov rbx, rdi",
    "lea rdi, [rip + __image]",
    "call relocate",
    "mov rdi, rbx",
    "call {first}",
    // Nothing of Rust's runs between here and the crossing.
    "mov rbx, rax",
    "mov rdi, rdx",
    "call relocate",
    "mov [rip + {tables}], rbx",
    "3:",
    "mov rax, [rip + {tables}]",
    "test rax, rax",
    "jnz 4f",
    "pause",
    "jmp 3b",
    "4:",
    "mov cr3, rax",
    "mov rcx, [rip + {areas}]",
    "mov rsp, r12",
    "imul rsp, rsp, {stride}",
    "add rsp, rcx",
    "mov rdi, rsp",
    "add rsp, {run_top}",
    "mov rsi, r12",
    "mov rax, [rip + {entry}]",
    "call rax",
    "ud2",
    // Makes every address that the image holds one for an image at `rdi`. Not Rust, because Rust's
    // code already uses such addresses. Every entry is ELF's "relative" kind, or there is no start.
    "relocate:",
    "lea rsi, [rip + __image]",
    "lea rcx, [rip + __rela]",
    "lea rdx, [rip + __rela_end]",
    "2:",
    "cmp rcx, rdx",
    "jae 4f",
    "cmp qword ptr [rcx + 8], 8",
    "jne 3f",
    "mov rax, [rcx]",
    "mov r8, [rcx + 16]",
    "add r8, rdi",
    "mov [rsi + rax], r8",
    "add rcx, 24",
    "jmp 2b",
    "3:",
    "mov dx, {port}",
    "mov eax, {crash}",
    "out dx, eax",
    "hlt",
    "jmp 3b",
    "4:",
    "ret",
    port = const abi::PORT,
    crash = const abi::Call::Crash as u32,
    stack = sym STACK,
    version = const abi::VERSION,
    own = const abi::FINDS_KVM
        | abi::LOOKS
        | abi::NUMBERS_CPUS
        | abi::COUNTS
        | abi::NAMES_CPU
        | abi::CLOCKS_APART
        | code::FROM_END << abi::KERNELS_CODE,
    stack_size = const STACK_SIZE,
    first = sym first,
    tables = sym TABLES,
    areas = sym AREAS,
    entry = sym ENTRY,
    stride = const percpu::STRIDE,
    run_top = const percpu::RUN_TOP,
);

unsafe extern "C" {
    #[link_name = "__image"]
    pub(crate) static IMAGE: u8;
    #[link_name = "__ro"]
    static CONSTANTS_START: u8;
    #[link_name = "__rw"]
    static DATA_START: u8;
    #[link_name = "__end"]
    static END: u8;
}

/// Where the monitor's instructions are.
pub(crate) fn instructions() -> core::ops::Range<u64> {
    &raw const IMAGE as u64..&raw const CONSTANTS_START as u64
}

const STACK_SIZE: usize = 0x4000;
#[repr(C, align(16))]
struct Stack(core::cell::UnsafeCell<[u64; STACK_SIZE / 8]>);
// SAFETY: the first vCPU's alone, until it has a stack of its own.
unsafe impl Sync for Stack {}
static STACK: Stack = Stack(core::cell::UnsafeCell::new(
    [percpu::UNUSED; STACK_SIZE / 8],
));

/// Where the first vCPU's work before the crossing had its stack, and how large that is.
#[cfg(feature = "selftest")]
pub(crate) fn first_stack() -> (u64, u64) {
    (&raw const STACK as u64, STACK_SIZE as u64)
}

/// What the first vCPU leaves for all: the tables to cross over on, set last by the
/// code above, then the areas and the address of `main`.
static TABLES: AtomicU64 = AtomicU64::new(0);
static AREAS: AtomicU64 = AtomicU64::new(0);
static ENTRY: AtomicU64 = AtomicU64::new(0);
/// Tables that hold the monitor's slot and nothing else, for good: without any vCPU's window for ring 3, and one behind the other each
/// vCPU's own, with its window alone.
static BARE: AtomicU64 = AtomicU64::new(0);
static OWN: AtomicU64 = AtomicU64::new(0);
static BOOT: AtomicU64 = AtomicU64::new(0);
/// What the boot block says of it, once for all: each way out asks for it a few times.
static WIDE: AtomicBool = AtomicBool::new(false);
/// Where the memory for code begins, if that was for us to say, else 0.
static BORDER: AtomicU64 = AtomicU64::new(0);
static ONLINE: AtomicU32 = AtomicU32::new(0);

/// Where the image is now, by the address of its first byte.
pub(crate) fn image() -> u64 {
    &raw const IMAGE as u64
}

/// Where a static of the image is in the machine's memory, for the VMM.
pub(crate) fn physical<T>(of: *const T) -> u64 {
    of as u64 - image() + boot().image.at
}

/// The image's code and constants, which nothing writes and in which no address is.
#[cfg(feature = "counts")]
pub(crate) fn text() -> &'static [u8] {
    let len = &raw const DATA_START as u64 - image();
    // SAFETY: the linker put them there, and they are mapped read-only for good.
    unsafe { core::slice::from_raw_parts(&raw const IMAGE, len as usize) }
}

/// The top-level table with nothing but the monitor's slot, by its physical address. Ring 3 can reach no vCPU's registers by it.
pub(crate) fn bare() -> u64 {
    BARE.load(Relaxed)
}

/// The same for vCPU `number`, whose ring 3 reaches its own registers by it.
pub(crate) fn own(number: u32) -> u64 {
    assert!(number < boot().cpus, "no vCPU of the guest's");
    OWN.load(Relaxed) + u64::from(number) * PAGE
}

/// How many bytes the heap got and how many the code, if that was for us to say.
pub(crate) fn divided() -> Option<[u64; 2]> {
    let border = BORDER.load(Relaxed);
    let Boot { heap, cache, .. } = boot();
    (border != 0).then(|| [border - heap.at, cache.at + cache.len - border])
}

/// The boot block.
pub(crate) fn boot() -> &'static Boot {
    // SAFETY: set by `first`; the VMM promises to change the block no more.
    unsafe { &*(BOOT.load(Acquire) as *const Boot) }
}

/// Whether the machine is a wide one, for good: one that becomes wide goes on in another monitor.
#[inline(always)]
pub(crate) fn is_wide() -> bool {
    WIDE.load(Relaxed)
}

/// Where the first vCPU's `rax` and `rdx` take it.
#[repr(C)]
struct Crossing {
    /// The tables to cross over on.
    tables: u64,
    /// Where they have the image.
    image: u64,
}

/// The first vCPU's work before anyone crosses over, at the image's guest-physical address.
///
/// # Safety
/// As `abi` promises for the first instruction.
unsafe extern "C" fn first(at: *mut Boot) -> Crossing {
    // SAFETY: the VMM's promise for `rdi`: it is there to be written too, and nobody else has it yet.
    aes::take(unsafe { &mut (*at).engine });
    // SAFETY: the same promise.
    let boot = unsafe { &*at };
    // SAFETY: the VMM's tables map the page at its own address, until `set_shared` below.
    unsafe { log::set_shared(boot.shared.at as *mut u8) };
    check(boot);
    apic::choose(boot);
    let mut boot = *boot;
    // SAFETY: the heap is ours by `abi`, and nobody uses it yet.
    let ends = unsafe { store::ends(&boot) };
    let (heap, cache) = (&mut boot.heap, &mut boot.cache);
    let end = cache.at + cache.len;
    if heap.at + heap.len == cache.at {
        let (all, cpus, ram) = (end - heap.at, boot.cpus.into(), boot.ram.len);
        let part = shares::part(ends.of(shares::size(all, cpus, ram)));
        cache.at = shares::divide(heap.at, end, cpus, ram, part);
        (heap.len, cache.len) = (cache.at - heap.at, end - cache.at);
        BORDER.store(cache.at, Relaxed);
    }
    // For a VMM that wants to know which of the memory is translated code. It may read `cache.at` at any time, so that is last, as one word.
    // SAFETY: as for `engine`, and nobody has a part of the block any more.
    let block = unsafe { &mut *at };
    (block.heap.len, block.cache.len) = (boot.heap.len, boot.cache.len);
    // SAFETY: a word of the block, at a multiple of 8.
    unsafe { AtomicU64::from_ptr(&raw mut block.cache.at) }.store(boot.cache.at, Release);
    let boot = &boot;
    // SAFETY: the heap is ours by `abi`, below 4 GiB, and so reachable now, and nobody else has what is behind the places.
    unsafe { heap::init(store::behind_places(boot.heap)) };
    let layout = Layout::choose(boot.is_wide());
    let tables = match tables(boot, at as u64, &layout) {
        Ok(root) => root,
        Err(paging::Error::Memory) => log::crash(format_args!("the heap is too small")),
        Err(paging::Error::Taken(at)) => log::crash(format_args!("{at:#x} is mapped twice")),
    };
    BOOT.store(layout.own + at as u64, Relaxed);
    WIDE.store(boot.is_wide(), Relaxed);
    AREAS.store(layout.percpu, Relaxed);
    layout::set(layout);
    ENTRY.store(main as *const () as u64 - image() + layout.image, Relaxed);
    // SAFETY: `log` and `heap` are next used on our own tables.
    unsafe { log::set_shared((layout.own + boot.shared.at) as *mut u8) };
    heap::moved(layout.own);
    apart::moved(&layout);
    Crossing {
        tables,
        image: layout.image,
    }
}

/// Refuses a boot block or a CPU this monitor cannot run with, by name.
fn check(b: &Boot) {
    if b.magic != abi::MAGIC || b.version != abi::VERSION {
        log::crash(format_args!(
            "the boot block is version {} of {:#x}",
            b.version, b.magic
        ));
    }
    if b.cpus == 0 || b.own_cpus > 1 || b.cpus > abi::MAX_CPUS - b.own_cpus {
        log::crash(format_args!(
            "{} vCPUs and {} of our own",
            b.cpus, b.own_cpus
        ));
    }
    if !matches!(b.cpu_numbers, abi::CPUS_BY_16 | abi::CPUS_IN_A_ROW) {
        log::crash(format_args!(
            "the vCPUs are to be numbered in the way {}, which this monitor doesn't know",
            b.cpu_numbers
        ));
    }
    let size = &raw const END as u64 - image();
    if b.image.at != image() || b.image.len < size {
        log::crash(format_args!(
            "the image is at {:#x}, not in {:x?}",
            image(),
            b.image
        ));
    }
    let end = |s: abi::Span| s.at + s.len;
    for low in [b.image, b.heap, b.cache, b.shared, b.state] {
        if end(low) > abi::LOW_END || low.at % PAGE != 0 || low.len % PAGE != 0 {
            log::crash(format_args!("a span of ours is {low:x?}"));
        }
    }
    let memory = b.ram.len;
    if memory == 0 || !(b.ram.at | memory).is_multiple_of(LARGE) {
        log::crash(format_args!(
            "the guest is to have {} KiB of memory, at {:#x}: it takes whole pieces of 2 MiB",
            memory / 1024,
            b.ram.at
        ));
    }
    if end(b.ram) > RAM_END {
        log::crash(format_args!(
            "the guest is to have {} GiB of memory: {} GiB is the most on this machine",
            memory.div_ceil(GIB),
            RAM_END.saturating_sub(b.ram.at) / GIB
        ));
    }
    const ARM_PAGE: u64 = 64 << 10;
    let more = b.firmware;
    let apart = end(more) <= b.ram.at || end(b.ram) <= more.at;
    if more.len != 0
        && (!(more.at | more.len).is_multiple_of(ARM_PAGE) || end(more) > 4 * GIB || !apart)
    {
        log::crash(format_args!("the firmware's memory is {more:x?}"));
    }
    if !b.store_len.is_multiple_of(PAGE) {
        log::crash(format_args!(
            "the translation file has {:#x} bytes",
            b.store_len
        ));
    }
    for need in abi::NEEDS {
        let all = x86::cpuid(need.leaf, 0);
        let register = [all.eax, all.ebx, all.ecx, all.edx][need.register as usize];
        if register >> need.bit & 1 == 0 {
            log::crash(format_args!("the CPU has no {}", need.name));
        }
    }
    if !apic::has_deadline() && b.apic_hz == 0 {
        log::crash(format_args!(
            "the CPU has no TSC deadline timer, and nobody said how fast its other timer counts"
        ));
    }
}

/// Builds the monitor's tables and every vCPU's area. Gives tables that hold the VMM's low 512 GiB
/// beside them, for the crossing.
fn tables(b: &Boot, boot: u64, l: &Layout) -> Result<u64, paging::Error> {
    let bare = heap::zeroed(0).ok_or(paging::Error::Memory)?;
    let cross = heap::zeroed(0).ok_or(paging::Error::Memory)?;
    let own = [
        (boot & !(PAGE - 1), PAGE),
        (b.image.at, b.image.len),
        (b.heap.at, b.heap.len),
        (b.cache.at, b.cache.len),
        (b.shared.at, b.shared.len),
        (b.state.at, b.state.len),
    ];
    for (at, len) in own {
        // SAFETY: the tables are new, and the window is the monitor's alone.
        unsafe { map(bare, l.own + at, at, len, DATA)? };
    }
    let part = |of: *const u8| of as u64 - image();
    let (constants, data) = (
        part(&raw const CONSTANTS_START),
        part(&raw const DATA_START),
    );
    let parts = [
        (0, constants, TEXT),
        (constants, data, CONSTANTS),
        (data, part(&raw const END), DATA),
    ];
    for (from, to, flags) in parts {
        // SAFETY: as above; the image's parts get the permission the linker meant them to have.
        unsafe { map(bare, l.image + from, image() + from, to - from, flags)? };
    }
    for cpu in 0..b.cpus + b.own_cpus {
        percpu::make(bare, l.percpu + u64::from(cpu) * percpu::STRIDE, cpu)?;
    }
    vcpus::make(bare, l, b)?;
    code::make(bare, l, b.cache)?;
    guest::make(b, l, bare)?;
    apart::make(l, bare)?;
    BARE.store(bare, Relaxed);
    // What the tests map is for all vCPUs, so the tables for it are.
    #[cfg(feature = "selftest")]
    for gib in crate::selftest::GIBS {
        // SAFETY: as above.
        unsafe { paging::lead_to(bare, (l.slot as u64 * 512 + gib) * GIB)? };
    }
    // Behind all else, as each is a copy of what is there.
    OWN.store(vcpus::make_own(bare, l, b.cpus)?, Relaxed);
    for number in b.cpus..b.cpus + b.own_cpus {
        percpu::alias((bare, bare), l, number)?;
    }
    paging::is_copied(bare);
    let slot = l.slot as u64 * 8;
    // SAFETY: both tables are ours, and the VMM's own is where CR3 says.
    unsafe {
        let ours = heap::reach(bare + slot).cast::<u64>().read();
        heap::reach(cross + slot).cast::<u64>().write(ours);
        let low = heap::reach(x86::read_cr3() & paging::ADDRESS)
            .cast::<u64>()
            .read();
        heap::reach(cross).cast::<u64>().write(low);
    }
    Ok(cross)
}

/// The tests of the monitor's own machinery run in place of an ARM system, and make what they need.
pub(crate) fn is_selftest() -> bool {
    #[cfg(feature = "selftest")]
    return boot().arm_entry == crate::selftest::ENTRY;
    #[cfg(not(feature = "selftest"))]
    false
}

/// Which monitor this is and on what CPU, for whoever gets a log from a PC that he can't look at. The addresses that a crash names mean something
/// only in the build that they are from.
// By itself, or its frame would be a part of `main`'s, which all that this vCPU ever does runs on.
#[inline(never)]
fn tell_build() {
    let version = option_env!("ROOTSTOCK_VERSION").unwrap_or("unreleased");
    let (maker, basic) = (x86::cpuid(0, 0), x86::cpuid(1, 0));
    let maker = [maker.ebx, maker.edx, maker.ecx].map(|part| part.to_le_bytes());
    let [more, beyond] = [0, 1].map(|subleaf| x86::cpuid(7, subleaf));
    log::log!(
        "monitor: version {version}, on a CPU {} {:x}, leaf 1 {:x}, leaf 7 {:x} {:x} {:x}, {:x} {:x}, registers {:x}",
        core::str::from_utf8(maker.as_flattened()).unwrap_or("of no name"),
        basic.eax,
        basic.ecx,
        more.ebx,
        more.ecx,
        more.edx,
        beyond.eax,
        beyond.edx,
        x86::cpuid(0xd, 0).eax
    );
}

/// Every vCPU, at the image's address for good, on its own stack.
unsafe extern "C" fn main(area: u64, number: u64) -> ! {
    if number == 0 {
        // SAFETY: the first vCPU, once, before `ONLINE` lets another load the gates.
        unsafe { traps::init() };
        counts::begin();
        ONLINE.store(1, Release);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the first vCPU loads the gates, and nobody has a joined piece yet"
    )]
    while ONLINE.load(Acquire) == 0 {
        core::hint::spin_loop();
    }
    let tables = if number < u64::from(boot().cpus) {
        own(number as u32)
    } else {
        bare()
    };
    // SAFETY: these tables hold all that `main` and its callees use.
    unsafe { x86::write_cr3(tables) };
    // SAFETY: the area is this vCPU's by its number.
    unsafe { percpu::load(area) };
    apart::come();
    patience::init();
    apic::end_in_memory();
    if number == u64::from(boot().cpus) {
        // Nobody waits for it, as it may never come.
        own::run()
    }
    waits::init();
    // SAFETY: nobody uses any before `ONLINE` lets all on.
    unsafe { vcpus::reset(number as u32) };
    ONLINE.fetch_add(1, AcqRel);
    while ONLINE.load(Acquire) != boot().cpus + 1 {
        patience::pause_for(|_| true);
    }
    patience::all_there();
    patience::done();
    if number == 0 {
        tell_build();
        #[cfg(feature = "counts")]
        crate::timeline::init();
        crate::hearing::begin();
        let b = boot();
        log::log!(
            "monitor: at {:#x}, {} vCPUs, {} MiB of heap left, waits by {}",
            image(),
            b.cpus,
            heap::left() >> 8,
            waits::name().0
        );
        if !x86::keeps_kernel_apart() {
            log::log!(
                "monitor: this CPU does not say that it is free of Meltdown: a program in the guest may be able to read its kernel's memory"
            );
        }
        if !is_selftest() {
            host::make();
        }
        vcpus::tell();
        x86::call_vmm(abi::Call::Ready);
        host::TOLD.store(true, Release);
    }
    #[cfg(feature = "selftest")]
    if is_selftest() {
        crate::selftest::run(number as u32, boot().arm_x0)
    }
    #[cfg(feature = "counts")]
    crate::samples::begin();
    host::boot(number as u32)
}
