# bare

Small ARM programs that run without an operating system, each about one subject, and what a real ARM chip made of
them. They say whether a machine treats exceptions, system registers, page tables and the rest as ARM does.

| Program | Subject |
|---|---|
| `exceptions` | Entry and return of every kind of exception, with ESR, FAR, ELR and SPSR, at EL1 and EL0 |
| `registers` | Which bits of each system register keep what is written |
| `psci` | vCPUs switched on and off |
| `steps` | One instruction at a time, as a debugger has it: what each kind leaves behind, at EL0 and EL1 |
| `points` | Breakpoints and watchpoints in a CPU's registers, for EL0: where each form of load and store stops, and whose comes first. Then a second vCPU runs the same code and uses the same memory, first with none and then with others |
| `floating` | Floating point switched off and on, and at its first use, as kernels do |
| `halves` | Every instruction in half precision, at both levels: what it makes of numbers of all kinds, with three settings of FPCR. A machine may say in its ID registers that it has none, but has to run them for programs that don't look |
| `signed` | Signed returns, calls and loads, and the checks behind them, at both levels, many times over; constants among such code, read by loads of all kinds |
| `paging-16k`, `paging-4k` | Page tables with either granule: rights, sizes, faults, memory types, TLBI, address spaces, AT |
| `timers` | Both timers, their interrupts, and loops that are interrupted |
| `interrupts`, `interrupts-smp` | The GICv3: priorities, preemption, both ways to end an interrupt, groups, SGIs between vCPUs |
| `wakes` | vCPUs that wait in every way for one another's interrupts, their timers and a device, while the pages of the code they wait in change. A lost interrupt stops it, and it says what each vCPU waits for |
| `handoff` | Work for a vCPU that sleeps: whether a number stored before an interrupt is there for its handler, and whether who goes to sleep and who has work for it can miss each other |
| `messages` | What systems hand messages on with, each as a whole, with 2 and 4 vCPUs at both levels: a queue whose tail is swapped and linked afterwards, a port with a lock that hands a message to who sleeps for one, a lock and semaphores whose waiters sleep, a list with a count beside its head, sums by each form of an atomic, and `wfe` until another one's store. By atomics with the least order, with all of it, and by exclusives, while a timer interrupts everybody at any place. Nothing may be missing, come twice or in another order, and nobody may wait for 3 seconds |
| `rests` | Sleeps that the vCPU's own timer ends and nothing else: by `wfi`, by PSCI and by the call for a kick, with interrupts masked and let in, by either timer, between waits of 1 us to 10 ms. The other vCPU sends nothing, and says so if one doesn't end within 3 seconds |
| `kicked` | What ends the call by which macOS's kernel sleeps until a lock is given to it: a kick, also one from before or in the moment of an interrupt, and an interrupt that is let in, but not one that is masked, which a `wfi` ends for. On one pair of vCPUs, then on two at once |
| `threads` | Threads that a timer stops at any instruction, about 20,000 times a second on each of 4 vCPUs, and that another vCPU takes up: every register that EL0 has changes in each turn, and has to be at the end what it is without an interrupt. What they share by CAS, CASP, LDADD, exclusives and an allocator's free list has to add up, also while its pages move |
| `exclusives` | Exclusive and atomic instructions, locks, `wfe` and the order of memory, on 4 vCPUs. One is a list whose first node others take and give back between a load-exclusive and its store |
| `code` | Code that changes, at both levels, under another address and by another vCPU |
| `order`, `order-first`, `order-last`, `order-all` | The [litmus tests](../litmus) of the order of memory at EL1, on up to 4 vCPUs, or twice at once on 8: by one mapping, or by two of which the first, the last or all of them use the other |
| `order-el0` and its three | The same at EL0, by addresses without a tag and with one |
| `remap` | Pages taken away, closed to stores and changed for others while 3 vCPUs use them |
| `overtaken` | Entries that change without a TLBI: one that another vCPU takes away and gives back while a number behind it is added to, and code that loses its access flag as it runs |
| `recode` | Code that gets another page, other bytes or other tables while 3 vCPUs run it, and loops without end that they are to leave then |
| `regions` | Programs on 4 vCPUs that share tables of global pages, in several sets, while tables come, go and are used again |
| `hot` | Loops made at random with calls in them, on 2 vCPUs, each run many times, while timers interrupt it and pages of its data and code go and come back. Each run has to end as the first one did |
| `allocator` | Blocks of memory that threads take, fill, hand on and give back by one word, as allocators do it, in processes that begin and end on 4 vCPUs, while their pages are closed, copied, taken away and used for something else at once. No block may have two owners, and nobody may store behind a `dsb` to what was closed. A short run may miss a race here too |
| `endings` | Short programs of two threads that start and end on 4 vCPUs, with fewer ASIDs than programs, and frames and tables used again at once |
| `again`, `again-smp` | Accesses that fault, are mended and tried again: interrupts, timers, PSTATE, flags, exclusives, other tables, and other code, that come between |
| `tables` | Jump tables, pointers of stubs and the word behind a call that change after the code that goes by them has run, at both levels |
| `pointers` | Stubs between libraries whose pointers change, and the pages of these and of the code, at random and against a model; then another vCPU writes the pointers |
| `devices` | Registers of a device, by the same loads and stores again and again: every register and flag beside them; an address that is a device's, then memory's, another space's or nobody's |
| `whole` | Stores of 16 and 32 bytes, which a machine may do by other means to make them one step: what they write, how they fault, in memory of every type and with the MMU off, and between LDXR and STXR |
| `keys` | A kernel that signs its returns, its pointers and the registers it saves with keys of its own, and seven programs with other keys that sign theirs, on 4 vCPUs: a timer interrupts the programs, and any vCPU goes on with one. A key that isn't changed at an entry or exit ends a program on a CPU that checks |
| `pieces` | 17,200 functions in 500 MiB of code that lies as macOS's shared library cache does: pieces of 125 MiB, at no multiple of 32 KiB, with 1.1 to 4 MiB between two of them. A machine that puts code of its own within a branch's reach has only these gaps for it. It says how long a call takes, and that with much room between the pieces |
| `gaps` | 2,640 pages of code full of an instruction that not every CPU has, on 4 vCPUs, with nothing mapped near them. A machine that puts code of its own there runs out of room, and starts anew while others run that code. Then one vCPU writes to page table entries that say that nothing is there, as 3 run code near it |
| `evicted` | A program maps something at one place near its code after another, 7 in turn, as 3 other vCPUs run that code, which is full of instructions that not every CPU has. A machine that puts code of its own there has to leave at once. Then each of the 4 vCPUs looks whether it reads and runs what is mapped there now, and whether the code still counts right |
| `wide` | A kernel and four programs, by turns on 4 vCPUs, of whom each comes to 10,000 pages that lie 2 MiB apart. A machine that makes page tables for its CPU from these needs one for each page, so each of the five wants more than all that there is room for |
| `straddle-16k`, `straddle-4k` | Loads and stores of every form over the ends of pages, which go and come back in another frame while a block runs, against a model |

