# On an arm64 host

How arm64e code, and an ARM system made for Apple's CPUs, runs on an arm64 CPU that lacks what it uses: pointer authentication, LSE atomics, RCpc loads, half precision, AES and SHA, PAN, pages of
16 KiB. The least CPU we serve is ARMv8.0 with CRC32, such as a Cortex-A72. [interfaces](../interfaces/README.md) is about x86-64 hosts; its sections 8 and 9 hold here too where this page says nothing else.

| Page | Sections |
|---|---|
| This one | 1: why code runs in place, and how fast it is; 7: how it is checked; 8: what is open |
| [stubs-and-pages.md](stubs-and-pages.md) | 2: what takes the place of an instruction; 3: copies of code, and the page tables |
| [guest.md](guest.md) | 4: what the guest sees, and the known differences; 5: in a process; 6: in a virtual machine |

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
  functions, and no scan can tell those from instructions. At EL0 each read of a copy faults, and is given the true bytes ([section 3](stubs-and-pages.md)). Tried on the CPU: such a page runs, and a load from it faults.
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
| Load through the other view, in a stub ([section 3](stubs-and-pages.md)): with a constant, a table of jumps, a literal; by a borrowed register | 0 to 1; 6 |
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
- **A third where it lives on system calls**, each of which is two exceptions that go by the monitor ([section 6](guest.md)), and two thirds of the time where it does nothing but start programs.

Of what every pointer signed costs, 1.4 % are the instructions that signing adds: the same programs with each signed instruction replaced in the file, in the ordinary machine, 2026-12-26.

An ordinary machine can't have pages of 16 KiB on this CPU, so there is nothing to put beside those. With them a program asks for a quarter as many (section 8).

### A host with FEAT_PAuth

On a CPU that can sign, ARMv8.3 and later, nothing has to change for a right result: the same words are replaced and no signature is ever made. This is from the architecture's text, as there was no such machine to try it on.

But most of the rewriting could go. macOS 27's shared library cache has 1.12 million pages of 4 KiB with code. 91 % of them have a word that is replaced for ARMv8.0, 27 % one that has nothing to do with signatures, and 17 % one that
ARMv8.3 lacks. All others would run themselves, without a copy, its stubs and loads by the other view. What stays: the kernel's system instructions, as it runs at EL0; the stores of pairs in one step ([section 4](guest.md)) below ARMv8.4; and Apple's own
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
