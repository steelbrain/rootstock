# 6. What a host gives (`Host`)

The monitor, `run-user` and `run-vm`'s test monitor each implement this, so the loop around units is written once, in `runtime`. It keeps the ARM registers in `Vcpu` whenever it asks the host
something, with `pc` at the instruction in question.

```rust
pub enum Next { Resume, Goto(u64), Leave }   // Resume: after the instruction, or for a fault the same again; Goto: at this ARM address, in the new context
pub enum AfterFault { Next(Next), ByHand }   // ByHand: the runtime has the instruction done through `read` and `write`, and goes on behind it
/// The CPU's registers, raw, as a host's assembly saves and loads them. What they mean is the runtime's to say.
#[repr(C, align(64))] pub struct Frame { pub v: [[u64; 2]; 32], pub gpr: [u64; 16], pub rip: u64, pub eflags: u64, pub mxcsr: u64 }
pub enum Left { Stub(Stub), Back, Fault(Option<Access>), Float, Astray, Interrupted }        // why translated code stopped; None: the CPU told no address
pub struct Access { pub va: u64, pub write: bool }                                      // the first address that failed
/// All that an instruction done by hand needs: `xlate::access` takes it, on an arm64 host too.
pub trait Memory {
    fn read(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64>;         // the error: the first address that failed; then nothing was read
    fn write(&mut self, vcpu: &Vcpu, va: u64, from: &[u8]) -> Result<(), u64>;
    /// One step against other vCPUs: stores the lowest `bytes` of `new` if memory holds those of `old`; what memory held.
    fn exchange(&mut self, vcpu: &Vcpu, va: u64, bytes: usize, old: u128, new: u128) -> Result<u128, Undone>;
}
pub trait Host: Memory {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left;             // loads the frame, runs, saves it again
    fn empty_returns(&self, el1: bool) -> u64;                                          // rsp at the sentinel pair of that level's stack
    fn space(&mut self, vcpu: &Vcpu) -> SpaceId;                                        // whose code the vCPU has found; in EL1 the last one said will do
    /// Walks with execute permission for the current context.
    fn code_page(&mut self, vcpu: &Vcpu, va: u64) -> Result<CodePage, Fault>;
    /// Which of some pages this vCPU's tables lead to now, and let it run: the one that `code_page` has just found, and others of its run (section 7).
    /// Asked while the cache may hold any of its locks, so it takes none that anybody holds who calls the cache, and only where pages have marks. Without them it is left as it is.
    fn look(&mut self, pages: &mut [Asked]);
    /// Copies the words of the page that `code_page` has just found with volatile reads, by its frame: other vCPUs may be writing it, and all that is
    /// made of it, or compared with it, comes from the one copy. Asked only when the cache has no unit there: in a start of Linux, after a third of the walks.
    fn copy_code(&mut self, vcpu: &Vcpu, page: &CodePage, to: &mut [u32; 4096]) -> Result<(), Fault>;
    /// The word at `pc`, if a fetch would find it in the page at `frame` now: for a load or store that its unit has left, as units don't keep their words.
    /// `None`: it would not, or the host doesn't say. Then the page is copied and compared with the unit.
    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32>;
    fn peek(&mut self, vcpu: &Vcpu, va: u64, to: &mut [u8]) -> bool;                    // RAM as the context may read it, for `Peek`; never a device, never a fault
    fn is_shared(&mut self, vcpu: &Vcpu, va: u64) -> bool;                              // whether all programs have the code there: its mapping is global
    fn target(&self, vcpu: &Vcpu, pc: u64) -> u64;                                      // the PC after a jump to `pc`: without a tag
    fn exception(&mut self, vcpu: &mut Vcpu, e: Exception) -> Next;                     // svc, hvc, brk, undefined, eret, no code at pc, unaligned access, the end of a step, a breakpoint
    fn to_step(&mut self, vcpu: &mut Vcpu) -> Option<bool>;                             // PSTATE.SS of a vCPU whose context has `SINGLE_STEP`. None: steps are off where it is now, and the bit is gone
    fn has_stepped(&mut self, vcpu: &mut Vcpu);                                         // clears it
    fn may_stray(&mut self, at: u64) -> bool;                                           // for Left::Astray and any address that no unit has: the program gets an undefined instruction. false: run ends, as for a mistake of ours
    fn breakpoints(&mut self, vcpu: &Vcpu) -> [Option<u64>; 6];                         // of a vCPU whose context has `points`, each time that it comes from the host. The host sees to its watchpoints as well
    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault;   // of the instruction `word`, at `pc`
    fn sys_read(&mut self, vcpu: &mut Vcpu, r: SysReg) -> Option<u64>;                  // None: undefined
    fn sys_write(&mut self, vcpu: &mut Vcpu, r: SysReg, v: u64) -> Option<Next>;
    fn maintain(&mut self, vcpu: &mut Vcpu, word: u32, v: u64) -> Next;                 // tlbi, ic, dc, at
    fn synchronize(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;                      // dsb, isb
    fn wait(&mut self, vcpu: &mut Vcpu, word: u32) -> Next;                             // wfi, wfe, sev, yield
    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next;
    fn breathe(&mut self, vcpu: &mut Vcpu) -> Option<Next>;                             // between two parts of something long that the runtime does: what `interrupted` would say if something has come, else None, and it goes on
    fn is_called(&mut self) -> bool;                                                    // in the middle of such a part: whether `breathe` would say something. If so the part ends there, `breathe` is asked, and the vCPU comes again. No lock is held
    fn call_others(&mut self);                                                          // every other vCPU leaves translated code; does not wait for it
}
pub enum Undone { Fault(Access), Unaligned(Access), Unknown }                           // why an instruction was not done by hand
pub struct CodePage { pub words: usize, pub frame: u64 }                                // words: 4096, or 1024 for a 4 KiB page
```

