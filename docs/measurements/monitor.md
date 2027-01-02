# The monitor's own work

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
- **Translated code has 2 MiB pages where the host has them**, and nothing more is done for it. The monitor maps it so, and QEMU asks the host for them ([how a host gives them](../../crates/monitor/README.md#large-pages-of-the-host)). On a machine with nothing else to do all of it was in such pages, with 0.06 walks for code in 1,000 instructions. On one with 13 to 30 runnable threads a third of it was, with 1.2 walks, which cost less than 2 % of the cycles of macOS's programs (a fit over half seconds, Zen 4, 2026-12-26).

## The translation file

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

## Reading a suspended machine's memory

What a state that isn't packed takes, on 27 December 2026 on two hosts with NVMe disks and much other work, one for each row, with a file that was not in the host's memory, read by 4 or 8 threads in pieces of 2 MiB:

| Memory | Read | Private memory, 4 and 8 threads | Shared memory (`memfd`), 4 and 8 |
|---|---|---|---|
| 4 GiB, half of it zeros | 2.07 GiB | 1.12 s, 0.99 s | 1.03 s, 1.01 s |
| 4 GiB, no zeros | 4.00 GiB | 2.31 s, 2.11 s | 2.15 s, 2.12 s |

So it is half a second for each GiB that isn't zeros, whichever kind of memory it is. A file mapped privately is there at once, but each page of 16 KiB that is touched first costs 55 to 190 µs, and it has small pages for good.
