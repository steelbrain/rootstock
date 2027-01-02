//! What the monitor and the VMM (QEMU, or `run-vm`) share. `include/monitor_abi.h` says the same in C; both files check every offset, and the
//! test below holds their numbers together.
//!
//! **Guest-physical memory** is laid out by the VMM:
//!
//! | From | To | What |
//! |---|---|---|
//! | 0 | [`LOW_END`] | The monitor's own memory: first page tables, [`Boot`], [`Shared`], image, heap, code cache |
//! | 0xfec00000 | 4 GiB | Nothing: the x86 interrupt controllers' addresses |
//! | 4 GiB | `Boot::low_base` | ARM physical addresses 4 GiB and up, at the same numbers |
//! | `Boot::low_base` | + 4 GiB | ARM physical addresses 0 to 4 GiB: firmware and devices |
//!
//! [`Boot::guest_physical`] is that rule. It never changes while the machine runs, and holds for addresses with nothing behind them. What is
//! behind an address (memory, a device, nothing) is the VMM's to change, and the monitor does not ask: an access to a device leaves the virtual
//! machine by itself, and is a plain one of 1, 2, 4 or 8 bytes with `mov`, the only form every VMM can be relied on to understand.
//!
//! **Start.** Every vCPU starts at once, in 64-bit mode at ring 0, interrupts off, at the image's first byte, with `rdi` = the guest-physical address
//! of `Boot`, `rsi` = its number from 0, and no stack. Its page tables map guest-physical 0 to 4 GiB at the same addresses, writable and
//! executable. CR4 has PAE, OSFXSR and OSXMMEXCPT, EFER has LME, LMA and NXE; all else is the monitor's to turn on. The local
//! APIC has the vCPU's number as its id, in xAPIC mode, as after an x86 reset; the monitor turns x2APIC on itself. There is no other x86
//! interrupt controller. After a machine reset the image, `Boot` and `Shared` are as at the first
//! start, and the heap and the cache hold whatever they held. All that was asked for of the file is done before the reset.
//!
//! **The translation file** is no memory of the virtual machine, so that no vCPU ever waits for a disk: not to read, not to write, and not for
//! the host to have room for a page of it. Every byte goes through memory of the monitor's own, by [`Item`]s that the VMM does.
#![no_std]
use core::mem::offset_of;
use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicU64};

/// "monitor\0"
pub const MAGIC: u64 = u64::from_le_bytes(*b"monitor\0");
/// Counted up by any change of this file that the other side can notice.
pub const VERSION: u32 = 8;
/// The monitor's own memory ends here at the latest.
pub const LOW_END: u64 = 0xfec0_0000;

/// The entries of the top-level page table, of 512 GiB each, one of which the monitor takes for itself at each start, by chance: an
/// ARM kernel has nothing at any address of theirs. Linux uses the high half's first ones, from 256 on, for a map of memory and those from
/// 384 on for its own mappings, macOS the last four.
pub const MONITOR_SLOTS: Range<u64> = 288..352;
/// The one that it takes in a wide machine, whose addresses are moved: always the same one, as each access of the ARM system's asks whether
/// it is for that. It is part 300 of the ARM system's low half and part 298 of its high one, or part 299 with [`WIDE_SECOND`], and Linux has nothing in
/// either by itself.
pub const WIDE_SLOT: u64 = 44;
/// In [`Boot::wide`].
pub const WIDE: u32 = 1;
/// In [`Boot::wide`]: a wide machine whose kernel's half lies elsewhere in x86's addresses than with [`WIDE`].
pub const WIDE_SECOND: u32 = 3;
/// In [`Boot::wide`]. Nobody knows beforehand what a kernel will ask for, so machines begin with this.
pub const MAY_WIDEN: u32 = 2;
/// vCPUs at most, with the monitor's own one.
pub const MAX_CPUS: u32 = 64;
/// How far apart the vCPUs' numbers at [`Shared::alive_at`] are, so that no two of them write to one line of a cache.
pub const ALIVE_STEP: u64 = 64;
/// The state of a machine has no more bytes than this, whatever machine it is.
pub const STATE_LEN: u64 = 256 << 10;

