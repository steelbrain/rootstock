# Plan

What Rootstock is to do, what is proven, what is built next, and where it differs from an ARM CPU. [interfaces.md](interfaces.md) says how the parts meet,
[arm64-host.md](arm64-host.md) how it works on an arm64 host, and [measurements.md](measurements.md) holds the numbers behind the decisions, with what was tried and left out.

**The goal:** arm64 and arm64e systems and programs, unchanged, on CPUs that can't run them:
- **on x86-64**, by translating their code, as fast as the same program built for x86-64 and run on the host itself. `cargo xtask speed` measures it so, program by program;
- **on plain arm64**, whose CPUs lack what Apple's have (pointer authentication, LSE atomics, pages of 16 KiB and more), by running the code in place and replacing only what the CPU can't do.

macOS is the hardest guest and the one that decides most of the design: a large kernel and libraries in arm64e, a desktop, hours of use. It isn't the only one. Every change is tested with Linux, with programs that need no system at all, and
with single programs in an ordinary process.

## What is proven, and where

Only what has run. "Zen 4" is a Ryzen 7 or 9 of the 7000 and 8000 series, "Core" one of the 13th generation, "A72" a Cortex-A72. A dash means that nobody has tried it.

| | Zen 4, Linux and KVM | Core, Linux and KVM | A72, Linux and KVM | Windows |
|---|---|---|---|---|
| Recorded instructions of a real ARM chip | Right but for [section 6](#6-known-differences-from-an-arm-cpu) | The same | Right, those that `inplace` replaces | - |
| ARM programs in a process | Yes | Yes | Yes, signed ones too | - |
| Bare programs and litmus tests in a virtual machine | Yes, on 1 and 4 vCPUs | The same | The same | The bare programs, on an i7-8700B |
| Linux to a shell, with its tests | Yes | Yes | Yes, with pages of 4 and 16 KiB | To a shell, on 1 and 4 vCPUs |
| macOS 26.6.2 | To the desktop. 61 minutes in use | To the desktop | - | - |
| macOS 27.3 | To the desktop. 92 minutes in use | To the desktop. 31 minutes under load | - | To the desktop |
| macOS suspended, and gone on later | Yes | Yes | - | - |
| gdb and lldb on a program of the same guest | In Linux: breakpoints, steps, watchpoints; six breakpoints and four watchpoints in the CPU's registers at once. In macOS 27.3.1 by the lldb of Xcode 26.6, six and four at once as well: programs in C, Objective-C and Swift, started by it or already running; breakpoints in them and in Apple's libraries, steps, expressions, watchpoints on one thread's and on others' variables, a bad access. Not tried: Xcode's own window, a program for iOS in the simulator | - | Not done | - |
| The monitor's own tests, no guest | Yes | Yes | Yes | 18 of 20. Two need a Linux host |

macOS needs a QEMU with an accelerator of ours, which is not in this repository (2.3). Its desktop was drawn by the graphics of AMD's and Intel's processors; on an NVIDIA card (RTX 2080) it ran for minutes, not hours.

**More than 16 vCPUs:** macOS 27.3 has come up with 18, 20 and 24, numbered in a row (`Boot.cpu_numbers`), counted them all and shut down cleanly: one start each on a Core i9-13900H, on 29 December 2026. That says nothing of its speed, as this CPU has 20
threads. Linux starts with 17, 18, 24 and 32 and uses them all.

**What isn't proven:** any other CPU; macOS with more than 24 vCPUs, or for more than some minutes with more than 14; macOS for a whole day; a host that sleeps (2.6); macOS on an arm64 host.

## 1. Decisions

| Question | Answer | Why |
|---|---|---|
| Where the translator runs | In a program of its own, the monitor, on the bare CPU of a virtual machine | Page tables, faults and interrupts are the CPU's own then. A load of the guest is one load of the host |
| Registers | 8 ARM registers are always in x86 ones, and 3 more are each unit's to choose. The state is behind `rbp`, the return stack in `rsp` | 4 to 10 % fewer instructions than with 11 fixed ones in six of nine programs, about the same in two, and 5 % more in gzip ([measurements](measurements.md#registers)) |
| Pointer signatures | **Signing gives the plain pointer and checking never fails, on every host** | Speed. It costs protection: section 6 |
| How a program finds its code again | A page's code is kept in a file by the digest of its ARM words, for every start and every program | A second start translates next to nothing anew |
| Address width | 47 bits for programs and 47 for the kernel, or 48 for each once the guest's kernel asks for them | x86-64 has 48 for both together. With 48 a constant is added to each address, and each access asks whether it is the monitor's: with 47 nobody pays for that. Tables of five levels would do it for nothing, and none of the four PCs asked has them |
| SVE, SME, the performance monitor, memory tags | Not offered to the guest | Linux and macOS run without |
| Devices | The VMM's: QEMU, or `run-vm` in tests | They have nothing to do with the CPU |
| The guest | Unchanged | It is what we are for |
| A second, optimizing translation of hot code | No. It was built, was never on for users, and has been taken out. Our branch `second-versions-kept`, which is not published, has all of it, in its history | Real programs were slower with it in 12 of 12 comparisons on 28 December 2026 ([measurements](measurements.md)) |
| Making known code once more while a virtual CPU rests, by the ways that its branches took | No. It was built, was on for users until 0.1.0-beta.10, and has been taken out. The same branch has it, at its end | Such units took a fifth more room, and the kernel's two fifths. Six real programs were not steadily faster by them, nor was a login of macOS ([measurements](measurements.md#where-code-lies-and-what-a-cpu-guesses)) |

## 2. The pieces

### 2.1 Translator (`a64`, `state`, `xlate`, `cache`)

One pass over a page's reachable ARM code makes units of x86-64 code: flags joined with their use, address pairs and compare-and-branch fused, and for each unit a table that says where every ARM register is at every instruction. So a
fault anywhere gives the exact ARM state. Units are linked with each other, returns go by the CPU's own return stack, and code that changes is dropped when the guest says so, as on ARM.

What is left to gain in the code itself is small, piece by piece: [measurements.md](measurements.md) has some twenty ideas that were built or counted, with what each gave. Read it before you try one.

### 2.2 Monitor (`runtime`, `mmu`, `gic`, `monitor`)

- **Start.** No operating system and no EFI: a flat file of some MB that the VMM places in memory. Every vCPU begins in 64-bit mode at its first byte. It builds its own page tables, then runs the guest's firmware or kernel, translated.
- **Memory.** The x86 page tables are filled from the ARM ones, page by page as they are touched, and follow them by the guest's `TLBI`s and by watching the tables that change.
- **Privilege.** ARM's EL0 runs in ring 3 and EL1 in ring 0. Page faults, invalid opcodes and general faults become ARM's exceptions.
- **System registers, interrupts, timers, PSCI.** The monitor answers them itself: GICv3 with its CPU interface, ARM's timers on the x86 deadline timer, up to 64 vCPUs. What it doesn't know is an error with a name in the log, never a guess.

`monitor-arm64` is the same program for arm64 hosts, with `inplace` instead of the translator.

### 2.3 QEMU, or another VMM

**The accelerator that puts the monitor into QEMU isn't in this repository**, but in [reims-vgpu's QEMU](qemu.md). With this repository alone you can run programs and Linux (`run-user`, `run-vm`), and not macOS. It is a new accelerator for "ARM target, x86-64 host" in
`qemu-system-aarch64`: QEMU keeps its machine and all devices, and the monitor takes the place of its CPUs and its interrupt controller. On an arm64 host the monitor runs in QEMU as it is, in place of a kernel.

