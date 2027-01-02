# Plan

What Rootstock is to do, what is proven, what is decided and what is open. [speed.md](speed.md) says how fast it is, [suspend.md](suspend.md) how a machine is suspended,
[differences.md](differences.md) where it differs from an ARM CPU, [interfaces](interfaces/README.md) says how the parts meet,
[arm64-host](arm64-host/README.md) how it works on an arm64 host, and [measurements](measurements/README.md) holds the numbers behind the decisions, with what was tried and left out.

**The goal:** arm64 and arm64e systems and programs, unchanged, on CPUs that can't run them:
- **on x86-64**, by translating their code, as fast as the same program built for x86-64 and run on the host itself. `cargo xtask speed` measures it so, program by program;
- **on plain arm64**, whose CPUs lack what Apple's have (pointer authentication, LSE atomics, pages of 16 KiB and more), by running the code in place and replacing only what the CPU can't do.

macOS is the hardest guest and the one that decides most of the design: a large kernel and libraries in arm64e, a desktop, hours of use. It isn't the only one. Every change is tested with Linux, with programs that need no system at all, and
with single programs in an ordinary process.

## What is proven, and where

Only what has run. "Zen 4" is a Ryzen 7 or 9 of the 7000 and 8000 series, "Core" one of the 13th generation, "A72" a Cortex-A72. A dash means that nobody has tried it.

| | Zen 4, Linux and KVM | Core, Linux and KVM | A72, Linux and KVM | Windows |
|---|---|---|---|---|
| Recorded instructions of a real ARM chip | Right but for [section 6](differences.md) | The same | Right, those that `inplace` replaces | - |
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

**What isn't proven:** any other CPU; macOS with more than 24 vCPUs, or for more than some minutes with more than 14; macOS for a whole day; a host that sleeps ([2.6](suspend.md)); macOS on an arm64 host.

## 1. Decisions

| Question | Answer | Why |
|---|---|---|
| Where the translator runs | In a program of its own, the monitor, on the bare CPU of a virtual machine | Page tables, faults and interrupts are the CPU's own then. A load of the guest is one load of the host |
| Registers | 8 ARM registers are always in x86 ones, and 3 more are each unit's to choose. The state is behind `rbp`, the return stack in `rsp` | 4 to 10 % fewer instructions than with 11 fixed ones in six of nine programs, about the same in two, and 5 % more in gzip ([measurements](measurements/better-code.md#registers)) |
| Pointer signatures | **Signing gives the plain pointer and checking never fails, on every host** | Speed. It costs protection: [section 6](differences.md) |
| How a program finds its code again | A page's code is kept in a file by the digest of its ARM words, for every start and every program | A second start translates next to nothing anew |
| Address width | 47 bits for programs and 47 for the kernel, or 48 for each once the guest's kernel asks for them | x86-64 has 48 for both together. With 48 a constant is added to each address, and each access asks whether it is the monitor's: with 47 nobody pays for that. Tables of five levels would do it for nothing, and none of the four PCs asked has them |
| SVE, SME, the performance monitor, memory tags | Not offered to the guest | Linux and macOS run without |
| Devices | The VMM's: QEMU, or `run-vm` in tests | They have nothing to do with the CPU |
| The guest | Unchanged | It is what we are for |
| A second, optimizing translation of hot code | No. It was built, was never on for users, and has been taken out. Our branch `second-versions-kept`, which is not published, has all of it, in its history | Real programs were slower with it in 12 of 12 comparisons on 28 December 2026 ([measurements](measurements/README.md)) |
| Making known code once more while a virtual CPU rests, by the ways that its branches took | No. It was built, was on for users until 0.1.0-beta.10, and has been taken out. The same branch has it, at its end | Such units took a fifth more room, and the kernel's two fifths. Six real programs were not steadily faster by them, nor was a login of macOS ([measurements](measurements/where-code-lies.md#where-code-lies-and-what-a-cpu-guesses)) |

## 2. The pieces

### 2.1 Translator (`a64`, `state`, `xlate`, `cache`)

One pass over a page's reachable ARM code makes units of x86-64 code: flags joined with their use, address pairs and compare-and-branch fused, and for each unit a table that says where every ARM register is at every instruction. So a
fault anywhere gives the exact ARM state. Units are linked with each other, returns go by the CPU's own return stack, and code that changes is dropped when the guest says so, as on ARM.

What is left to gain in the code itself is small, piece by piece: [measurements](measurements/README.md) has some twenty ideas that were built or counted, with what each gave. Read it before you try one.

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
- **The state's bytes**, kept and given back unread, if machines are to be suspended ([2.5](suspend.md)).