/// In [`ImageHeader::own_cpus`]: the monitor finds KVM's leaves of CPUID at 0x40000100 as well as at 0x40000000, so the VMM may put Hyper-V's
/// at the first place. Every VMM asks of that word only whether it is 0.
pub const FINDS_KVM: u32 = 1 << 8;
/// In [`ImageHeader::own_cpus`]: the monitor knows [`Boot::looks_only`]. One without this would start the machine.
pub const LOOKS: u32 = 1 << 9;
/// In [`ImageHeader::own_cpus`]: the monitor knows [`Boot::cpu_numbers`]. One without this numbers all by 16 and says nothing. So a VMM that wants
/// another numbering for more than 16 vCPUs asks for this bit first.
pub const NUMBERS_CPUS: u32 = 1 << 10;
/// In [`ImageHeader::own_cpus`]: the monitor knows [`Boot::midr`]. One without this shows its own number, which a VMM may say in its log.
pub const NAMES_CPU: u32 = 1 << 12;

/// [`Boot::cpu_numbers`]: affinity 0 has 16 values, and affinity 1 goes on from there. vCPU 16 is 0x100.
pub const CPUS_BY_16: u32 = 0;
/// [`Boot::cpu_numbers`]: affinity 0 has them all. vCPU 16 is 0x10, and an SGI reaches it by the range selector. macOS's own description of a virtual
/// Mac has its CPUs so.
pub const CPUS_IN_A_ROW: u32 = 1;

/// In [`ImageHeader::own_cpus`]: the monitor can do without the CPU's TSC deadline timer, by [`Boot::apic_hz`]. One without this can't.
pub const COUNTS: u32 = 1 << 13;
/// In [`ImageHeader::own_cpus`]: the monitor knows [`Boot::clocks_apart`]. One without this would let time run backwards, so a VMM that would
/// set the field refuses the host instead.
pub const CLOCKS_APART: u32 = 1 << 14;
/// In [`ImageHeader::own_cpus`], from this bit on: how many MiB before the end of [`Boot::cache`] the kernel's translated code begins, rounded
/// down to 2 MiB, if the cache is eight times as long. So a VMM can have this code, which runs more than any other, in its host's large pages.
/// 0 in a monitor from before that.
pub const KERNELS_CODE: u32 = 16;

/// A register that `cpuid` fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    Eax,
    Ebx,
    Ecx,
    Edx,
}

/// Something that a CPU has if `cpuid` says so, in subleaf 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    /// Behind "the CPU has no".
    pub name: &'static str,
    pub leaf: u32,
    pub register: Register,
    pub bit: u32,
}

const fn need(name: &'static str, leaf: u32, register: Register, bit: u32) -> Need {
    Need {
        name,
        leaf,
        register,
        bit,
    }
}

/// What the monitor asks for of its CPU at the start, and ends without. A VMM that says whether a host can run it goes by the same list. The timer of
/// [`Boot::apic_hz`] isn't in it: KVM says apart that it makes one for every CPU.
pub const NEEDS: [Need; 20] = [
    // The guest's time is made of it, for all vCPUs alike.
    need(
        "time-stamp counter of a constant rate",
        0x8000_0007,
        Register::Edx,
        8,
    ),
    need("x2APIC", 0x1, Register::Ecx, 21),
    need("XSAVE", 0x1, Register::Ecx, 26),
    need("CMPXCHG16B", 0x1, Register::Ecx, 13),
    // What translated code counts on.
    need("SSE4.2", 0x1, Register::Ecx, 20),
    need("POPCNT", 0x1, Register::Ecx, 23),
    need("PCLMULQDQ", 0x1, Register::Ecx, 1),
    need("AES", 0x1, Register::Ecx, 25),
    need("FMA", 0x1, Register::Ecx, 12),
    need("F16C", 0x1, Register::Ecx, 29),
    need("MOVBE", 0x1, Register::Ecx, 22),
    need("LZCNT", 0x8000_0001, Register::Ecx, 5),
    need("AVX2", 0x7, Register::Ebx, 5),
    need("BMI1", 0x7, Register::Ebx, 3),
    need("BMI2", 0x7, Register::Ebx, 8),
    need("FSGSBASE", 0x7, Register::Ebx, 0),
    need("SMEP", 0x7, Register::Ebx, 7),
    need("SMAP", 0x7, Register::Ebx, 20),
    need("NX", 0x8000_0001, Register::Edx, 20),
    need("SYSCALL", 0x8000_0001, Register::Edx, 11),
];