- **While the host is asked, the vCPU is out of translated code** and holds nothing of the cache, but in `data_fault`, `Exception::Unaligned`, `sys_read`, `sys_write`, `read`, `write` and
  `exchange`, which can go on where they were in the unit. In those it must not call `Cache::quiet` and then say `Resume` or `ByHand`.
- **`code_page` is asked only for code that translated code would not find either.** After a stub, a fault or an interrupt the runtime calls `quiet` if anything was dropped, then looks in the vCPU's
  current lookup table, and enters what is there. So a host that changes what an address means, or may be run, says so (`Cache::unmark` for some addresses, `Cache::forget` for whole spaces or one vCPU) or gives another `space`; the
  walk of the next `code_page` alone does not make it so.
- **Nobody waits for a vCPU that was not asked.** When the cache is full, the pages that came first are dropped (`Cache::make_room`), and their memory is free once every vCPU has been `quiet`. One that loops inside a unit never
  is by itself, so the runtime calls `call_others` first. An interrupt that arrives as `Left::Interrupted` is enough: the runtime of the other then calls `quiet` before it goes on. The host remembers
  one that comes while the vCPU is outside translated code, and lets the next `enter` end with it at once. Whoever waits for memory calls its own `quiet` again and again
  meanwhile, so that waits don't add up, or go in a circle. A vCPU that sleeps in the host is `away`.
- **`enter` may do `Svc` and `Eret` by itself** and stay in translated code, as `exception` and the runtime would: at both stubs every register is where the plan has it, and NZCV is saved. Code of the
  other level may be entered if `Private::ready` has its `Ctx` as it is now, with the fields for floating point, and `returns` is not 0: then the level's lookup table is current and nothing in it or on that return
  stack was dropped before the vCPU was last let go. The host keeps the `rsp` of the level it leaves in that one's `returns`. Where there is no code yet, `enter` ends at the new level with
  `Left::Stub(Lookup)`, or after an `Eret` with `Left::Back`, which the runtime takes for a way back to the middle of a unit ([section 5](translator.md)); the ARM address in `rax`, and that level's `rsp`, or 0 if it is not ready. An interrupt that comes meanwhile must still end `enter` before a unit runs on.
- **The same holds for an access that faults.** `Homes::take` brings the ARM CPU's registers home from the row where the CPU stopped, `data_fault` answers as it does the runtime, and then the vCPU goes on: in the unit, where the
  runtime would, for `Next::Resume`; or at the address of `Next::Goto`, with the registers of `runtime::give`. The vector registers stay in the CPU, so a row that has them elsewhere than the plan is the runtime's. So is every other answer:
  then `enter` ends with the `Left::Fault` that it is, and the runtime begins anew, as nothing has been done.
  **First the host maps the page if the level may use it like that**, without asking which instruction it was, and the vCPU goes on at that same host instruction, whatever its row: as at a miss of the TLB, nothing that translated
  code can see has changed. `LDTR` counts as EL1's own there; where units do it, no page of the low half is mapped that EL0 may not touch (section 8).
