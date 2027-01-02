# Better code: what was tried

## Registers

Each unit has registers of its own: 8 are in place wherever units meet, and 3 are each unit's to choose ([interfaces/state.md](../interfaces/state.md), section 3). Before, 11 were the same everywhere. Of all x86 instructions that a program executes, by exact count on 26 December 2026,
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
  - *Homes for D13 to D15 in the plan itself*, for three others: it gains as much on spectral-norm and costs nbody 5 % ([below](instructions.md#beside-another-translator)).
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
