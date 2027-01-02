//! What a host gives the runtime: the monitor, or a test host such as `run-user`
//! (docs/interfaces/host.md, section 6).

use cache::{Asked, BREAKPOINTS, Look};
use state::{Cpu, Vcpu};
use unit::{Ctx, Hints, Peek, SpaceId, Stub, Unit};

/// The CPU's registers as translated code left them, or as it is to find them. A host's assembly
/// fills and loads it; what the registers mean is the runtime's to say.
#[derive(Clone, Debug)]
#[repr(C, align(64))]
pub struct Frame {
    /// `xmm0` to `xmm15`, and on to 31 where the plan uses them.
    pub v: [[u64; 2]; 32],
    /// By their numbers in the encoding: `rax`, `rcx`, `rdx`, `rbx`, `rsp`, `rbp`, `rsi`, `rdi`, `r8`
    /// to `r15`.
    pub gpr: [u64; 16],
    pub rip: u64,
    pub eflags: u64,
    pub mxcsr: u64,
}

impl Frame {
    /// EFLAGS' trap flag. It is good for one entry, which ends after one instruction as
    /// [`Left::Interrupted`], and is clear in every frame that comes back. If that instruction faults or
    /// goes to a stub, the entry ends as that instead: the stub's own code does not count as steps.
    pub const TRAP: u64 = 1 << 8;
    /// EFLAGS' alignment check, by which code of EL1 has the pages of programs open. A host has it in the
    /// frame as the code left it, and enters with it if it is set there or PAN is not in the way; so what
    /// goes on where it was finds them as it had them. In the frame of an EL0 it is never set.
    pub const OPEN: u64 = 1 << 18;
    /// None of EFLAGS': the host does nothing by itself behind what leaves the code, so that the runtime hears of each. It is good for one entry too.
    pub const ALONE: u64 = 1 << 32;

    /// Everything zero but what the CPU wants set.
    pub const RESET: Frame = Frame {
        v: [[0; 2]; 32],
        gpr: [0; 16],
        rip: 0,
        eflags: 1 << 1,
        // All exceptions masked, rounding to the nearest.
        mxcsr: 0x1f80,
    };
}

/// Why translated code stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Left {
    /// It called a stub: [`Frame::rip`] is the address after the call, which is off the stack
    /// again. It jumps to [`Stub::Lookup`] and [`Stub::Walk`]; then `rip` means nothing.
    Stub(Stub),
    /// The host has done an `ERET` by itself, and has not found the code where that leads. `rax` has the ARM address, as
    /// for [`Stub::Lookup`].
    Back,
    /// The CPU refused the memory access of the instruction at [`Frame::rip`], which did nothing.
    ///
    /// `None` if the CPU told no address, as x86 does (#GP) for two reasons: the address is not
    /// canonical, or it is not aligned for an instruction that needs that.
    Fault(Option<Access>),
    /// The instruction at [`Frame::rip`] raised a floating-point exception that MXCSR does not mask
    /// (#XM), and did nothing but set MXCSR's flag for it. For that, the monitor sets CR4.OSXMMEXCPT.
    Float,
    /// A program is where no code of ours leads, at [`Frame::rip`]: only what it has written to its own return stack itself can have brought it
    /// there. Its registers are whatever it has.
    Astray,
    /// An interrupt, a request of another vCPU, or [`Frame::TRAP`]: the instruction at
    /// [`Frame::rip`] is the next one. A request may come before anything ran, with the trap flag too.
    Interrupted,
}

/// An access that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    /// The first address that failed.
    pub va: u64,
    /// An atomic counts as a write. ARM's syndrome calls it a read where the page does not let it read
    /// either.
    pub write: bool,
}

/// The memory that one instruction accesses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    /// The first address.
    pub va: u64,
    pub bytes: u64,
    /// An atomic does both.
    pub read: bool,
    pub write: bool,
    /// It has EL0's rights whatever the level is, as LDTR and STTR.
    pub user: bool,
}