/// The image's first 32 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    /// A jump over this header: the entry is the image's first byte.
    pub jump: [u8; 8],
    pub magic: u64,
    pub version: u32,
    /// In the lowest byte how many vCPUs of its own it asks for: none, and 1 in some monitors from before. Then [`FINDS_KVM`],
    /// [`LOOKS`], [`NUMBERS_CPUS`], [`COUNTS`], [`NAMES_CPU`], [`CLOCKS_APART`], and a number from bit [`KERNELS_CODE`] on.
    pub own_cpus: u32,
    /// Bytes of memory the image takes, its zeroed data included: a multiple of 4096.
    pub memory: u64,
}

/// A range of guest-physical memory.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub at: u64,
    pub len: u64,
}

/// An engine for AES that a machine for macOS has beside its CPUs, and that the monitor answers for itself. It clears the keys once it has
/// read them, as they are to be nowhere that a report of a crash could have.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Engine {
    /// Where its registers are, in ARM physical addresses. 0: the machine has none.
    pub at: u64,
    /// Which SPI it raises, from 0: 18 is interrupt 50.
    pub spi: u32,
    /// How many of `key` there are: the keys that the machine has itself, and which ARM code can use but not read.
    pub keys: u32,
    pub key: [EngineKey; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EngineKey {
    /// The number by which ARM code asks for it.
    pub name: u32,
    /// Its length: 128, 192 or 256.
    pub bits: u32,
    pub key: [u8; 32],
}

/// Without the key, so that no log has it.
impl core::fmt::Debug for EngineKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "key {} of {} bits", self.name, self.bits)
    }
}