`run-vm` does all of it in a few thousand lines for KVM, and is the example to read. What KVM offers beyond that (stolen time, a hint that a vCPU has no CPU, a yield to one) is used where CPUID names it, and nothing depends on it.

### 2.4 macOS as a guest

macOS runs on QEMU's `vmapple` machine. Its kernel and libraries are as Apple ships them: in a start of macOS 26.6.2 on 26 December 2026, all 10,145,792 words of the kernel's executable segments in memory were those of the file on its disk.

What it needs beside the monitor are other projects:

- [Ambrosia](https://github.com/steelbrain/ambrosia), the firmware that loads macOS's kernel. It runs translated, too. From 0.1.7 on it leaves the kernel as it is; earlier versions start macOS as well, but change its kernel.
- [reims-vgpu](https://github.com/steelbrain/reims-vgpu), the graphics device, with the kexts and the Metal driver that macOS loads for it, and `reims-ctl`, which sets up and starts the machines.
- [qemu-reims-vgpu](https://github.com/steelbrain/qemu-reims-vgpu), the QEMU that has this device. Our accelerator goes on top of it.
- [metal2vulkan](https://github.com/steelbrain/metal2vulkan), which reims-vgpu uses to run Metal's shaders on the host's Vulkan.

[What macOS's kernel asks of the CPU](measurements/macos.md#what-macoss-kernel-asks-of-the-cpu) lists every register and call that is out of the ordinary, and what the monitor answers.

### 2.5 Suspend and resume

On a page of its own: [suspend.md](suspend.md).

### 2.6 When the host sleeps

On a page of its own: [suspend.md](suspend.md).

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
| **M2 Instructions right** | Every recorded case equal to the real chip's, faults included | Passed on both CPUs, but for [section 6](differences.md). Rare operands are still being added |
| **M3 Linux to a shell** | 100 starts, no failure | Passed: 100 of 100 in `run-vm`, 133 of 133 in QEMU, on 1 and 4 vCPUs |
| **M3b Translations kept** | A second start makes less than a tenth of the first one's translations again | Passed: 56 of 5,134 units for Linux |
| **M4 macOS answers over SSH** | No unknown register or instruction in its log | Passed, macOS 26 and 27 with 1, 2, 4 and 8 vCPUs. 41,986 instruction cases replayed six times inside macOS had no wrong answer |
| **M5 Desktop** | Its programs work for an hour without a crash, then an orderly shutdown | Passed. macOS 26.6.2: 61 minutes at 10fbacc3. macOS 27.3: 92 minutes at 30d5734fe, 60 of them in use; then each of its 65 programs was opened once, and none crashed. That says that they start, not that all in them works |
| **M6 All vCPUs, 3 times QEMU's own translator** | SSH after a third of its time or less; the litmus tests clean | Passed: 19 % of its time, with 4 and with 8 vCPUs ([table](measurements/macos.md#how-fast-macos-26-started)) |
| **M7 Native speed** | Real programs in the virtual machine as fast as their x86-64 builds on the host, in the middle | **Not reached.** Ten real programs on Linux are at 80 % in the middle, from 58 % (Python) to 108 % (SHA-256). Programs that start others are further off: [speed.md](speed.md) |

**Where macOS falls short today:** when other programs keep the PC busy, it waits noticeably for its turn, and a menu that opens in 0.2 s may then take seconds. Give a machine no more vCPUs than the host has CPUs free for it. A login costs about twice the CPU time of the same login in a virtual machine
on an Apple M3 Max (one start each, 27 December 2026).

### How fast whole programs are, for M7

On a page of its own: [speed.md](speed.md).

### On an arm64 host

| | Done when | Where it stands |
|---|---|---|
| **A1 Programs** | Programs built for Apple's CPUs, with signed returns, pointers and data, run in a process on an ARMv8.0 CPU | Passed: busybox, Lua, SQLite, OpenSSL's hashes, a C compiler and CPython with their own tests |
| **A2 A guest** | A Linux that needs 16 KiB pages, LSE and pointer authentication starts in a virtual machine there and runs those programs | Passed, under an unchanged QEMU, on 1 to 4 vCPUs. Signed programs run at 80 to 98 % of the speed of plain ones in an ordinary machine, what lives on system calls at 30 to 67 % ([table](arm64-host/README.md#how-fast-it-is)) |
| **A3 A kernel that signs** | A bare kernel with keys of its own, and programs with a key each, says what an Apple chip says | Passed. As no signature is checked here, it shows that a right kernel runs right, not that a wrong one is caught |
| **A4 16 bytes at once** | The litmus tests of 16 bytes pass for a guest that is told that it has FEAT_LSE2 | Passed. It costs programs 11 % in the mean. Stores by way of SP or X29 are left out |
| **A5 Much code** | A program laid out as macOS's shared library cache runs right | Passed, for one program at a time |

Everything ran on one kind of CPU, a Cortex-A72. A full macOS isn't part of this. What such a CPU could do for itself if it has pointer authentication is in [arm64-host](arm64-host/README.md#a-host-with-feat_pauth); it was not tried.

### What the monitor takes of the host's memory

On a page of its own: [speed.md](speed.md).

## 5. What is open

In the order in which it counts:

1. **Speed**: programs that start others, compilers and browsers ([speed.md](speed.md)).
2. **A busy host.** vCPUs that wait for a CPU hold up the others. The monitor naps and yields where KVM tells it of that, and it is still the most noticeable fault.
3. **Windows as a host** (below).
4. **The accelerator for QEMU** in a form that others can build.
5. **Debuggers in the guest**: gdb and lldb set breakpoints and watchpoints and step through programs of Linux, and lldb through ones of macOS 27.3. arm64 hosts have none of it. What a kernel can't have for itself is in [section 6](differences.md).
6. **Other CPUs.** Zen 2 first: the guest is promised that 8 bytes anywhere inside 16 aligned ones are read and written at once, and AMD promises it for 8 aligned bytes only. Zen 3 does it ([interfaces/rules.md](interfaces/rules.md), rule 9). `cargo xtask vm bare` and `WHOLE_MS=5000 cargo nextest run -p xlate --test whole` tell whether a CPU does it.
7. **Intel programs in macOS, by Rosetta.** macOS runs none as long as AIDR_EL1 says that the CPU lacks what Apple's have for them, and here it is 0. The kernel turns those abilities on for each thread of such a program by ACTLR_EL1, which reads 0 here. x86's order of memory is there for everybody ([interfaces/rules.md](interfaces/rules.md), section 9, rule 9), but not the rest: PF and AF, two of Intel's flags that ARM has no place for, and x86's numbers by FPCR (FEAT_AFP). The kernel also reads and writes S3_6_C15_C8_3 for each thread of such a program, without asking whether it is there, and stops if it isn't. It keeps what is written (`el1::INTEL_FLAGS`).
8. **A host that sleeps** ([2.6](suspend.md)).
9. **Kernels with 48 bits of address and pages of 16 or 64 KiB.** By calculation Linux 6.12 has its list of all pages in the last TiB of its half then, where x86 has no address for the kernel in the first layout, so each access there is done by hand. How slow such a kernel is has not been measured; those that were have pages of 4 KiB.
10. **How the monitor's memory is divided for a start with a full translation file.** Its pages come whole, which is much code and few notes: one start of macOS 27.3 with 2,288 MiB would have had both full with notes at some 0.43 of programs' code (30 December 2026), and a first start gets 0.58. The last four starts' numbers bring it there one by one. What is in the file is known before the first unit comes and could say it at once.
11. **Programs against the registers on an arm64 host**: no test yet has a program go for another vCPU's and the kernel's registers there, as `window` of `crates/bare` does on x86-64. By its design `monitor-arm64` keeps them out of a program's
   reach: each vCPU has tables of its own, and a program's have only what its level may touch.

### Windows

macOS 27.3 comes to its desktop there, and Linux to a shell, under QEMU with an accelerator of its own (29 December 2026, a PC with an i7-8700B). macOS 27.3.1 has run on one with an AMD CPU too, a Ryzen 5 7600, for 95 minutes, as [a contributor reported](https://github.com/steelbrain/qemu-reims-vgpu/pull/38). The monitor is the same file; what differs is the VMM. [windows.md](windows.md) says what runs and what is missing:
suspending, and memory that is ready before it is touched. AMD's and NVIDIA's cards are untried.

One image of ring 0 ran under the Windows Hypervisor Platform and, byte for byte the same, under KVM on 28 December 2026 ([all numbers](measurements/hosts.md#kvm-and-the-windows-hypervisor-platform)). What the monitor needs is there, and most of it costs 1 to 3 times what KVM's does. Three things don't:

- **The first touch of a page of the guest's memory takes 10 µs**, some 20 s for 8 GiB. The platform can make memory ready before, at 0.8 µs a page.
- **A short sleep ends 20 to 30 µs late**, and KVM's hardly at all. The monitor has to watch longer before it halts.
- **Nothing says that a vCPU has no CPU**, and none can hand its own to another. On a full host that will be felt most.

## 6. Known differences from an ARM CPU

On a page of its own: [differences.md](differences.md).
