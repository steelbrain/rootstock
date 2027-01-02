# Programs that start others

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

**The base of `gs` at each way in.** A program of x86's can set it, so the monitor set it anew whenever ring 3 was left, by one `wrgsbase`. In a loop by itself that took 9 ns. On the way it took a Zen 4 65 to 72 cycles: a call of the kernel and back went from 391
to 464, and a fault of a program from 1,032 to 1,098 (`cargo xtask case events`, by turns on a Ryzen 7 8745H, 2 January 2027). Most likely all loads by `gs` behind it waited for it. The monitor uses no `gs` any more: it finds the vCPU's data by the address of its own code, and the stubs of EL1 by `rbp`.
A call took 405 cycles then against the 421 of the monitor without that mend, by turns on the same kind of CPU, and 628 to 634 instructions in all three. What gained nothing: to give the way in a line of its own, so that no line of the vCPU's data was in use by two addresses (526 and 531 cycles).

## A program at another address

When a program begins at another address than before, the units of its pages move there ([interfaces/cache.md](../interfaces/cache.md), section 7). A page that is awake is put to sleep first, for whoever comes next. Moving units straight from a page that is awake, but that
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

To move all pages of a file together, awake and with the links between them, gained less than it costs in code (2 January 2027, Zen 4 with other work beside it). Programs of a Linux distribution begin at random addresses, and the pages that one leaves behind go to the
next one's. On trial whoever asked for the first page of a library had all of its copy moved that nobody had a mark for. Seconds awake of one vCPU are the least of three or four turns, instructions of both rings the middle one:

| | as it is | files move together | the kernel gives fixed addresses |
|---|--:|--:|--:|
| `configure` of GNU hello, s | 17.56 | 15.04 | 12.44 |
| the same, billion instructions | 129.3 | 114.3 | 105.0 |
| 60 compiles of a small file, s | 4.26 | 3.90 | 3.66 |
| the same, billion instructions | 43.07 | 41.48 | 40.40 |

Exits linked fell from 1,610,000 to 185,000 in `configure`, as many as with fixed addresses. But 430,000 pages moved, as a program needs a part of a library and all of it goes, and each took 3.9 us. 2.2 of these went to finding it by its address and entering it under
another, in each list that the cache has by address. Macs would gain next to nothing, as macOS's own libraries stay where they are. Two things it showed:

- Pages that a direct branch links are of one file, so they always move alike. Neighbours by address don't: libraries lie side by side, and in the next program at other distances. Moved by that, `configure` took 104 s.
- Where programs with other libraries take turns, a file goes back and forth. With fixed addresses `configure` took 13.3 s for 11.2, until the second return left each of them a copy of its own.

## A build of many short processes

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