/// Written by the VMM before the start. After it only the monitor writes here, as it starts: the keys of `engine`, and the border at [`Boot::heap`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Boot {
    pub magic: u64,
    pub version: u32,
    /// How many vCPUs run; each has a number below this.
    pub cpus: u32,
    /// The image as loaded with its zeroed data: `ImageHeader::memory` bytes.
    pub image: Span,
    /// The monitor's to use: page tables, stacks, tables.
    ///
    /// Where `cache` begins right behind it, the monitor moves the border between the two as it starts, and writes both back here: the lengths first and
    /// then `cache.at`. From then on they stay until the VMM writes the block anew. So a VMM can tell which of this memory is translated code. A
    /// monitor from before 30 December 2026 moves the border and doesn't say so.
    pub heap: Span,
    /// Translated code, within 2 GiB of the image.
    pub cache: Span,
    /// [`Shared`].
    pub shared: Span,
    /// The guest's memory, in ARM physical addresses.
    pub ram: Span,
    /// Where ARM physical address 0 is.
    pub low_base: u64,
    /// The first ARM instruction, a physical address, and x0 there.
    pub arm_entry: u64,
    pub arm_x0: u64,
    /// What `CNTFRQ_EL0` reads, and the time-stamp counter's rate.
    pub counter_hz: u64,
    pub tsc_hz: u64,
    /// The width of ARM physical addresses the machine uses.
    pub pa_bits: u32,
    /// SPIs, from interrupt 32 on.
    pub spis: u32,
    /// The GIC's distributor, its redistributors (0x20000 for each vCPU) in ARM physical addresses. The monitor answers there itself.
    pub gicd: u64,
    pub gicr: u64,
    /// How long the translation file is: a multiple of 4096 that never changes while the machine runs. 0 where the VMM keeps no file:
    /// then no [`Item`] is asked for. Where nothing was written, or what was is given back, it reads as zeros.
    pub store_len: u64,
    /// Not 0: the monitor only looks whether the machine can go on from `state`, as it would before a start, and makes the call [`Call::Fits`] or
    /// [`Call::NoState`]. No ARM instruction runs, and nothing of the guest's changes. `store_len` is 0 meanwhile, as the translation file is the
    /// machine's own too. For a machine that starts behind it all is set up anew, as after a reset.
    pub looks_only: u32,
    /// By which numbers the ARM system knows its vCPUs, in `MPIDR_EL1`, `CPU_ON` and the interrupt controller: [`CPUS_BY_16`] or [`CPUS_IN_A_ROW`], as the
    /// description says that the VMM gives it. A monitor that has [`NUMBERS_CPUS`] refuses any other value. Up to 16 vCPUs the two are the same.
    pub cpu_numbers: u32,
    /// More of the guest's memory, for its firmware: in ARM physical addresses below 4 GiB, apart from `ram`, and whole pages of any
    /// size that ARM has, so both numbers are multiples of 64 KiB.
    /// Its length is 0 where there is none.
    pub firmware: Span,
    pub engine: Engine,
    /// The machine doesn't start at `arm_entry`: it goes on from this, which another monitor has shown at [`Shared::state_at`]. Whole pages of the
    /// monitor's own memory, apart from the other spans, that only the monitor uses; what is behind the state in them doesn't matter.
    /// Its length is 0 where the machine starts, and so after every reset.
    ///
    /// Before the first vCPU runs, the VMM has put back all memory, all devices, and `level` and `raised` as they were behind the
    /// devices. It has also marked the state as used, on the disk: a second machine from one state would write over the disk of the first.
    pub state: Span,
    /// How many vCPUs there are beside those, 0 or 1. It has the number `cpus`, starts as the others do and is parked with them, and never
    /// runs ARM code. The monitor does without, but where there is one it says what each
    /// minute was like even if the others are all busy without an interrupt. The ARM machine isn't told of it.
    ///
    /// A VMM from before there were any writes nothing here, and the memory that `Boot` is in begins as
    /// zeros. So a monitor and a VMM of one version go together, whether or not either knows of this.
    pub own_cpus: u32,
    /// Not 0 where the CPU leaves the machine for `mwait` and `mwaitx`, and so doesn't wait in them. The VMM knows it: it asks KVM to have them stay,
    /// and KVM may not offer that. 0 as well from a VMM that says nothing of it.
    pub mwait_leaves: u32,
    /// [`WIDE`]: the ARM kernel may use 48 bits of address in its own half, and not 47 at most. All that this costs falls on such machines alone, so
    /// it is for kernels that do. [`WIDE_SECOND`]: so too, for a kernel that lies badly for the first. [`MAY_WIDEN`]: it isn't so yet, and the VMM knows [`Call::Wider`]. 0: neither. A VMM from before there were any
    /// writes nothing here.
    pub wide: u32,
    /// What `MIDR_EL1` reads: whose CPU the ARM system takes this for, and which. 0: the monitor's own number, whose maker is nobody. It is a name alone, and
    /// what the CPU can do is in the registers for that, whatever stands here. A machine that goes on from `state` keeps the number that it has shown.
    /// A monitor that knows this field has [`NAMES_CPU`]. One from before shows its own number, and a VMM from before leaves 0 here.
    pub midr: u32,
    /// The rate at which the timer of the vCPUs' APICs counts, undivided. The monitor goes by it where its CPU has no TSC deadline timer, and
    /// doesn't read it elsewhere. 0 from a VMM that says nothing of it: then the CPU has to have that timer.
    pub apic_hz: u64,
    /// Not 0: the vCPUs' time-stamp counters are not one clock. They have the rate `tsc_hz`, and may differ by some milliseconds at any moment. So it is
    /// where the host's Linux has found the CPUs' counters apart and keeps time by something else: KVM then sets a vCPU's anew each time its thread gets to a
    /// CPU. The monitor sees to it that the ARM system's counter never runs backwards, from one vCPU to another either.
    ///
    /// 0 from a VMM that says nothing of it, which has to refuse such a host. A VMM sets it only for a monitor that has [`CLOCKS_APART`].
    pub clocks_apart: u32,
}

