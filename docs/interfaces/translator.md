# 5. Translator (`xlate`)

```rust
pub struct Request<'a> {
    pub words: &'a [u32],     // the ARM page (or a function that spans pages, when translating ahead of time)
    pub entry: u32,           // index to start from
    pub ctx: Ctx,
    pub tagged: &'a [u16],    // words that have met addresses with a tag, or zeros and infinities that x86 has another answer to
    pub ends: &'a Words,      // words of the page, a bit each, that its units are entered at already
    pub splits: &'a Words,    // words that end a unit wherever they are, and however it is entered: a debugger has a breakpoint there
    pub plan: &'a Plan,
    pub limit: u32,           // ARM instructions at most
}
pub trait Peek {                                                      // guest memory so many bytes from words[0]
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool;               // false: it can't be read
    fn pointer(&mut self, at: i64) -> Option<i64>;                    // where the pointer there leads, from words[0] on too
}
pub fn translate(r: &Request, peek: &mut dyn Peek, out: &mut Unit);   // an unknown word becomes Stub::Undefined

/// What a translation depends on beyond the bytes. A new dependency is a new bit here, never an assumption.
#[repr(transparent)] pub struct Ctx(pub u32);  // el1, fp_trapped, tbi (TCR_EL1.TBI0: data addresses of the low half have a tag), SINGLE_STEP, points (some breakpoint or watchpoint in registers is on for EL0), three of FPCR, wxn (SCTLR_EL1.WXN: which code may run), page size, the guest's feature set number

pub struct Unit {
    pub code: Vec<u8>,
    pub used: Vec<Range<u32>>,        // the words read: what must not change
    pub entries: Vec<EntryPoint>,     // { word: u32, host: u32 }, each entered in the plan with flags Saved
    pub side: Vec<Row>,               // sorted by host offset
    pub maps: Vec<RegisterMap>,       // the register maps that rows name, beside the plan
    pub exits: Vec<Exit>,             // { host: u32, target: i64 }: direct branches that leave, a `jmp`, `call` or conditional jump by 4 bytes each, patchable: host is the opcode's last byte, and host + 1 is 4-aligned
    pub relocs: Vec<Reloc>,
    pub low: Vec<Low>,                // { first: u32, last: u32, register: u8, from_64: bool }: the zeros that a vCPU must have to go on at the rows that begin from first to last
}
pub enum Reloc { GuestPc { at: u32, add: i64 }, Stub { at: u32, id: Stub }, Known { at: u32, id: u32 }, Site { at: u32 } }
```

- **A unit has no address in it but by a relocation.** The same bytes serve every slide, every process and the file.
- **What `peek` gives is a hint.** It is for the tables of a compiler's switches, whose cases then are in one unit, and for the pointers through which one library calls another. Memory may be another one a
  moment later, or in another program that runs the unit, so a unit is right whatever `peek` said: a branch compares the address it computed with those it knows, and looks up any other. What was peeked is no
  part of `used`. False for what would fault, for devices, and where there is no memory behind the words, as ahead of time.
- **A stub between libraries goes straight to where its pointer led.** Behind ADRP, perhaps ADD, and LDR, the unit compares the pointer with the one that was there when the unit was made, and leaves by a branch
  out like any other if it is the same. The unit holds how far the pointer leads from its own place, so it is good where both have moved together.
  macOS puts each program at another place in every start, some 2.3 GiB from its libraries, so there they have not: the file's unit would be wrong, and all of its page would go with it. So over 2 GiB `pointer`
  says how far it is only for code that all programs have (`Host::is_shared`), which is as far from other such code in each start, and else `AWAY`, where no branch goes. The unit then jumps by the lookup.
  Many a pointer leads to a function that puts another in its place at the first call, which is when the unit is made. And often it can't be read then, as its page comes in with this very load. So with another
  pointer, or with any if the unit knows none, the unit asks the runtime (`Moved`). That has it made again with the pointer as it is then: a unit that knew another one at the second time, as it may be the last, and one that knew none at the first, and
  at once: a later start with the translation file would find it there, and drop its whole page for it. The BR's word is in `tagged` from then on, in any
  context, and a unit made with it there never asks: another pointer costs it a lookup, so programs that differ can't have it made in turns.