impl Reach {
    /// Whether the CPU can have refused this access to the instruction. Another one may be there than its unit was made from, if the guest has
    /// written it and not said so yet.
    #[must_use]
    pub const fn explains(&self, Access { va, write }: Access) -> bool {
        /// Without a tag, which the unit may have taken out.
        const PLACE: u64 = (1 << 56) - 1;
        (va.wrapping_sub(self.va) & PLACE) < self.bytes && (self.write || !write)
    }
}

/// How a vCPU goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// After the instruction. After a fault: the same instruction again.
    Resume,
    /// At this ARM address, in the context the host left in [`Vcpu`].
    Goto(u64),
    /// Not at all: [`crate::Runtime::run`] returns.
    Leave,
}

/// How a vCPU goes on after a load or store that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFault {
    /// [`Next::Resume`] once the access would work.
    Next(Next),
    /// The access is not for translated code: a device's memory, or a page that is not in the CPU's
    /// tables on purpose. The runtime has [`Translate::access`] do the instruction, through
    /// [`Memory::read`] and [`Memory::write`], and goes on behind it.
    ByHand,
}

impl From<Next> for AfterFault {
    fn from(next: Next) -> AfterFault {
        AfterFault::Next(next)
    }
}

/// Why [`Translate::access`] did not do an instruction. No register has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undone {
    /// [`Memory::read`] or [`Memory::write`] failed. What the instruction accessed before that is done: a
    /// store may have been written in part, as ARM allows.
    Fault(Access),
    /// The access is not aligned, and the instruction needs it to be. It accessed nothing.
    Unaligned(Access),
    /// There is no code here that does this instruction. It accessed nothing.
    Unknown,
}

/// Why an ARM instruction does not end like others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    /// With its immediate.
    Svc(u16),
    Hvc(u16),
    Brk(u16),
    /// [`Ctx::SINGLE_STEP`] is set, and the one instruction is done: this word, if that is known. [`Cpu::pc`] is where it led.
    Stepped(Option<u32>),
    /// [`Cpu::pc`] is one of [`Host::breakpoints`], and nothing of the instruction there is done.
    Breakpoint,
    /// The word.
    Undefined(u32),
    Eret,
    /// It needs floating point or NEON, and [`Ctx::FP_TRAPPED`] is set.
    FloatTrapped,
    /// The next instruction cannot be fetched: [`Cpu::pc`] is not mapped, or not executable.
    Fetch(Fault),
    /// [`Cpu::pc`] is not a multiple of 4.
    Misaligned,
    /// The access is not aligned, and the instruction needs it to be. It did nothing. An atomic counts
    /// as a read here, as in ARM's syndrome.
    Unaligned(Access),
}

/// A page-table walk that ended without a page, or without the right. The host knows what it means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault(pub u32);

/// A system register: bits 20 to 5 of the words that name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SysReg(pub u16);

impl SysReg {
    /// These two are the runtime's: no host is asked for them.
    pub const FPCR: SysReg = SysReg(0xda20);
    pub const FPSR: SysReg = SysReg(0xda21);
}

/// A page of ARM code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodePage {
    /// How many words it has: 4096, or 1024 for a page of 4 KiB.
    pub words: usize,
    /// Its ARM physical address.
    pub frame: u64,
}

/// The most words a page has.
pub const PAGE_WORDS: usize = 4096;

/// Guest memory, for whoever does an ARM instruction by hand. All that needs of a host, so one without
/// translated code has it too.
pub trait Memory {
    /// Reads guest memory as the vCPU would, with the rights of the instruction at [`Cpu::pc`]: of LDTR
    /// and STTR these are EL0's. The error is the first address that failed; then nothing
    /// was read. Every call that [`Translate::access`] makes is one access of the ARM instruction, of 1,
    /// 2, 4 or 8 bytes, which a device sees as such, or of 16 at a multiple of 16, which a device sees as
    /// two. In memory each is one step for other vCPUs, wherever in 16 aligned bytes it lies.
    fn read(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64>;

    /// Writes it, likewise.
    fn write(&mut self, vcpu: &Vcpu, va: u64, from: &[u8]) -> Result<(), u64>;

    /// Reads the two words of an LDP of W registers, all of them inside 16 aligned bytes: in memory one step for other vCPUs, as
    /// ARM has it with FEAT_LSE2, and for a device two accesses of 4 bytes. A host with devices has one of its own; what is here
    /// does for one without.
    fn read_words(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8; 8]) -> Result<(), u64> {
        self.read(vcpu, va, to)
    }

