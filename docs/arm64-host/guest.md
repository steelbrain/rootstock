# On an arm64 host: what a guest sees, and where it runs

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

It costs 11 % of time in the mean of the plain programs of [section 1](README.md), there and in their kernel, 2026-12-28: gzip 1 %, sort, sha256 and OpenSSL's sha256 4, awk 6, lua 7, python 10, sqlite 11, tcc 14, sha512 27 and sha3 36, with the
same outputs. `ROOTSTOCK_LINUX` with that image and `Boot::lse2` set in [`tests/guests.rs`](../../crates/monitor-arm64/tests/guests.rs) measure it.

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
one step. x86-64 hosts do the same ([rule 9](../interfaces/rules.md)). Such stores are most of all pairs, and with them `awk` would take more than twice as long.

**Known differences.** A branch to an address with a tag, where TBID says that code has none, goes on without the tag instead of faulting; an `ERET` there faults as it should. A guest that reads or runs an address of a region of stubs ([section 2](stubs-and-pages.md)) may not get its translation fault. And `LDRSB` and `LDRSH` of a device's register
give it without its sign, zeros above. The serial port's page is mapped ([section 1](README.md) has what a trap costs), so the host answers such a load and not the monitor. No system tried so far loads a device's register so.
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