- **An interrupt that comes in translated code need not end `enter`** if nobody has asked for the vCPU: no `dsb`, no cache that waits for memory (`call_others`), no VMM. The host does what `interrupted` does, and then the vCPU goes on at the
  vector, or at the start of the row, **never at the host instruction where it was**: that one may be about to go by something that was read before and is otherwise now, as whether an interrupt waits. For that the CPU must have stopped before the
  `commit` of a row, and at its first byte unless it says `enter`; to go to the vector, one that has the vector registers where the plan has them, as for a fault. Anything else ends with `Left::Interrupted`.
  What the row had loaded until then is loaded once more, as after any fault or interrupt ([section 9](rules.md), rule 2). A row that has stored to memory is behind its `commit`, so no store is done twice.
  Loading twice is right for memory, and nothing else can have been: a device's page is in no table of the CPU's, so an access to it has faulted.
  Attending it changes nothing that a unit has asked in an earlier row and still goes by, which is PAN, the context and `low_end`: where an address lies is asked once for all accesses by a base (a build with `checks` ends there if it did).
- **An `Eret` back to where a fault or an interrupt stopped the vCPU** goes on at the start of that row, with all general registers and the flags as the ARM CPU has them then (`Homes::give`) and the vector registers as they are in the CPU, which
  is where the plan has them at an `Eret` too. For that the address and the context are the same, the flags some that the row can have (`has_flags` in `runtime::registers`), and `Cache::again` allows it: it asks what a gate and a lookup table ask, so
  after a drop, a `TLBI` or a switch to other tables the vCPU goes the long way.
  Only the last step is another one than of any `Eret`. Until then all is done that an `ERET` does: the exclusive monitor is open, so a `STXR` there fails; an interrupt that the new masks let in is taken instead; PAN is as SPSR has it. SPSR.IL,
  or a mode that there is no way to, ends `enter`. SPSR.SS counts only while a debugger has something on. Then the `ERET` goes by the runtime, which sets PSTATE.SS, and EL0 is not `ready`. The level is `ready`, with its return stack, or `enter` ends with `Left::Back` as above.
  What else the kernel may have changed without a drop is in the context, so the addresses do not fit then: CPACR_EL1.FPEN, and of FPCR all but what MXCSR has, which follows each write of FPCR and FPSR.
  Interrupts are off from the question to the way in. One that asks for the vCPU in between stops it at the first instruction there, as behind a gate.
- **FPCR and FPSR are the units' and the runtime's**, as `Cpu` and MXCSR hold them: a host is not asked. xlate's units read both and write FPSR; a write that changes FPCR is the runtime's. FPCR.FZ, FPCR.DN and "FZ16 or AHP" are bits of `Ctx`, which the runtime adds to `Private::ctx`; the
  rounding is in MXCSR alone. After a write that changes one of them the vCPU goes on in another unit, with an empty return stack.
- **Accesses by hand.** Some must not be done by the unit: those to a device, and those of EL1 to a page of the low half with AP[1] = 0 once units do `LDTR` there (section 8). Neither is in the CPU's tables then, so both
  arrive as `data_fault`, and the host answers `ByHand`. The runtime then has `Translate::access(0, ...)` do the whole ARM instruction of that row, and goes on at the next row, with the flags
  where that one expects them. **Each element is one call of `read` or `write`**, of 1, 2, 4 or 8 bytes, in the architecture's order: a 4-byte LDR is one read of 4 bytes. An LDP or STP of
  two W registers inside 16 aligned bytes is one call of `read_words` or `write_words`: one step in memory, as FEAT_LSE2 has it, and for a device two accesses of 4 bytes, which only the host can tell apart. Elsewhere it is two calls. 16 bytes at a multiple of 16, of LDP, STP and Q registers, are one call, which a device sees as two of 8; at other addresses they are two calls. In memory, a call whose bytes lie inside
  16 aligned ones is one step for the other vCPUs ([rule 9](rules.md)). A prefetch is none.
  If a call fails, no register has changed, and `data_fault` is asked again, with the first address that failed and `pc` still at the instruction. `Resume` and `ByHand` then mean the same:
  all of it once more, by hand. What it had accessed until then stays accessed, as ARM allows: an access that lies half on a device's page and fails on the other half may reach the device twice.
  An instruction that nobody can do by hand is `Exception::Undefined`, and one that ARM wants aligned is `Exception::Unaligned`; both before any access.
  Every load and store that has code in units can be done by hand, and so can LDTR and STTR at EL1, for which a unit calls `Mem(0)`. So **`read`, `write` and `exchange` have the rights of the
  instruction at `pc`**, as `data_fault` has: LDTR and STTR go as EL0.
  **What this asks of a unit**: an instruction that accesses guest memory is not in code that lies apart from its row, and is the first of its row, if that is a group.
