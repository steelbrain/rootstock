# speed

How fast translated code is beside this CPU's own: small programs, compiled from one Rust source for x86-64 and for
ARM, run both ways, and in Linux on the monitor too.

`cargo xtask speed` builds both and compares them. It needs Linux on x86-64.

| Command | What it says |
|---|---|
| `cargo xtask speed` | For each program the best time of either side, the share of native speed by time and by cycles, how many instructions the CPU does for each native one, and what translating cost |
| `cargo xtask speed NAME...` | The same for these programs |
| `cargo xtask speed --hot NAME` | Where the time of the translated program goes: ARM beside x86-64, with the share of the cycles at each ARM instruction. It needs `objdump` |
| `cargo xtask speed --cost [NAME...]` | Which kinds of ARM instructions cost most, over all programs with the same weight: how often each kind runs, how many x86 instructions one takes, and what part of all those beyond the first are. The programs count this themselves, exactly. It needs `objdump` |
| `cargo xtask speed --vm [NAME...]` | The least time of each by this CPU, translated in a process, and in a virtual machine: Linux on the monitor, with the ARM file as its only program. It needs `/dev/kvm`, and `ROOTSTOCK_LINUX` naming a directory with an arm64 kernel, `Image-16k` (what one needs: [run-vm](../run-vm)) |
| `cargo xtask speed --kernel [NAME...]` | Nanoseconds of what a kernel does for programs, from the second list below: in this machine, in an ordinary virtual machine of it, and in Linux on the monitor. The ordinary one needs `qemu-system-x86_64`, and a kernel like the ARM one beside it, `bzImage-x86`; without that its column is empty |
| `cargo xtask speed --where NAME...` | Where the time of one of these programs goes in Linux on the monitor: everything that translated code is left for while it runs, how often, and for how long. `--where --whole LINES DIRECTORY [NAME...]` says it of each of the programs below, for a start with an empty translation file and one with what that left, and how often KVM left the virtual machine meanwhile, by its own count of the causes; `cargo xtask budget` on what it prints makes the table of shares |
| `cargo xtask speed --whole LINES DIRECTORY [NAME...]` | The speed of whole programs, made elsewhere, in the same three places, but on the monitor twice: the first time with an empty translation file, and again with what the first left there. `LINES` has a line `NAME PROGRAM ARGUMENT...` for each; one with the name `NAME:4` gets 4 CPUs. They run in `DIRECTORY`, which has their data in `src`, `cc`, `python` and `text`, and the programs themselves in `x86_64` and `aarch64`. `scripts/programs/loads` is such a list; `loads-with-processes` beside it has what starts processes of its own, which `cargo xtask programs` can't run. `loads-large` has a build with a real compiler, Go's, on ten packages of its library, whose directory `scripts/programs/large.sh DIR PROGRAMS` makes on an x86-64 host. `loads-kernels` has the parts of `src/kernels.c` one by one, loops as benchmarks and apps have them: a cipher, pictures, video, a ray tracer, products of bytes and others |

In the machine each run is a process of its own, and its time has that kernel's page faults in it, as the native one has
this kernel's.

`--kernel` and `--whole` are made for a machine that does other work too. The places take turns with one program,
directly after each other and on whichever cores have the least to do then, with all their threads. What counts is the
time that the process, or the machine's process, ran on a CPU: while the kernel runs somebody else there, it stands still.
Only programs of `--kernel` that need several CPUs, and wait for each other, are timed by the clock. Each share is of two
times of one turn, and the table has the middle one of all turns, with the least and the most. A row whose native time
differs by more than a tenth between the turns is marked as doubtful. Beside that is the most that other programs had of
these cores' time in a turn. The programs of `--kernel` are short: they have 20 turns, and the 5 count in which others
had the least. Whole programs asked for by name have 15. After 7
minutes no further turn begins, if there are 5.

On a machine that is kept free for it, `ROOTSTOCK_OTHERS_MOST=5` leaves out a turn in which others had more than 5 % of a
program's cores, says so and does it again. After 20 such turns it leaves
out no more, and marks a row as doubtful if a turn counts that is over it.

A machine whose free memory is in small pieces gives a virtual machine few huge pages, and stops its vCPU to make some.
`ROOTSTOCK_STARTS=FILE` appends a line to that file for each start, of the huge pages that the host gave meanwhile.

To compare two monitors, have `ROOTSTOCK_MONITOR_BEFORE` name the earlier one: it takes part in the same turns, in a
column of its own. Both must speak to the same `run-vm`.

