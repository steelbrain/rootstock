# On an arm64 host

How arm64e code, and an ARM system made for Apple's CPUs, runs on an arm64 CPU that lacks what it uses: pointer authentication, LSE atomics, RCpc loads, half precision, AES and SHA, PAN, pages of
16 KiB. The least CPU we serve is ARMv8.0 with CRC32, such as a Cortex-A72. [interfaces.md](interfaces.md) is about x86-64 hosts; its sections 8 and 9 hold here too where this page says nothing else.

## 1. The decision: in place

**Guest code runs on the CPU as it is**, with every register, the PC and SP where the guest has them. Only the words this CPU cannot do, or would do otherwise, are replaced, in a copy of the page that
is mapped at the guest's own address. The guest never sees the copy. The other way, units with links and lookups as on x86, would need the same replacements and pay for branches, calls, returns and
two or three registers besides. It stays in reserve for what this way can't do; so far that is nothing.

A replaced word has one of four fates (crate `inplace`):

| Fate | For | Price on a Cortex-A72 |
|---|---|---|
| **Same** | All that the CPU does as the guest's CPU would. A list says which words these are; a word on no list is Trap | 0 |
| **Word**: one other word | `RETAA` is `RET`, `BLRAAZ` is `BLR`, `LDRAA` is `LDR`, `LDAPR` is `LDAR`; `PACIA`, `AUTDA` and their like are `NOP` | 0; `LDAR` 5 |
| **Stub**: a branch to some words nearby, which end in a branch back | LSE atomics, `LDAPUR`, `XPACD`, DotProd, `EOR3`, the guest kernel's system registers | 4 for the two branches, and for `XPACD` altogether; 6 to 11 more where registers must be freed |
| **Trap**: an undefined word, done by the monitor | What is rare, long or not known here, and any stub that finds no room within 128 MiB | 137 at the least, 220 with all general registers saved |

Signing gives the plain pointer and checking never fails, as on x86. `PACGA` gives a cheap mix of its operands.

### Why the guest's kernel runs at EL0 too

- **Only EL0 can have pages that run and can't be read.** ARMv8.0 lets EL1 read whatever it runs. So a kernel at EL1 would read replaced words where it keeps constants and jump tables between its
  functions, and no scan can tell those from instructions. At EL0 each read of a copy faults, and is given the true bytes (section 3). Tried on the CPU: such a page runs, and a load from it faults.
- **It is not slower.** Masking and unmasking interrupts at EL1 takes 78 cycles on this CPU. A stub that reads its
  value from memory takes 4, and one that sets the mask in memory and looks for waiting interrupts about 20.
- The monitor's own memory is EL1's alone, so neither a program nor the guest's kernel can reach it, but for the page with the kernel's own registers. On x86 the kernel can reach all of it.

### What was measured

Cycles on a Cortex-A72 at 1.8 GHz, the loop taken off, 2026-12-26. The first table in a process, the second in a KVM virtual machine. Independent iterations overlap, so small figures are lower bounds.

| In a process | |
|---|---|
| Branch to a stub and back | 4 |
| Call and `RET`; the same with `BR X30` | 4; 4 |
| Atomic add as LL/SC with acquire and release, registers free | 30 |
| The same in a stub, registers free | 30 |
| The same in a stub, one register put into TPIDR_EL0 and one into memory | 36 |
| The same, and TPIDR_EL0 restored for the guest | 41 |
| `LDAR`; `LDR` and `DMB ISHLD` | 5; 3 |
| A register to TPIDR_EL0 and back | 12 |
| Load through the other view, in a stub (section 3): with a constant, a table of jumps, a literal; by a borrowed register | 0 to 1; 6 |
| Read or write of FPSR | 30 for both |
| SIGILL and return | 6460 |

| In a virtual machine | |
|---|---|
| EL0 to EL1 and back, by `SVC`; by an undefined word | 142; 137 |
| The same with all general registers saved and loaded | 221 |
| Both TTBRs written on the way | 54 more |
| A load that faults, and return | 472 |
| `MSR DAIFSet` and `DAIFClr`; `SPSel` there and back | 78; 78 |
| `TLBI` of one page with its `DSB` and `ISB` | 577 |
| Call to KVM; device read in QEMU | 3390; 13630 |

### How fast it is

