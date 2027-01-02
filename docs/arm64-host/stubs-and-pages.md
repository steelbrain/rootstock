# On an arm64 host: stubs and pages

## 2. Stubs

A stub needs registers, and all 31 are the guest's. So it begins by putting one into TPIDR_EL0, which costs no register to reach, and two more into the vCPU's save area, which `ADRP` finds: each vCPU
has page tables of its own, with its own save area at the same address. The guest's TPIDR_EL0 is therefore kept elsewhere: in TPIDRRO_EL0 while a program runs, so that `MRS Xn, TPIDR_EL0` becomes one
other `MRS`.

```text
        msr   tpidr_el0, x16          save
        adrp  x16, save
        stp   x17, x15, [x16]
    1:  ldaxr x15, [x1]               body: LDADDAL x2, x3, [x1]
        add   x17, x15, x2
        stlxr w16, x17, [x1]
        cbnz  w16, 1b                 commit: the store has been done
        dmb   ish                     acquire and release in one instruction order everything around it; LL/SC alone does not
        mov   x3, x15
        adrp  x16, save               restore
        ldp   x17, x15, [x16]
        mrs   x16, tpidr_el0
        b     back
```

**Exact state.** `Stub::leave` takes the number of a word in a stub and says how to get out of it:
- Before `commit`: nothing of the guest's has changed but the borrowed registers. They are restored, and the PC is the replaced instruction's. A fault can only be here.
- From `commit` on: the rest of the stub must be done. The monitor lets it run to its end from a copy of its own, whose last word is a trap, with interrupts masked. The rest is straight code.

So a stub has all its memory accesses that can fault before `commit`, and changes no guest register, flag or FPSR before it. An interrupt is taken with the PC in a stub only through `leave`. No address
of a stub is ever seen by the guest: `ELR`, `X30` and `ADR` hold guest addresses, as the calls and branches themselves are never moved into a stub.

**Loops.** Where a loop of at most 32 words has a word whose stub borrows registers, its first word leads to a stub that is the whole loop, which borrows them once. The loop's own branches stay inside it, and
those out of it restore first. Each word of such a stub knows the instruction it is for, so an interrupt ends at that instruction's address with its exact registers, and an instruction that has had its effect is
finished alone, not the loop. A dot product runs at the pace of the CPU's own code this way, instead of 57 % of it.

A vCPU may stay in such a stub for as long as the guest's loop runs, without another look at the page it came from. So whoever drops code by `IC`, or by a `TLBI` for all, waits until each vCPU has left guest
code once, if any code has had such a loop.

**Where stubs live.** Within 128 MiB of their page, in regions at which the guest has mapped nothing: a block of 2 MiB if there is one, or else a hole between two mappings of 64 KiB and more. The first pages of a region are each vCPU's own: its save area, one for each level; behind it,
for EL1 alone, the registers of EL1; and room to finish a stub in. Address spaces that have the same place free share a region, and with it the copies that branch there. Where no room is found the word is Trap: slower, and as right.

**macOS's shared library cache** leaves such holes and nothing else. That of macOS 27 has 4.3 GiB of code in pieces of up to 125 MiB. Between two pieces nothing is mapped for 1.1 to 4 MiB, at any multiple of 16 KiB, so no code is more
than 125 MiB from a hole. The mean page of 4 KiB there has 260 bytes of stubs. An hour of macOS runs some 90,000 pages, so if they lay evenly a piece would need 0.7 MiB. The bare program `pieces` has code laid out so, with up to 8,000
pages that run in one piece, and loses nothing by it: a call takes 1.2 µs, as with 256 MiB between the pieces. It took 4.0 µs while a region was a block of 2 MiB at a multiple of 2 MiB (Cortex-A72, monitor of `dist`, 2026-12-28).

All copies and stubs are thrown away when the copies take half of the monitor's memory, or the stubs an eighth. So for that hour of macOS it needs some 800 MiB. A page whose stubs are in a region that is full by now keeps them.

**When the guest maps something there later**, no `TLBI` tells, as nothing was mapped before. So the entries of its page tables that say so are watched: their pages are mapped read-only, and before a write to one
of these entries is done the region is given up for that address space. Its mappings go, and every vCPU has to leave guest code once, so that none is in a stub any more. One that goes on in its stub after a stop there, as for a page of stubs that it has not mapped yet, has not left. The code there gets another region when
it next runs. The place is chosen where not even a table is, so this happens when a process ends and seldom before.

**A kernel's registers** are words in memory, in `state::Private`, whose page EL1's stubs reach. Only what traps here is `el1`'s to do.

| Instruction | What the stub does |
|---|---|
| `MRS` of TPIDR_EL1, ELR, SPSR, ESR, FAR, SCTLR and the others that are a word | `ADRP` and `LDR` with the register that is written anyway |
| `MSR` of those whose write has no further effect | Borrows one register |
| `MRS` and `MSR` of SP_EL0 | First looks at SPSel, as the name is undefined while that is the stack pointer in use |
| `MSR DAIFSet`, `MSR DIT`; `MRS DAIF` | Changes or reads PSTATE's word |
| `MSR DAIFClr`, `MSR DAIF` | Writes PSTATE's word, then looks whether an interrupt waits: if one does, a word that traps asks the monitor (`Way::Asks`) |
| `LDTR`, `STTR` | In the low half the plain instruction, where EL1's tables then have only pages that programs may touch too: what the kernel alone may touch there is done by hand. In the high half it traps. A small loop of them, as a kernel copies to and from programs, is done whole in one stub |
| `DC` by address | Goes through at EL0 as it is |