`--whole --memory LINES DIRECTORY [NAME...]` says how much of the time is memory and not instructions: page walks, code
that was not in the first cache, and cycles that waited for either, of the program's own code in the three places. It
has the counts of Zen 4 and of the large cores of the 12th to 14th Core. `--branches` in place of `--memory` gives
cycles, instructions and the branches guessed wrong, in all, to an address in a register and by returns. `--slots` in
place of `--memory` says what becomes of the 6 operations that a cycle has room for: done, of a wrong guess, not there
from the front end, or not taken by the back end; how many branches were guessed wrong; and how much the core's other
thread ran, which takes its part of the decoders and of the op cache. Where that is more than about 1 %, hold the
numbers of one place against the other's only.

`--whole --rounds LINES DIRECTORY [NAME...]` runs each program 50 times in one machine, and gives the time of the first
rounds and of the 10th to 14th and the 46th to 50th: a system that has long been up must not be slower than a fresh one.

`scripts/programs/compare.sh OTHER PROGRAMS LARGE` times `build` and `compiler`, on one CPU and on four, on this version and on the one in the
directory `OTHER`, by turns, each with its own tools, so that the two may speak different interfaces. GitHub runs it each night against the last version.

`--whole --one-file LINES DIRECTORY` is a test and measures nothing: the programs run twice with one translation file for
all of them, and must write what they write in this machine.

Each program has a start of the machine of its own. One of `--kernel` runs twice there, and the second time counts: its
kernel's code for it isn't new to the translator then. Before a whole program one that does nothing has run.

Cycles and instructions are the CPU's own counts of this process outside the kernel, by `perf_event_open`. On a machine
that does other work too, trust them more than the times. A count that the CPU didn't keep all the time, as its few
counters had other things to count too, isn't shown.

## The programs

Each has the shape of some common kind of code. They have copies and random numbers of their own, so that no library made
for one CPU helps it.

| Program | What it is |
|---|---|
| `deep` | 32 calls deep and back |
| `hash` | A hash table |
| `interp` | An interpreter: a branch through a table for each instruction |
| `json` | A parser |
| `library` | Copies, fills, lengths and comparisons of bytes with vector registers, as C libraries have them |
| `lz` | A compressor of bytes |
| `matrix` | The product of two matrices of `f32`, by fused multiply-adds on vector registers |
| `msort` | A merge sort with a comparison called through a pointer |
| `nbody` | Bodies that attract each other, in `f64` |
| `objc` | Methods found by name, and counts of references |
| `picture` | A decoder of pictures or video: inverse cosine transforms of 8 by 8 numbers, added to the pixels, with saturating vector instructions |
| `quantize` | Sums scaled to bytes, rounded and with no overflow, as neural networks, codecs and sound have it |
| `scanner` | A search for many patterns at once, as programs against malware do it: a table of states, and small programs of steps for what may be a match |
| `script` | A hash as a JavaScript engine makes it without a compiler: doubles, each tested for an integer of 32 bits |
| `sha256` | SHA-256 in plain arithmetic: more values at once than x86-64 has registers |
| `simd` | Loops that a compiler makes vectors of |
| `sort` | A quicksort |
| `strmem` | Loops over text, byte by byte |
| `tree` | Recursion, over numbers and over a tree |
| `wide` | An application: hundreds of small methods found by name, calls between libraries, counts of references. It misses the caches of code as often as programs of macOS do, so judge by it what changes how many bytes code has, or where it lies |

Those of `--kernel` do one thing many times. `cargo xtask speed --kernel` says what beside each: a system call, a
signal, a file by its name, fork and exec, a byte or a wake there and back, memory mapped and touched, and a file in memory. They are one
small static program for either CPU, without a C library.

## Where things are

- `src/programs/`: a file for each; `src/room.rs`: what they have in place of a C library.
- `src/host.rs`: runs and compares; `src/count.rs`: the CPU's counters; `src/hot.rs`: where time goes; `src/cost.rs`: which
  instructions cost most.
- `src/loads.rs`: the same for real programs, which `cargo xtask programs` makes and starts it with;
  `src/names.rs`: the names of their functions.
- `src/counted.rs`: what the CPU counts of page walks, missing code, places for operations and branches.
- `src/vm.rs`: the virtual machines, and the tables with them; `src/turns.rs`: the turns of several places, and what is
  compared; `src/quiet.rs`: the cores with the least to do, and time on a CPU.
- `src/kernel.rs` and `src/kernel/`: the programs of `--kernel`; `src/sys.rs`: Linux's calls.
- `src/whole.rs`: runs whole programs, for `--whole`; `src/sum.rs`: the checksum by which what they write in a
  machine is held against what they write in this one.
- `src/small.rs`: the start and end of the small static program, as a process and as the first one of a machine.