- **Atomics by hand** are `exchange` alone: CAS and STXR one call, the others one after the other until the value they were computed from is there. `bytes` is 1, 2, 4, 8 or 16. For 16, `va` is a
  multiple of 16; for fewer, all of them lie inside 16 aligned ones: for any other address the caller has said `Unaligned` before. It needs the right to write, also where memory holds
  something else than `old`, so that a compare that fails faults like a store. Where there is no such step, as on a device, it is `Unknown`, which nothing was done for.
- **`sys_write` may change what the unit was made for.** If the vCPU's `Ctx` or space is another one after `Resume`, it goes on at the next instruction through a lookup. A host after whose write EL1 may find other code at the same addresses answers
  `Goto` to the next instruction, which leaves the unit as well. Otherwise the vCPU stays in it, with the ARM registers that `Vcpu` then has, as SP may be another one. `MSR` of an immediate comes with a `SysReg` of the word's bits 20 to 5, so with the immediate in CRm, and no value.
- **What EL1's units do themselves**: the registers that are a word (`el1::plain`, which also has the bits whose change is the host's), CurrentEL, SP_EL0, SPSel, DAIF, DIT, PAN, SSBS, and UAO but to set it; and CNTV_CTL_EL0 to read it, where its ISTATUS is known (the timer is off, or its line is high already), and CNTV_TVAL_EL0 to write it,
  where the new deadline isn't before the count from which `el1::timer::allow` lets them: the CPU's timer comes by then in any case, and the host then goes by the registers. Units of EL0 have DIT in `Cpu.dit`. A DC by address,
  other than ZVA, reads a byte there: nothing is to be done about the line, but the address may fault, for which the host finds the DC at `pc`. A write of DAIF that leaves I or F clear asks the
  host if `Private.pending` has `el1::LOOK`, and is the unit's own otherwise. So a host sets that bit before the vCPU goes on in translated code, whenever an interrupt may be waiting, masked or not.
- **The runtime needs no operands of stubs.** It takes the ARM word from the unit: those of `Svc` are for a host that does it by itself, and `SysRead` and `SysWrite` have only the value, in `rax`.
- **A stub other than `Lookup` and `Link` gets the address behind a call that is inside its instruction's row**, before that instruction has changed any ARM register. But for
  `Tables` and `Quick`, which may return (`Stub::is_called`), the stub is not called itself, as the CPU would guess all later returns wrong: the unit calls what is right behind, which the CPU doesn't take for a call, and jumps to the stub. For `SysRead`, `SysWrite`, `Op` and `Mem` the runtime has it
  go on behind that jump, 5 bytes on (`Stub::behind`), and the jump counts as their first change ([rule 2](rules.md)); `Op` and `Mem` leave their results in the ARM registers, in the row's map, and flags in `Cpu.flags`. After all others the vCPU goes on through a lookup, at the next instruction, or behind `Moved` where the branch goes.
- **The host sets `rbp`** in `enter`, as the vCPU has one address for each ring ([rule 11](rules.md)). The runtime leaves it alone.
- An interrupt inside an instruction that must not be started again ([rule 2](rules.md)) is taken after it: the runtime sets the trap flag in `Frame.eflags` and enters again.
- **The trap flag is good for one entry**, and clear in every frame that comes back. The entry ends as `Interrupted` after one host instruction, or as `Fault` or `Stub` if that instruction
  faults or goes to a stub. The stub's own code is never stepped: a host whose trap arrives there clears the flag and lets it finish.