What the monitor asks of any VMM is in [`crates/abi`](../crates/abi), once in Rust and once as a C header. In short:

- **A machine of x86-64 vCPUs** that start at once at the image's first byte, in 64-bit mode at ring 0, with the local APIC of each and no other interrupt controller. The time-stamp counter has a constant rate.
- **Memory** where `abi` says: the monitor's own below 4 GiB, the guest's from 4 GiB on at its own addresses. The VMM may put memory, a device or nothing behind an address, and change that while the machine runs.
- **`Boot`**, written before the start: where everything is, how many vCPUs, the first ARM instruction, the counter's rate, the AES engine's place and keys if the machine has one.
- **Devices** by plain loads and stores of 1, 2, 4 or 8 bytes that leave the virtual machine. Their interrupt lines are words in shared memory and a kick.
- **A few calls**, by the port that `abi` names: a line for the log, power off, reset, "parked".
- **Reads and writes of the translation file**, if there is one, into memory of the monitor's. No vCPU ever waits for a disk.
- **The state's bytes**, kept and given back unread, if machines are to be suspended (2.5).

`run-vm` does all of it in a few thousand lines for KVM, and is the example to read. What KVM offers beyond that (stolen time, a hint that a vCPU has no CPU, a yield to one) is used where CPUID names it, and nothing depends on it.

