# How fast it is

## How fast whole programs are, for M7

Ten real programs, each built by the same compiler for both CPUs, in Linux in a virtual machine: milliseconds on a CPU, the middle one of five turns with the least in brackets, by `cargo xtask speed --whole` at f1605c79 on a quiet Ryzen 7 8745H (Zen 4), 26 December 2026. The first start has an
empty translation file, the second what the first one left. Cycles and instructions are those of the program's own code, in times of the native build's.

| Program | On the host | x86-64 guest | First start | Second start | Second, of the host's speed | Cycles, times | Instructions, times |
|---|--:|--:|--:|--:|--:|--:|--:|
| awk over a text | 1567 (1532) | 1530 (1521) | 2224 (2209) | 2204 (2170) | 71 % | 1.39 | 1.76 |
| gzip of a text | 693 (690) | 684 (683) | 767 (767) | 777 (759) | 89 % | 1.10 | 1.78 |
| A Lua program | 666 (664) | 633 (631) | 1057 (1041) | 1030 (1026) | 65 % | 1.60 | 1.83 |
| A Python program | 449 (443) | 410 (407) | 1032 (1023) | 772 (769) | 58 % | 1.73 | 1.85 |
| SHA-256 | 435 (435) | 413 (412) | 415 (410) | 403 (401) | 108 % | 0.93 | 1.02 |
| SHA-256 by the CPU's own instructions | 131 (129) | 124 (124) | 156 (155) | 134 (134) | 98 % | 1.04 | 1.43 |
| SHA-3 | 299 (297) | 289 (287) | 411 (408) | 403 (398) | 74 % | 1.36 | 1.45 |
| sort of a text | 509 (498) | 372 (370) | 538 (484) | 493 (470) | 105 % | 1.24 | 2.15 |
| SQLite's speed test | 1025 (1018) | 988 (984) | 1473 (1466) | 1349 (1336) | 76 % | 1.32 | 1.91 |
| A C compiler on a large file | 393 (387) | 329 (324) | 599 (595) | 540 (535) | 73 % | 1.57 | 1.93 |

In the middle (geometric mean) the second start has 80 % of the host's speed and 73 % of the x86-64 guest's, the first one 74 and 68 %. The host has its CPU's mitigations on and neither guest's kernel has, so what a kernel does is dearer on the host.

**More instructions, not worse ones, are what programs lose by**: about 2.0 x86-64 instructions run for each ARM one, and ARM code has about as many as x86-64 code for the same program. Registers that have no place in the CPU are most of what is above that, then flags,
then calls and returns ([measurements](measurements/instructions.md#where-the-instructions-go)).

**Real compilers and browsers are at about half.** Go's compiler on 71,000 lines: 51 % of the host's speed on a Zen 4 (e8bde32c, 27 December) and 59 % on a Core (3204dab1, 28 December). A JavaScript engine with its compiler on, in Linux: 51 to 63 % for objects, numbers,
JSON, text patterns and closures, 34 to 38 % for code that makes new functions all the time (Zen 4, 28 December). These machines had other work.

**A build of 65 short compiles** runs at 71 % of the host's speed with one compiler at a time and 55 % with four, and at 55 and 51 % of the speed of an x86-64 guest with the same kernel (b4082fdea, 30 December, an i9-13900H with nothing else to do).
[Where the time goes](measurements/processes.md#a-build-of-many-short-processes).

## What the monitor takes of the host's memory

After macOS's login and ten programs 1.8 to 1.9 GB, after an hour and a half with many programs 3.5 GB (27.3, 8 vCPUs, 28 December 2026): translated code, notes about it, and x86 page tables. It has a limit that the VMM sets, 4 GiB at most, and drops the oldest
code when it comes there; an hour and a half with 1.5 GiB and a full cache went well. It gives nothing back to the host while it runs.