impl Boot {
    pub const fn is_wide(&self) -> bool {
        matches!(self.wide, WIDE | WIDE_SECOND)
    }

    /// Where the VM has an ARM physical address.
    pub const fn guest_physical(&self, arm: u64) -> u64 {
        if arm < 1 << 32 {
            self.low_base + arm
        } else {
            arm
        }
    }

    /// The ARM physical address of what the VM has at `at`, if it has one.
    pub const fn arm_physical(&self, at: u64) -> u64 {
        let low = at.wrapping_sub(self.low_base);
        if low < 1 << 32 { low } else { at }
    }
}

/// Written by both while the machine runs. All zero at the start.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Shared {
    /// The level of each SPI, bit 0 of the first word being interrupt 32. Written by the VMM.
    pub level: [AtomicU64; 16],
    /// An SPI's line has gone up. Set by the VMM after `level`, cleared by the monitor with an exchange. Each time it is set is an edge, whether the
    /// line was high already or not, and without `level` it is a message-signalled interrupt's. The monitor takes both over once before the
    /// first ARM instruction, with its interrupts on already. So what stands here then needs no interrupt.
    pub raised: [AtomicU64; 16],
    /// The vCPU that gets the VMM's interrupts, [`VECTOR`] on its local APIC, and never the monitor's own one. Written by the monitor; the VMM reads it for each one.
    pub irq_cpu: AtomicU32,
    /// Not 0: every vCPU is to stop between two ARM instructions, write its [`Registers`] with this number in `parked`, and make the call
    /// [`Call::Parked`]. The VMM sets it, sends each vCPU [`VECTOR`], and makes it 0 once it has seen enough, or doesn't want to wait
    /// any longer: some may not have called by then. Each time it is one more than the last time, and it comes round to 1.
    /// Not before `registers_at` is there. All are parked once each has called with this number. The VMM lets a vCPU that has called go on
    /// only once this is 0 or another number.
    ///
    /// That holds for vCPUs that sleep or are switched off as well. One that waits for another, for its answer to a `dsb`, still gets it:
    /// whoever parks has let go of all that others may wait for.
    pub park: AtomicU32,
    /// The vCPUs' [`Registers`], one after the other, and the size of each, which may grow. Written by the monitor before its first
    /// `Ready`.
    pub registers_at: AtomicU64,
    pub registers_size: AtomicU64,
    /// Where a list of [`Item`]s is, whole and inside `Boot::heap` or `Boot::cache`: what is to be written to the translation file and
    /// given back of it, or will be read soon. Neither this nor `save_len`, the list or the bytes it names change until `saved` has gone up.
    pub save_at: AtomicU64,
    /// How many items it has: 1 to [`ITEMS`].
    pub save_len: AtomicU64,
    /// How many lists the VMM is through with since this start or reset. What came of each item is in [`Item::done`], written before. It has
    /// one to do as long as this is less than `given`.
    pub saved: AtomicU64,
    /// Memory that a device has and that is plain memory of the VM too, such as a screen's: where it begins in ARM-physical addresses, and
    /// its length. It lies below 4 GiB, apart from `ram` and `firmware`, and both numbers are multiples of 64 KiB. A length of 0: no such
    /// one. The monitor lets ARM code reach it as it does the RAM, whatever kind of memory ARM's own tables say it is. What is
    /// not here works too, by an exit for each access or by hand.
    ///
    /// The VMM writes here while no vCPU runs, adds 1 to `plain_changes`, and sends every vCPU [`VECTOR`] before one runs on.
    pub plain: [[AtomicU64; 2]; 8],
    /// How often `plain` has changed. Each vCPU takes its interrupt before it goes on with ARM code, and gives up all it has mapped.
    pub plain_changes: AtomicU64,
    /// Bytes ever written to the log; the next goes to this modulo its length. The VMM prints what is new at [`Call::Log`].
    pub log_end: AtomicU64,
    pub log: Log,
    /// How many lists the monitor has given since this start or reset, `saved` or one more. It counts up once the list is there, and then
    /// the monitor makes the call [`Call::Save`].
    pub given: AtomicU64,
    /// Where the places for reads are, whole and inside `Boot::heap` or `Boot::cache`: [`ITEMS`] items, each for a [`Do::Read`]. Written before the first
    /// is asked for, and never again until a reset.
    pub reads_at: AtomicU64,
    /// Where a number for each vCPU is, whole and inside `Boot::heap` or `Boot::cache`: a `u64` in the order of the vCPUs, the monitor's own one last,
    /// [`ALIVE_STEP`] bytes from one to the next. Written once, before the first `Ready`. 0: the monitor has none.
    ///
    /// A vCPU adds 1 to its number whenever it takes an interrupt, and nobody else writes it. So it may stand still while the vCPU sleeps, or runs
    /// with its interrupts on and gets none. One that stands still while the vCPU uses its CPU with interrupts off belongs to a vCPU that hangs, or to
    /// one that waits for another that does.
    pub alive_at: AtomicU64,
    pub reserved: AtomicU64,
    /// Where the machine's state is, once all vCPUs are parked with one number and until `park` is 0 again: all of it that is not in memory or in
    /// devices, for a machine that is suspended. The form is the monitor's own, and [`Boot::state`] takes it. Written before the first `Ready`,
    /// as is its length of at most [`STATE_LEN`].
    ///
    /// Lines may still change while it is taken, as the devices come to rest. Those changes are in `level` and `raised`, which the VMM saves behind them.
    pub state_at: AtomicU64,
    pub state_len: AtomicU64,
}