Everything in one run on the Cortex-A72 at 1.8 GHz, 2026-12-28: a Linux with 4 KiB pages, one vCPU, with the monitor of the `dist` profile and in an ordinary virtual machine of KVM with the same kernel and image. The best of
three rounds by the clock. All outputs are the same. *Signed* has no form that this CPU could run by itself: built for `armv8.4-a`, with LSE atomics and signed returns, and in the last four rows for `apple-m1` and `aarch64-linux-pauthtest`, whose
calls, returns and tables of functions are all signed, as arm64e has them. The two on its left are the same sources for `cortex-a72`, by the same compiler: gcc 13, and clang 23 in the last four rows. Speed is that of the signed program beside the ordinary machine's.

| | Ordinary | Monitor | Monitor, signed | Speed |
|---|---|---|---|---|
| sha256 | 1.67 s | 1.71 s | 1.71 s | 98 % |
| lua | 4.18 s | 4.40 s | 4.45 s | 94 % |
| sqlite | 5.00 s | 5.44 s | 5.50 s | 91 % |
| tcc | 1.91 s | 2.13 s | 2.18 s | 88 % |
| python | 2.84 s | 3.22 s | 3.19 s | 89 % |
| gzip | 2.70 s | 2.74 s | 2.69 s | 100 % |
| `find`, five times over 20,000 files, by name and size | 0.37 s | 0.56 s | 0.56 s | 66 % |
| A pipe between three programs, 100 MB by 512 bytes | 1.29 s | 2.15 s | 2.10 s | 61 % |
| The same, 400 MB by 4 KiB | 4.07 s | 6.09 s | 6.08 s | 67 % |
| 1,000 programs started and ended | 0.34 s | 1.11 s | 1.13 s | 30 % |
| `getpid` | 0.29 µs | 0.97 µs | | 30 % |
| `read` of 1 byte of /dev/zero | 0.32 µs | 0.99 µs | | 33 % |
| The same of 4 KiB | 0.91 µs | 2.15 µs | | 42 % |
| **Every pointer signed** (arm64e) | | | | |
| sha256 | 1.67 s | 1.71 s | 1.71 s | 98 % |
| lua | 3.94 s | 4.74 s | 4.95 s | 80 % |
| sqlite | 5.43 s | 5.85 s | 5.91 s | 92 % |
| tcc | 2.03 s | 2.23 s | 2.30 s | 88 % |

So a signed program does as well as a plain one. What is lost depends on how often a program goes to the kernel:

- **Next to nothing where it computes**: sha256 and gzip.
- **A tenth or so where it asks for memory**: each new page takes two faults of the system's, two of ours to map what it did, and a `TLBI`. The lua of the last rows, with musl's allocator, takes about 60,000 of them, which is where its fifth goes.
- **A third where it lives on system calls**, each of which is two exceptions that go by the monitor (section 6), and two thirds of the time where it does nothing but start programs.

Of what every pointer signed costs, 1.4 % are the instructions that signing adds: the same programs with each signed instruction replaced in the file, in the ordinary machine, 2026-12-26.

An ordinary machine can't have pages of 16 KiB on this CPU, so there is nothing to put beside those. With them a program asks for a quarter as many (section 8).

### A host with FEAT_PAuth

On a CPU that can sign, ARMv8.3 and later, nothing has to change for a right result: the same words are replaced and no signature is ever made. This is from the architecture's text, as there was no such machine to try it on.

But most of the rewriting could go. macOS 27's shared library cache has 1.12 million pages of 4 KiB with code. 91 % of them have a word that is replaced for ARMv8.0, 27 % one that has nothing to do with signatures, and 17 % one that
ARMv8.3 lacks. All others would run themselves, without a copy, its stubs and loads by the other view. What stays: the kernel's system instructions, as it runs at EL0; the stores of pairs in one step (section 4) below ARMv8.4; and Apple's own
instructions and registers.

To leave signatures to such a CPU, `inplace` has to ask it what it has, and four things are missing:
- **The keys in the CPU's registers.** Today they are words in memory that nothing reads. ARM has one set for EL0 and EL1, and here the guest's kernel and its programs both run at EL0. Apple's CPUs have programs' keys apart from the
  kernel's, and macOS in a virtual machine says by `HVC` what they differ by (`el1`'s `psci.rs`). So the monitor would load the keys on each way from a program to the kernel and back, all of which come by it already, and set
  SCTLR_EL1's four bits as the guest has them: programs built without signatures run with these off.
