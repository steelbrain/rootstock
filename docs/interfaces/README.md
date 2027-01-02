# Interfaces

How the parts of the translator meet. A change here is a commit of its own, read by whoever works on either side of the call. Everything else inside a crate is
free to change. **Bold** marks the rules that everything else leans on.

## The pages

A section keeps its number, by which code and other pages name it. Sections 7, 8 and 12 have several pages.

| Page | Sections |
|---|---|
| [state.md](state.md) | 3: the guest CPU in memory, which host registers have what, the forms of the flags |
| [decoder.md](decoder.md) | 4: what the decoder says of an instruction, and how instructions are tested against a real chip |
| [translator.md](translator.md) | 5: what the translator is asked and gives, and what a unit may rely on |
| [host.md](host.md) | 6: what the runtime needs of whoever runs units: entering them, memory, faults, stubs |
| [cache.md](cache.md) | 7: units in memory, lookup tables, guesses, pages that sleep, what is kept of ARM's words |
| [runs.md](runs.md) | 7: pages that belong to no program, and how a vCPU comes to have found them |
| [translation-file.md](translation-file.md) | 7: the file that keeps units across starts |
| [monitor.md](monitor.md) | 8: rings and rights, single steps, breakpoints, PAN, the x86 page tables |
| [wide-machines.md](wide-machines.md) | 8: how a guest kernel with 48 bits of address fits into x86's |
| [vmm.md](vmm.md) | 8: the memory and the calls that QEMU, or another VMM, and the monitor share |
| [rules.md](rules.md) | 9: the rules that keep the translation correct, by number |
| [checks.md](checks.md) | 10: how a change is checked |
| [page-marks.md](page-marks.md) | 12 to 12.5: why pages of code belong to no program, the marks by which a vCPU knows a page, and what takes them |
| [pages-without-a-space.md](pages-without-a-space.md) | 12.6 to 12.12: new units and pages, the same page elsewhere, finding without a lock, runs, costs, what is open |

## 1. The whole in ten lines

For a whole system, QEMU starts a KVM virtual machine whose one program is the **monitor**. The guest's memory is the VM's memory. The monitor runs in ring 0, turns ARM code into x86-64
code with the **translator**, and lets it run on the CPU: ARM programs (EL0) in ring 3, the ARM kernel (EL1) in ring 0. A guest address is used as it is, so an ARM
load is one x86 load. The x86 page tables are filled by the monitor from the ARM ones, page by page, when first touched. Devices stay in QEMU.

For a single program the same translator and runtime work in an ordinary Linux process, `run-user`, which also answers its system calls; the tests use it too.
On an arm64 host nothing is translated: `inplace` replaces only the instructions that the CPU lacks ([arm64-host](../arm64-host/README.md)).

## 2. Crates

