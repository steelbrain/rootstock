# Measurements

What was measured or tried, and what it decided: among it what was built and left out, so that nobody has to try it twice. [plan.md](plan.md) has the goals and where they stand.

**Each number was true at its commit, on its machine, on its day**, and says which where that is known. Nobody has repeated them for this page. The translator and the monitor have changed since, mostly for the better, so take a share or an order of size from
here and not today's speed. For that run `cargo xtask speed` ([what it needs](../crates/speed/README.md)). "Quiet" is a machine with nothing else to do; many were not. `dist` is the profile that users get.

## Registers

Each unit has registers of its own: 8 are in place wherever units meet, and 3 are each unit's to choose ([interfaces/state.md](interfaces/state.md), section 3). Before, 11 were the same everywhere. Of all x86 instructions that a program executes, by exact count on 26 December 2026,
these load or store an ARM register:

| | lua | awk | tcc | python | sort | sqlite | gzip | sha256 | sha3 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 11 registers for all | 25 % | 21 % | 21 % | 23 % | 29 % | 25 % | 26 % | 13 % | 10 % |
| 8, and 3 for each unit | 18 % | 13 % | 15 % | 17 % | 15 % | 18 % | 31 % | 15 % | 11 % |
| All x86 instructions | -5.3 % | -6.5 % | -3.8 % | -6.3 % | -10.0 % | -5.6 % | +5.0 % | -0.9 % | +1.8 % |

The hashes and `gzip` lose, as their loops want more registers than there are and the choice doesn't look at each step. Choosing costs time: translating takes 30 % longer. Not worth their rules, by an earlier count: a callee
that says which registers it leaves alone (0.3 to 0.6 % of the instructions), and taking temporaries for dead that the ABI calls so (0.5 to 1.2 %). What is left is mostly ARM code that saves registers for its caller, so the
unit gains there only where it has the call's other side too.

## Better code: what was tried

Counted or modelled only, over the same units and exact counts, and not in:

- **Giving registers out anew at each instruction, by which is used next**, and not once for each loop. By a model of it with the same 3 registers, SQLite would execute 3.8 % fewer x86 instructions than with the maps, and awk 1.5 %,
  Python 1.4 %, the C compiler 0.8 %, sort 0.4 % and Lua none. Moves between registers, which it needs where ways meet, are not in that. Not worth a second allocator.
- **Joining a small function with its caller when both are on one page.** Of all calls, 5 % in Lua and at most 0.5 % in awk, the C compiler, Python, sort and SQLite go to a function that is on the caller's page, calls nothing and runs
  10 instructions or fewer. On whatever page, it is 21, 27, 11, 19, 19 and 6 %. So it needs units that span pages.
- **Testing once, in front of a loop, whether its LDPs and STPs have aligned addresses**, and not in each turn. In the loop that would gain most, that is 2 of some 23 micro-operations a turn. The way for an address that isn't aligned
  comes back into the loop, so there would have to be two versions of it. All such loops are 1.4 % of the time in macOS's kernel, so it would gain at most 0.3 % of its translated cycles.
- **Not saving the flags in front of a branch or a call whose target writes them before it reads any.** The saves that stand right at a direct way out to such code are 0.25 % of the x86 instructions that Lua executes, 0.16 % of the
  C compiler's, and 0.04 % of Python's and SQLite's. A unit would have to go when another one that it leads to changes.

Built, measured and left out:

- **Moving a pair of registers with one move of 16 bytes**, through a vector register, for LDP and STP of two X registers. The programs execute 1.0 to 3.3 % fewer x86 instructions, and take no fewer cycles: the C compiler +0.2 %,
  Python 0.0, Lua +5.6 %, awk −0.7 %, sort −0.6 % (Intel, `dist`, 26 December 2026). A pair is mostly saved with its higher register first, which needs a shuffle: 3 instructions and 16 bytes instead of 4 and 18.
- **Two loads of 4 bytes for an LDP of two W registers.** ARM promises such a pair whole inside 16 aligned bytes (FEAT_LSE2, which the guest is told), so it is one load of 8 bytes, and the litmus tests ask for it. That one waits some 30 cycles
  on a Core Ultra 9 where a half was just stored: `script`, which keeps a number and its kind side by side, would take 200 million cycles a round for 324. JavaScriptCore and SQLite have under 2 such loads in 1,000 ARM instructions, `script` has 10.
- **BMI, LZCNT and POPCNT for the monitor's own code.** The translator executes 3.0 % fewer instructions in 1 to 2 % fewer cycles (Core Ultra 9), and page faults, `fork`, `exec` and `mmap` take as long as before (Zen 4, `dist`,
  26 December 2026). It would take a check before any Rust runs, as an old CPU would stop at such an instruction without a word.