All programs are one flat file, built for `aarch64-unknown-none-softfloat`. A machine loads it at `LOAD` and enters it
there with a program's number in `x0`. The program writes lines to the serial port and switches the machine off. The
[library](src/lib.rs) says the rest: where memory and devices are, the list of programs, each one's recorded answer, and
`differences`, which compares.

`BARE_ONLY=NAME cargo xtask vm bare_programs_see` runs one of them. `cargo xtask vm --checks bare_programs_see` has the monitor
compare what vCPUs may enter with ARM's tables meanwhile: see the monitor's [`checks.rs`](../monitor/src/checks.rs).

Those of `order`, `remap`, `overtaken`, `recode`, `regions`, `hot`, `endings`, `straddle`, `wakes`, `handoff`, `messages`, `keys`, `gaps`, `evicted` and `threads` look for races between vCPUs, and a short run may miss one. `BARE_EFFORT=10 cargo xtask vm
bare_programs_see --profile long` has them do ten times as much. `BARE_CPUS=8` gives the first four 8 vCPUs in place of
4: two sets of 4 run each litmus test side by side, and in the others 7 use what the first one changes, or all 8 share
the tables. `BARE_CPUS=3` gives them 3, all but `order`, whose tests need 4, for a machine with 3 CPUs to spare: a race needs vCPUs that run at the same time.

Each `order` program has time for 12 combinations of a shape's ways. The eight together run every way of each vCPU, which a test of
[litmus](../litmus) asks. No other program chooses by steps: they go through all of a list, or draw from it by a random number with a fixed seed, many
times as often as it is long (`hot`, whose lists are the longest: some 2,400 times from 89 instructions, and 300 times from 21 groups).

## Cases

The programs that measure, each in the shape of something that is slow in a real system: [cases.md](cases.md).

## Recordings

`answers/NAME.txt` is what a program of `src/programs/` wrote on an M3 under Apple's hypervisor, with nothing of macOS in the machine. On an ARM Mac:

```sh
cargo xtask referee                     # run all and compare
cargo xtask referee psci                # one
cargo xtask referee --record psci       # record it anew
```

The machine around the CPU is [`run-hv`](../run-hv)'s, so PSCI's answers are by Arm's specification and not the chip's.
The interrupt controller is the framework's, in software: where it isn't what the specification says, the program leaves
that out.
Lines that begin with `#` are remarks and never compared. What else the architecture leaves open is said at the top of
each program, and left out of what it writes.

## Where things are

- `src/programs/`: the programs. `src/programs.rs`: which name is which.
- `src/cases/`: those that measure, in the same way; `common.rs` has programs with tables of their own, and code for EL0. What starts them is `examples/case.rs` in [`run-vm`](../run-vm).
- `src/mmu.rs`: page tables, and the move to the high half that most programs begin with.
- `src/cpu.rs`: exceptions as values, `tried!` and `tried_el0!` among them. `src/start.rs`: the first instructions and the
  exception vectors.

A new program is a file in `src/programs/`, a line in `src/programs.rs` and one in `PROGRAMS`, and an empty
`answers/NAME.txt` until it is recorded.
