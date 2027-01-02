# Where the instructions go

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
  nor after [`deep`](where-code-lies.md#where-code-lies-and-what-a-cpu-guesses).
- **A lookup by a table of each thread's own**, which compares and jumps through memory, takes 4.6 % of the instructions from Lua, 3.6 from Python, 2.8 from SQLite, 2.7 from `sort`, 0.8 from the C compiler and nothing from gzip. The same with a table that has a place for every address took 1.2 % off the cycles of Python and 3.2 off
  Lua's, on a machine with other work. With several vCPUs or programs somebody has to empty it, which these trials didn't do.

## Flags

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

## Calls and returns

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
