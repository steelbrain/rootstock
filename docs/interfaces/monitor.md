# 8. Monitor, VM and QEMU: rings, rights and page tables (`monitor`, `mmu`)

**Rings and permissions.** EL0 is ring 3, EL1 is ring 0, in one set of x86 tables per address space, both halves in it. ARM's four access forms are x86's U and W bits exactly.
Execute permission is checked when code is looked up: guest pages are never executable in the x86 tables.

With the ARM MMU on, **a page of the low half with AP[1] = 0** (the kernel's own, or execute-only for programs) is a supervisor page of the x86 tables, but **never in tables in which units do `LDTR`
and `STTR`**: ring 0 would reach it, and so a kernel copy from user memory could read what the program itself may not. So a vCPU's tables of one address space are open or closed:
- They start open. Such pages are mapped like any other, and `Private.low_end` is 0, by which every `LDTR` and `STTR` goes by hand. Firmware, and a kernel that runs in the low half, stay there.
- The first `LDTR` or `STTR` of the low half that is done by hand closes them, for as long as they exist: the monitor takes out what they have of the low half, if any such page is there, and
  `low_end` is 2^47 from then on. An EL1 access to such a page faults now, and the monitor does it through its own walk.
- `low_end` goes with the tables in use: the host sets it at every entry into units. The tables are this vCPU's alone, and it writes them outside of units, so nobody else is told.

**A step is a unit of one instruction**, in a context of its own (`Ctx::SINGLE_STEP`), which a vCPU has only where MDSCR_EL1.SS counts: at EL0, and at EL1 with KDE set and PSTATE.D clear.
- The runtime sees to PSTATE.SS. If it is clear, `Exception::Stepped` comes before anything else. If it is set, the vCPU runs one unit, and the runtime clears it once the instruction is done: before an SVC or HVC is
  told of, as those are done then, and not at all if the instruction has another exception or is to be tried again.
- The vCPU comes back to the runtime behind each. So no exit of such a unit is linked, no lookup table leads to one, and the host does nothing by itself behind what leaves it (`Frame::ALONE`). None is kept in the file.
- Others pay nothing for it: that MDSCR_EL1.SS is set stands in the word that has PSTATE, which `ERET` looks at for IL anyway. An exception leads to EL1 with PSTATE.D set, where steps are off, and leaves the bit in the
  context until `to_step` takes it away: only the runtime runs a vCPU whose context has it.

**Breakpoints and watchpoints in registers are for EL0 alone**, and a vCPU at EL0 has `points` in its context while some are on. Units of that context are made for it, so all others stay as they are. Its way out of
them is as in a step: by the runtime (`Frame::ALONE`), and nothing of them is kept in the file.
- Registers are a vCPU's own, and units are everybody's. So units of that context end in front of each address where **any** vCPU has a breakpoint (`Cache::break_at`), and whoever adds one drops those that go on past it, and
  has the ones refused that are being made. A unit may begin there, but no link and no table leads to it. So each vCPU comes to its own runtime there, and stops if the breakpoint is its own.
- There are six and four, as Apple's CPUs have. x86's four debug registers are used for none of them, so no number is the one from which on they would be missed or slow.
- A debugger writes these registers at each change of thread. The cache hears only of an address that the vCPU's last ones didn't have.
- A page with a watched address is in none of the vCPU's own x86 tables (`Shadow::keep_apart`), for EL1 neither. So each access to it faults and is done by hand, and there EL0's is compared with the addresses, before anything is read
  or written. Other vCPUs have the page as always. It is said again each time that the vCPU comes to EL0, as the tables may be others by then.
- `ERET` pays nothing: the bit in PSTATE's word that says that there are steps says it for these too. An `ERET` that finds it goes by the runtime.

**PAN is SMAP**, and no part of `Ctx`: plain loads and stores are the same code either way.
- `Private.pan` is the truth and AC follows it, but for the stretches below. Every entry into EL1 code sets AC if the field is 0. It also does if the vCPU goes on **where it was**, in the same unit
  after a fault, an interrupt or a stub, and had AC set there (`Frame::OPEN`). Whoever goes on anywhere else, or has written a system register, starts from the field alone.
- An exception to EL1 saves the field into SPSR, then sets it and clears AC when SCTLR_EL1.SPAN is 0. ERET sets both from SPSR.
- `MSR PAN` is an inline `stac` or `clac` and one store to the field.
- **`LDTR` and `STTR` at EL1 have EL0's rights without a walk**: a page of the low half that closed tables have is one that EL0 may read, and AP[2] forbids a write to both levels or to none. So a unit
  does the access with AC set, once it has compared the address with `Private.low_end`, unsigned. An address from there on, and so any of the high half, goes to `Mem(0)`, by hand and with the rights of
  the instruction at `pc`.
- **AC stays set from one of them to the next**: `stac` and `clac` take some 40 cycles together, more than the 64 bytes that a round of a kernel's copy moves. A stretch goes over plain loads and
  stores, arithmetic and branches in the unit, also round a loop, and ends before anything else and at every way out: the field is loaded into `rcx`, and `clac` done unless it is 0 (`jrcxz`). Both ends
  have rows of their own. **PAN holds inside**: a plain access first tests that its address is in the high half, and is done by hand if not, where the host sees to PAN.
- **One test does for what follows it** in the stretch: an access by the same base, from the tested address up to 4 KiB on, as the hole between the halves is larger. The high half has no such hole behind
  it, so there the test fails in the last 4 KiB too. Code behind a test counts on it, so a vCPU whose access failed one goes on through a lookup.
- **A write of TTBR0_EL1 or TTBR1_EL1 may be noted and done later.** Linux writes three for one switch between programs, with an empty table in the middle, and each would cost a way out and
  a CR3. With PAN set, EL1 reaches no page of the low half that programs may reach too. So while the tables in use have no other there, no mapping of the high half is for one ASID
  alone, for code neither, and EL1 has found no code by the tables of the low half, the host sets `Private.may_switch`. Such a unit then stores the register and `Private.switched`, and goes on with the CPU's tables of before.
  **Whatever could reach the low half asks the host first**: `low_end` is 0 from the write on, so the next `LDTR` or `STTR` asks before it goes by hand, and so does `MSR PAN, #0`: if `switched` is set they call `Tables` and begin again. The short ways of `ERET` and of a fault have the host change the tables first;
  everything else is a fault or a stub. An `hvc` that a unit answers ([section 5](translator.md)) asks nobody, no more than an `ISB` does: it reaches no memory. The host changes the tables as soon as `enter` is over, before it does anything else. In the high half nothing has to wait for that: what is mapped there stays until
  a TLBI anyway, and what is not is a fault. The unit writes the register first and `switched` right behind it, so that the host never sees to half of a write that an interrupt stopped.
- Units never write EFLAGS as a whole, so no `popf`: it would carry AC, IF and TF. `sahf` is fine.
- CR0.AM stays 0, as AC in ring 3 would otherwise mean alignment faults.

**Addresses.** Both halves are 47 bits. The ARM system may give its low half 48, as Linux does for its map of physical addresses while it starts: what is mapped from 2^47 up is done by hand. The monitor and all translated code live in one top-level slot (512 GiB) of the high half, chosen where the guest's kernel has none (on a wide machine in a fixed one of the low half), and
position-independent. A guest kernel with 48 bits gets a wide machine, where the VMM can make one, and is refused where not. One with 52 is refused.

**Pages.** Leaf sizes: 16 KiB as four 4 KiB entries written together, a 2 MiB contiguous run or a 32 MiB block as 2 MiB pages.
Each vCPU has x86 tables of its own, a set for each address space (`Key`: the ASID and the low half's table) it ran lately, with one high half for all of its sets.
- **All pages of the high half are global in x86.** Those that ARM calls private go before another ASID is entered. Pages of the low half that ARM calls global are not global in x86: another
  set may hold them, and only the set in use is looked at when one goes.
- A process switch loads CR3; where the CPU has PCID it keeps entries, and the design needs none.
- What a set misses of the `TLBI`s while it is not in use it reads from their log when it is used again. If the log has moved on too far, it starts empty.
- **A `TLBI` by address for one ASID is for the other sets only where one of ARM's tables of the last level was written.** On an ARM CPU it takes global pages from every space, and macOS's libraries are global: as each program ends, a
  `TLBI` over gigabytes names them all, and nothing of them has changed. So a vCPU knows for each 32 MiB of the low half where it has global pages which one table they come from, and the words of its 4 KiB pages as they were before the
  first entry was read (see "Only what was written"). While all vCPUs keep a page and its word is still that one, the others don't hear of the `TLBI`. It is for all as before where two tables have been for the same 32 MiB, where a table is
  not in 16 KiB pages, or beyond 512 times 32 MiB. The words are read behind the `TLBI`, and anew before the others are told.
  macOS writes to these tables all the time, mostly to entries that nobody has yet. So a vCPU also keeps each entry that it has given to some set, and where a word has changed the others hear only of pages whose entry is another one
  now: what ARM's tables still say, an ARM CPU may walk to again right behind the `TLBI`.
  This is about entries of the last level. One from a level above goes for the ASID that is named alone, on an ARM CPU too (Arm's page of the register `TLBI VAE1IS`). So a kernel that takes a table from several programs owes a `TLBI`
  for each of their ASIDs, or one for all, and each set hears of its own. A `TLBI`'s hint of the level is not looked at: all levels go.
- **A `TLBI` for one vCPU** drops what ARM's tables no longer say, and leaves the rest: an ARM CPU may walk them again right behind it. The set in use is compared at once, the others when they are used
  again. macOS does one over the whole shared region at most switches between programs, and as a rule nothing has changed.
- **Only what was written is compared again.** One of ARM's tables of the last level that was found unchanged a few times is read-only in every vCPU's x86 tables, although ARM lets it be written. The first store there faults:
  the vCPU adds to the word of that 4 KiB, which all share, and may write from then on until its own next `TLBI` of all, or until it changes sets or sleeps, if the tables of libraries are waiting for it. A page that is written again each time may be written for longer: for 32 of its `TLBI`s of all, then 64, and so on. Each x86 table remembers which of ARM's it was compared with, and that word: while both are the
  same nothing of it is read. **So whatever of the monitor's writes to the ARM system's memory by hand says so first**: `Shadow::writes`, inside `by_hand_with`. **What a device or the VMM writes is not seen.** A table that is in use is written by
  a CPU alone; what was written before it came into use is no matter. Of ARM's tables above the last level
  the kernel's are read-only in the same way, and a program's are walked each time.

```rust
pub trait Tables { fn read(&self, pa: u64) -> Option<u64>; }                     // ARM page-table words
pub fn walk<T: Tables>(t: &T, r: &Regime, va: u64, user: bool) -> Result<Leaf, Fault>;    // `Leaf::check` says whether an access is allowed
impl Walker<'_, T> { pub fn walk(&mut self, va: u64, user: bool) -> Result<Leaf, Fault>; }    // the same for many addresses in order, with one read each
pub trait Hardware: Tables { /* words that all vCPUs see, a full barrier, this vCPU's TLB and CR3, an interrupt for another vCPU */ }
impl Shadow {                                                                    // one vCPU's tables, for that vCPU alone
    pub fn enter(&mut self, h: &H, r: &Regime, key: Key) -> Result<(), Failed>;  // use the tables of an address space
    pub fn fill(&mut self, h: &H, r: &Regime, va: u64, a: Access, user: bool, pan: bool) -> Result<Filled, Failed>;    // after a fault: mapped, to be done by hand, or ARM's fault
    pub fn by_hand<T>(&mut self, h: &H, access: impl FnOnce(&H) -> T) -> T;      // an access by a walk of its own, which a `dsb` waits for
    pub fn by_hand_with<T>(&mut self, h: &H, access: impl FnOnce(&mut Shadow, &H) -> T) -> T;    // the same for one that may write, which calls
    pub fn writes(&mut self, h: &H, pa: u64);                                    // before it does
    pub fn look<T>(&mut self, h: &H, look: impl FnMut(&H) -> T) -> T;            // what a walk finds, for no access: no `dsb` waits for it, and it may run again
    pub fn has_device(&self, va: u64) -> bool;                                   // whether `fill` has lately found a device's page there, and
    pub fn device(&self, h: &H, r: &Regime, va: u64, (write, user, pan): (bool, bool, bool)) -> Option<&Leaf>;    // in `by_hand_with`: it, if all that the walk read is still so. It must be all that is accessed there
    pub fn low_end(&self) -> u64;                                                // for `Private.low_end`
    pub fn close(&mut self, h: &H);                                              // units do `LDTR` and `STTR` here from now on
    pub fn invalidate(&mut self, h: &H, op: Op);                                 // a TLBI for all vCPUs, finished by
    pub fn finish(&mut self, h: &H, others: u64);                                // the `dsb`, which asks `others` too; `unfinished` says whether one has something to wait for
    pub fn finish_alone(&mut self, h: &H) -> bool;                               // the same if nobody has to be waited for: whether it is done
    pub fn invalidate_here(&mut self, h: &H, r: &Regime, op: Op);                // a TLBI for this vCPU, done at once
    pub fn drop_all(&mut self, h: &H);                                           // TCR, MAIR or SCTLR changed
    pub fn answer(&mut self, h: &H);                                             // what another vCPU's request asks for; right at any other time too
    pub fn sleep(&mut self, h: &H); pub fn wake(&mut self, h: &H);               // in between nobody waits for this vCPU
}
pub fn tlbi(crm: u16, op2: u16, value: u64, r: &Regime) -> Option<(Op, bool)>;   // what a TLBI drops, and whether on all vCPUs
```