- **At EL1 the cache remembers where BLR and BR go**, as ring 0 may not go by the CPU's guess: where the host has automatic IBRS, a jump to an address in a register waits for it, some 25 cycles, however often it
  went there before. A comparison and a direct jump do go by the CPU's prediction. So the jump to `Lookup` of such a branch is behind a `jmp` or `call` of its own with an aligned displacement (`Reloc::Site`), with the address in `rax`, `rcx`
  free, and all else as at an exit. The cache may lead that to a comparison with an address and a jump to its code first ([section 7](cache.md)). In ring 3 nothing is held back, and a unit of EL0 has no such place.
- **`tagged` is a hint too**: words of the page, in order, that have met addresses with a tag in the top byte. x86 has no page for these, so each such access is done by hand, which takes microseconds.
  In a context with `tbi`, a unit takes the tag out before the accesses at these words, and before any other from the same base register. As most pointers have no tag, the others pay nothing.
  Such a unit is right for an address without a tag as well, so `tagged` is part of no key, and nobody has to know which of the two a unit is. An address of the high half stays as it is, and what is
  written back or noted as an exclusive's address has the tag. In a wide machine `tagged` also has the words of the kernel that have met an address in the last part of its half, which their units can lead elsewhere (section 8).
- **All 80 rounds of SHA-512 on a block are one instruction** where a function has them in a row, some 480 words: `vector/rounds.rs` finds them by following what each half of a register is, a word of the hash or a part of its state, so
  neither a name nor the choice of registers matters. They count as one towards `limit` too. Each constant is loaded once, in order, and no register changes before the last round, so an interrupt has them start again,
  0.2 us at most. A fault that the host mends does the same. For one that the guest is to hear of, or a device's, the first of them goes into `tagged`, and a unit made with a word of theirs there has them one by one:
  then the load that it belongs to faults, with the state before it. Only if the page goes between the host's look (`peek`) and its answer does the guest hear of the fault at the first of them, with the state before that.
- **A unit ends where another of its page begins.** `ends` has all words at which units of the page are entered already, those in the translation file among them, and the unit goes only as far as the first of them on each
  way: code that several ways lead to is translated for one of them. So nothing is walked or translated in vain. That holds in a loop too: whoever began in the middle of
  it has all of it, and is gone on in by whoever comes from outside. A unit made earlier
  stays as it is when a later one begins in the middle of it, so both have the words from there to the next entry. `ends` is part of no key: the way on is an exit like any other, so a unit is right whatever `ends` said.
- **A vCPU that comes back to the middle of a unit goes on in that unit**, at a row that says it may be entered (`enter`, below). An interrupt or a fault can stop it at any instruction, and the way back is a jump there that no code
  has. The unit need not be the one that it left, nor the vCPU the same: `Cache::find_back` asks what `find` asks, and gives the last entries before the word, and `Cache::row_near` looks for it behind these, then among all rows of their units,
  both without the lock. A vCPU remembers some of these places with where the registers are there, and the row that an interrupt or a fault has just stopped it at (`Cache::left_at`), and goes there without a walk, as by a lookup table (`Cache::again`). No table or link ever leads to such a place, as the registers are not where units meet.
  Where there is no such row, or a vCPU has come back 16 times from something else than an interrupt, it gets a unit that begins there. Interrupts give it none, however many: a loop would be worse code in that one, and the vCPU stays in it. If the word before goes on to this one (`Translate::goes_on`), that is in the cache like any other, but not in the translation file or at hand: the next interrupt is at another place. And it has
  nothing of what is in front of its first word: a loop around that would be entered in the middle, with its flags saved there in each round, and the vCPU would stay in it. So the way back to the loop's head leads to another unit. That is so behind each floating-point
  exception from the 16th one on, or from the first if the code behind counts on it that there was none. Where a word is in `tagged`, so that nobody goes on behind it any more, the word behind it is not in `ends`.
- **A unit reads words of one 16 KiB page only**, when made at run time. Ahead of time it may span pages; then its key holds all of them.
- **Signing a pointer gives the pointer, and checking one gives it back, always.** Speed is worth more here than the protection. The guest still sees pointer authentication in its identity
  registers, as arm64e code asks for it. PACGA gives a cheap mix of its operands: the same for the same ones, and otherwise different, as those who compare its results expect. The key is left out, as ring 3 has no address for it.
  XPACI and XPACD take away what a CPU does where TCR_EL1.TBI1 is 0, as macOS has it.
  Under QEMU, macOS 26 starts to its desktop and runs Safari with plain signatures; PACGA was Arm's own there.