### 2.4 macOS as a guest

macOS runs on QEMU's `vmapple` machine. Its kernel and libraries are as Apple ships them: in a start of macOS 26.6.2 on 26 December 2026, all 10,145,792 words of the kernel's executable segments in memory were those of the file on its disk.

What it needs beside the monitor are other projects:

- [Ambrosia](https://github.com/steelbrain/ambrosia), the firmware that loads macOS's kernel. It runs translated, too. From 0.1.7 on it leaves the kernel as it is; earlier versions start macOS as well, but change its kernel.
- [reims-vgpu](https://github.com/steelbrain/reims-vgpu), the graphics device, with the kexts and the Metal driver that macOS loads for it, and `reims-ctl`, which sets up and starts the machines.
- [qemu-reims-vgpu](https://github.com/steelbrain/qemu-reims-vgpu), the QEMU that has this device. Our accelerator goes on top of it.
- [metal2vulkan](https://github.com/steelbrain/metal2vulkan), which reims-vgpu uses to run Metal's shaders on the host's Vulkan.

[What macOS's kernel asks of the CPU](measurements.md#what-macoss-kernel-asks-of-the-cpu) lists every register and call that is out of the ordinary, and what the monitor answers.

### 2.5 Suspend and resume

A machine can be stopped, its state written, and later go on in a new monitor, also one of another version. `run-vm` does it for bare programs and Linux in `cargo xtask vm suspended`; our QEMU does it for macOS.

**The rule: only what ARM's architecture knows goes out, in a form of its own, never the monitor's memory.** So a state outlives the monitor that wrote it. What the monitor keeps besides is a cache of that and of the guest's memory, and a new
monitor makes it again.

| Goes out, some 30 KB (crate `suspend`) | Is made again | The VMM's |
|---|---|---|
| Each vCPU's registers, both levels, with timers, debug registers and the keys of signatures | x86 page tables, watches, address spaces | RAM, the firmware's memory, every device |
| Which vCPUs are on, orders to start, a kick that a vCPU hasn't had | Units, links, return stacks: from the translation file, by digest | The interrupt lines' words, saved as they are |
| The interrupt controller whole | What a `DSB` still had to finish: a new monitor has nothing older than the guest's memory | The translation file, which may have changed meanwhile |
| The virtual counter as one count, read after the last vCPU has stopped. It goes on when the new monitor is ready, just before the first vCPU | The exclusive monitor, open, and the event register, set: ARM allows both at any time | The time of day |
| The AES engine's work, without its keys | | |

**What the guest was promised has to hold in the new machine**, or the resume is refused by name: the number of vCPUs and interrupts, the memory map, the width of physical addresses, the counter's frequency, the size of a cache line, and each identity
register as it read it. The new monitor shows those again, whatever its own are, and refuses only what it can't do. What a signed pointer looks like belongs to it too: the guest's memory is full of plain ones.
The VMM can ask for that while it loads the state, before it marks it as used or changes anything on a disk: `Boot.looks_only`. So a state that is refused stays as good as it was, for the monitor that wrote it.

**How the vCPUs come to a whole moment.** Each parks between two ARM instructions, also those that sleep or are switched off; nobody waits for a parked one. A vCPU that sleeps in `WFI` or `HVC` is shown behind it, as ARM and PSCI allow a wait
to end at any time. The last one that parks writes what is shared. Parks are numbered, so that a slow vCPU isn't counted twice.

**A state is used once.** From the first ARM instruction on, the disk goes on without it, and a second machine from the same state would destroy the first one's file systems. So the VMM marks it as used before that instruction, for good, and refuses it if a file
of the machine has another length or time than when it was saved. A disk that was put back with its old length and old time isn't noticed. Who has nothing left that takes the state starts the machine as after a power cut.

**The counter stands still** while a state is away. So the guest's time of day is behind by the pause until something sets it: for macOS one of reims-vgpu's kexts does, from the machine's clock. A counter that jumps instead was tried: macOS 26 bore up to 12 hours,
but an open WebGL page in Safari lost its picture at 2 minutes, and programs with time limits of their own ended early.

**A state holds all of the guest's memory, and so its passwords and keys.** It has to stay on the user's disk with the rights of the disk image.

What has run, macOS 27.3 with 8 vCPUs, up to 29 December 2026: more than twenty returns on a Zen 4 and a Core, after 0 seconds to 10 minutes. Each time the picture, unsaved text, files, network and clock were right. In one of them, on a busy machine, macOS was slow for half a minute afterwards; why isn't shown, the host's disk is likely. On a quiet Core with 8 GiB and an NVMe disk the save took 3.6 to 4.8 s for 3 to 4.6 GB packed, and the picture was back 4.4 to 5.1 s after the start; a start from
shut down has its desktop there at 21 s. On slower disks and busy machines a save took 9 to 42 s and the picture was back 4 to
15 s after the start, in one case 33 s. In that one a thread that reads the translation file ahead was busy for 20 s. It has been mended since, and takes less than a tenth of a CPU: six returns with the mend, on another machine with the same kind of disk, took 5 to 11 s. It isn't possible with an NVIDIA card, nor while a video is decoded or encoded in the guest. Connections to the outside
are gone afterwards.

### 2.6 When the host sleeps

**Open: no host was put to sleep to see.** By the documents the guest's counter jumps by the whole sleep if the host suspends to idle, and does something that KVM's documentation doesn't say if it suspends to RAM. macOS bears a jump, but Safari's
pictures don't (2.5). So the VMM has to make the sleep not exist for the counter, and it can without the monitor:

1. It holds one of systemd-logind's [delay locks](https://systemd.io/INHIBITOR_LOCKS/) for `sleep`, and is told before the host sleeps.
2. It takes every vCPU out of `KVM_RUN`, notes the host's counter and each vCPU's offset, and lets go of the lock.
3. Afterwards it moves every offset (`KVM_VCPU_TSC_OFFSET`) by the same difference, so that the vCPUs still agree, and writes each deadline again.

`run-vm` does steps 2 and 3 in a test that needs no sleep (`src/sleep.rs`): the offsets are moved as if three minutes had gone by, or as if the counter had begun anew, and two vCPUs that read it all the time see neither a jump nor a step
back. Our QEMU has all three steps, off by default. What is left is one sleep of a real laptop.

## 3. How it is tested

| Level | Test | Runs on |
|---|---|---|
| Instruction | Generated words with random states, recorded on a real ARM chip once and compared for ever. Again with each memory access made to fault | Any x86-64 host, seconds |
| Unit | Every way through a finished unit is followed in its x86 code, to see that each ARM register is where the unit's table says (`a64_tests::places`) | Any host |
| Program | Static Linux programs in a process, their output against that of an ARM CPU (`cargo xtask programs`) | x86-64, and arm64 in place |
| Several CPUs | Litmus tests of ARM's memory model. Every order of the vCPUs' steps in a model of the cache with the real code in it (`monitor`'s `orders`) | Any x86-64 host |
| Bare machine | Small ARM programs for page tables, exceptions, timers, interrupts and PSCI. The same ones on an Apple chip say what is right (`cargo xtask referee`) | `run-vm`; an ARM Mac |
| Linux | An arm64 Linux with pages of 4 and 16 KiB to a shell, then its own tests; suspended at random moments | `run-vm`, with `/dev/kvm` |
| macOS | Starts, hours of use, its programs one after the other. By hand, and not in this repository: the results hold Apple's code | Our QEMU |

`cargo xtask check` has what needs no virtual machine, `cargo xtask vm` the rest but macOS, `cargo xtask arm64 HOST` the same for an arm64 host.

## 4. Stages

On x86-64. "Where it stands" is of 29 December 2026 unless it names an older commit.

| | Done when | Where it stands |
|---|---|---|
| **M1 Speed proof** | The small programs of `cargo xtask speed` at 40 % of native or more in the middle | Passed: about 60 % |
| **M2 Instructions right** | Every recorded case equal to the real chip's, faults included | Passed on both CPUs, but for section 6. Rare operands are still being added |
| **M3 Linux to a shell** | 100 starts, no failure | Passed: 100 of 100 in `run-vm`, 133 of 133 in QEMU, on 1 and 4 vCPUs |
| **M3b Translations kept** | A second start makes less than a tenth of the first one's translations again | Passed: 56 of 5,134 units for Linux |
| **M4 macOS answers over SSH** | No unknown register or instruction in its log | Passed, macOS 26 and 27 with 1, 2, 4 and 8 vCPUs. 41,986 instruction cases replayed six times inside macOS had no wrong answer |
| **M5 Desktop** | Its programs work for an hour without a crash, then an orderly shutdown | Passed. macOS 26.6.2: 61 minutes at 10fbacc3. macOS 27.3: 92 minutes at 30d5734fe, 60 of them in use; then each of its 65 programs was opened once, and none crashed. That says that they start, not that all in them works |
| **M6 All vCPUs, 3 times QEMU's own translator** | SSH after a third of its time or less; the litmus tests clean | Passed: 19 % of its time, with 4 and with 8 vCPUs ([table](measurements.md#how-fast-macos-26-started)) |
| **M7 Native speed** | Real programs in the virtual machine as fast as their x86-64 builds on the host, in the middle | **Not reached.** Ten real programs on Linux are at 80 % in the middle, from 58 % (Python) to 108 % (SHA-256). Programs that start others are further off, below |

**Where macOS falls short today:** when other programs keep the PC busy, it waits noticeably for its turn, and a menu that opens in 0.2 s may then take seconds. Give a machine no more vCPUs than the host has CPUs free for it. A login costs about twice the CPU time of the same login in a virtual machine
on an Apple M3 Max (one start each, 27 December 2026).

### How fast whole programs are, for M7

Ten real programs, each built by the same compiler for both CPUs, in Linux in a virtual machine: milliseconds on a CPU, the middle one of five turns with the least in brackets, by `cargo xtask speed --whole` at f1605c79 on a quiet Ryzen 7 8745H (Zen 4), 26 December 2026. The first start has an
empty translation file, the second what the first one left. Cycles and instructions are those of the program's own code, in times of the native build's.

| Program | On the host | x86-64 guest | First start | Second start | Second, of the host's speed | Cycles, times | Instructions, times |
|---|--:|--:|--:|--:|--:|--:|--:|
| awk over a text | 1567 (1532) | 1530 (1521) | 2224 (2209) | 2204 (2170) | 71 % | 1.39 | 1.76 |
| gzip of a text | 693 (690) | 684 (683) | 767 (767) | 777 (759) | 89 % | 1.10 | 1.78 |
| A Lua program | 666 (664) | 633 (631) | 1057 (1041) | 1030 (1026) | 65 % | 1.60 | 1.83 |
| A Python program | 449 (443) | 410 (407) | 1032 (1023) | 772 (769) | 58 % | 1.73 | 1.85 |
| SHA-256 | 435 (435) | 413 (412) | 415 (410) | 403 (401) | 108 % | 0.93 | 1.02 |
| SHA-256 by the CPU's own instructions | 131 (129) | 124 (124) | 156 (155) | 134 (134) | 98 % | 1.04 | 1.43 |
| SHA-3 | 299 (297) | 289 (287) | 411 (408) | 403 (398) | 74 % | 1.36 | 1.45 |
| sort of a text | 509 (498) | 372 (370) | 538 (484) | 493 (470) | 105 % | 1.24 | 2.15 |
| SQLite's speed test | 1025 (1018) | 988 (984) | 1473 (1466) | 1349 (1336) | 76 % | 1.32 | 1.91 |
| A C compiler on a large file | 393 (387) | 329 (324) | 599 (595) | 540 (535) | 73 % | 1.57 | 1.93 |

In the middle (geometric mean) the second start has 80 % of the host's speed and 73 % of the x86-64 guest's, the first one 74 and 68 %. The host has its CPU's mitigations on and neither guest's kernel has, so what a kernel does is dearer on the host.

**More instructions, not worse ones, are what programs lose by**: about 2.0 x86-64 instructions run for each ARM one, and ARM code has about as many as x86-64 code for the same program. Registers that have no place in the CPU are most of what is above that, then flags,
then calls and returns ([measurements](measurements.md#where-the-instructions-go)).

**Real compilers and browsers are at about half.** Go's compiler on 71,000 lines: 51 % of the host's speed on a Zen 4 (e8bde32c, 27 December) and 59 % on a Core (3204dab1, 28 December). A JavaScript engine with its compiler on, in Linux: 51 to 63 % for objects, numbers,
JSON, text patterns and closures, 34 to 38 % for code that makes new functions all the time (Zen 4, 28 December). These machines had other work.

**A build of 65 short compiles** runs at 71 % of the host's speed with one compiler at a time and 55 % with four, and at 55 and 51 % of the speed of an x86-64 guest with the same kernel (b4082fdea, 30 December, an i9-13900H with nothing else to do).
[Where the time goes](measurements.md#a-build-of-many-short-processes).

### On an arm64 host

| | Done when | Where it stands |
|---|---|---|
| **A1 Programs** | Programs built for Apple's CPUs, with signed returns, pointers and data, run in a process on an ARMv8.0 CPU | Passed: busybox, Lua, SQLite, OpenSSL's hashes, a C compiler and CPython with their own tests |
| **A2 A guest** | A Linux that needs 16 KiB pages, LSE and pointer authentication starts in a virtual machine there and runs those programs | Passed, under an unchanged QEMU, on 1 to 4 vCPUs. Signed programs run at 80 to 98 % of the speed of plain ones in an ordinary machine, what lives on system calls at 30 to 67 % ([table](arm64-host.md#how-fast-it-is)) |
| **A3 A kernel that signs** | A bare kernel with keys of its own, and programs with a key each, says what an Apple chip says | Passed. As no signature is checked here, it shows that a right kernel runs right, not that a wrong one is caught |
| **A4 16 bytes at once** | The litmus tests of 16 bytes pass for a guest that is told that it has FEAT_LSE2 | Passed. It costs programs 11 % in the mean. Stores by way of SP or X29 are left out |
| **A5 Much code** | A program laid out as macOS's shared library cache runs right | Passed, for one program at a time |

Everything ran on one kind of CPU, a Cortex-A72. A full macOS isn't part of this. What such a CPU could do for itself if it has pointer authentication is in [arm64-host.md](arm64-host.md#a-host-with-feat_pauth); it was not tried.

### What the monitor takes of the host's memory

After macOS's login and ten programs 1.8 to 1.9 GB, after an hour and a half with many programs 3.5 GB (27.3, 8 vCPUs, 28 December 2026): translated code, notes about it, and x86 page tables. It has a limit that the VMM sets, 4 GiB at most, and drops the oldest
code when it comes there; an hour and a half with 1.5 GiB and a full cache went well. It gives nothing back to the host while it runs.

## 5. What is open

In the order in which it counts:

1. **Speed**: programs that start others, compilers and browsers (section 4).
2. **A busy host.** vCPUs that wait for a CPU hold up the others. The monitor naps and yields where KVM tells it of that, and it is still the most noticeable fault.
3. **Windows as a host** (below).
4. **The accelerator for QEMU** in a form that others can build.
5. **Debuggers in the guest**: gdb and lldb set breakpoints and watchpoints and step through programs of Linux, and lldb through ones of macOS 27.3. arm64 hosts have none of it. What a kernel can't have for itself is in section 6.
6. **Other CPUs.** Zen 2 first: the guest is promised that 8 bytes anywhere inside 16 aligned ones are read and written at once, and AMD promises it for 8 aligned bytes only. Zen 3 does it (interfaces.md, rule 9). `cargo xtask vm bare` and `WHOLE_MS=5000 cargo nextest run -p xlate --test whole` tell whether a CPU does it.
7. **Intel programs in macOS, by Rosetta.** macOS runs none as long as AIDR_EL1 says that the CPU lacks what Apple's have for them, and here it is 0. The kernel turns those abilities on for each thread of such a program by ACTLR_EL1, which reads 0 here. x86's order of memory is there for everybody (interfaces.md, section 9, rule 9), but not the rest: PF and AF, two of Intel's flags that ARM has no place for, and x86's numbers by FPCR (FEAT_AFP). The kernel also reads and writes S3_6_C15_C8_3 for each thread of such a program, without asking whether it is there, and stops if it isn't. It keeps what is written (`el1::INTEL_FLAGS`).
8. **A host that sleeps** (2.6).
9. **Kernels with 48 bits of address in QEMU on x86-64.** `run-vm` has them (interfaces.md, section 8, "A wide machine"). Our QEMU has to answer the call wider, which may come twice: park, and go on from the state in a new monitor.
10. **Kernels with 48 bits of address and pages of 16 or 64 KiB.** By calculation Linux 6.12 has its list of all pages in the last TiB of its half then, where x86 has no address for the kernel in the first layout, so each access there is done by hand. How slow such a kernel is has not been measured; those that were have pages of 4 KiB.
11. **How the monitor's memory is divided for a start with a full translation file.** Its pages come whole, which is much code and few notes: one start of macOS 27.3 with 2,288 MiB would have had both full with notes at some 0.43 of programs' code (30 December 2026), and a first start gets 0.58. The last four starts' numbers bring it there one by one. What is in the file is known before the first unit comes and could say it at once.
12. **Programs against the registers on an arm64 host**: no test yet has a program go for another vCPU's and the kernel's registers there, as `window` of `crates/bare` does on x86-64. By its design `monitor-arm64` keeps them out of a program's
   reach: each vCPU has tables of its own, and a program's have only what its level may touch.

### Windows

macOS 27.3 comes to its desktop there, and Linux to a shell, under QEMU with an accelerator of its own (29 December 2026, one PC, an i7-8700B). The monitor is the same file; what differs is the VMM. [windows.md](windows.md) says what runs and what is missing:
suspending, and memory that is ready before it is touched. Untried are AMD's CPUs, and AMD's and NVIDIA's cards.

One image of ring 0 ran under the Windows Hypervisor Platform and, byte for byte the same, under KVM on 28 December 2026 ([all numbers](measurements.md#kvm-and-the-windows-hypervisor-platform)). What the monitor needs is there, and most of it costs 1 to 3 times what KVM's does. Three things don't:

- **The first touch of a page of the guest's memory takes 10 µs**, some 20 s for 8 GiB. The platform can make memory ready before, at 0.8 µs a page.
- **A short sleep ends 20 to 30 µs late**, and KVM's hardly at all. The monitor has to watch longer before it halts.
- **Nothing says that a vCPU has no CPU**, and none can hand its own to another. On a full host that will be felt most.

## 6. Known differences from an ARM CPU

**Pointer authentication protects nothing here.** Signing a pointer gives the plain pointer, and checking one never fails, on x86-64 and on arm64 hosts. The guest sees the feature in its identity registers, its instructions run, and its keys can be written and
read, but a pointer that an attacker or a bug has changed is used as if it were right. So **a guest has less protection against its own faults than on Apple's hardware**, in macOS's kernel as in its programs. We chose speed. System
Integrity Protection stays on in macOS, as it doesn't depend on signatures.

What else a guest is less protected by:

| What | When |
|---|---|
| A program may be able to read its kernel's memory, and the monitor's, by speculation (Meltdown) | On Intel CPUs with that fault. Kernel, programs and monitor share one set of page tables, and the guest is told that its CPU is free of it. The monitor's log says so if the host's CPU doesn't say that it is |
| Branch targets are not checked (BTI), and memory has no tags (MTE) | Always. The guest is told so |
| The guest's kernel can write to the monitor's memory, if it stores to a wild address | On x86-64. The monitor's own code is read-only and it lies at a random place between unmapped pages. **The host isn't in reach**: its border is that of the virtual machine, which is KVM's and the VMM's |
| A program can reach its own copy of its registers, and read translated code and lookup tables, at an address where ARM would refuse it | On x86-64, if it guesses the random place. Its own stores reach nothing there that another program uses later, but the translated code that it could read may be another program's |
| Instructions take the time that the host's take, also with PSTATE.DIT set | Always. Code that relies on DIT for equal times has no such promise |

None of the following is a wrong number under macOS or Linux as far as we know. They are accepted, for what a check would cost:

| What | When | What a check would cost |
|---|---|---|
| Breakpoints and watchpoints in the registers DBGBVR_EL1, DBGWVR_EL1 and their like are for EL0 alone, and none goes by a context or is linked to one; the log says so | A kernel has some for itself, as a debugger of the kernel does, or for one program among several without writing the registers at each change | Those of EL1: a fault or a unit's end in the kernel's own code and data, with units of their own as for EL0 |
| Steps of EL1's own don't begin | MDSCR_EL1 has them on, and the kernel clears PSTATE.D by `msr daifclr`, not by an `eret`. Kernels begin a step by the latter | A test at every `msr` that changes the masks |
| An ordered access (LDAR, STLR, LDAPR and the like) is done, and not refused with an alignment fault | Its address is not aligned and it crosses 16 bytes. Its bytes are then not read or written at once | A test of the address at every such access |
| Any access is done, and not refused with an alignment fault | Its address is not aligned, and it is to a device's memory, or the MMU is off, or SCTLR_EL1.A is set | A test of the address at every access; for a device's memory alone, nothing in units |
| A stack pointer that is no multiple of 16 raises no exception | A load or store goes through it, and SCTLR_EL1.SA or SA0 is set | A test of it at every such access |
| A store-exclusive succeeds though another CPU stored other values since the load-exclusive and then the first one again | Unless something is left of a load whose address came from the value that the load-exclusive read, as with the first node of a list. So it succeeds where nothing was loaded between the two, and nobody can tell. It succeeds where something was loaded at another address: a flag of a class, a number on the stack, what a thread has for itself. And where a load by way of the value only decided, by a branch, whether to go on to this store, and is in no register or flag any more: an object's count goes up so unless a flag of its class says no. What was looked at can be out of date then. **Code that is right only because the store-exclusive also vouches for what was read in between can go wrong**: one that writes a number that it read at a fixed place, and relies on the store to fail if that number has changed since, or "take the last one if there is no next", which may take it though there is a next by now. The branch's other way may end in another store of the pair if that one is outside the translated unit. A source that is right with a load, the same work and a compare-and-exchange is right here too, as that goes by the value on every CPU: compilers make both of one source, by whether the CPU has LSE. In all other cases it fails, as on ARM ([interfaces.md](interfaces.md), "Exclusives") | Every such pair done as those that fail are: some microseconds, for which all other vCPUs stand still. An iOS simulator does such pairs all the time |
| A store-exclusive fails, each time | The program itself stored another value to the same place since the load-exclusive. A Mac's fails there too ([its recording](../crates/bare/answers/exclusives.txt)); another CPU's may succeed. A loop that goes on until one succeeds never ends here | A mark at every store between the two |
| NZCV has an older value in what an exception saves | A load or store faults, or an interrupt comes, where every way on sets the flags before it reads them. The program itself cannot tell; a debugger or a crash report can | The flags saved at every load and store behind a comparison |
| FPSR already has the exceptions of the next instruction in what an interrupt saves | The interrupt comes between that instruction's operation and its end. It is started again and has the same exceptions | MXCSR saved before every operation |
| Underflow (UFC) is not told of | A product, a multiply-add of singles or doubles, or a conversion to a narrower format is rounded up to exactly the least normal number. ARM looks before rounding, x86 after | A fifth to two thirds more for each such operation, and EFLAGS |
| Inexact (IXC) is told of too often | FPCR.FZ is set and a result is flushed to zero. x86 sets its flag before it traps | MXCSR saved before every operation |
| Input Denormal (IDC) is not told of | FPCR.FZ is set and a denormal operand meets a quiet NaN | A comparison of each operand with itself |
| DC ZVA and reads of CNTVCT_EL0 work in every program | A kernel keeps them from programs, by SCTLR_EL1.DZE or CNTKCTL_EL1. Linux and macOS don't | Nothing in units, but a set of its own for programs under such a kernel |

**Not offered, and the identity registers say so:** SVE, SME, the performance monitor, memory tagging, BTI, access and dirty flags set by the CPU, 52-bit addresses, pages of 64 KiB, RNDR, RAS, FEAT_AFP, AArch32 at any level, and FPCR's bits that trap exceptions. Virtual addresses have up to 48
bits; on x86-64 a kernel that uses all of them runs slower than one with 47 ([README.md](../README.md#known-limits)), and is refused in QEMU so far (section 5). FEAT_FP16 and FEAT_FHM are there, but on x86-64 only machines for macOS, which are those with Apple's AES engine or vCPUs numbered in a row, are told of them:
x86 calculates in single precision for each operation in half precision and converts before and behind it, where a program that isn't told converts once. [`el1`'s `identity.rs`](../crates/el1/src/identity.rs) has every field, beside an Apple M3's.

An arm64 host has these differences and a few of its own: [arm64-host.md](arm64-host.md).