    /// Writes those of an STP, likewise.
    fn write_words(&mut self, vcpu: &Vcpu, va: u64, from: &[u8; 8]) -> Result<(), u64> {
        self.write(vcpu, va, from)
    }

    /// In one step against other vCPUs: stores the lowest `bytes` of `new` if memory holds those of
    /// `old`. Returns what memory held. Bytes above the lowest `bytes` are 0 in all three.
    ///
    /// `bytes` is 1, 2, 4, 8 or 16. For 16, `va` is a multiple of 16; for fewer, all of them lie inside
    /// 16 aligned ones. For any other address the caller has said [`Undone::Unaligned`] before.
    ///
    /// It needs the right to write even where memory holds something else than `old`:
    /// [`Undone::Fault`]. [`Undone::Unknown`] if there is no such step, as on a device; then nothing was
    /// accessed.
    fn exchange(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        bytes: usize,
        old: u128,
        new: u128,
    ) -> Result<u128, Undone>;

    /// For a store-exclusive whose pair had something [come between](state::Cpu::BETWEEN), so that the value in memory
    /// doesn't say enough. True: since this was last asked, no other vCPU has stored anything, and none will until
    /// [`Memory::let_others_in`], which comes next but for one [`Memory::exchange`]. False: some may have. Then that store fails, as ARM
    /// lets it at any time, and from now on the others are kept from it for as long as a host will: mostly until the
    /// program has tried once more.
    ///
    /// A host whose vCPUs the others need not be kept from says true at once, as this does. So does one that can't keep them
    /// out, and then such a store succeeds if the value was changed and changed back.
    fn is_kept_alone(&mut self) -> bool {
        true
    }

    /// See [`Memory::is_kept_alone`].
    fn let_others_in(&mut self) {}
}

/// What [`Host::part`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    /// Looking for units at hand and in the translation file.
    Find,
    /// Putting units in the cache.
    Place,
    /// Keeping new ones, at hand and for the file.
    Keep,
}

/// The machine around translated code. Where `vcpu` is passed, all ARM registers are in it, and `pc`
/// is the address of the instruction in question.
pub trait Host: Memory {
    /// Loads the CPU from `frame` and goes to `frame.rip`. Returns once translated code has left, with
    /// the CPU's registers in `frame`.
    ///
    /// The host sets `rbp` itself, to the vCPU's address plus [`state::BIAS`]: which address that is
    /// depends on the exception level. What the frame says about it means nothing.
    ///
    /// It may do [`Stub::Svc`] and [`Stub::Eret`] by itself and go on, as [`Host::exception`] and the
    /// runtime would. At these calls every register is in the plan. The other level's
    /// [`Ready`](state::Ready) says whether its lookup table is good, and what `rsp` is there. It keeps
    /// `rsp` of the level it comes from in that one's. If there is no code yet, it comes back at the new
    /// level with [`Stub::Lookup`], and that level's `rsp`, or 0 if it is not ready.
    ///
    /// # Safety
    ///
    /// - `frame.rip` is in a unit the [`cache::Cache`] placed, whose memory it has not used again, and
    ///   that is of the level the vCPU is at.
    /// - The other registers are what the unit expects there: at an entry, the vCPU's in the plan;
    ///   elsewhere, what the last `enter` left, but for what the instruction that left was to change.
    /// - `rsp` is [`Host::empty_returns`] of that level, or what the last `enter` at that level left if
    ///   the vCPU has not called [`cache::Cache::quiet`] since.
    /// - `lookup` and `lookup_mask` of that level are a table of the same cache, for the vCPU's space and
    ///   context.
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left;

    /// What `rsp` is when the return stack of EL0, or of EL1, is empty: it points at a pair whose ARM
    /// address no instruction has.
    fn empty_returns(&self, el1: bool) -> u64;