- **A direct branch out of a unit is linked itself**: the cache writes the displacement of the `call` that a BL is, of the `jcc` that a conditional branch is, or of the `jmp`. The way out is then no jump longer than on an ARM CPU,
  and no line of code is fetched for it. That took 4 to 7 % of the cycles off tcc and python on a Zen 4, and 2 to 3 % off tcc on a Core Ultra 9.
  A `jcc` is one only if nothing is left to do on the way: every register is where the plan has it, NZCV is saved, the pages of programs aren't open to EL1, and no load-exclusive waits for its store. Otherwise it leads to a
  piece behind the unit's main way that does this and ends with a `jmp` of its own, and that is linked. In front of a BL all of it is done in any case. The displacement is aligned to 4 bytes, by prefixes that do nothing.
- **An exit is known by the place of its stub**, which the cache writes behind the unit's code: `call Link` and 12 bytes of data, which are the word it goes to, how far in front of them the displacement is that is to be written, and the
  number of its link. Only an exit that is linked has a record elsewhere, of 16 bytes, for the list of those that lead to one unit.
- **A unit changes no guest-visible state it did not get from the ARM code**, and calls nothing but stubs.

```rust
/// One ARM instruction's (or fused group's) host range. Rule 1 of section 9 is written in these.
pub struct Row { pub host: u32, pub word: u32, pub len: u8, pub flags: FlagsAt, pub map: MapId, pub commit: u16, pub enter: bool }
pub fn locate(side: &[Row], host: u32) -> Option<&Row>;
```

**`enter` says that a vCPU may go on at the row's start whatever it did before**, with the registers where the row's map has them and NZCV where `flags` says. Every register is in its place in the vCPU as well then, which the runtime has filled: the code may count on that until it changes the register, as on what it has stored there itself. So the code from there on counts on nothing but the ARM CPU's state:
in between a debugger may have written registers, or a signal's handler have been left. False is always right, and is what a row says unless its emitter knows better. It is false where a later row of the unit counts on something that
an earlier instruction left: a vector register's lanes known to be no NaN, a scratch register that still holds a value, flags that are in EFLAGS as well as in memory, the sum that a switch's index comes from, an ISB
that has done the next one's work. It is false also for whatever is no start of an ARM instruction on the unit's main way, and while the pages of programs are open to EL1.

**`Unit.low` says what a vCPU must have to go on at some of these rows**: zeros in the upper bits of a vector register, from 32 or 64 on. ARM clears them with each scalar result, and x86 takes them from the first source. So a sum that goes round in a loop
needs an instruction that clears them in the very chain that the loop waits for, unless they are known to be zero where the loop begins, which they are if every way there leaves them so. The unit's own code sees to that: nothing is known
where it is entered by a link, a table or a return, nor behind a call, and what comes in there with a full upper half meets the instruction that clears it. A place that the code counts on it from is no entry. But whoever goes on in the middle came none of these ways. So who takes a vCPU there
looks at these registers as they are now, as it looks at NZCV, and if one has something there the vCPU goes on in other code. Whoever only goes back to the row that it was at, with no register changed, needs no look.
What is known where a loop begins is asked at all rows of the unit. Behind an instruction that leaves the zeros itself, as each load of a number does, they are asked from its own row to the last one that counts on them in the same straight run.
The state is ARM's at every row all the same: an exception in the loop shows the upper halves that the instructions gave.

**Stubs**: where translated code asks the runtime. `call` with `rax`, `rcx`, `rdx` as arguments and results; every other register is kept unless the table says otherwise.