- **The place of a signature** in a pointer, which TCR_EL1's sizes and its rules for the top byte give. The monitor's own have to be the guest's.
- **What is done by hand** has to sign and check by the CPU's instructions, with the same keys.
- **A check that fails** has to end as the guest's identity registers say: in a wrong pointer, or with FEAT_FPAC in an exception.

The signatures need not be Apple's, as the loader and the kernel make them all on the machine itself. A machine's saved state has them in its memory, though, so it could go on only on a CPU that makes the same ones.

The bare program `keys` is the test for the first of these: where signatures are checked, a program's or the kernel's key that isn't changed ends it. It doesn't switch the keys off for a program, nor set them by `HVC`.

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

- **A page runs itself at first**, 4 KiB at a time, after a walk that finds execute permission, if the CPU does each of its words as the guest's would, or traps by itself (section 4). Its constants are then read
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

## 4. What the guest sees

`el1`'s identity, without what this host can't keep:

| Not offered | Why |
|---|---|
| PAN, UAO | Each switch would be a change of tables, about 200 cycles, twice for each copy between kernel and program. Whoever starts the monitor can ask for them, as the tests do |
| LSE2 | ARMv8.0 does not promise that a pair of X registers is stored at once at a multiple of 16, and a Cortex-A72 doesn't. Whoever starts the monitor can ask for it, as macOS counts on it: *16 bytes at once*, below |
| AES, PMULL, SHA | Each instruction would be a trap, and the code that programs have for CPUs without them is far faster. Some look by trying one, so they are undefined too. `EOR3`, `BCAX`, `RAX1` and `XAR` are not announced and yet done, by stubs: compilers write them by themselves for Apple's CPUs |

Everything else that Apple's CPUs have and `el1` offers is there, by one of the four fates.

`IC IVAU` traps and drops a whole page of a copy, so CTR_EL0 says that one is for 2 KiB, the most there can be: a kernel then needs 2 for a page of 4 KiB instead of 64.

**What the CPU does without a trap, and otherwise than the guest's**, is what a list of undefined words would miss, so it is named here and in `inplace`: `XPACLRI` (a `NOP` here), all of TPIDR_EL0 and
TPIDRRO_EL0, FPCR's bits for half precision, the identity, cache and counter registers EL0 can read, `IC IVAU` and `DC CVAU` where the host lets EL0 use them, and `LDTR` and `STTR` at the guest's EL1.

**The counter** is the host's, which programs then read without a trap. Whoever starts the monitor can ask for a slower one, for a system that expects Apple's 24 MHz; then each read traps.

**With the guest's MMU off** all memory is a device's, which the monitor's tables don't say. The CPU checks alignment then, and `DC ZVA` traps, so that both fault as they should.

**16 bytes at once.** With FEAT_LSE2 an STP of two X registers is one step where its address is a multiple of 16, and so is an LDP. A CPU without it may store and load two times 8 bytes. On a Cortex-A72 a pair stored by one thread and
loaded by another was of two stores up to 24,000 times in a million loads at such an address. It is the store that comes in two halves: where it was one, by a loop of LDXP and STXP, no LDP ever loaded a half, in 60 million
loads at each multiple of 16 in a line. Loads and stores of 2, 4 and 8 bytes inside 16, at any address, were whole as well, in 3 million each. ARM promises none of this for an ARMv8.0 CPU, so on another one the program `order` has to say it again.

So where the guest is told that it has LSE2, by ID_AA64MMFR2_EL1, and the CPU's own register of that name says that it has none, each STP and STNP of two X registers has a stub, whatever the address, and loads stay as they are. Nothing
else turns this on, and a CPU that has LSE2 does its plain stores. What the monitor does by hand is one step as well.

It costs 11 % of time in the mean of the plain programs of section 1, there and in their kernel, 2026-12-28: gzip 1 %, sort, sha256 and OpenSSL's sha256 4, awk 6, lua 7, python 10, sqlite 11, tcc 14, sha512 27 and sha3 36, with the
same outputs. `ROOTSTOCK_LINUX` with that image and `Boot::lse2` set in [`tests/guests.rs`](../crates/monitor-arm64/tests/guests.rs) measure it.