- **A fault without an address.** x86 tells none (#GP) for an address that is not canonical, and for one that is not aligned for `cmpxchg16b` or `vmovdqa`. ARM needs it for FAR_EL1, so the
  runtime asks the translator what the ARM word accesses with the registers from before it (`Translate::reach`). If part of that is not canonical, it is a `data_fault` at the first such address;
  if not, it is `Exception::Unaligned`. So a unit uses an instruction that needs alignment only where ARM does too, or behind a test.
- **An address with a tag** (TCR_EL1.TBI0) is such a one. `data_fault` gets it as it is, tag and all, as FAR_EL1 does. If the page is there the host says `Resume`, and the runtime has the instruction
  done by hand, so `read`, `write` and `exchange` take tags too. The second time at the same word the unit is dropped (`Cache::met`), and the next one takes the tag out;
  the translation file is told that its units of that word are outdated (`Kept::outdate`), and gets the new ones. An access of that one that
  fails is a `data_fault` at the address with its tag. The high half has no tags in macOS (TBI1 is 0); where it has, each access is done by hand.
- **A fault with an address is ARM's, not x86's**: the runtime asks `reach` there too. An atomic faults as a write even where x86 only reads first, and an address below the one ARM has
  (DC ZVA with an address inside its block) becomes that one, and one whose tag the unit took out has it again. What is left to the host is ESR's WnR for an atomic: 0 if the page does not let it read either, else 1. Unaligned atomics arrive with
  `write` false, as ARM has it.
- **Exclusives.** LDXR notes its address and what it read in `Cpu.excl_addr` and `excl_val`; STXR is a compare-and-exchange with that value, and then closes the monitor (`excl_addr` = `u64::MAX`), as
  CLREX does. So no store of another vCPU needs to know of a monitor. If others change the value and change it back in between, that STXR succeeds, where ARM's would fail. Nobody can tell where the vCPU accessed nothing
  else in between: it is as if LDXR came right before STXR, behind all that the others did. Where something was loaded in between it can be a wrong answer: whoever takes the first node off a list loads the node's `next` between the two, and that is out
  of date once others have taken two nodes and put the first one back.
  - **A pair is *strict* if something is left of a load by way of the value**: a load whose address hangs on what LDXR has read, as the `next` of a list's first node does, or a ring's entry whose number LDXR has read. An address
    hangs on it by way of registers, flags, and memory that the pair itself has stored to. Something is left if a register or a flag hangs on such a load as the store comes, whether anybody reads it or not, if it was stored or is the
    address of a store, or if a branch on it had two ways that both lead to a store-exclusive. A pair is strict too if an atomic or a call comes between, and wherever the translator can't follow.
  - **All others go by the value**: those that load at any other address, whatever they do with it, and those that store in between. Compilers make them of a loop that updates a word: for a CPU with LSE they make a load, the
    same work and a compare-and-exchange of the same source, and that goes by the value on every CPU. So do those with a load by way of the value that only decides whether to go on to the store: programs count an object's users so, and
    look at a flag of its class in between. That flag can be out of date then, and so the guard may choose wrongly whether this store is done: "take the last one if there is no next" may take it though there is a next by now.
    [differences.md](../differences.md) has both among the differences from an ARM CPU. A way out of the unit counts as one that leads to no store-exclusive, though one may be behind it: that one is strict, and the one in the unit goes by the
    value. To count it otherwise would make a pair strict or not by where units happen to end.

  For strict pairs, and only for them:
  - **A unit notes that something came between.** At the latest before the STXR it stores a byte into `excl_addr` that makes it no address (`Cpu::BETWEEN`), and so it does before a call or a return and on every other way out
    with a pair open: no unit knows what another one does, so a pair in two units counts as one with something between. The runtime does the same where it lets a vCPU into a unit with the monitor closed, as after an interrupt that the guest
    doesn't see. LDXR writes the address anew. A unit doesn't end inside a pair because another begins there. A page's end can't be helped.
  - **Its STXR is done by hand**, by the way that it takes for another address as well, so the others have the code that they would have without this. It fails unless `Memory::is_kept_alone`: that no other vCPU has stored anything since this vCPU
    was last told that it isn't, which was before this LDXR. Being asked is what has the host keep the others out. So the first try always fails, as ARM lets it, and the program's next one mostly stores.
  - **The monitor keeps the others out** of ARM code and of what is stored by hand (its module `alone`), one vCPU at a time for all addresses. It waits for none that is at a device, as that may take seconds to answer: such an access stores nothing in the ARM system's memory by itself, and whatever the vCPU does behind it begins with a look whether it is to stay out. Whoever waits ends that 100 us after it began, or as soon as the host has put that vCPU off its CPU, as the program may never try again, and half of
    that is what the others have to come out. **Where they come out later, the next one has twice the time for that**, up to 6.4 ms: a host that is a virtual machine itself may take longer than 50 us for every interrupt to a vCPU,
    and then no try would ever be long enough. What was enough stays, for the whole machine, and is halved once a quarter of it would do. The time for which the vCPU that waits had no CPU itself doesn't count. A monitor that takes a machine over begins with 50 us again.
    Where nothing came of it, it has cost some of what all programs have together, by its length: three of the short ones in a row at most, and then one in 4 ms. So the others lose no more than a
    twentieth of any 10 ms to tries that come to nothing. A vCPU that never comes out costs them 25 ms in the first second and 1.3 % behind that. While there is nothing left, such an STXR only fails. A try that gets done costs nothing. So two such vCPUs don't stop each other, and each program gets through in the end, but for one
    whose try takes longer than some 50 us or has an exception in it each time: ERET opens the monitor on ARM's CPUs too, and ARM promises progress only to pairs without another access. A host without other vCPUs says true at once. So does one
    that can't keep others out, and there such an STXR still succeeds if the value came back.
  - **An arm64 host has none of this**: the guest's pairs run as they are, and the CPU's own monitor sees every store. But for a pair at an address that is no multiple of its size, which is done by hand: there the value alone decides.

  What a host does for it:
  - **ERET sets `excl_addr` to `u64::MAX`**, as ARM's clears the monitor. Without it a thread that comes back between its LDXR and its STXR could succeed by the value that another thread read.
    Taking an exception or an interrupt changes nothing, and neither does an interrupt that the guest does not see.
  - **WFE returns soon by itself.** ARM wakes it when another CPU writes to the address of the last LDXR, and kernels wait for a lock that way. Here nothing tells:
    the monitor compares what is at `excl_addr` with `excl_val` until it differs, a vCPU does SEV or a microsecond is over. Then it lets another vCPU run that has no CPU.
- **Floating-point exceptions (#XM) are how x86 says that ARM's answer is another one.** MXCSR leaves unmasked what leads there: an invalid operation, as the NaN it makes differs in sign and the
  one it takes over may be the other operand's; and with FPCR.FZ set also denormal operands, underflow and a division by zero, as x86's own modes for denormal numbers tell of them otherwise. The CPU does
  not do such an instruction, and the host says `Left::Float` with `rip` at it. The runtime then has `Translate::operate(0, ...)` do the ARM instruction of that row, forgets MXCSR's flags for
  what is not masked, and goes on at the next row, with the flags where that one expects them. So ordinary numbers cost no check, and EFLAGS stay.
  Once FPSR has told of a denormal operand and of an inexact result (IDC and IXC), there is nothing more to tell until a program clears those bits, and x86's mode for operands (DAZ) is on; the same
  with an underflow and an inexact result (UFC and IXC) and the mode for results (FTZ). Either takes IXC, as x86 notes that before it traps for an underflow. So MXCSR goes by FPCR and FPSR: the runtime makes it anew whenever it loads the registers, also behind its own write of FPSR, and
  a unit's `MSR FPSR` goes to the runtime if a mode is on. x86 rounds before it looks whether a result is denormal, in its mode too, so with FZ units test for the least normal number either way.
  **What this asks of a host**: CR4.OSXMMEXCPT set, or `SIGFPE` taken; nothing else, as the frame has `mxcsr`. Ring 0 code raises #XM as well as ring 3's.
  **What it asks of a unit**: an instruction that may raise one is not in code that lies apart from its row, and comes before any change of an ARM register. Nor is it behind the first
  instruction that overwrites EFLAGS, if NZCV is there alone and somebody still needs it. Debug builds look at this in every instruction that they translate.
  `Runtime::float_traps` counts them, each a few hundred nanoseconds. One kind is common enough to be tested for instead: a number that no integer of the size is near enough to, which
  JavaScript engines convert, or round by FRINT32Z, to see if it is an integer. The translator does that off the main way. Not for vectors: a start of macOS has fewer
  than a hundred thousand of both, and the test costs half as much again as the conversion. What is invalid in FADD, FSUB, FMUL, FDIV, FABD, FNMUL, FRECPS and FRSQRTS,
  FSQRT of a number below zero, which a compiler makes of `sqrt(d > 0 ? d : 0)`, and a NaN in FCMPE, FMAX, FMIN, FMADD, FMLA and their kind are common in few places: where one has raised an exception 100 times (`Translate::learns`), its word goes into `tagged`, and a unit made from then on does it without.
  Each address has a count of its own, so any number of such places by turns learn, and those of the same page that are half as far do so along with it. After 200, 400 and so on its unit is made again once more, as one from before may have the place too.
- The first form leaves translated code for each stub, saving every register. Shorter ways for the frequent ones come once they are measured.