/// Something to do with the translation file. There are two ways to ask for it:
///
/// - **To write and to give back**, and to have the host read ahead for itself: by a list, [`Shared::save_at`]. A thread of the VMM's own reads it
///   once and does its items one after the other.
/// - **To read**: at some of the places at [`Shared::reads_at`], by the call [`Call::Read`]. The thread of the vCPU that makes it does them, before the vCPU
///   goes on, and nobody else ever writes to the monitor's memory. A read finds all that was written by lists that `saved` had counted when it was
///   asked for.
///
/// An item outside of the file, or one whose memory isn't in `Boot::heap` or `Boot::cache`, is not done, and the VMM's log says so. A list
/// or places that lie elsewhere, or are too many, end the machine: the monitor's own state is wrong then.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Item {
    /// A [`Do`].
    pub what: u32,
    /// Written by the VMM: 1, it is done. 2: it is not, as the disk is full or fails, or for want of a file. Then those bytes of the file, or
    /// of the memory, may be anything. For a list it is good once `saved` has gone up, and for a read when the call comes back.
    ///
    /// 3, for a read: the host doesn't have all of it in its memory, and a thread of the VMM's reads it from the disk now, into memory
    /// of the VMM's. The next read of just the same bytes finds it there, unless
    /// a list has written there or many others were asked for meanwhile.
    pub done: AtomicU32,
    /// Where the bytes are, or are to be: a guest-physical address. Not for [`Do::GiveBack`] and [`Do::ReadAhead`].
    pub at: u64,
    /// Which bytes of the file, from its first on. In a list this and the length are multiples of 4096, and a write has at most 512 MiB. A read has
    /// 1 byte to 1 MiB, from anywhere.
    pub to: u64,
    pub len: u64,
}

/// A list has this many items at most, and there are as many places for reads.
pub const ITEMS: u64 = 64;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Do {
    /// Writes the bytes to the file. What comes to the disk first nobody says, if the host stops.
    Write = 1,
    /// Those bytes of the file are needed no more: the disk has the room again, and they read as zeros.
    GiveBack = 2,
    /// The host is to have these in its own memory soon. It is done at once, whether they are there by then or not.
    ///
    /// The first of a list are wanted first. The VMM has the host read no more than a quarter of the memory that it says is available, and leaves out what
    /// comes behind that: it would push out what somebody uses.
    ReadAhead = 3,
    /// Copies bytes of the file into memory, if the host has them in its own. Never in a list.
    Read = 4,
}