    /// The address space of the program that the vCPU runs: whose code it has found. In EL1 it may be the last one that this
    /// has said, as what EL1 has found is the same in all of them.
    fn space(&mut self, vcpu: &Vcpu) -> SpaceId;

    /// Walks to the page `va` is on, with execute permission for the current context.
    fn code_page(&mut self, vcpu: &Vcpu, va: u64) -> Result<CodePage, Fault>;

    /// Says of some pages of code whether this vCPU's tables lead to them now, and let it run them: the one that
    /// [`Host::code_page`] has just found, and others near it. The cache may hold any of its locks meanwhile. Asked only
    /// where pages have [marks](cache::Cache::marking).
    fn look(&mut self, pages: &mut [Asked]) {
        let _ = pages;
    }

    /// Whether the vCPU's tables say the same now as [`Host::look`] has told of pages. It writes that to each, but where it is
    /// another table.
    fn compare(&mut self, looks: &mut [Look]) {
        let _ = looks;
    }

    /// Copies the words of the page that [`Host::code_page`] has just found, with volatile reads. It is
    /// asked only when there is no code for them yet.
    fn copy_code(
        &mut self,
        vcpu: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault>;

    /// The word at [`Cpu::pc`], if a fetch would find it in the page of code at `frame` now. `None`: it would not, or the host doesn't say, and then
    /// the runtime copies the page.
    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32> {
        let _ = (vcpu, frame);
        None
    }

    /// Runs a part of the work for code that a vCPU has come to. For a host that counts where time goes.
    fn part<T>(&mut self, part: Part, run: impl FnOnce() -> T) -> T
    where
        Self: Sized,
    {
        let _ = part;
        run()
    }

    /// Reads memory for [`Peek`], with the rights of the current context for data. False if any of it
    /// can't be read without a fault or a side effect, as a device can't; `to` is then of no use.
    fn peek(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> bool {
        let _ = (vcpu, va, to);
        false
    }

    /// Whether all programs have the code at `va`, as they have macOS's libraries: what one of these calls in another is as far from it in
    /// each start. A program's own code is somewhere else in each, and so is that of a host which doesn't know.
    fn is_shared(&mut self, vcpu: &Vcpu, va: u64) -> bool {
        let _ = (vcpu, va);
        false
    }

    /// What the PC is after a jump to `pc`: without a tag, where addresses of code can have one.
    fn target(&self, vcpu: &Vcpu, pc: u64) -> u64 {
        let _ = vcpu;
        pc
    }

    /// [`Next::Resume`] goes on after the instruction; after [`Exception::Fetch`] and
    /// [`Exception::Unaligned`] it tries again.
    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next;

    /// An access of the instruction `word`, the one at `pc`, that the CPU, [`Memory::read`] or [`Memory::write`]
    /// refused; `va` is the first address that failed, and may be one that is not canonical. After
    /// [`Next::Resume`] and [`AfterFault::ByHand`] the vCPU goes on in its unit, so neither is an answer after
    /// a [`cache::Cache::quiet`].
    ///
    /// Of an instruction that is done by hand already, both mean the same: again by hand.
    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault;

    /// `None`: undefined here.
    fn sys_read(&mut self, vcpu: &mut Vcpu, register: SysReg) -> Option<u64>;

    /// `None`: undefined here. `MSR` of an immediate comes here too: `register` is then what its word has
    /// in the same bits, with the immediate in CRm, and `value` means nothing.
    ///
    /// After [`Next::Resume`] the ARM registers are what `vcpu` holds, as SP may be another one, and the
    /// vCPU leaves its unit if the context or the space is another.
    fn sys_write(&mut self, vcpu: &mut Vcpu, register: SysReg, value: u64) -> Option<Next>;

    /// `TLBI`, `IC`, `DC` or `AT`, by its word, with the value of its register.
    ///
    /// Here and in every call below but `read` and `write`, the vCPU is out of translated code and uses
    /// nothing of the cache, so the host may call [`cache::Cache::quiet`] for it and wait for others.
    fn maintain(&mut self, vcpu: &mut Vcpu, word: u32, value: u64) -> Next;

    /// `DSB`, by its word: what was queued is finished on return.
    fn synchronize(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;

    /// `WFI`, `WFE`, `SEV` or `YIELD`, by its word.
    fn wait(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;

    /// An interrupt or a request arrived. [`Next::Resume`]: go on where it was.
    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next;

    /// Between two parts of something long that the runtime does for this vCPU. The host may see here to what has come meanwhile, as in
    /// [`Host::interrupted`]: then the vCPU goes on from what this returns, as after that, and else with what it was at.
    fn breathe(&mut self, _vcpu: &mut Vcpu) -> Option<Next> {
        None
    }

    /// Whether a vCPU whose context has [`Ctx::SINGLE_STEP`] is to do an instruction before [`Exception::Stepped`]. `None`: it has come to where
    /// steps are off, by an exception or an instruction, and now the context says so.
    fn to_step(&mut self, vcpu: &mut Vcpu) -> Option<bool> {
        let _ = vcpu;
        None
    }

    /// Whether a program that is at the host address `at`, where nothing of ours leads, is to have an exception for it. Else
    /// [`Runtime::run`](crate::Runtime::run) returns, as if it were our mistake.
    fn may_stray(&mut self, at: u64) -> bool {
        let _ = at;
        false
    }

    /// Such a vCPU has done the instruction.
    fn has_stepped(&mut self, vcpu: &mut Vcpu) {
        let _ = vcpu;
    }

    /// Where a vCPU whose context has [`Ctx::POINTS`] has breakpoints now. It is asked each time that such a vCPU comes from the host, so this is
    /// also when to see to its watchpoints: the accesses that they are for fail, as [`Host::data_fault`] says.
    fn breakpoints(&mut self, vcpu: &Vcpu) -> [Option<u64>; BREAKPOINTS] {
        let _ = vcpu;
        [None; BREAKPOINTS]
    }

    /// Whether [`Host::breathe`] would have something to return. It is asked in the middle of something long, which is given up for that
    /// and begun again.
    fn is_called(&mut self) -> bool {
        false
    }

    /// Has every other vCPU leave translated code, or not enter it before its next [`Host::interrupted`],
    /// and does not wait for that. The [`crate::Runtime`] of each then calls [`cache::Cache::quiet`] by
    /// itself. The vCPU is out of translated code here, too.
    ///
    /// Whoever waits for another vCPU's `quiet` calls its own again and again meanwhile, so that waits
    /// don't add up, or go in a circle. A vCPU that is to sleep in the host calls [`cache::Cache::away`] first, and
    /// `quiet` when it wakes up.
    fn call_others(&mut self);
}

/// The translator, or a stand-in for it.
pub trait Translate {
    /// Makes the unit entered at `words[entry]`. `out` is empty. False: there is no room.
    ///
    /// The address of the words is not told: a unit is kept across runs, and is good wherever the same
    /// words are. What needs it has a [`unit::Reloc::GuestPc`].
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool;

    /// Whether a unit that has the instruction `word` goes on with the next one, and nothing goes to that by itself, as
    /// it does behind a call. If so, a vCPU that is to go on there was stopped between the two.
    fn goes_on(&self, _word: u32, _ctx: Ctx) -> bool {
        false
    }

    /// Whether the units do the instruction `word` by themselves, once it is one of [`Hints::tagged`], for what x86 raises an exception for.
    fn learns(&self, _word: u32) -> bool {
        false
    }

    /// [`Stub::Op`]: does the instruction `word` on the registers, or the part of it that `number`
    /// stands for. 0 is all of it, and what the runtime asks for after [`Left::Float`] too.
    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32);

    /// [`Stub::Mem`]: does the instruction `word` at [`Cpu::pc`], or the part of it that `number` stands
    /// for, with its accesses through [`Memory::read`] and [`Memory::write`]: each element is one call, in
    /// the architecture's order. 0 is all of it, and what the runtime asks for after
    /// [`AfterFault::ByHand`] too. The PC stays.
    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone>;

    /// What the instruction `word` accesses with the registers in `vcpu`, for a fault whose address the
    /// CPU did not tell ([`Left::Fault`]). A tag is part of the address only where the context has tags
    /// checked. `None`: the instruction accesses nothing, so its unit is wrong.
    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach>;
}