A plain store where only one vCPU has the page would cost a third of that: natively sqlite then loses 2 % in place of 8, python 3 in place of 9. It isn't done. Each vCPU has all memory mapped by the kernel's pieces of 2 MiB, so no
page is one vCPU's alone without another fault, of 5 µs, for each new page. Counted natively for 4 KiB pages, that is 3 % of sqlite's time, 5 of lua's, 6 of the C compiler's and 7 of python's: more than the cheaper stores give all but sqlite.
And who a page was given to besides, a device's rings in it for one, the monitor can't know.

- **At no multiple of 16** the stub does the store itself. ARM promises less there: each half alone.
- **The right to write is asked for by a load**, which may fault first. The guest is told of a store all the same, at the same address, and nothing has been stored.
- **Memory that is no ordinary one.** The guest's memory is the monitor's ordinary memory whatever type the guest gives it, so the pair goes through; what the guest calls a device's is done by hand. A real device's page isn't mapped for such a
  guest, as an exclusive pair may fail there for ever: each access to it is done by hand, by plain stores.
- **Between the guest's own LDXR and STXR** such a store ends what the first began. The STXR then stores nothing and says so, each time. ARM allows that: it promises no progress for a loop with another access between the two. Apple's
  CPUs do get through one, so a program that has such a loop would never end here. A search found none in macOS 27: 11 places in the 1.1 billion words of its libraries look like one, all of them data, and none in the 36 million of its kernels.
- **An interrupt or a fault in the middle** finds the store not begun, or done.

*Q registers are not made one step*, neither one nor a pair of them, as ARM doesn't promise it, with LSE2 either. Its pseudocode for a write of memory (A64 instruction set, DDI 0602, release 2026-03, `aarch64/functions/memory/Mem`) says: "128-bit
SIMD&FP stores are treated as a pair of 64-bit single-copy atomic accesses", before it looks at FEAT_LSE2, and "If a 32 byte STP (SIMD&FP) access is not aligned to 32 bytes but aligned to 8 bytes, it is treated as four 8 byte single-copy
atomic accesses". The manual's own sentence, known to us only from a quotation, is about "LDP, LDNP, and STP instructions that load or store two 64-bit registers" (DDI 0487, B2.2.1). Apple's CPUs do more: no Q register was ever torn on one in
our tests. So a program that counts on that, beyond what ARM promises, can go wrong on such a host. To do them all as one step made `awk` and `tcc` take 40 % longer, as copies of memory are made of them.

*A known difference*: a store whose base register is SP or X29 is not made one step, so a pair on a stack that another thread reads meanwhile can be of two stores. Only the base register's number decides: the same address in any other register is stored in
one step. x86-64 hosts do the same (rule 9 of [interfaces.md](interfaces.md)). Such stores are most of all pairs, and with them `awk` would take more than twice as long.

**Known differences.** A branch to an address with a tag, where TBID says that code has none, goes on without the tag instead of faulting; an `ERET` there faults as it should. A guest that reads or runs an address of a region of stubs (section 2) may not get its translation fault. And `LDRSB` and `LDRSH` of a device's register
give it without its sign, zeros above. The serial port's page is mapped (section 1 has what a trap costs), so the host answers such a load and not the monitor. No system tried so far loads a device's register so.
Steps, and the breakpoints and watchpoints that ARM has in registers, are not done: a debugger in the guest writes the registers, and no exception comes. The tests leave out the bare programs `steps` and `points` for it.

**What traps is done in Rust.** `inplace::operate` has the instructions on registers and falls back on the one that `by-hand` has for x86. `by_hand::access` has the loads and stores, also for one that faults here
and not on Apple's CPUs: ordered, exclusive and atomic accesses at an address that is no multiple of their size. An exclusive load done that way leaves its reservation in `Cpu::excl_addr`, which the CPU
knows nothing of, so from the first of them on each `CLREX` traps too. The stack pointer's alignment, which the CPU looks at before it does an access, is looked at here for one that it can't do.

## 5. In a process

The same crate serves a Linux process, which is where instructions and programs are tested first (crate `run-user`). Four things differ:
- **A word is replaced when it first raises SIGILL**, not when its page is first run, since a process can't have pages that run and can't be read. So constants stay whole, but a program that reads
  its own replaced instructions sees the replacement, until it takes the right to run them from the page: then its own words are back. `SVC` is among these words from its first run on. The few words that would not raise it (section 4) are looked for in the program's executable segments before it starts.
