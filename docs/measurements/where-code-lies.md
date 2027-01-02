# Which code is in a unit, and where it lies

## Which code is in a unit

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

**The flags within a byte's reach** ([interfaces/state.md](../interfaces/state.md), section 3; 1.4 to 2 % less code) were in before Zen 4 had said much. Measured again there with many layouts, still beside other work: `lua` +0.6 % (60 pairs, quarters at -0.6 and +2.5 %) and `python` +0.5 % (106 pairs,
-1.7 and +3.0 %), with as many instructions, and 1 % fewer mispredictions in both. That is no loss that these quarters let one see. The Core has -0.2 to -2.2 % in five programs.

## Where code lies, and what a CPU guesses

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
what macOS's kernel takes, and guesses ([interfaces/cache.md](../interfaces/cache.md), section 7) can win 5 to 8 % of it. Two ideas for the same lookups are not in:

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