**The check behind an authentication.** Without FEAT_FPAC a failed `AUT` gives a wrong pointer, and compilers find out by `MOV b, a`, `XPAC b`, `CMP a, b`. No `AUT` fails here, so in just this sequence, on
these registers and with no branch of its page into the middle, `XPAC` is a `NOP`. So a pointer whose upper bits are junk passes the compiler's check, and faults only where it is used: that is the protection that was
given up. Any other `XPAC` is done exactly, tags included.

## 3. Pages

**Two views.** The guest's addresses have 47 bits in each half and the CPU's 48, so everything the guest has mapped can be reached a second time, with bit 47 inverted.

| View | A page that has a copy | Any other page |
|---|---|---|
| The guest's address | The copy: EL0 may run it, nothing else | The page itself, with the guest's rights. It can be run only once it was looked at |
| Bit 47 inverted, only once a stub asks for it | The page itself, to be read, if the guest may | The same, as an instruction that once read a copy reads other pages too |

- **A page runs itself at first**, 4 KiB at a time, after a walk that finds execute permission, if the CPU does each of its words as the guest's would, or traps by itself ([section 4](guest.md)). Its constants are then read
  where they are, and the trapping words done by hand.
- **It gets a copy**, whose words are all vetted, once 16 words have been done by hand that have a stub; at once if one is met that another word does, or if it has a word that the CPU would do otherwise without a trap. A kernel's start
  runs most of its code once, and a copy takes 30 to 60 µs, a word by hand about one.
- **Nobody watches a page that runs itself.** Up to the `IC` a CPU may run old or new code, and the page is looked at again at the `IC`, as with a copy. The words that ARM lets change while others run them, without
  one, are `B`, `BL`, `BRK`, `HVC`, `ISB`, `NOP`, `SMC` and `SVC`: the CPU does all of these right or traps. Two cases are easy to forget:
  - A page that is written through another mapping, or by a device, needs an `IC` all the same before its new code runs. What is known of a page goes by its frame, so an `IC` by any address of it counts.
  - After a write by another vCPU, that vCPU's `IC` is for all: the page goes out of every vCPU's tables before the instruction is done.

  The bare program `recode` tests it, with words that need a copy written over those that don't while three vCPUs run them.
- **A load or store that hits a copy faults.** The monitor does it by hand, in about 1 µs. After 16 such on a page, that page gets a new copy in which its loads that have hit a copy go through the other view, by a stub each
  (`inplace::load_through`). What they read is always the guest's own bytes. Jump tables and constants between functions are reached this way. A store is done by hand each time.
- **Such a stub borrows no register**, as to give one back takes longer than all the rest:

  | Load | Stub |
  |---|---|
  | At a register and a constant | The base register's bit inverted, the load itself, the bit inverted again |
  | At the sum of two registers | The same, after a look whether the sum has the bit from the base: the sum goes into the register that is loaded, whose old value waits in TPIDR_EL0. If not, it is done by hand |
  | The same, where the register that is loaded is one of the two, as with tables of jumps | The sum with its bit inverted goes there, and the load is at that |
  | A literal | The same with the literal's address |
  | Vector registers at a sum, and any of these in the stub of a loop | One register is borrowed |

  Loads based on SP, those that add a register to their base, exclusive ones and atomics have no such stub.
- **A small loop with such a load is done whole**, as one that borrows registers is (section 2): the branches to the stub and back cost more than the stub. That is for programs alone.
- **The ends of the halves.** A base register may be on the other side of address 0, or of an end, than what the load reads. With its bit inverted it then leads into 64 KiB at an end of another half. So the monitor
  maps those in neither view, for data: what is there is done by hand.
- **What it costs.** `signed` of `crates/bare` has two loops that read constants from the page of signed code they are in, 2026-12-26, a Cortex-A72 at 1.8 GHz, `dist`, ns for each constant, with
  `ROOTSTOCK_ONLY=signed` and its test in `monitor-arm64`:

  | | By hand | Through the other view | At EL1, where no loop is whole | The same loop in a page that runs itself |
  |---|---|---|---|---|
  | A checksum by a table | 991 | 4.5 | 6.1 | 4.9 |
  | A hash's rounds | 979 | 3.9 | 5.9 | 3.9 |
- **Where the guest's addresses have 48 bits** in either half there is no other view, and such loads are done by hand. macOS has 47.
- **Changed code is seen by `ic`**, as in rule 8: `IC IVAU` traps, and the copies of that frame go, once they are out of every vCPU's tables.
- **Copies are all vCPUs'**, and the page tables each vCPU's own. A vCPU looks into the guest's tables, and maps or does what it found, with its own tables locked; a `TLBI` for others goes through all of theirs. So
  nothing that was found before a `TLBI` is used behind it.
- **A known difference from an ARM CPU.** A guest that uses one of its addresses with bit 47 inverted should get a translation fault. Where the other view of that page is mapped it can read it, if it may anyway, and
  a load that has such a stub reads the page itself. The other view of a page is made only when a stub asks for it, and only instructions that have hit a copy get such a stub, so nearly all such addresses fault as they should.
- A copy belongs to a frame, an address and a level, as its branches to stubs are relative.

**Levels.** The guest's EL0 and EL1 have a set of tables each per address space, since the CPU sees both as EL0: a program's has only what programs may touch. A switch writes TTBR0 and TTBR1.

**16 KiB pages** are four entries of 4 KiB, as on x86, by the same `mmu`. It needs the entries' form as a parameter.