| Crate | Owns | `no_std` |
|---|---|---|
| `a64` | ARM word to typed instruction; what it reads, writes, and whether it can fault | yes |
| `unit` | What passes from the translator to the cache and the monitor: `Unit` and all it is made of, `Ctx`, `SpaceId`, the ids of runtime entries. And what the translator is told of a page beside its words: `Hints`, `Peek`. No logic but a structure check | yes, `alloc` |
| `state` | The guest CPU in memory, the register plan, flags forms | yes |
| `el1` | What a CPU does between programs and a kernel: system registers and where a vCPU keeps each, exceptions, timers, PSCI; what an access may end in (`Fault`, `Leaf`). Pure logic | yes |
| `xlate` | Instructions in, a `Unit` out: x86 bytes, entries, side table, relocations. `Maker` has the settings of one machine | yes, `alloc` |
| `by-hand` | What a unit leaves to Rust: rare instructions, and the loads and stores that must not be done in it. `Translator`, which is that and `xlate` as the runtime asks for them | yes, `alloc` |
| `image` | A unit as bytes, as the cache and the translation file have it, and several units as one | yes, `alloc` |
| `made-of` | For build scripts: the digest of all sources that a crate is made of, its own and those of each crate that it depends on | no |
| `cache` | Units placed in memory: keys, lookup tables, links, dropping, reuse of space; the translation file | yes, `alloc` |
| `runtime` | The loop around units: finds, makes, links and enters them, does what stubs ask for, turns faults and interrupts into the exact ARM state. The `Host` and `Translate` traits | yes, `alloc` |
| `mmu` | Reading ARM page tables; each vCPU's x86 tables that stand for them; what a TLBI drops, and the wait for it. Pure logic over a trait for the machine | yes |
| `aes` | The AES engine of the `vmapple` board as macOS uses it: its registers, its commands, the cipher | yes |
| `suspend` | The state of a machine as bytes: out of one monitor, and into another. Pure logic | yes |
| `gic` | GICv3 distributor, redistributors, CPU interface. Pure logic | yes |
| `regret` | Which bounds throw something away, and in a monitor that counts: how often that was needed again, and what it cost. `cache`, `mmu` and `runtime` tell it; without the feature `counts` every call is empty | yes |
| `inplace` | For arm64 hosts ([how](../arm64-host/README.md)): which instructions the host's CPU can't do, and what takes their place. Pure logic | yes |
| `monitor` | The program: start, x86 tables, vectors, system registers, exceptions, timers, all vCPUs, devices' exits | yes, own allocator |
| `monitor-arm64` | The same program for arm64 hosts, by `inplace` instead of the translator: start, page tables, copies of code and their stubs, all vCPUs | the program |
| `abi` | What QEMU (or `run-vm`) and the monitor share; writes the C header | yes |
| `linux-user` | What a static arm64 Linux program needs around its code: loading its file, its first stack, the answers to its system calls | no |
| `run-user` | Test host: a Linux process that runs units on given state and memory, and static ARM programs. On an arm64 host it runs them in place, by `inplace` | no |
| `run-vm` | Test host: a small KVM machine for the monitor, with a UART and a timer, no QEMU | no |
| `speed` | Small programs run by this CPU and translated from ARM, side by side: `cargo xtask speed` | the programs |
| `a64-tests` | Instruction cases, the recorder that runs them on a real ARM chip, the comparer | no |
| `litmus` | Litmus tests of the order of memory as data: what each vCPU runs, and which outcomes ARM forbids | yes |
| `bare` | Small ARM programs without an operating system, for `run-vm` and QEMU, and what a real ARM chip made of them | the library, yes |
| `disk` | One read of a virtual machine's disk, taken apart by time: a driver for `bare`, and a program for x86-64 beside it | the library, yes |
| `run-hv` | Runs `bare` on an ARM Mac's own CPU, under Apple's hypervisor | no |

**What a unit is made by** is `xlate` and `image` with the crates that these depend on: `a64`, `unit`, `state`, `el1` and `gic`. Nothing else has a say in its bytes but the ARM words, what the translator is told of the page, for which it is right in any case, and the settings in `Maker`.
So these two depend on no crate that has to do with where a unit lies or how it is run: not on `runtime`, `cache`, `mmu` or the monitor. An address or an offset from there gets into a unit by a `Reloc` alone, which is filled in when it is placed, or it is a setting. The translation file goes by this: it keeps what was made by the same sources and settings, whatever
else has changed ([section 7](translation-file.md)).

`mmu`, `gic`, `cache` and `a64` have no unsafe entry to hardware, so their tests run in an ordinary process on any host.

## 11. Conventions

Rust 2024, the toolchain in `rust-toolchain.toml`, `#![forbid(unsafe_op_in_unsafe_fn)]`. License: GPL-2.0-or-later OR LGPL-3.0-or-later. No code copied from GPL or unlicensed projects; from an MIT or
0BSD one only with its notice, named in the commit. No Apple code in the repository, nor anything translated or recorded from it. No names of machines, people or paths in any text.