- **Other forms of the rule that a loop's ways out are seldom taken.** A conditional branch that leaves a loop and the unit counts as taken once in 16 (LuaJIT's guards are such), and that made its spectral-norm take 1,002 M cycles for 3,487
  (`run-user`, Ryzen 7 8745H, `dist`, 1 January 2027, three to five turns each). Three other forms fell:
  - *Every branch that leaves the loop, also for code in the unit.* LuaJIT's sparse matrix gains 15 % and not 9, its FFT 11 % and not 7. But such a way is often the loop's end and no guard: recursive calls execute 2.7 % more instructions, text 2.5 %
    and coroutines 2.1 %, and on a Core i9-13900H the recursive calls take 6.6 % more cycles and the coroutines 3.1 %.
  - *Without counting a write as two uses where the unit has a register without a home, if it has homes enough by number.* LuaJIT's LU decomposition takes 61 % more cycles and executes 26 % more instructions.
  - *Homes for D13 to D15 in the plan itself*, for three others: it gains as much on spectral-norm and costs nbody 5 % ([below](#beside-another-translator)).
- **Keeping a register that a loop writes first at hand at its head as soon as one way there has it there**, and not only if the way that is taken most does. It saves stores in SQLite's loops and adds loads and stores to awk's.
  Against the maps as they are, SQLite executes 0.8 % fewer x86 instructions in some 0.9 % fewer cycles, and awk 0.4 % more in 1.2 % more; Lua −1.1 %, Python +0.7, the C compiler −0.3 and `gzip` 0.1 % of the cycles
  (Core Ultra 9, 68 rounds, `dist`, 27 December 2026).

**What a second round for hot code could gain.** C: user cycles, measured on a quiet Core Ultra 9 with the change made in the ARM programs, or in a trial. I: x86 instructions executed, by exact counts or a model, which are upper bounds (26 December 2026).

| | awk | lua | sqlite | tcc | python | |
|---|--:|--:|--:|--:|--:|---|
| Callees of up to 40 words joined with their callers | -7.6 % | -6.1 % | -3.2 % | +1.4 % | -0.4 % | C |
| Callees of up to 200 words | -5.5 % | -8.0 % | -1.3 % | +11.7 % | -0.6 % | C |
| Flags that stay in EFLAGS through every return | -2.2 % | -2.0 % | -4.3 % | -4.2 % | -3.5 % | I |
| Registers by next use, without the moves that takes | -1.5 % | 0.0 % | -3.8 % | -0.8 % | -1.4 % | I |
| Only code that has run, by counts from an earlier run | +6.9 % | +1.5 % | -1.5 % | -4.5 % | -5.7 % | C |
| All hot code laid side by side | | | +2.1 % | | -0.1 % | C |

None of them is worth its rules by itself. Joined calls give 6 to 8 % on two programs and nothing on two others, as an upper bound, and macOS spends 3 % of its time in calls and returns. What Python and the C compiler gain in the fifth line is the runtime's work for fewer
units, not better code. For comparison, a native compiler with a profile makes Lua 10 % faster and the C compiler not at all.

Such a second version of hot code was built all the same: of up to 8 pages, by a vCPU with nothing to do, from samples. On 28 December 2026 Lua, SQLite, Python and Go's compiler were slower with it in 12 of 12 pairs, on a Zen 4 and a 13th-generation Core, by 0.4 to 47 % of their CPU time. It was never on for users, and has been taken out.

**Vector code:**

- **Pairs of NEON operations are not joined into operations of 256 bits.** It was built for loops of one block, on 30 December 2026: two V registers in the two halves of a `ymm`, and two instructions side by side done as one, for sums, products, FMLA, the least and the
  greatest, comparisons of floating-point numbers and logic, with LDP and STP. A weighted sum of five rows, as clang makes it, took 1.97 times fewer cycles on a Zen 4 and 1.70 times on a 13th-generation Core. It was left out, as programs hardly have such loops:
  - **By time**, in one start of macOS 27 with a page and a film in Chrome, a page in Safari, a folder of pictures in Finder, and pictures opened, scaled and made into thumbnails (Zen 4, 3.3 million samples of 14 minutes): of 46,785 samples in vector instructions one was in a pair. All
    instructions of those kinds, joined or not, had 3.3 %, and those in loops of one block 0.8 %. **Loops with any vector instruction had 1.9 % of the CPU time**, loads and counters included, and 3.2 % in the part with most. So no other form of joining is worth much there either.
  - **By places**, of the 2.7 million vector instructions in loops of 40 libraries for Linux (OpenCV, OpenBLAS, SciPy, Skia, ONNX Runtime, LiteRT, and video and picture codecs), each counted once however often it runs, and each row with those above it:

    | Joined if | at most |
    |---|--:|
    | as built | 0.1 % |
    | all of floating point, in one block, the partner right beside it | 3 % |
    | integers, widening and permutations too | 13 % |
    | loads by single LDRs too | 14 % |
    | the partner further on in the same run of code | 24 % |
    | loops of several blocks, outer ones among them, and long ones | 72 % |

  - **By time in a benchmark**, Geekbench 6.7.3 in Linux on one CPU (Zen 4, 2 January 2027): none of its 16 parts had as much as 0.1 % of its cycles in such a loop. With products of matrices of bytes joined too it is 0.2 % of the total at most, each loop's time
    halved, as they stand in loops with branches; with those loops as well 3.2 %.
  - **What it cost all others**: at first 3.1 % more instructions to make any unit. Built again on 2 January 2027, with one question a step for a unit without pairs and all that they need behind one pointer, it was 0.3 to 0.5 %.

  A loop that does nothing but vector arithmetic stays near half of a native build that uses 256 bits: 49 % for the bench's `simd`, 27 % for its `matrix`, on Zen 4. What would change it: programs with much time in such loops. Then it takes the partner further on, loops of several blocks, and integers.
- **FMLA has a comparison for NaNs in front**, one for each two of them, as x86 takes another operand's NaN than ARM does. On a Core Ultra 9 it runs on the two units that multiply, so the loop of `matrix` takes 6.4 cycles a turn, and 4.5 without (4.6 for a native one that
  does twice as much a turn, 29 December 2026); on a Zen 4 6.9 and 6.3. Additions and integer ORs would cost nothing there, but an addition sets flags of its own (inexact), and an OR doesn't tell a NaN. Two pairs joined into one comparison of 256 bits take 5.5 cycles
  on the Core, with three instructions for two. Comparing the factors and not the sums would take one comparison more here.
- **Whether any or all lanes of a comparison hold** (UMAXV and the like, FMOV, and a branch) stays as it is. VPMOVMSKB tells it, but as the registers have to have the result too, that takes no fewer instructions: 0.50 ns became 0.73 on Zen 4 for lanes of 16 bits, 0.62 became 0.66 for 32, and on Raptor Lake 0.74 became 0.92 and 0.85 became 0.86. Only where the next comparison waits for the result is it 10 to 15 % quicker.
- **Pairs of X registers that a loop only copies don't get vector registers for that time.** It makes such a loop 2 to 2.5 times as fast: a page of 4 KiB in L1 by a loop like the kernel's copy_page in 72 ns for 174 on a 13th-generation Core, 58 for 119 on a Core Ultra 9. But by samples on a Zen 4 a kernel's build has 1.4 % of its cycles in such loops, a fork 1.6 %, and a start of macOS and its programs 0.4 %, so at most 0.9 % is to be had, for two more kinds of place in every map. To hold them by 16 bytes in the vCPU, which needs no new kind, was 0.9 to 1.3 times as fast: such a loop waits for its stores there.

## Where the instructions go

A login of macOS 27.3 runs 2.03 x86-64 instructions for each ARM one of EL0, both counted in one start (28 December 2026, Zen 4). By cause, for what macOS 27.3 runs at EL0 from its start to the login and 60 s on, with the translator of ec584973, and for two programs with that of
0b49bf3a (26 December 2026):

| | macOS | python | tcc |
|---|--:|--:|--:|
| The ARM instructions themselves | 56 % | 55 % | 59 % |
| Registers loaded from the vCPU | 8.2 % | 7.0 % | 6.1 % |
| Registers stored to it | 9.5 % | 9.5 % | 8.9 % |
| Of these two, at the borders of units and loops | 4.7 % | 6.6 % | 5.8 % |
| Moves, as x86 overwrites an operand | 1.8 % | 1.7 % | 1.9 % |
| Flags | 4.2 % | 6.7 % | 8.7 % |
| Addresses that need an instruction | 1.9 % | 1.7 % | 1.9 % |
| Constants | 1.2 % | 0.4 % | 0.1 % |
| Calls and returns | 5.4 % | 6.2 % | 4.6 % |
| Other branches to a register | 5.7 % | 6.2 % | 1.4 % |
| Jumps between units and in them | 1.1 % | 2.1 % | 2.6 % |
| The rest | 5.4 % | 3.7 % | 4.5 % |
| x86 for each ARM instruction | 1.88 | 2.05 | 2.01 |

macOS's column is an estimate. 59,784 samples of the program counter on Zen 4 say how long each stretch of code between two branches took, its pages were translated again, and the time of a stretch is spread evenly over
its instructions: so one that waits for memory weighs more than it was run. The two others are exact. Each branch behind an ADRP and a load is counted
as one whose pointer still leads where it did. What stands out: registers in memory weigh most there, flags little, and ADRP is 8 % of all ARM instructions, nearly all of them in the stubs through which one library calls
another.

**Little of it is in loops.** Of the time in macOS's translated code from its start to the login, 10 % in programs and 17 % in the kernel, 7 of it waiting, is in innermost loops of 40 instructions or fewer. The rest is long straight code
with calls that comes round a few times, so what a unit does where it is entered and left weighs more than what a loop body has. By kind of loop, in per cent of all that time (the same samples, 2026-12-26):

| Innermost loops that | Programs | Kernel |
|---|--:|--:|
| load a byte at a time | 3.3 | 2.8 |
| move pairs of X registers | 0.4 | 1.4 |
| move pairs of Q registers | 0.3 | 0.4 |
| take the minimum or maximum over 16 bytes | 0.7 | 0.1 |
| zero by DC ZVA | 0.1 | 0.4 |

- *The loops of single bytes have no mistake in common.* Six of the longest-running have 1.3 to 2.3 x86 instructions for each of ARM. One of the kernel's keeps three of its registers in memory, and another saves the flags
  in every turn, as an ORR stands between SUBS and B.NE. Half of the time in these loops is on the load itself, 12 % (programs) and 21 % (kernel) on registers in memory, 2 and 6 % on flags.
- *Pairs of X registers that are only passed on are rare.* Of the programs' LDP of two X registers, 0.4 % are stored whole and read by nothing else; 83 % give a caller its registers back. The kernel has its loop for copying pages, 1 % of its time. Compilers copy with Q registers.
- *Native versions of library functions, by name, would bring little.* Copies, fills, comparisons, compression, hashes and pixels are 6 % of the time in translated code. If each ran like code for this CPU, 2 to 3 % would go, and half as much of all CPU time.

### Beside a build for x86-64

For 100 ARM instructions, by what each x86-64 instruction is there for, in translated code of 1e67603d1 and in the same source built for x86-64 at the same level of optimization (30 December 2026). Ours is exact: how often
each recipe ran, times its instructions. The native build was stepped one instruction at a time, in windows spread evenly over its run. The first three are programs of `crates/speed`, the others real ones under `run-user`.

| | json | script | interp | lua | python | sqlite | tcc |
|---|--:|--:|--:|--:|--:|--:|--:|
| Ours, all | 167 | 281 | 303 | 200 | 189 | 185 | 184 |
| Native, all | 104 | 109 | 88 | 110 | 104 | 96 | 98 |
| Registers from and to the vCPU | 34 | 34 | 111 | 33 | 29 | 31 | 28 |
| Flags kept | 13 | 18 | 17 | 12 | 14 | 18 | 17 |
| The program's loads and stores, beyond native | 5 | 21 | 3 | 11 | 12 | 15 | 16 |
| Calls and returns, beyond native | 4 | 16 | 0 | 9 | 8 | 5 | 7 |
| Links, and lookups at a jump by a register | 1 | 1 | 49 | 13 | 8 | 5 | 4 |
| Jumps of checks that ARM doesn't have | 3 | 13 | 10 | 5 | 4 | 3 | 2 |
| Moves, addresses, extensions and constants together | 10 | 45 | 11 | 12 | 10 | 11 | 10 |
| Arithmetic and comparisons, beyond native | -4 | 26 | 10 | -6 | -3 | -2 | 1 |

The loads and stores beyond native are mostly ARM's own, as x86 takes an operand of its arithmetic from memory; an LDP counts as two on both sides. In `script` 43 of the 281 are one form, FCVTZS to 32 bits of numbers that these can't
hold, at 17 instructions each.

**No kind of these by itself is worth a change.** That is what was judged, and not what all of them together would give. What nothing of a kind would take off the cycles, as the most there can be, by a model of a Zen 4 on stepped instructions of Lua, Python, SQLite and the C compiler:

- *Registers in the vCPU*, 12 to 20 % of the instructions, 37 in `interp`: 5 to 11 % of the cycles. Nobody has a way to a real part of it.
- *Flags*, 6 to 10 % of the instructions: 3 to 5 % of the cycles, and only for some of the saves can it be proved that nobody reads them (below).
- *Calls and returns*, 3 to 6 %: 2 to 4 % of the cycles. A return checked behind the call, with two instructions fewer for both, gave 0 to 1.1 cycles a call on Zen 4 and nothing on a Core.
- *Lookups*, 7 % in `lua`, 16 in `interp`, under 5 elsewhere: a trial with 6 of its 14 instructions fewer, which wasn't safe with several vCPUs, took 1.1 % off the cycles of `lua` and 2.1 off those of `python`.
- *All four together*: 18 to 23 % in Lua, 14 to 18 in SQLite, 12 to 16 in Python and the C compiler.

**The model is not the CPU, so take these for an order of size.** It has 6 instructions a cycle, 320 in flight and two caches of data, but nothing that limits fetching code, and it goes over 24 windows of 50,000 instructions three times. Its own guesser is wrong up to four times as often as the CPU with ours,
and then it comes within 15 % of the counted cycles of both builds for Lua and the C compiler alone. With as many wrong guesses as were counted it is 13 to 50 % faster than the CPU in all of them. The ranges are from these two ways.

### Beside another translator

Another translator from ARM to x86-64 ran 31 programs beside ours (232f42130) on a Zen 4 on 30 December 2026: 20 of `crates/speed` and 11 real ones, the same files for both. Compared are the x86-64 instructions that the translated code executes, without the translators' own work, in one run each,
as such a count hardly changes. **Cycles were not compared, so this says nothing of time.** Ours executes fewer in all 11 real programs, by 1 % (the C compiler) to 58 % (SHA-512 by the CPU's instructions), and in 11 of the small ones, by 2 to 77 %. (Of `awk` the count for ours is from a run with as few environment variables as theirs had: awk itself does a fifth more work then, and ours is 16 % below theirs.) It executes more in these nine:

| | interp | objc | scanner | deep | tree | wide | hash | msort | script |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| Ours beside theirs | +25 % | +14 % | +12 % | +9 % | +6 % | +6 % | +5 % | +4 % | +4 % |
| The same, if theirs keeps the flags over calls and returns | +20 % | +15 % | +9 % | +9 % | -1 % | +3 % | -5 % | -8 % | -1 % |
| Ours with macOS's homes, and one for X29 in the place of X9's | -1.6 % | -6.1 % | -1.3 % | -12.9 % | -6.0 % | -2.2 % | -5.3 % | -5.1 % | -4.8 % |
| Ours with a shorter lookup at BR and BLR, a trial that wasn't safe | -11.5 % | -6.7 % | 0 | 0 | 0 | -2.6 % | 0 | -7.0 % | 0 |

The last two lines are what ours would lose by a change of ours. These three things are most of it, and none is in:

- **Theirs takes the flags for undefined behind a call and a return.** ARM's architecture doesn't say so, and some code reads them there ([below](#flags)). With a setting it keeps them, as ours does, and then runs 2 to 13 % more in seven of the nine.
- **X29 has no home**, neither in Linux's nor in macOS's plan. These small programs are LLVM's, with a frame pointer in each function. Real programs run more instructions if X2 gives its home to X29: `sort` 4.2 %, SQLite 2.0, Lua 1.7, awk 1.3, gzip 1.1, Python 0.2, and only the C compiler 0.4 % fewer. The units of an opening of
  Preview, made again with macOS's homes, have 0.3 % fewer at best, with X29 for X9.
- **Which three vector registers have no home with AVX-512** matters for LuaJIT, which takes D15 first, then D14 and D13, the three that have none. With D10 to D12 without one instead, its spectral-norm took 1,037 M cycles for 3,486 on a Ryzen 7
  8745H, but nbody 5 % more. Since a loop gives homes to what it uses also where checks lead out of it, that takes 1,002 and nbody no more, so they stayed (1 January 2027, `run-user`).
- **Where a short loop lies** is worth 4 % on a Core i9-13900H: the same instructions of LuaJIT's LU decomposition took 2,717 M cycles, and 2,606 to 2,617 with 8, 24 or 40 bytes in front of the unit. Nothing looks after that,
  nor after [`deep`](#where-code-lies-and-what-a-cpu-guesses).
- **A lookup by a table of each thread's own**, which compares and jumps through memory, takes 4.6 % of the instructions from Lua, 3.6 from Python, 2.8 from SQLite, 2.7 from `sort`, 0.8 from the C compiler and nothing from gzip. The same with a table that has a place for every address took 1.2 % off the cycles of Python and 3.2 off
  Lua's, on a machine with other work. With several vCPUs or programs somebody has to empty it, which these trials didn't do.

### Flags

**What is left of the flags.** A save is three instructions, there because something overwrites EFLAGS before the next comparison, or because a call or a return leaves the unit, and hardly anybody reads
what it saves. Each executed save was followed to the next comparison through the whole program, and these are the points of all instructions that would go if nothing on the way overwrote EFLAGS. They are
upper bounds, as ways that meet have to agree on where the flags are.

| | awk | lua | python | sort | sqlite | tcc |
|---|--:|--:|--:|--:|--:|--:|
| All saves | 6.7 | 5.3 | 6.5 | 10.3 | 8.5 | 8.2 |
| In a unit, with moves, LEA and shifts that leave the flags alone, as now | 0.6 | 0.2 | 0.7 | 0.9 | 1.7 | 1.3 |
| and CBZ by JRCXZ | 1.0 | 0.6 | 1.7 | 2.7 | 3.9 | 2.7 |
| and through direct calls | 1.9 | 0.9 | 2.3 | 4.6 | 4.4 | 3.9 |
| and through returns | 2.8 | 2.2 | 4.2 | 7.1 | 6.0 | 5.5 |

AND, OR and XOR have no form that leaves the flags alone, which is most of what the last line lacks. **Through a direct call** every function would need a second way in, with the flags in EFLAGS. **Through a
return** the comparison behind the call would have to leave EFLAGS alone as well, for two instructions more at each call, which takes back most of the gain. Dropping flags at a return is out of the question: what a
return leads to is not known when it is translated, and some code does read them there. LLVM moves instructions that a program repeats into functions of their own, and one of these may end in `tst x0, #1`,
`ldr x30, [sp], #16` and `ret`, with `b.ne` behind the call. A trial that dropped them where no reader was in sight took 6 % of the instructions from `tcc` and `sqlite`, and `python` crashed (2026-12-26). Looking ahead
in the page for code that writes the flags first saves nothing more, as units reach that far by themselves.

### Calls and returns

**What was tried for calls and returns, and is not in.** Each of these passed the tests of units and ran fewer instructions than a call of 24 bytes and a return of 12, together nine instructions, and each
lost somewhere (2026-12-26, `dist`, Zen 4 and a Core Ultra 9, builds in turns). A call takes 21 bytes since: it writes X30 and pushes it from there, and drops the pair by an `add`:

- *The return compares X30 with the constant of the call's own `mov r64, imm64`*, 13 bytes before the host's return address: 15 bytes a call, six instructions. `wide` takes 3 % longer on Zen 4 and 1.8 % on the Core,
  and `deep` 8 % longer on Zen 4; six whole programs run 1.4 to 2.9 % fewer instructions in the same cycles, within 1.2 %. The constant is code that is read as data. In a run of `wide` on the Core, the loads that miss the
  first cache of data go from 5.2 to 20.3 million, and 15 million reads from the second cache are about the 235 million cycles that it takes longer. So no form that reads code as data is worth building for code that comes round rarely.
- *The code behind the call compares X30 with that constant, and RET is the host's alone*: 28 bytes a call. It had another form of the lookup table in it as well, whose entries are one address and whose code
  checks. `tcc` lost 1 to 3 % on the Core.
- *The pair is pushed from X30, and `ret 8` drops it*: 17 bytes a call. `ret 8` is predicted as well as `ret` on both, but a short function takes 2.4 cycles with it on the Core, for 1.4. `wide` on Zen 4: no difference.
- *A `pop` drops the pair*: 18 bytes a call, for a load more. `gzip` takes 0.3 % longer on the Core, and four other programs as long as with an `add` (105 rounds).
- *CBZ by JRCXZ where the flags then stay*: `sort` runs 1 % fewer instructions, and the cycles of five programs change by -1.2 to +4.5 %.

### Which code is in a unit

**Leaving out what nothing has gone to** was built and is not in: a unit ended before the target of a conditional branch that nothing had taken yet, took it in once something had, and was made anew with it at the next start.
User cycles against the same code without it (2026-12-26, `dist`, second and later starts, a Core Ultra 9, runs in turns):

| | python | tcc | sqlite | lua | awk | wide |
|---|--:|--:|--:|--:|--:|--:|
| Built so | -1.6 % | -3.3 % | -0.7 % | +1.0 % | 0.0 % | +0.9 % |
| Told beforehand what an earlier run had executed | -5.7 % | -4.5 % | -1.5 % | +1.5 % | +6.9 % | -0.3 % |
| The same, only in the pages with 95 % of what runs | -3.0 % | -3.9 % | -0.2 % | | | |
| Its first run without a file, against a first run without it | -2.3 % * | -0.4 % * | | +2.4 % | +4.3 % | +15 % |

\* On a Zen 4, less quiet.

The first run is made of more and smaller units, with registers stored and loaded where they meet, and python's file had 39 MiB instead of 28. On a machine with other work python seemed to gain 6 %, so only a quiet core counts.
For python the second line is not from denser code: in profiles, translated code took as long in all three. The runtime took less, as it read, checked and placed 18 MiB of units and not 28: about 12 % of the run instead of 16. So the
thing to make cheaper is a unit that comes from the file.

**The tables of `goto *table[n]`**, which hold whole addresses, were read as a switch's are, so that an interpreter's main loop is one unit in which registers stay and each jump goes straight to its code. It is not in. Many labels lie in
other pages of 16 KiB than the jump: Python's loop is longer than one, so it was done where at least half are in the page. User cycles against the same code without it, the middle of pairs that each have another layout of the units, with their number
(2026-12-26, `dist`):

| | python | lua | sqlite |
|---|--:|--:|--:|
| 13th-generation Core | -0.15 % (37) | -0.55 % (16) | -0.10 % (48) |
| Zen 4, with much other work | -3.1 % (15), -2.2 % (8) | +0.9 % (51) | 0.0 % (26) |

The form without that rule took 5 % longer in python and 2.4 % less in lua on Zen 4, in one layout each. What is less than 5 % needs many layouts. Nor do these jumps go wrong often: 0.04 to 0.11 in 1,000 instructions in these programs on Zen 4, about 1 % of their cycles.
A small interpreter whose every jump Zen 4 guesses wrong in place (11 million of them, in each of 24 layouts) is guessed right if the lookup is reached by one more jump, but that one costs python 1.4 % and lua 1.3 % on the Core.

**Short jumps inside a unit** were chosen by a guess at how far their target is, as it isn't made yet when they are written; a unit whose guess was wrong was made a second time, with long ones. It is not in. (To shorten
them at the unit's end cost about 100 instructions for each ARM word, about 5 % of what the translator takes.) User cycles on a Core Ultra 9 against the same code without it, in pairs as above: `tcc` +0.4 %, `lua` -0.1 %, `sqlite` +0.5 %, `awk` +0.2 %,
`gzip` 0.0 %, 21 to 62 pairs each, and `sqlite` asked the second cache for 8 % more code, though there was less of it (2026-12-26, `dist`). Later they were in at the unit's end, for units that a vCPU at rest made once more, and went with [those](#where-code-lies-and-what-a-cpu-guesses).

**The flags within a byte's reach** ([interfaces/state.md](interfaces/state.md), section 3; 1.4 to 2 % less code) were in before Zen 4 had said much. Measured again there with many layouts, still beside other work: `lua` +0.6 % (60 pairs, quarters at -0.6 and +2.5 %) and `python` +0.5 % (106 pairs,
-1.7 and +3.0 %), with as many instructions, and 1 % fewer mispredictions in both. That is no loss that these quarters let one see. The Core has -0.2 to -2.2 % in five programs.

### Where code lies, and what a CPU guesses

**Where the code lies is worth little.** Counting only runs with nobody on the core's other thread (2026-12-26): over 6 to 8 random placements of all units, the user cycles of `python` change by 1 %
on a 13th-generation Core and by 1.6 % on Zen 4, and those of `lua` by 0.6 % on Zen 4. Of the small loops, `interp` changes by 1 % on the Core CPUs and by 13 % on Zen 4 (more of its indirect jumps are
guessed wrong), and `deep` by up to 4 % on a Core Ultra 9 and 25 % on the 13th-generation Core. Differences of 10 to 30 % between equal code came from the core's second thread, so a comparison of
cycles leaves out runs in which that one took part.

**What a few bytes in front of each unit change on Zen 4.** 0 to 56 of them in steps of 8, which nobody runs, by turns on a Ryzen 7 8745H (`run-user`, `dist`, 1 January 2027):

- 31 whole programs, LuaJIT's benchmarks, Lua, Python, SQLite and a C compiler among them, 5 turns: by the geometric mean each of the eight takes 99.6 to 100.5 % of the cycles of today's place, 0. Each program in the best of its eight would take 98.9 %, which is
  partly luck, and the best isn't the same for all. 22 of the small loops: 99.9 to 101.0 %, and 99.0 %. So units lie as they did.
- Single ones change more. `tree` takes some 20 % longer with 24 to 48 bytes, `sort` of BusyBox 4 to 6 % less with 16 to 32, and LuaJIT's fannkuch 5 % less with 8, 40 and 48.
- **`deep`** takes 295 million cycles with 0, 210 with 8 to 40, and some 265 with 48 and 56. These are returns that the CPU guesses wrong: 3 to 5 of 32 in each round, or none. Its stack of return addresses has 32 places (AMD's optimization guide), and `deep` is 32 calls
  deep. Two calls fewer, and no place differs by 1 % from another. It is the CPU's own: a chain of 32 calls in raw x86-64 has no wrong return in seven places and 5 a round in the eighth. By what rule isn't known. What stands behind the RET has no part in it: INT3 there, or all
  that is aside 128 bytes further away, changes nothing. Beyond 32 calls each one more is a wrong return, some 22 cycles in raw code, wherever it lies.
- **`tree`, `sort` and fannkuch** go by how often the decoder finds that the CPU had guessed a branch's target wrong (PMCx091 in AMD's manual for these models): 2.2 million times for 0.01 in `tree`, 15.9 for 0.1 to 1.3 in `sort`, 6.0 for 0.4 to 0.6 in fannkuch. One costs some 12 to 16 cycles there, and less in
  `json`. At 16 cycles each, all of them are 1.1 % of the cycles of the 31 programs as they lie, so no rule against them was looked for.

**Making known code once more, with what never ran behind the rest,** was in and is out again. While a vCPU had nothing to do, the monitor asked by `int3`s which ways the branches of a page take, wrote that into the translation file, and made the page's units
once more: what no way that was taken leads to came last, and jumps inside a unit were short. The next start had these units. In a program made for it, `cargo xtask case sides`, of whose code half never runs, that took 21 % off the time on a Zen 5 and 7 % on a Xeon 6973P-C; in the same program without
the sides, nothing. Real programs, by the clock in a machine with 4 vCPUs, the middle of 10 turns on each machine, 2026-12-29, the time with a file of such units against the same file without them, each start of the machine by turns:

| | AMD | Intel | Two equal ones |
|---|--:|--:|--:|
| SQLite | +1.4, +1.7, +0.6 % | +0.4 % | 0.0 to +0.8 % |
| Lua, 0.1 to 0.2 s | -1.3, -0.8, -0.9 % | -0.9 % | -0.8 to +1.0 % |
| Python | +0.7 % | -0.4, +0.2, -0.3 % | 0.0 to +0.2 % |
| Python started 12 times | -0.8 % | -0.4, -0.2, -1.9 % | -1.1 to +0.2 % |
| A C compiler | 0.0, -0.4 % | +0.1, -0.8 % | -1.1 to +0.4 % |
| `sort` | +1.1, -5.6 % | +1.4, +0.4 % | -0.7 to +0.3 % |
| `awk` | -0.2, -1.4 % | -3.6, -4.0 % | -0.9 to +0.4 % |

The machines were GitHub's: EPYC 7763, 9V74 and 9V45, Xeon 6973P-C, 6975P-C and 8573C. Where a program's first units were made with the ways known already, starts of short programs took 3 to 6 % longer, as such units take longer to make. `awk` on Intel is one hot loop in one layout, and it took 2.5 % longer with units
from a file than with new ones to begin with. A login of macOS took as much CPU time as before, 32.2 vCPU-seconds for 100 G ARM instructions, and samples of its programs gave the whole at most 0.6 % (2026-12-28). It took 40 to 70 seconds of a CPU in the first hour of a new machine, and 5 to 20 in later ones.

Such units took more room as well, not less. In the translation file of a first start of macOS 27.3 (30 December 2026), 9,086 of the programs' pages were there as first made and as made once more: 186 MB of code and notes, and 227 MB, from
1.3 % more ARM words. 47,061 units had become 9,375, each with most of its page, so one place of a page brought nearly all of it: for a quarter of the old places a start would place 179 MB and not 67. Of the kernel's 883 pages it was 21.8 MB and 30.6.

What counts is how much of it there is: 10 % more cache lines of hot code cost `python` and `tcc` about 1 % of their cycles on a Core Ultra 9.

**The host's pages under it are worth more.** With 4 KiB pages the CPU has to look up where code is again and again, as programs' code lies all over the memory for it. macOS 27.3 with 8 vCPUs on a Ryzen 7 8745H, a window dragged at 120 Hz after a browser was
installed and started twice, 29 December 2026, five starts, pictures a second (the mean of four drags of 12 s) with the programs' code in the host's small and in its large pages: 75 and 89 where the monitor has 2.3 GiB, 83 and 88 to 92 where it has 3.5. Moved into
large pages in the running machine it went from 1,254 to 1,105 cycles for 1,000 instructions of ring 3 (7 to 12 % fewer in three starts), and from 76 to 92 pictures. A host gives small pages where its memory is in pieces, as it is once the guest has taken its own.
`cargo xtask case --small-code large` shows the same without macOS, and more of it, as it does nothing but run code: 256, 512 and 1,024 functions all over a full memory took 81, 94 and 171 ns each in small pages and 65, 78 and 123 in large ones (Ryzen 7 7840HS with other work beside it, `dist`). It is the CPU's: on an
EPYC 9V45 of GitHub's the same took 28.6, 32.8 and 53.7 ns in small pages and 27.8, 32.4 and 52.8 in large ones, no gain, and 5 to 8 % less in another run (30 December 2026). So the nightly judges by the monitor's page tables, and only shows the times.

How much of it has to be large was asked on 30 December 2026, on the same machine with 8 GiB of guest, by turns inside each start: pieces of 2 MiB were moved between small and large pages, and each form was compared with the nearest
turn that had none. Programs' cycles for 1,000 instructions, by the CPU's own counters in ring 3, and pictures a second of a window dragged at 120 Hz:

| | pairs | all of it | the kernel's 24 pieces and the programs' first 40 | the kernel's 24 and the programs' first 8 |
|---|--:|--:|--:|--:|
| First starts, a room of 2.3 GiB that is full (4) | 9, 6, 8 | -8.8 %, +8 % | -1.6 %, +2 % | -1.6 %, +2 % |
| A first start, 4 GiB | 4 each | -8.1 %, +17 % | -4.1 %, +8 % | -0.6 %, +2 % |
| A second start with its translation file, 4 GiB | 4 each | -9.0 %, +20 % | -5.2 %, +9 % | -1.9 %, +4 % |
| The same after half an hour of programs opened and closed | 3 each | -7.2 %, +13 % | | -2.6 %, +2 % |

Single pairs lie up to 5 % from the mean. Which pieces are enough depends on where the hot code lies. With 4 GiB the programs' first 8 pieces had 44 to 50 % of their cycles, and the best 40 of 140 to 180 had some 88 %. In the room that was full the first 8 had 15 %, the best 40
of 390 had 50 %, and only 128 had 77 %. The kernel's 24 pieces hold nearly all that its code runs: large, they took 95 % of its missed lookups away and about 8 % of its cycles, by samples in ring 0. Once 1.9 GiB of programs' code were in large pages, all but 1 % of it still
was half an hour later. To move it took 2.2 s in the running machine, 1.4 ms for the longest piece. The guest pays for it where the host has few whole pieces left; what that costs it isn't measured.

**Calls and jumps to an address in a register at EL1** wait for the address in ring 0, as Linux's automatic IBRS holds in its guests too (`run-vm`'s example `jumps` measures it). By samples of cycles these branches and what follows them are 8 to 9 % of
what macOS's kernel takes, and guesses ([interfaces/cache.md](interfaces/cache.md), section 7) can win 5 to 8 % of it. Two ideas for the same lookups are not in:

- *A second lookup table for EL1 without gates*, for a vCPU that has found all of the kernel's run. A gate at a lookup is two instructions. It saved 1 to 3 cycles of 50 where 16 functions take turns, and nothing where 256 do, by the CPU's counters.
- *A new page of the kernel's code that takes no marks*, as it can be in the way of nobody. New pages were 9,313 of the asks in a start, 0.1 % of the time.

**What Zen 4 knows of the way to a jump.** Raw jumps on two Ryzen 7 8745H, 2026-12-27, the same numbers on both: at random one of two ways leads over the same further branches to a jump that must go where the way says. The two ways
differ in one bit of the address of one branch, or of where it leads. How often the jump was guessed right because of that:

| | Zen 4 | 13th-generation Core |
|---|--:|--:|
| Bit 2 or 3 of the address of the branch's last byte | 100 % | 97 to 100 % |
| Any other bit of it, from 4 on | 0 % (6 and 7 of a direct branch right in front: 100 %) | 100 %, bits 0 to 12 were tried |
| Any bit of where it leads, the jump's own target too | 0 % | not apart from the address |
| Behind so many further taken branches | 8, and nothing from 12 on | 33, the most tried |

A branch that is not taken takes no place. So on Zen 4 the CPU guesses by the last ten or so taken branches and two bits of each, for conditional branches by the same bits, though those also learn a long order by heart. That is why `interp` differs by its placement: it takes two
branches for each operation, and in a raw copy of its order 8 to 37 % of the jumps go wrong with nothing changed but places. For translated code it means: the common way falls through; a taken branch costs one of ten places beside its cycle; and one that ends
at the same place in 16 bytes in every unit tells the CPU nothing.
So the jumps inside a unit with a switch end in the four quarters of 16 bytes by turns, with NOPs in front: the CPU can tell the cases of a small interpreter's loop from each other
that way. Before, that was left to chance, and its cases often have lengths that differ by multiples of four. At each of 12 places for its code `interp` now has 2.8 to 4.0 million wrong guesses a round on a Ryzen 7 7840HS, where it had 3.7 to 14.2 (29 December 2026; its x86-64
build has 2 to 4). Lua, Python and SQLite, whose operations have more branches, gain nothing: hardly any of their jumps go wrong (above).

Ten free places are not cycles yet. An atomic that is not aligned to 16 bytes, most are not, jumps over a second test. With that test in cold code, so that the common way falls through, programs take 4 to 9 % fewer branches, and no fewer cycles: on two
Zen 4 `wide` +0.1 and +0.1 %, `objc` -0.6 and -0.1 %, a desktop's window code -0.3 and -1.0 %, its straight form -2.7 and +2.2 %; on a Core Ultra 9 -0.1, -0.1, +2.0 and +2.5 % (31 to 44 pairs each, quarters up to 10 % apart in the window's; 2026-12-27, `dist`). It is not in.

## Which floating point still asks the runtime

Every form of every such instruction was given eleven numbers and each pair of them, on 29 December 2026, and what left the unit is here. The
price is 0.2 us where the unit asks, and 0.6 us where x86 raises an exception (AMD EPYC 9V74 and Intel Xeon 6975P-C under KVM). "Learns": after 100 exceptions at one place
the unit is made again and does them by itself (`fp::learns`).

| Input | Instructions | |
|---|---|---|
| A NaN | FCMPE, FCCMPE; FCMGE, FCMGT, FCMLE, FCMLT, FACGE, FACGT; FMAX, FMIN, FMAXNM, FMINNM; FMADD and its kind; FMLA, FMLS; FCVTZS, FCVTNS, FCVTMS, FCVTPS of S lanes, and of one D | learns |
| | FMAXP, FMAXV and their kind; FRECPS, FRSQRTS; FCMLA; FCVTAS and those to integers without a sign, of lanes | asks |
| Below zero | FSQRT | learns |
| Infinity less infinity, zero times infinity, zero by zero, infinity by infinity | FADD, FSUB, FABD, FMUL, FNMUL, FDIV; FRECPS, FRSQRTS for the product | learns |
| | FMADD and its kind; FMLA, FMLS; FMULX; FADDP | asks |
| Too large for the integer | FCVTZS, FCVTNS, FCVTMS, FCVTPS of S lanes, and of one D | learns |
| | the other FCVT of lanes; FRINTA of infinity | asks |
| Any | FRINT32 and FRINT64 of vectors; FRECPE and FRSQRTE of D; FRECPX; FCVTXN; URECPE, URSQRTE; SQRDMLAH and SQRDMLSH of S lanes; SQSHL, UQSHL, SQRSHL and UQRSHL by a register, of S and D lanes; but for ordinary numbers also all with FPCR's AHP set, and with FZ or DN those that don't learn | asks |
| A denormal number, with FPCR's FZ set | all, until FPSR has told of one | asks |

FADD, FSUB, FMUL, FDIV, FCMP and FCMEQ take a NaN in the unit from the start, and FRECPE and FRSQRTE of S take zeros and infinities, but no NaN, off the main way.
A signaling NaN always asks.

Four starts of macOS 27 up to the desktop with a monitor that counts, on 29 December 2026, had 6,600 to 36,000 such visits, 6 to 34 ms in all: FCVTZU of a D to a general
register 2,500 to 5,300, a FMAXP of halves 29,800 in one of the four, FMLA with a NaN 1,900 to 3,200, FCVTZS of one D 280 to 1,600. No FCMPE, FMAX of S or D, or FRINTA was among the
first 20. So none of the table is worth an instruction on the ordinary way for macOS itself. No page of JavaScript has been counted so.

**A window that is dragged is another matter.** Four longer starts, with windows dragged for minutes at 120 Hz, had 5.1 to 9.4 million such visits of 0.73 to 0.81 us: FMLA of two D by an element, some
60 instructions of macOS's products of 4 by 4 matrices, with a NaN in the matrix. They made 200 a picture, 0.15 of the 4.8 ms for which the window server's main thread draws one, and never learned: the
runtime counted at 16 addresses at once and took one from each as a 17th came, so that by turns none got to 100. Now each address has its own count. `cargo xtask case --code invalid`, sixty such
instructions in a loop, on a 13900H beside other work, 30 December 2026, `dist`, middle of five: 56.2 us a turn before, 0.56 after, and 2 units more made in all.

## Where macOS's programs wait

What the CPU's slots go to in translated code of EL0, six for each cycle: macOS 26 on 4 vCPUs from its first instruction over the login and some tools, middle of four starts, and two programs under
`run-user` beside their x86-64 builds. Counted by a Ryzen 7 8745H (Zen 4) with nothing else to do, 2026-12-26, translator of 6407b12a with X8 and X9 in registers for macOS.

| | macOS | tcc | tcc, x86-64 build | python | python, x86-64 build |
|---|--:|--:|--:|--:|--:|
| Instructions for each cycle | 2.05 | 2.81 | 2.40 | 3.28 | 3.25 |
| Slots with work that counts | 33 % | 46 % | 39 % | 53 % | 54 % |
| The front end has nothing | 31 % | 19 % | 21 % | 11 % | 14 % |
| The front end has too little | 9 % | 15 % | 18 % | 8 % | 13 % |
| The back end is full, mostly for loads | 22 % | 15 % | 13 % | 22 % | 12 % |
| Lines of code from L2, in 1,000 instructions | 16 | 20 | 7.1 | 8.4 | 3.4 |
| Lines of code from beyond L2 | 6.7 | 0.39 | 0.05 | 0.37 | 0.20 |
| Page walks for code, for data | 0.06, 0.15 | 0.01, 0.04 | 0, 0.06 | 0.02, 0.03 | 0, 0.04 |
| Branches guessed wrong, those through a register | 2.1, 0.23 | 1.8, 0.19 | 3.1, 0.57 | 0.9, 0.04 | 1.1, 0.07 |

**macOS's code is too large for the caches, and that is most of what sets it apart.** Half of the lines from beyond L2 are the same 1,430, and three quarters 5,360: code that is used all the time and falls out each time
others have run. They cost some 15 % of the cycles, by a fit over half seconds, which can't tell what the lines from L2 cost. For the same 59,784 samples as above our code takes 1.4 to 1.7 times
as many lines as ARM's, 26,700 against 18,000 in all and 200 against 140 in a quarter of a second, so at most 40 % of these misses are ours and the rest are macOS's own.
An ARM instruction takes 8.7 bytes, by how often each runs. To pack what runs without gaps, if one knew it, would save 40 % of the lines of a whole start, 17 % of the hottest half and none within a second. Smaller code
helps everywhere, so it comes first. Units at multiples of 16 and not 64 change the lines by 3 % at most.

## What programs pay in the kernel

**Older than most of what has been done for it:** the table is from before 12e32dc4, by which code belongs to its page and not to a program, so the monitor's columns are likely too high now. The columns of the ordinary machines hold.

Compiles live on fork, exec, page faults, pipes and small calls about files. One thing done many times, in nanoseconds each: the program for this machine's CPU on this machine, the same in an ordinary
virtual machine of it, and the ARM one in Linux with pages of 16 KiB on the monitor, all on one CPU but for the last row. By `cargo xtask speed --kernel` at f1605c79, 2026-12-26, the middle one of the
5 calmest of 20 turns, on a 13th-generation Core and a Zen 4 without other work. Rows with ° are at 4791e223 beside 5 % of other work, the least of the turns. The instructions are those that QEMU's
translator counts for one each, in either machine, with `-icount shift=0`. The two kernels are the same version, or near it, but not the same code, and this machine's own has more built in than either
and its CPU's mitigations on: so the ordinary machine is the quickest.

| | Core: here | Ordinary VM | On the monitor | Times the VM's | Zen 4: here | Ordinary VM | On the monitor | Times the VM's | ARM instructions | x86-64 instructions |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| A system call | 91 | 60 | 140 | 2.3 | 272 | 40 | 121 | 3.0 | 287 | 219 |
| A wake of nobody (futex) ° | 107 | 80 | 200 | 2.5 | - | - | - | - | 486 | 436 |
| `stat` ° | 275 | 210 | 450 | 2.1 | - | - | - | - | 1 616 | 1 809 |
| `open`, `close` ° | 525 | 299 | 872 | 2.9 | - | - | - | - | 2 716 | 2 360 |
| A signal to itself | 1 092 | 649 | 1 160 | 1.8 | 1 855 | 600 | 899 | 1.5 | 4 041 | 2 880 |
| A byte written to a file in memory ° | 182 | 148 | 374 | 2.5 | - | - | - | - | 1 286 | 1 155 |
| A byte read from it ° | 170 | 98 | 341 | 3.5 | - | - | - | - | 933 | 904 |
| A page of zeros read for the first time | 600 | 390 | 1 074 | 2.8 | 620 | 265 | 871 | 3.3 | 1 102 | 1 199 |
| 16 KiB mapped, written, unmapped | 2 029 | 1 399 | 4 923 | 3.5 | 3 406 | 1 149 | 4 019 | 3.5 | 10 216 | 14 640 * |
| A byte through a pipe and back, two processes | 2 635 | 1 200 | 7 692 | 6.4 | 4 374 | 1 194 | 5 691 | 4.8 | 6 890 | 6 465 |
| `fork`, exit, wait | 39 737 | 13 377 | 35 353 | 2.6 | 47 357 | 9 565 | 28 237 | 3.0 | 53 000 | 105 000 * |
| `fork`, `exec`, wait | 72 680 | 24 984 | 73 880 | 3.0 | 87 675 | 19 903 | 68 907 | 3.5 | 121 000 | 226 000 * |
| A timer set and taken back, two calls | 329 | 707 | 1 364 | 1.9 | 740 | 540 | 1 183 | 2.2 | - | - |
| An interrupt to another CPU, answered | 1 191 | 1 521 | 4 080 | 2.7 | 1 344 | 1 924 | 4 199 | 2.2 | - | - |

\* With copies or zeros by `rep`, of which each byte counts as an instruction.

The kernel's own work is the same: about as many instructions of ARM as of x86-64. What runs without a switch of programs takes 1.5 to 3.6 times as long as in the ordinary VM. The dearest are two
processes that take turns. For a round of `pipe` the monitor compares the code that programs share four times, about 0.8 us each (twice before 67ba040f, 3.2 times before 87a9e2ba: 4 604 ns a round on
the Zen 4 at 6565ff4a for 5 691 at f1605c79). Since 12e32dc4 there is no such comparison: with a build of it on trial, 029f0915, a round took 5 692 ns on the Core for 8 275 at 6565ff4a, beside other work. The monitor also
does the first `LDTR` or `STTR` after a switch by hand, once, 1 to 2 us. The test kernels have CONFIG_ARM64_TLB_RANGE, as distributions do and macOS has its like: one TLBI does for all pages of an
unmapping. Without it a page read for the first time took 2 109 ns for 1 461, and 1 MiB mapped, touched and unmapped 174 us for 129 (Zen 4, before faults had their short way).

### A program at another address

When a program begins at another address than before, the units of its pages move there ([interfaces/cache.md](interfaces/cache.md), section 7). A page that is awake is put to sleep first, for whoever comes next. Moving units straight from a page that is awake, but that
nobody is in, is not in, as no form of it was faster everywhere. Time against that of today, `cargo xtask case slide begins`, and a case of its own with 1,000 pages of a library at other addresses, for one vCPU / four at once (two Zen 4 with other work beside it,
`dist`, 29 December 2026):

| Units that move | `slide`: one page | `begins`: small programs | 1,000 pages |
|---|--:|--:|--:|
| The one asked for, and up to seven that are linked to it | 0.83 / 1.57 | 5.1 / 9.9 | 1.11 / 1.13 |
| As many as have moved already | 1.14 / 1.40 | 2.6 / 5.8 | 1.57 / 1.25 |
| All of the page | 1.14 / 1.43 | 1.13 / 0.95 | 0.63 / 0.79 |

macOS's own libraries, which are such pages by the thousand, stay at one address until it restarts. A browser's don't: its second start in macOS moved 21,000 pages for some ten programs that have the same library, each at an address of its own. In a bench with such
pages (`cargo timed -p cache --bench cache -- wakes`: 17 units a page, 1,088 bytes of code and 794 of notes a unit, more in all than any CPU's cache holds) the first lookup of a page took 17 us with one vCPU, and 43 with four, about half of it in waits for the
cache's lock. Most of the 17 is memory that nobody has used for a while: the units' notes, the code with ARM addresses in it, the jumps and stubs of links that are cut.

So all of a page's lines are asked for (`PREFETCHT0`) before the first is used, as it moves and as it falls asleep, and where a unit has ARM addresses is found from the end of its notes, without the rest. By turns with the monitor before, three times each, AMD EPYC
7763 in a VM with four CPUs, `dist`, 30 December 2026, in us:

| | before | with it |
|---|--:|--:|
| ten programs begin, one vCPU: a page's first lookup | 16.3, 16.9, 16.8 | 12.4, 13.3, 12.7 |
| the same, four vCPUs | 65.0, 42.7, 42.9 | 36.2, 37.9, 38.7 |
| a page of 50 units comes to another address (`-- moves`, medians) | 15.1, 15.2, 15.5 | 7.1, 7.2, 7.2 |

`slide`, `begins` and `alive`, whose pages are few and at hand, took 0.96 to 1.03 of the time before, as the same monitor against itself did. To ask for a page's memory as it goes for good, to make room, gained nothing (a 64th of the room at once: 84, 97 and 100 ms before,
82, 86 and 94 with it).

To give the lock up between the parts of a page that goes to make room ahead, or after each 32 or 16 of its units, gained nothing either. All that the working vCPUs of
`full` waited for it was 1,751 and 1,840 ms before, and 1,613, 1,698 and 1,811 ms with the three; the longest wait 0.8 and 1.9 ms before, and 2.7, 1.7 and 2.8 ms; in `rush`
2,164 and 1,290 ms before, and 1,781, 3,294 and 2,130 ms (2 January 2027, Zen 4). Whoever waits wants the memory that this frees, so it is the work that counts and not how it is cut.

To link a page to all that it led to before, at once as it comes to its new address, made it slower, though 93 % of the targets were there. `opens-again` with five passes through its pages, which is as often as a browser comes to one, three rounds by turns, us a page
before and with it (2 January 2027, Zen 4): 34.1, 47.8 and 64.5 to 61.4, 83.7 and 115.5 behind a rest, and 86.4, 101.2 and 156.4 to 142.9, 183.2 and 253.8 without one. 2.6 million links were made in place of 1.03 million, each under the lock that all want, and most of
them led where nobody went. With 2 or 8 units to a hold of the lock, or all of them, it was the same. To keep the links in the page that falls asleep, shut, and to open them as both pages are awake again took 1.53 to 1.67 times as long in `begins`.

A vCPU without work put the pages of ended programs to sleep, one by one, so that the next program would find them so. Behind a rest `opens-again` took x0.43 of the time. But no `TLBI` says that a program has ended: Linux names all addresses of a shell too, each time that
it begins a command. Three ways to tell the two apart each cost too much, or gave too little (2 January 2027):

- To look whether the guest's tables still lead to the pages. A shell's forked copies have tables of their own, and a run knows the last two: the shell's pages slept behind every second command.
- To wait for 100 ms. Of the pages that lookups put to sleep as a browser was opened again, only 47 % and 34 % had been left for over 128 ms, and 19 % and 11 % for over a second. A page of 8 units that is woken for nothing takes 2.2 us.
- To leave a page alone from the first time on that it was woken where it was. Few were, 46 to 91 of 228,900 in 4,000 `/bin/true`. But 1,000 nested subshells took 46.3 billion instructions of both rings in place of 44.4, and 4,000 commands at the same addresses 35.2 in place of 33.6.

In `forks` with four shells, whoever puts a page to sleep for others is what the others wait for most. In a browser that is opened again on a machine with room it is whoever moves a page to its new address.

### A build of many short processes

**A small build in a Linux guest runs at 71 % of the host's speed with one compiler at a time and at 55 % with four; beside an x86-64 guest that KVM runs, at 55 and 51 %.** `scripts/programs/src/build.sh` has the shell write 64
small C files and start a compiler for each, looks at all of them again, and links them. Milliseconds on a CPU by `cargo xtask speed --whole` at b4082fdea, the middle one of 5 to 15 turns with the least in brackets, on the large cores of an i9-13900H
that had nothing else to do (load 3), 2026-12-30; every output is the same as on the host:

| Compilers at a time, vCPUs | On the host | x86-64 guest | First start | Second start | Second, of the host's speed | Of the guest's |
|---|--:|--:|--:|--:|--:|--:|
| 1, 1 | 107 (106) | 84 (84) | 182 (177) | 152 (144) | 71 % | 55 % |
| 2, 2 | 119 (110) | 103 (96) | 254 (222) | 201 (171) | 59 % | 52 % |
| 4, 4 | 115 (113) | 109 (107) | 312 (289) | 208 (193) | 55 % | 51 % |
| 1, 4 | 122 (117) | 124 (116) | 228 (224) | 193 (187) | 62 % | 64 % |
| Go's compiler, 1 | 5170 (4850) | 5331 (4980) | 9725 (8886) | 9546 (8715) | 54 % | 56 % |
| Go's compiler, 4 threads | 5517 (5047) | 5874 (5350) | 10635 (9967) | 10596 (9574) | 53 % | 56 % |

The rows with more than one vCPU scatter: 41 to 69 % for four compilers. The x86-64 guest becomes dearer with four as well, by 30 %, and so of the 16 points that are lost against the host 4 are lost against the guest.

What four at a time cost more than one, by `cargo xtask speed --where --whole`, the middle of eight second starts each, by turns, in milliseconds on all vCPUs together. The i9 as above, and a Ryzen 7 8745H with a load of 6 to 16 from other programs:

| | i9, one | i9, four | Ryzen, one | Ryzen, four |
|---|--:|--:|--:|--:|
| Awake | 159 | 232 | 164 | 254 |
| The kernel's code | 42.5 | 64.1 | 52.7 | 73.8 |
| The programs' code | 80.3 | 98.5 | 72.8 | 87.2 |
| Links, lookups and gates | 11.6 | 24.2 | 12.9 | 22.3 |
| Units made or fetched | 6.5 | 13.1 | 8.0 | 14.2 |
| `TLBI`s, and waits for other vCPUs | 6.3 | 11.0 | 6.5 | 10.2 |
| Faults | 4.9 | 7.5 | 5.4 | 8.4 |
| Waits for the monitor's locks | 0 | 2.4 | 0 | 3.6 |

The programs do the same work in both, so the 14 to 18 ms more that their code takes are the CPU's, with four threads at work in place of one. Links and lookups are made twice as often: a vCPU that finds the cache's lock taken goes on without and is asked again, 3,500 to 4,200 times in a start with four compilers and never with one.

This is a build of 65 processes that live for 1.5 ms each, with a compiler of 700 KB. It says what processes cost, and little of a compiler that works on one file for a second, as Go's does.

## Page tables

**What was tried for the faults that only fill our tables, and is not in.** A start of macOS 26, 330 s, each form once with every fault counted, on a loaded Zen 4, so the counts say more than the times (26 December 2026). It has 3.47 million such faults. In 13 % a vCPU sees the page for the first time.
Nearly all others fill what was there before and had not changed: 28 % after another program on the vCPU, as each has tables of its own, 23 % after a `TLBI` for all vCPUs of that one page, 15 % after the program's tables were thrown away and 13 % after it had missed too many `TLBI`s to be told of each.

- *A fault fills the pages beside its own as well*, up to the eight whose entries lie in one line of ARM's table: 43 % fewer faults, 1.98 million. But each took 4.3 us and not 2.4, 8.4 s together both times. In a test
  program on plain memory a fill takes 780 cycles with seven neighbours and 425 without. Now a fault fills up to
  four, whose entries lie in two lines of our table, where nothing is yet: 45 % fewer faults by a later count, each 2 to 4 % dearer (`cargo xtask case fill`).
- *An entry that a `TLBI` for all vCPUs names stays if ARM's table still says the same*: 32 % fewer faults, 2.37 million. For that 56 million entries were read again, 0.9 million of which had changed, and a change of
  tables took 15.4 us and not 5.5.

- **What a fault seldom needs stands in functions of its own.** `Shadow::fill` is a loop that hardly ever goes round twice, and the compiler calculated in front of it whatever some way through it may use: some 130 instructions,
  most of them for machines of 48 bits, in each fault. As a function that the loop calls, with the seldom ways out of line, a program's fault has 2 242 instructions in place of 2 421 (`cargo xtask case events`), so no second copy
  of that code for such machines is needed. A step through the monitor's instructions showed it; samples and counts had not.
- **No 2 MiB pages in the shadow tables to make programs faster.** Page walks take 0.2 to 3.7 % of a program's cycles on the monitor (awk 0.2, python 0.8, sort 3.7, SQLite 0.5, a C compiler 0.9), against 0.2 to 4.6 % for the same programs natively (0.2, 1.1, 4.6, 0.5, 0.7) and 0.3 to 5.6 % in an x86-64 guest. Counted by a 13th-generation Core on 2026-12-26 with `cargo xtask speed --whole --memory`: loads, stores and code together, of the program's own code. macOS's programs, on a Zen 4, have 0.15 walks for data in 1,000 instructions, which take 490 cycles: 5 % would be 160 cycles for each walk. What would change it: that share for a program under macOS.
- **Translated code has 2 MiB pages where the host has them**, and nothing more is done for it. The monitor maps it so, and QEMU asks the host for them ([how a host gives them](../crates/monitor/README.md#large-pages-of-the-host)). On a machine with nothing else to do all of it was in such pages, with 0.06 walks for code in 1,000 instructions. On one with 13 to 30 runnable threads a third of it was, with 1.2 walks, which cost less than 2 % of the cycles of macOS's programs (a fit over half seconds, Zen 4, 2026-12-26).

## How a machine is set up

- **macOS gets 8 vCPUs**, and 4 on a host with 8 threads or fewer. With 8 the desktop came 22.5 s after QEMU's start, with 4 after 32.4 s. A menu took 98 ms from the press to the picture with either, and programs opened equally fast: a click's work is mostly on one thread. In minutes 3 to 6 after the start, when macOS still works by itself, all vCPUs together took 24 % of one core with 8 and 19.5 % with 4 (macOS 26 with 4 GiB, a Zen 4 with 16 threads and nothing else to do, disk image in memory, one start each, 2026-12-27).
- **The guest's RAM is put into 2 MiB pages before the start** (QEMU's `prealloc=on`, with a thread for each CPU of the host). 8 GiB took 0.32 and 0.33 s on a 13th-generation Core and 0.60 s on a Zen 4 (2026-12-28), and a laptop took 5.3 and 6.5 s for 16 GiB (2026-11-08). Without it a vCPU makes each piece at its first touch, holds QEMU's memory lock for that, and the others wait: up to 1.8 s at a time there. With 4 threads, on a Zen 4 whose memory was in pieces, 4 GiB took 8 to 16 s (2026-12-26), so a PC with little free memory pays for it. What would change it: taking the memory beside the rest of the start, before the first vCPU runs.

## How fast macOS 26 started

Seconds from the start of QEMU, macOS 26.6.2 from a disk that has started before, on a Ryzen 7 8745H (Zen 4) on which others used a CPU at most, 2026-12-26, monitor of 1282a6b8. No serial
console, no translation file. TCG is QEMU's own with a thread for each vCPU, and has the same firmware and disk; it ran once each.

| | 4 vCPUs | TCG | | 8 vCPUs | TCG | |
|---|--:|--:|--:|--:|--:|--:|
| SSH answers | 15.2, 15.5 | 80.0 | 19 % | 13.2, 14.2 | 73.5 | 19 % |
| A login over SSH is done | 16.5, 16.7 | 96.8 | 17 % | 15.2, 15.7 | 90.8 | 17 % |
| The process `loginwindow` has started | 7.3 | 33.8 | 22 % | 7.3 | 36.2 | 20 % |
| The process `WindowServer` has started | 7.4 | 82.9 | 9 % | 7.8 | 87.0 | 9 % |

The last two rows are by macOS's own clock, of the processes that run at the login: macOS may have had an earlier one that ended. They say when a process began, not when the screen shows something.

## What macOS's kernel asks of the CPU

From Apple's published kernel source and a count of the registers in macOS 27's kernel for virtual machines (`kernel.release.vmapple`), beside what Linux already uses. **Not in that kernel at all**, though
kernels for Apple's chips have them: guarded levels (GXF), SPRR and APRR, the KTRR and CTRR locks, the memory controller's (AMCC), Apple's interrupt controller with its IPI registers, and the performance
monitor. The monitor's log has a line for each register, word and call that nothing answers.

| Register or call | What it must do | State |
|---|---|---|
| `hvc` 0xC1000000 to 0xC1000006 and 0xC10000F0: the keys of signatures | Answer 0 and keep X1 to X3, or the kernel stops for good. About 30 000 calls in a billion instructions. Number 1 gives the first keys in X1 to X3 | Done. The keys are 0 |
| `hvc` 0x84000002 (CPU_OFF), 0xC4000003 (CPU_ON) | Switch vCPUs. At sleep each vCPU but the first goes off | Done |
| `hvc` 0xC400000E (SYSTEM_SUSPEND) | Sleep, then start at the address given. The kernel stops for good if refused | Done. QEMU is not told, so to it the machine is idle |
| `hvc` 0x8300FF01, 0x8300FF03, 0x8300FEFF, 0xC3000005, 0xC3000006 | Name the hypervisor and what it offers: the time since the host's start, its session, and a lock's waiter that sleeps until it is woken | The last one is there, for hosts with fewer CPUs than vCPUs: whoever has the lock, or the next turn at it, may have no CPU, and a waiter that sleeps gives one up. The kernel does without the others, and the log names each once |
| ICC_IAR0, EOIR0, BPR0, IGRPEN0 (_EL1); GICR_IGROUPR0, GICD_CTLR | The virtual timer, PPI 27, is in group 0 and comes as an FIQ. The kernel looks at CNTV_CTL first and at IAR0 after it, and may have stopped the timer when it writes EOIR0 | Done, in `gic` |
| ICC registers of group 1, SGIs | Devices' interrupts and those between vCPUs, by a driver that is not in the kernel's own file and so not in the count | Done as Arm's manual has them |
| CNTV_TVAL, CNTV_CTL | The only timer | Done |
| CNTP_CTL | Written, to keep the physical timer quiet | Done |
| CNTKCTL_EL1 | The clock for programs; an event for `wfe` every microsecond or so | Kept. `wfe` ends after a microsecond by itself, so no event is needed |
| ISR_EL1, `wfi` | Idle with interrupts masked, woken by one that waits | Done |
| SPSel, SP_EL0, SP_EL1 | The kernel runs on SP_EL0; SP_EL1 is for exceptions, whose vectors are then the first four | Done |
| ACTLR_EL1 | Read, changed and written back for each thread: x86's memory order, Apple's floating point | Reads 0, writes are dropped. AIDR_EL1 is 0, which says that there is none of it |
| S3_3_C15_\*, S3_4_C15_\*, S3_5_C15_\*, S3_6_C15_\* | Apple's own, 13 of them, each for a feature that an identification register would tell of | Undefined. macOS 26 to its desktop, under a CPU without them, touched none |
| S3_6_C15_C1_5, S3_4_C15_C2_7, TINDEX_EL0, TPIDR2_EL0, CNTVCTSS_EL0 | The same in the system's libraries, among them the way to write JIT code and a clock read that needs no barrier. They ask the kernel's page of features first | Undefined, as above |
| SVCR, SMCR_EL1, SMPRI_EL1, SVE and AMX instructions | Only if offered | Undefined. ID_AA64PFR0_EL1, PFR1 and SMFR0 say so |
| SCTLR_EL1, TCR_EL1 | All of its bits at once, among them some of extensions that this CPU lacks. The kernel doesn't check what stayed | Done: bits without a meaning stay as they are, and the log names them |
| TCR_EL1 at each switch between a program with pages of 16 KiB and one with 4 KiB | Give the low half the other page size | Right, but slow: that vCPU drops all of its x86 tables each time. A virtual machine hardly has programs of 4 KiB |
| APIAKey to APGAKey | Not touched: the calls above do it | Kept. No signature depends on them |
| TLBI by range, by address and by ASID, IS, OS and of one vCPU; AT S1E0 and S1E1; DC CISW, CIVAC and ZVA; IC IALLUIS and IVAU | As Arm's manual says | Done |
| DBGBVR, DBGBCR, DBGWVR, DBGWCR | As many as ID_AA64DFR0_EL1 says, for each thread that a debugger has set one in | Kept, without effect: [plan.md](plan.md), section 6 |

**What has to be changed in Apple's kernel: nothing.** The firmware asks whether the calls for the keys of signatures are answered, and then leaves the kernel as it is. Shown on 26 December 2026 by a start of macOS 26.6.2 with 2 vCPUs: after a login over ssh, all 10,145,792 words of the
kernel's executable segments in memory were those of the kernel file on that disk, and each vCPU had made at least 65,536 such calls. Not covered: whether that file is as Apple shipped it, as a restore may have changed it; the kernel's data; and other versions of macOS.

## Reading a suspended machine's memory

What a state that isn't packed takes, on 27 December 2026 on two hosts with NVMe disks and much other work, one for each row, with a file that was not in the host's memory, read by 4 or 8 threads in pieces of 2 MiB:

| Memory | Read | Private memory, 4 and 8 threads | Shared memory (`memfd`), 4 and 8 |
|---|---|---|---|
| 4 GiB, half of it zeros | 2.07 GiB | 1.12 s, 0.99 s | 1.03 s, 1.01 s |
| 4 GiB, no zeros | 4.00 GiB | 2.31 s, 2.11 s | 2.15 s, 2.12 s |

So it is half a second for each GiB that isn't zeros, whichever kind of memory it is. A file mapped privately is there at once, but each page of 16 KiB that is touched first costs 55 to 190 µs, and it has small pages for good.

## What an arm64 host could still win

What is left to win there, as a share of the time on that CPU, counted by kind of trap on 2026-12-28. Nobody works on it, as each is small and only programs that start others or live on system calls would show it:

| | Starts and ends of a small program, 3.1 times an ordinary machine's | A pipe by 4 KiB, 1.5 times |
|---|---|---|
| First run of a page of code in a new program, 70 a start | 8 %. To map the pages around as well would win 4 to 5, less for signed programs, if finding out what a page needs cost next to nothing. As it is, it wins nothing | |
| Faults of the kernel's own accesses | 8 % | |
| Writes of the registers that name the page tables | 3 % | 7 %, of which only a part can go. How much isn't known |
| `ERET` and `SVC` | 4 % | 6 % |
| Two registers of the thread, written at each switch | | 3 %: a stub could do them |
| `TLBI` of an address space, and of a page | 3 % each | |

The rest of what these take longer isn't told apart.

## KVM and the Windows Hypervisor Platform

On 28 December 2026 one image of ring 0 ran under the Windows Hypervisor Platform (an i7-8700B of 2018, Windows 11, build 26300) and, byte for byte the same, under KVM (an i9-13900H of 2023, Linux 7.3). Each number is the middle of 300 to 2,000 rounds, in
microseconds. Windows has two: at the full clock, and after builds had heated the machine, whose clock was up to 30 % lower then. KVM's machine had other work beside. The CPUs are five years apart,
so times say nothing, and ratios say something from about three on.

| What | Windows | KVM | Ratio |
|---|---|---|---|
| `out` to the VMM and back | 4.1, 7.1 | 2.1 | 1.9 to 3.4 |
| A read of a device's page, done by the VMM | 4.8, 8.3 | 2.6 | 1.8 to 3.2 |
| `cpuid`, which the hypervisor answers | 0.37, 0.57 | 1.2 | below 1 |
| A page that is not mapped: the exit, and the VMM maps it | 29, 45 | 15 | 1.9 to 2.9 |
| **The first touch of 4 KiB that are mapped** | 9.9, 14 | 1.3, and 0.02 with large pages | **7.5 to 11** |
| The VMM interrupts a vCPU that runs | 1.4, 2.1 | 1.1 | 1.3 to 1.9 |
| A vCPU interrupts another that runs | 1.2, 1.8 | 1.2 | 1.0 to 1.5 |
| A write of the APIC's end of interrupt, command, deadline | 0.40, 0.61, 0.48 | 1.5, 0.9, 0.8 | below 1 |
| **A vCPU ends the `hlt` of another, after 100 us** | 20, 27 | 1.5 | **14 to 19** |
| The same after 2 ms | 54, 34 | 16 | 2.1 to 3.3 |
| **The timer ends a `hlt`, after 100 us: how late** | 18, 31 | 0.6 | **31 to 53** |
| The same after 2 ms | 29, 39 | 13 | 2.3 to 3.1 |
| CR3 with the flush, without it, `invlpg` | 0.06, 0.05, 0.07 | 0.07, 0.06, 0.07 | 0.9 |

`rdtsc`, CR3 and `invlpg` don't leave the machine on either. What is over three times KVM's, or missing:

1. **The first touch of the guest's RAM, 10 us for 4 KiB**, whether the host has the page already or not: some 20 s for 8 GiB. The platform can have a range ready before (`WHvAdviseGpaRange`, "populate"): 0.8 us a page and 0.08 us at the touch.
   QEMU does so for the main RAM on Windows, on a thread of its own. By its authors' measurement with an x86-64 macOS on up to 8 GiB: 167 ms a GiB for pages that the host has not got, and the first picture after 19 to 20 s instead of 23 to 25. To do for us: the same for
   the monitor's own memory, which is no part of that RAM: 1.9 GB after macOS's login are some 5 s of first touches, on the vCPUs, while a user waits.
2. **The end of a short sleep, 20 to 30 us.** By its defaults KVM watches for up to 200 us before it lets the CPU go, so there a sleep of 100 us is none. Nothing of that kind shows on Windows. The monitor watches itself before it halts, for as long as a sleep takes to end by its reckoning: 12 us at most where the
   CPU has no `umwait` for it (`patience::Own::watches`). That is less than a sleep costs here. To do: reckon with 30 us on this platform.
3. **CPUID does not say that the time-stamp counter has a constant rate**, and the monitor does not start without. The VMM can answer that leaf itself (`WHvPartitionPropertyCodeCpuidResultList`); tried, and then all 21 things are there that the monitor asks for. PCID, INVPCID and pages of 1 GiB are there too.
4. **No `mwait` and no performance counters by default.** The monitor uses neither but for `samples`. This CPU has no `umwait`; whether the platform passes it on where there is one is open.
5. **What the monitor has from KVM alone** (`x86::kvm_features`). On Windows CPUID names no hypervisor, so all of it is off, and what then holds is what holds on a KVM without it. The platform has a property for a hypervisor's features
   (`WHvPartitionPropertyCodeSyntheticProcessorFeaturesBanks`), which the VMM would have to set first; not tried. What stands there instead, by
   Microsoft's [specification for guests](https://learn.microsoft.com/en-us/virtualization/hyper-v-on-windows/tlfs/tlfs):

   | From KVM | On Windows |
   |---|---|
   | How long a vCPU had no CPU (stolen time) | A vCPU reads how long it has run itself, in 100 ns (`HV_X64_MSR_VP_RUNTIME`). What is missing to the clock, less its own sleeps, is the same. For another vCPU: nothing found |
   | The mark that a vCPU has no CPU now, by which a waiter naps, and a `dsb` doesn't wait for one that runs nothing | Nothing found. How late a vCPU goes on that was kicked for a lock, the monitor measures by itself ([`kicks.rs`](../crates/monitor/src/kicks.rs)). A waiter may tell the hypervisor that it has waited for long (`HvCallNotifyLongSpinWait`), which "allows the hypervisor to make better scheduling decisions" |
   | A vCPU that wakes another one, which has no CPU, hands its own CPU to it (`KVM_HC_SCHED_YIELD`). On a full host that is what a user feels most | Nothing found: none of the 28 calls in the specification's list names a vCPU to run. `HvCallNotifyLongSpinWait` takes only how long the caller has waited |
   | The host's watching before a sleep, switched off as the monitor watches itself | Nothing found, and by item 2 there is nothing to switch off |
   | The end of an interrupt told in memory, without an exit | The same: a bit in the page that a vCPU shares with the hypervisor ("EOI assist"), taken out by the same `btr`. The write that it saves takes 0.4 us here |

**A vCPU that never waits for the translation file's disk gains macOS nothing** (30 December 2026). A look at the file that needs the disk waits for up to 300 microseconds and then goes on without its units. A trial went on at once. The small case gains much: each program visits
200 pages of 16 KiB for the first time, with their units in the file, and the host takes a fixed time for each read (`cargo xtask case --file sparse` with other times for the disk, a Ryzen 7 8745H). Microseconds a page, the middle of five starts by turns:

| functions wanted of a page | file in memory | 60 us: at once, waiting | 100 us: at once, waiting | 250 us: at once, waiting |
|---|---|---|---|---|
| 1 | 31 to 40 | 60, 177 | 51, 245 | 73, 88 |
| 2 | 32 to 49 | 82, 184 | 81, 248 | 106, 119 |
| 8 | 39 to 67 | 163, 232 | 141, 257 | 188, 284 |

macOS 27.3 doesn't. 8 vCPUs, 6 GiB, a Core i9-13900H with nothing else on it, `dist` monitors that differ in nothing else, by turns, each start by itself; seconds since the start, and vCPU seconds for the same work:

| start | desktop: at once, waiting | Chrome opens in: at once, waiting | vCPU seconds: at once, waiting |
|---|---|---|---|
| the first, from an empty file | 24.4 26.3, 24.6 23.8 | 21.6 21.1, 21.0 21.2 | 817 825, 804 824 |
| a filled file and the disk out of the host's memory | 15.4 23.4 22.6 21.9 23.7, 21.6 24.3 21.8 23.1 | 20.2 19.8 19.9 19.3 19.7, 19.2 20.7 20.2 19.1 | 381 374 396 384 388, 375 395 381 384 |
| the first, beside 20 busy threads and a disk that others read and write at 120 MB/s | 80.1 78.9, 80.2 74.7 | 65.9 69.1, 67.0 65.4 | 1,528 1,493, 1,541 1,638 |
| the filled file of that one, as busy, out of the host's memory | 72.3 72.9, 74.5 67.7 | 3.6 6.2, 2.1 3.8 | 366 393, 367 331 |

The waits cost 1.1 to 4.2 vCPU seconds a start, about 1 % at most, and going on at once costs as much elsewhere. Two starts of one kind differ by more than the two kinds do. So the trial was left out, and nothing between the two was built.

**vCPUs that only try the lock of the threads that read the translation file gain a user nothing** (30 December 2026, macOS with 12 vCPUs on a CPU with 12 threads, Windows, a filled file). In our QEMU for Windows all vCPUs and the
eight threads that read share one lock. A trial had a vCPU that finds it taken go on at once and ask again later, as on Linux. The two QEMUs differed in nothing else, and a simulated slow disk took 6 ms longer for each first read, with 16 MB/s for all:

| start | lock | desktop after | a look into the file | all vCPUs' looks in the first minute, of 720 vCPU-seconds |
|---|---|---|---|---|
| 1 | waited for | 166.9 s | 20.2 us | 6.2 s |
| 2 | tried | 161.7 s | 11.7 us | 3.4 s |
| 3 | tried | 150.8 s | 12.9 us | 2.9 s |
| 4 | waited for | 151.0 s | 21.5 us | 5.2 s |

A look takes a little over half as long, which is 3 of 720 seconds, and the desktop comes no sooner than two starts of one kind differ: 159.0 s and 156.3 s in the middle. So it was left out. What had led there, 571 of 720 vCPU-seconds in such looks at 5.7 ms each, came mostly from
the QEMU of that trial: started again with the same monitor and file, its looks took 104 and 114 us, and 11 us in the QEMU before it. By reading, its switches for the trial were asked for with `getenv` under that lock.

Not measured: many vCPUs on few CPUs, where the missing mark costs most; Zen; and Windows on Arm.