- The save area is one, as the program has one thread.
- The guest's TPIDR_EL0 is in the save area, as a process can't set TPIDRRO_EL0.
- Some kernels give a process no more than 39 bits of address. The program's memory lies below that. The recorded
  instructions have addresses above it, so they are run in a small virtual machine of the test's own, which needs
  `/dev/kvm`.

**What has run there**, on the Cortex-A72 on 28 December 2026, by `cargo xtask programs run`. Each program said the same as the plain one on an Apple chip.

| Programs | Built | Result |
|---|---|---|
| busybox with 19 of its tools, Lua, SQLite with its speed test and its eight fuzz files, OpenSSL's hashes, a C compiler that also runs what it made, CPython 3.12 with 1,206 of its own tests, which skip 30: 41 runs | plain, by gcc 13 | all right |
| The same 41 | *signed*: ARMv8.4, `-mbranch-protection=standard`, so returns are `RETAA` | all right; without us the two tried end with SIGILL |
| Lua, SQLite with its speed test, the hashes, the C compiler, tests of the C library: 11 runs | *arm64e*: clang 23 for `apple-m1` with signed calls, returns, pointers in data and computed gotos; the libraries of C and OpenSSL plain | all right |

| C++ with the libraries of C++: 5,000 exceptions, thrown through up to 60 calls, on again and around others, out of a sort and a coroutine; unwinding goes by the return addresses on the stack | plain, *signed*, and *arm64e* | all right |

Threads need the guest of section 6, as `run-user` has none: four in one program, with locks, atomics, waiting for each other in turn, barriers, 2,000 signals in between, jumps out of a handler, a
`fork` and a cancelled thread. *Signed* and *arm64e*, each three times on 1 and 3 vCPUs under Linux with pages of 16 KiB and of 4, all right, as was the C++ program there.

Not shown: Objective-C, whose classes arm64e signs too, and a program of
Apple's, whose format and system calls are macOS's. Pointers in data were written plain into the arm64e files, as the start of such a program would leave them here.

Seconds of the CPU's time, best of three, `dist`:

| | Plain, by itself | Plain, by us | Signed, by us | Signed to the first |
|---|---|---|---|---|
| lua | 4.16 | 4.13 | 4.10 | 102 % |
| gzip | 2.77 | 2.80 | 2.80 | 99 % |
| awk | 7.15 | 7.30 | 7.20 | 99 % |
| sqlite | 4.89 | 4.98 | 5.03 | 97 % |
| sha3 | 1.54 | 1.60 | 1.60 | 96 % |
| tcc | 2.13 | 2.17 | 2.23 | 95 % |
| sha256, busybox | 1.66 | 1.74 | 1.74 | 96 % |
| sha256, OpenSSL | 1.70 | 1.82 | 1.82 | 94 % |
| sort | 2.35 | 2.45 | 2.53 | 93 % |
| sha512, OpenSSL | 0.63 | 0.71 | 0.71 | 89 % |
| python | 2.92 | 3.24 | 3.42 | 85 % |

Signing costs 0 to 5 %. What sha512 and python lose beyond is for the most part their start, 0.06 s for a file of 13 MB and 0.19 for one of 45, as all of it is read, copied and looked through first.

**A system call** raises SIGSYS where the program first makes it, and that way in and out, by two signals, took 10.8 µs for a `getpid` that `linux-user` answers without the kernel. So `SVC` is replaced as well: its stub borrows two
registers and goes to `run-user` directly, which comes back to the stub (`inplace::call`, `src/arm64/cpu.rs`). That `getpid` takes 0.38 µs, for 0.47 of the kernel's own by a plain program. A `read` of one byte, which does go on to the kernel, takes
1.46 µs for 0.60: 0.9 of ours, 0.05 of it for the filter that catches first calls. By signals it was 12.4. A signal in the middle of the stub finds the program before the call or behind it, and no call is lost or done twice.

A block grows by `mremap`: its pages move to a free place by the host's own. Refused, as a kernel may, the C library copied it: `sort` took 94,665 page faults in place of 7,010 and 0.5 s more.

## 6. In a virtual machine

The monitor (crate `monitor-arm64`) is a flat file that QEMU starts with KVM on its plain `virt` machine, in place of a kernel. It runs at EL1 with 4 KiB pages. The guest's machine is in it: `el1` for registers,
exceptions, timers and PSCI, `gic` for a GICv3, `mmu` for the walk. The serial port is QEMU's. The host's own interrupt controller, a GICv2, only has to deliver the monitor's interrupts.