pub const LOG_LEN: usize = 16384 - 496;
#[repr(transparent)]
pub struct Log(pub [core::cell::UnsafeCell<u8>; LOG_LEN]);
/// SAFETY: one writer at a time, under the monitor's own lock; the VMM is outside of Rust's view.
unsafe impl Sync for Log {}
impl Default for Log {
    fn default() -> Log {
        Log([const { core::cell::UnsafeCell::new(0) }; LOG_LEN])
    }
}
impl core::fmt::Debug for Log {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.write_str("Log")
    }
}

/// What the ARM architecture says a vCPU's state is, for the VMM's debugger. The monitor keeps its state in a form of its own and
/// fills this in for [`Shared::park`]. What the VMM writes here has no effect.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Registers {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub sp_el1: u64,
    /// The next instruction.
    pub pc: u64,
    /// The level, the flags, the masks and the rest, each bit where SPSR_EL1 has it. Flags that no code reads any more may be older ones.
    pub pstate: u64,
    pub fpcr: u32,
    pub fpsr: u32,
    /// Each register's low half first.
    pub v: [[u64; 2]; 32],
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    /// This and all that follow are EL1's.
    pub tpidr_el1: u64,
    pub sctlr: u64,
    pub tcr: u64,
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub mair: u64,
    pub cpacr: u64,
    pub vbar: u64,
    pub esr: u64,
    pub far: u64,
    pub elr: u64,
    pub spsr: u64,
    pub par: u64,
    pub contextidr: u64,
    /// 1: PSCI has the vCPU switched on. If not, nothing else here means anything.
    pub on: u32,
    /// The [`Shared::park`] that this was written for. The call with another one is of a vCPU that is late, and which calls again.
    pub parked: u32,
}

/// The interrupt vector of a changed SPI line or `park`.
pub const VECTOR: u8 = 0xe0;
/// What the monitor writes to with `out dx, eax` to call the VMM: a [`Call`].
pub const PORT: u16 = 0x5e00;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// The guest has switched itself off. The machine stops a moment later, so the vCPU may come back from the call: it then waits.
    Off = 1,
    /// The guest asks for a reset. The vCPU may come back from this call too.
    Reset = 2,
    /// The monitor has given up. The log says why. It does not return.
    Crash = 3,
    /// The log has something new.
    Log = 4,
    /// This vCPU has stopped for `park`, and its [`Registers`] are written. Returns once `park` is another number than the one there.
    Parked = 5,
    /// The monitor has set itself up, from the first vCPU, before the first ARM instruction.
    Ready = 6,
    /// `Shared::given` has gone up. Returns at once, and needs nothing of the vCPU: the VMM may have the host take this call and wake a
    /// thread, without the vCPU leaving the kernel.
    Save = 7,
    /// The machine can't go on from [`Boot::state`], and the log says why. Nothing of the ARM system's memory has changed. It does not return.
    NoState = 8,
    /// The ARM system asks for something that this machine doesn't have, and a line of the log that begins with
    /// "monitor: this kernel" says what. That is no fault of the monitor's. It does not return.
    Refused = 9,
    /// The thread that runs this vCPU is to do the reads at some of the places at `Shared::reads_at` before it goes on: those from the one in bits
    /// 8 to 15 of what is written to the port on, and as many as bits 16 to 23 say. It never waits for a disk, nor for a lock that somebody may
    /// hold who does, or who has no CPU just now. So it asks the host first what that has in its memory, without what is still on its way there
    /// (docs/interfaces/vmm.md, section 8, says which of Linux's calls wait for what).
    Read = 10,
    /// The machine can go on from [`Boot::state`], for which [`Boot::looks_only`] has asked. It does not return.
    Fits = 11,
    /// The ARM kernel wants 48 bits of address in its own half, and [`Boot::wide`] is [`MAY_WIDEN`]. The VMM is to suspend the machine as for
    /// `Shared::park`, and to have a new monitor go on from there at once, with [`WIDE`]. Memory, devices and the translation file stay as they are.
    /// It returns at once, and the vCPU waits for that park. Several vCPUs may call it. A reset begins with [`MAY_WIDEN`] again.
    ///
    /// With [`WIDE`] it may come once more: the kernel lies where x86 has programs, and the machine is to go on with [`WIDE_SECOND`] in the same way. This
    /// vCPU goes on until it is parked. With that number there is no such call.
    Wider = 12,
}