| Stub | Meaning |
|---|---|
| `Lookup` | `rax` = ARM address: find or make code, jump there. The host looks into the level's lookup table first, for all units, which changes `rcx`, `rdx`, `xmm0` and the flags; the monitor then into EL0's second one. EL0's BR does the same in its unit, so that each has a jump of its own for the CPU to guess |
| `Walk` | The same behind a gate that was shut (section 7): the runtime does not ask the lookup table, which led there or has nothing better. No unit names it. In the monitor a shut gate comes here by code that asks the table first (`way::shut`), and goes on by itself if the entry's gate is open |
| `Link` | A direct branch not yet linked: the address behind the call is its `ExitId` |
| `Site` | The branch at a `Reloc::Site`, which goes to the ARM address in `rax`: as `Lookup`, but the cache may remember the address there. The address behind the call is its `SiteId`. No unit names it |
| `Svc`, `Hvc`, `Brk`, `Undefined`, `Eret` | Exceptions, with exact state. At `Svc` and `Eret` all registers are where the plan has them and NZCV is saved, and at `Svc` `rax` is the ARM address behind it and `edx` its immediate: enough to go on in another unit without a look at this one |
| `Hvc` in EL1 | Only for what the unit does not answer itself: `hvc #0` with one of `el1::psci::OFTEN` in W0, by which macOS sets keys at each switch between programs, is X0 = 0 and nothing else, as nothing here has a key |
| `FloatTrapped` | The same, for every instruction with a V register and MRS and MSR of FPCR and FPSR, in a unit whose `Ctx` has `fp_trapped`: CPACR_EL1.FPEN |
| `SysRead`, `SysWrite` | A system register that is more than a word of `Vcpu`; also FPSR, a write of FPCR, and `MSR` of an immediate |
| `Quick` | `ICC_IAR0`, `ICC_IAR1`, `ICC_EOIR0`, `ICC_EOIR1` and `ICC_SGI1R`, which each interrupt of a kernel takes several of. `ecx` has the register's number, bits 20 to 5 of the word. The host may do it and return, with the value in `rax` and every register but the scratch ones kept; then `Private.pending` has `el1::LOOK` if an interrupt waits behind it, and an SGI is as much behind the vCPU's earlier stores as by the long way. If not, it has changed nothing, and the runtime takes it for `SysRead` or `SysWrite`. Also a write of `CNTV_TVAL` that the unit does not do itself. Also a `TLBI` by address for all vCPUs (`el1::is_quick_tlbi`), whose bits are the operation and `unit::QUICK_SYS`: the host may do it there if no code is at its addresses (`Cache::has_none_at`), as the unit goes on right behind it. If it has done it only in part, or an interrupt came meanwhile, the runtime takes it for `Tlbi` and has all of it done again, which changes nothing more |
| `Tlbi`, `Ic`, `Dc`, `At` | Maintenance |
| `DsbIsh` | Where queued maintenance must be finished: if `Shown.unfinished` says so; `DMB` is emitted inline, and `ISB` is nothing ([rule 7](rules.md)) |
| `Wfi`, `Wfe`, `Sev`, `Yield` | Waiting |
| `Moved` | `rax` = ARM address that a branch goes to, by a pointer that led elsewhere when the unit was made, with `rdx` = 0. Or that couldn't be read then: `rdx` = one more than the word that the unit is to be made from again, now |
| `Tables` | Nothing but that the host follows the page tables, as it does whenever a unit has been left ([section 8](monitor.md)). The instruction that found `Private.switched` set begins again behind it |
| `Op(n)` | A rare operation done in Rust: `fn(&mut Cpu, word: u32)`, no memory access. `n` is below 1024; `Op(0)` is all that the instruction does |
| `Mem(n)` | A rare memory form: does its accesses through `Memory::read`/`write`. `n` is below 1024; `Mem(0)` is all that the instruction does |

## What a unit may rely on

A unit runs again and again, in later starts and other programs, after everything that it was made by may have changed. **So whatever its code relies on is compared, by the cache or by the code itself.** Whoever adds a
read to the translator adds it here, with what compares it. There are three kinds:

- **Its own words**: in `Unit.used`, which the cache compares. A word that was only looked at belongs there too, if the code would be wrong with another one.
- **What the code tests each time that it gets there**, with a way out for any other answer.
- **What only gives the unit its form**: how far it goes, what stands next to what. The code is right whatever the answer was, so nothing compares it. A test shows that, by changing what was read: `tables` in `crates/bare` does for the first three below.

| what is looked at beside `Unit.used` | what for | what compares it |
|---|---|---|
| the word behind a call | whether the unit goes on there | nothing: form only. A return goes where its address says |
| a switch's words before the branch, its table, and the word before each case | which cases are in the unit | the branch tests the address that it computed, and looks up one that it doesn't know. The cases' own words are in `used` |
| the pointer of a stub between libraries | the way out behind it | the code compares the pointer that it loaded |
| `tagged`, `ends`, `splits` | where a tag is taken off, where the unit ends | nothing: form only |
| whether a load of SHA-512's rounds could fault | the rounds as one instruction | the load itself, which faults if it can't be done |
| `Ctx`, the page size, what the CPU can do | the code | they are part of the key, and of the number that the translation file is for |

What a register holds is never known when a unit is made: it begins with none. Whether data may be read or written is up to the MMU, at each access.