- **Memory.** The system has the machine's memory from its start, at the same physical addresses, and the monitor the rest above it. The monitor is in one slot of 512 GiB of the high half, where a guest whose
  addresses have 47 bits has nothing; that slot is in every table, for EL1 alone.
- **The tables that guest code runs on** are made at the accesses that fault, from the guest's own as `mmu` reads them, and can be thrown away at any time. They are simpler than x86's `Shadow`, which this may use
  later. All vCPUs' together have a quarter of the monitor's memory, each the same. When a vCPU has no more, the tables of the address space that it left the longest time ago go, then those of the one in use. The kernel's half goes only
  when it leaves the others less than 4 MiB, or half of all if that is less. So whoever needs room finds it. A macOS kernel's half is some 21 MiB on each vCPU: with 8 of them the monitor needs 800 MiB for the tables to hold it and some
  programs.
- **A `TLBI`** looks only at the sets of tables that it is for, and in each table only at groups of 32 entries that have ever had something: the CPU leaves bits of a table's descriptor to software, and 16 of them say which.
  Looking at all of every set took 17 % of the time in which programs start and end.
- **A system call** is two exceptions, `SVC` and `ERET`, and each goes by the monitor, which changes the tables and hands it on. Section 1 has what that costs. Beside those, on the same day, busybox's `grep -r` over 20,000 files took 0.63 s
  for 0.41 in an ordinary machine, `dd` of 64 MiB by 512 bytes 1.25 for 0.86, `dd` of 6 MiB by 16 bytes 1.51 for 0.68, and `cp` of 64 MiB, eight times, 0.65 for 0.61.
- **What still traps** at half a microsecond or more: exceptions and `ERET`, `TLBI`, `IC`, the interrupt controller's registers, writes of FPCR and of what changes page tables.

## 7. How it is checked

`cargo xtask arm64 HOST` builds everything on any machine and runs it on an arm64 Linux one, by `ssh`. The monitor's own tests need QEMU and `/dev/kvm` there.

| What | How |
|---|---|
| The list of what stays the same | Every encoding of Arm's table is Same, Word, Stub or Trap by name; what `a64::need` says is beyond ARMv8.0 is never Same |
| Instructions | `a64-tests`: the recorded answers of an Apple chip, on the ARMv8.0 CPU itself |
| Pages that run themselves | A word that the CPU would do otherwise without a trap is found, for every encoding of Arm's table; the bare programs fail if it is not |
| Stubs | The same recorded instructions, interrupted at each word of their stubs: each must still end as the chip did. Loops in a stub likewise, against the same loop with a stub for each such word |
| Programs | Built for `apple-m1` with signed returns and pointers; without us they end with SIGILL |
| The guest | Bare programs against what an Apple chip answered, on one vCPU and four, one of them a kernel that signs with keys of its own, then Linux with pages of 16 KiB and of 4, which finds LSE and pointer authentication and uses them, with its own tests |
| Speed | The same program built for ARMv8.0 natively, against the arm64e build through us |

## 8. Open

- The start of a Linux with 4 KiB pages takes 0.154 s to its first program, 1.53 times as long as the 0.101 s of an ordinary virtual machine. The mark was 1.3, and is missed. About 45 ms are the monitor's own part, 26
  of them the first run of about 1400 pages of code: 14 µs for one that runs itself, most of it for memory that nobody has touched before, and 30 to 60 for a copy. Many small steps would be needed for the rest.
- A new page of a program costs some 13 µs, which is most of what lua, sqlite and tcc lose (section 1). In a system with pages of 16 KiB, as arm64e programs have, there are a quarter as many, and it is 1.1 % of sqlite's time, 2.1 of
  lua's, 2.4 of tcc's and 2.8 of python's, reckoned from their number. None of what was tried helps much:
  - Letting a `TLBI` for one page drop one page of our tables, and not the 64 KiB around it: lua 4 % faster, nothing for tcc and python. Not done.
  - Mapping what the system has just mapped at its `ERET`, before the access comes again: nothing at a start.
  - Mapping 64 KiB at once: nothing, as the pages around are new as well.
  - The kernel of the host tested has no huge pages, so its own mappings of the machine's memory are all of 4 KiB. Not measured on one that has them.
- A kernel's loops that read constants from pages of its code take 1.25 to 1.5 times as long as elsewhere, as they are not done whole.