const _: () = {
    assert!(
        size_of::<Boot>() == 416 && size_of::<Shared>() == 16384 && size_of::<ImageHeader>() == 32
    );
    assert!(
        offset_of!(Boot, image) == 16
            && offset_of!(Boot, heap) == 32
            && offset_of!(Boot, cache) == 48
    );
    assert!(
        offset_of!(Boot, shared) == 64
            && offset_of!(Boot, ram) == 80
            && offset_of!(Boot, low_base) == 96
    );
    assert!(
        offset_of!(Boot, arm_entry) == 104
            && offset_of!(Boot, arm_x0) == 112
            && offset_of!(Boot, counter_hz) == 120
    );
    assert!(
        offset_of!(Boot, tsc_hz) == 128
            && offset_of!(Boot, pa_bits) == 136
            && offset_of!(Boot, spis) == 140
    );
    assert!(offset_of!(Boot, gicd) == 144 && offset_of!(Boot, gicr) == 152);
    assert!(offset_of!(Boot, store_len) == 160 && offset_of!(Boot, looks_only) == 168);
    assert!(offset_of!(Boot, cpu_numbers) == 172);
    assert!(offset_of!(Boot, firmware) == 176);
    assert!(offset_of!(Boot, engine) == 192 && offset_of!(Engine, key) == 16);
    assert!(offset_of!(Boot, state) == 368 && offset_of!(Boot, own_cpus) == 384);
    assert!(offset_of!(Boot, mwait_leaves) == 388 && offset_of!(Boot, wide) == 392);
    assert!(offset_of!(Boot, midr) == 396 && offset_of!(Boot, apic_hz) == 400);
    // All behind this is newer than some VMMs that are in use, and they leave zeros there.
    assert!(offset_of!(Boot, clocks_apart) == 408);
    assert!(size_of::<EngineKey>() == 40 && offset_of!(EngineKey, key) == 8);
    assert!(
        offset_of!(Shared, raised) == 128
            && offset_of!(Shared, irq_cpu) == 256
            && offset_of!(Shared, park) == 260
    );
    assert!(
        offset_of!(Shared, registers_at) == 264
            && offset_of!(Shared, registers_size) == 272
            && offset_of!(Shared, save_at) == 280
    );
    assert!(
        offset_of!(Shared, save_len) == 288
            && offset_of!(Shared, saved) == 296
            && offset_of!(Shared, plain) == 304
    );
    assert!(
        offset_of!(Shared, plain_changes) == 432
            && offset_of!(Shared, log_end) == 440
            && offset_of!(Shared, log) == 448
    );
    assert!(offset_of!(Shared, given) == 16336 && offset_of!(Shared, reads_at) == 16344);
    assert!(offset_of!(Shared, alive_at) == 16352);
    assert!(offset_of!(Shared, state_at) == 16368 && offset_of!(Shared, state_len) == 16376);
    assert!(
        size_of::<Registers>() == 936
            && offset_of!(Registers, sp_el0) == 248
            && offset_of!(Registers, fpcr) == 280
            && offset_of!(Registers, v) == 288
    );
    assert!(size_of::<Item>() == 32 && offset_of!(Item, done) == 4 && offset_of!(Item, at) == 8);
    assert!(offset_of!(Item, to) == 16 && offset_of!(Item, len) == 24);
    assert!(offset_of!(Registers, sctlr) == 824 && offset_of!(Registers, on) == 928);
    assert!(offset_of!(Registers, parked) == 932);
};
