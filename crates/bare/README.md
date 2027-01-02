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

Some of the programs measure. Each repeats the shape of something that is slow in a real system: how many pages, tables
and vCPUs, in which order, but nothing of that system itself. Nobody compares what they write with a chip's.

```sh
cargo xtask case                              # all, on this tree's monitor
cargo xtask case calls --before MONITOR       # one, by turns with another monitor: a file of `cargo build`, or a flat one
cargo xtask case calls --rounds 20 --before MONITOR --before MONITOR   # only times, each round against MONITOR's, which is given twice as a control
cargo xtask case turned --rounds 7 --file --before MONITOR   # the same, each on a translation file that a start of its own has filled
cargo xtask case calls --counts               # what each vCPU and the monitor did with the time
cargo xtask case opening --code               # what the CPU counted in ARM's code, without the monitor
cargo xtask case large --small-code           # by turns with a host that has only pages of 4 KiB for the translated code, and with one of 2 MiB
cargo xtask case far --small-pages            # by turns with a host that has only pages of 4 KiB for the ARM memory
cargo xtask case apps --file                  # by turns with a translation file that an earlier start has filled
cargo xtask case copies --wide                # with 48 bits of address in the kernel's half, in a wide machine; before any of the above
cargo xtask case wake --x86                   # beside what an x86-64 kernel pays for the same in an ordinary virtual machine
```

That needs Linux on x86-64 with `/dev/kvm`, and takes seconds. Each case is started 5 times on each monitor, by turns.
The table has the middle time of the 5, and the least and the most. With `--x86` nothing is counted but in `relay`: a guest
with counters pays some microseconds more for each way out of the machine and back, which would be most of what is compared there.

Something is slow because the CPU had more to do, or because it did nothing for a while. Below the times stands what it
counted for each of what was measured, in the vCPU that tells of it: cycles and instructions; slots for operations that
got no code (`no code`); branches that nothing foretold (`unseen`), that were foretold wrongly (`wrong`), and the
returns and other jumps to an address among these; branches taken; code that was in no cache of decoded operations, not
in L1 and not in L2; addresses of code that only the second TLB had or neither, and of data that neither had; data that
was not in L1; loads that waited for a store they overlap; cycles that retired nothing (`idle`), and those of them in
which there was nothing to retire (`none`) or the oldest waited for a load; operations retired and sent off; slots that
got none for want of room, or as it was the turn of the core's other thread. Two lines below say as shares why it did
nothing. What had to be fetched anew behind a wrong guess is among what had no instructions.

Each number is the middle of the 5 starts, and below it stands how far they lie apart: a difference that is smaller
says nothing. A guest has five counters, so all but cycles and instructions take turns of 5 ms or more, and a short
part has some of them from fewer starts. All that the vCPU did from the line `begin` to the line `end` is in them, but
not what the host did meanwhile: cycles that don't fit the time say that the case did other things between its samples.
On a host with other work, compare the cycles: they stand still while the host runs others, and the times don't. A vCPU
that waits for another has cycles and instructions too, more of them if the host has no CPU for that one. All of this
needs a Zen 4 CPU whose KVM gives guests its counters.

With `--rounds` each monitor is started once a round, and each round begins with another one. A part is called slower or faster if it is so by over 5 %
in the middle, and in 4 of 5 rounds, against each place of the first monitor. Such a line begins with `SPEED`. Times say what counts of instructions
don't: from 27 to 29 December 2026 the start of a program (`begin`) got 18 % slower with 2 % more instructions. So
[`speed.yml`](../../.github/workflows/speed.yml) compares some cases with the last release each night.

The last release may be slow already: from 0.1.0-beta.1 to 0.1.0-beta.3 a pair of exclusives with a load in between, which code built for older chips has for every
object it counts, stopped all vCPUs. So [`best.txt`](../run-vm/examples/case/best.txt) keeps the best time that a part ever took on GitHub's machines, and
this tree's monitor is an error if it takes over 3 times that, or if such a part isn't measured any more (`SPEED over`). The head of the list says who
changes it. The times are in the lines `SPEED took` of `speed.yml`. A release that falls in a case, or never ends, is named by a line `SPEED fell` and left
out from there on: with `retain` 0.1.0-beta.1 to 0.1.0-beta.3 may do so.

With `--counts` each part is told by itself, once: what every vCPU did, in shares of the time, that the host had no CPU
for it, and for how long how many were at work at once; and then all that the monitor did.

| Case | Shape |
|---|---|
| `all` | A vCPU goes from one of two programs to the other with a `TLBI` of everything. The kernel has pages below 76 tables and 160 blocks; before each `TLBI` nothing is written to the tables, or 3 pieces of 4 KiB of the kernel's, or 7 of the program's as well. Then what comes behind one: a way through 300 pages of the kernel's code, in pages or in a block, and 60 of a program's, and another TTBR0 right after it, as a kernel does that gives an ASID to another program, or goes to one with other libraries: that once more with programs of 224 x86 tables, 13 pieces of them written and 10 of the kernel's, as macOS 27.3 has it while Safari opens |
| `clash` | A program has its memory where x86 has pages of the kernel's too, as Go's heap is in some starts. The kernel and the program run by turns while two vCPUs move the program's pages, and each has to find its own. Then what an access costs the program there, and where nobody else has anything. Only in the file for 48 bits of address |
| `atomics` | EL1 does one kind of atomic or ordered access in a loop, on a line that nobody else has: LDADD, LDSET, CAS, exclusives, STLR and others. Then a pair of exclusives with a load in between, also beside three vCPUs that run |
| `numbers` | EL1 converts or rounds one and the same number to an integer in a loop, as JavaScript engines do to see if it is one: a number in reach, a time in milliseconds, infinity, no number. Also the other way, 4 at once, how compilers count ones, a sum in a loop that uses 16 vector registers, and one in a loop with guards that lead far away, as a tracing compiler makes it |
| `branches` | A conditional branch whose target wants a register that only the other way has used, taken and not taken |
| `calls` | A program calls its kernel by `svc`, again and again |
| `copies` | A program calls its kernel by `svc`, which copies nothing, 16 bytes each way, or 4 KiB from the program or to it, by `LDTR` and `STTR` |
| `exits` | EL1 reads a register that the machine answers, and calls the firmware, each again and again from one place: ways out of the code and back |
| `timer` | The deadline of the virtual timer put off, set earlier, and let come |
| `wake` | A vCPU sleeps for 20 us to 5 ms until another one sends it an interrupt |
| `events` | One of each: a call, faults, interrupts, faults with cold caches, a device's register, another program's tables, the `tlbi` of a program's own page, and of one that 0, 1 or 3 other vCPUs read. With `--counts` it fails if more than a tenth of these leave the unit |
| `apps` | A user goes from app to app, two, fourteen, then twenty-four in turn, and in the end one of them alone, each with 12,800 functions of its own in 200 pages of code: more translated code than there is room for. Each function counts in a sum that has to be right |
| `day` | The same for a long time with thirty apps, in turn and by chance, and what the slowest hundredth of the pages and of the visits took |
| `full` | Thirty apps on 8 vCPUs, three at a time while five rest, with more code than the cache holds: half of it in long functions, half in short ones, all of which call a library that every app has at the same address. What making room costs those that work. The spread of the pages and visits moves with the host's load, so read all vCPUs' time and the waits, with `--counts` |
| `rush` | The same with all eight vCPUs going from app to app, so that several want room at once and call each other for it. What goes for one unit and how long a vCPU hears nothing: `--counts`, which fails if one request for room takes more than a 32nd of the notes, or if a vCPU works for over 15 ms without an ear for interrupts |
| `far` | Reads from anywhere in 512 MiB, one after the other, by pages of 16 KiB in no order and by blocks of 32 MiB: page walks |
| `prefetch` | Reads like those of `far`, but asked for by PRFM eight reads ahead, as compressors and collectors of garbage do it, and the same without |
| `device` | EL1 reads and writes registers of a device that the VMM answers for, by one instruction each |
| `engine` | Commands for the AES engine of QEMU's `vmapple` board, as macOS gives them. It needs that board: [`aes`](../aes) says how it is started |
| `disk` | Reads of a virtio disk, one and several at once, from 4 to 256 KiB: `cargo xtask disk` starts it, in QEMU |
| `kernel-calls` | EL1 calls functions of 20 instructions through a register, within 1 MiB of code: from 1, 64 or 1024 places, each to one of its own, to two in turn or to one of four, and from one place to any of 16 or 4096. Beside them the same by name |
| `aged` | A kernel takes the access flag off 8 of the 336 pages of a library that all programs share, a program goes on through the others, and then it comes to the 8 again. What the way through a library costs before that, and once each of its pages has lost the flag once, also with a range `TLBI` for all of it in front. On one vCPU, and beside three others that run the pages that stay. Two programs take turns, one of which has got its 8 pages back and the other hasn't. At last half of a library loses the flag while the three write code of their own: how long they wait for whoever parts its pages, one of which 10,752 places in the others go to |
| `begin` | A small program from its begin to its end, on one vCPU and on four at once: a new space, 384 functions of libraries that all programs share, 256 pages by a fault, a quarter of them copied when they are written to, 192 calls of the kernel, and a `TLBI` for each range at the end. Each part for itself, and then all as it goes, with code of the kernel and the program between, which nobody ran for a while |
| `starts` | 160 programs like that of `begin` begin at once on 8 vCPUs, and each calls 1,500 functions besides that nobody has run before, of 16,384, and has its objects counted 10,000 times; and then the same twice more, when nothing of it is new. What is told is a 160th of the time from the first one's begin to the last one's end. A program's own time is about eight times that. The monitor gets a GiB, as it has at the least on a PC: with the 256 MiB of the others the code doesn't fit, and it is a case of a full cache |
| `hash` | SHA-256 of 16 KiB by the CPU's own instructions, as a kernel does it for each page of code and libraries that it brings in |
| `invalid` | One floating-point instruction in a loop, whose operands x86 calls invalid: a root of a negative number, zero by zero, a comparison with a NaN and others. Its answer is ARM's own. A root of an ordinary number is beside them |
| `kernel-code` | EL1 goes through 1024, 4096 or 16,384 functions of some 32 instructions, each called once by name in a round: in the order in which they first ran, in another one, and that with what is rare having run between them |
| `imports` | A program calls 1024 functions of another library, as those of macOS do it: by a stub for each, which loads its address from a table, or a message's name before. Beside them the same functions called by name, functions more than 2 GiB away, 8192 functions, which are more than a CPU remembers the targets of, and libraries that are at another distance from the program in each start: with `--file`, units that a start before made for that are wrong |
| `jit` | A program writes small functions into pages that it may write to and run, says so by `ic ivau` for each line, and calls them, as the engines of web pages do; and it turns a branch of one that has run to other places. Behind each new function none or all of 16 older ones of its page, which are to stay as they are. Alone, and while three other vCPUs run the older ones. The first call of a function that nobody wrote just now is a part of its own |
| `sides` | The same as it goes, on one vCPU, with functions of which half never runs, as in whole programs: every other stretch of that ends with a jump to elsewhere, so that its exit says that nobody came. Beside `straight`: what it costs to have them in between |
| `straight` | The same without the words that never run, and with all the same branches: what no order of the units' code can be better than |
| `ways` | Code that goes the other way at 40 branches one after the other for the first time, and then again. |
| `crowd` | A picture is drawn 60 times a second on 8 vCPUs: a chain of 4 ms on the first, which takes locks as macOS's kernel does and hands pieces to others. These have work of their own for some 40 % of the time, and take the same locks. How late the picture is done, and what holders of locks and those who wait for them lost without a CPU. For a host with other work: `taskset` the machine and some endless loops to the same CPUs |
| `queue`, `queue-of-8` | 14 vCPUs, or 8, do a round of work together: 1,000 pieces of 20 us, each with 2 us under a kernel's lock, which its waiters get in the order in which they came. One lock for all, one for each 5 vCPUs, both with waiters that sleep until they are kicked, as macOS's kernel has it, one for all whose waiters never sleep, pieces that each wake the next vCPU, and one lock for all with a timer that comes due while its owner waits. That last one is the shape that macOS has: its kernel waits for the scheduler's lock with interrupts masked, for longer than its timers leave it, so mostly one is due and can't be taken. How long a round takes, a wait, and the way of the lock from one to the next. For a host with other work, as `crowd`: there each hand-over takes as long as a vCPU that is woken waits for a CPU, and the queue never ends |
| `retain`, `retain-on-14` | 1, 2, 4 and then all but one of 8 vCPUs, or 14, count holders of objects of their own, by pairs of exclusives with a load through the word itself in between, as runtimes of languages do that are built for chips without atomic instructions. The others run code. How long a holder takes, and how long a stretch of the others' code |
| `write` | As `retain`, with words of their own into which each writes what it loaded between the pair's halves from elsewhere: a flag of a class, a number on the stack, and one that the thread has for itself. Also whether every word is right at the end |
| `take` | As `retain`, but they take the first node off one list for all and put it back: the pair that has to go wrong if others took part meanwhile. How long that takes, whether a node had two owners, and whether all are there at the end |
| `kicks` | A vCPU does a `TLBI` by address and a `DSB` for a page, of code or not, while three others run code that has nothing to do with it, is in the same program, or in the page's run. It also says what that costs them |
| `back` | Ways back to places in the middle of a program's code, as after a fault: to 256 of them, and to 1.3 million in 40,000 pages, by eight vCPUs at once that read other memory in between. Its machine gives the monitor 4 GiB |
| `lookup` | Calls through a register to 64 up to 32,000 places all over 64 MiB of code, some of them much more often than others, and to libraries that begin at like addresses |
| `own-page` | A kernel does a `TLBI` for a page of the program that it goes back to, on the same vCPU: one that stays, and one that goes and comes back. Alone, and while three others run another program |
| `click` | A click on a menu of a desktop, on 4 vCPUs: a chain of 1,400 pieces of work on the first, through code all over the libraries of several programs and the kernel's, and light work beside it that is handed to vCPUs that sleep. Pages, programs and the timer come between as often as there. The caches are swept before each round, which no count and no time has in it. Misses of code and data and wrong guesses are as many as in the desktop's programs and kernel, for 1,000 instructions. Then the same with one of these left out at a time, or with more or fewer changes to a program with other libraries, after which a `TLBI` for a range has the vCPU find all that it runs again |
| `opening` | The same for the start of a large program: its threads are on all vCPUs, and its own pages of code go and come all the time |
| `drag` | A window follows the pointer: an interrupt wakes a thread, which works for a moment and wakes the next one, of another program and on another of 4 vCPUs, through a kernel's lock. For each move of the pointer, 1,000 or 125 times a second, and for a whole frame of 25 pieces. How long that takes from the interrupt on, and how much of it the hand-overs are |
| `send` | Messages to 256 objects, as Objective-C sends them: a look in a cache and a `br` to the method, which sends twice more. The code in one page, in two, and in two programs that take turns with the same first page and another second one; when it has run for a second, and after 200 times 5 ms of sleep, with some work between them |
| `switch` | A vCPU goes round 16 programs that share six libraries, each in a run of code of its own |
| `range` | A `TLBI` of a range for every ASID on the own vCPU alone, and then 400 runs of 10 pages that have not changed. A look still reads each run, whose lines other vCPUs write. Whoever changes a run could strike out what every vCPU keeps of it, and then a look needs only the vCPU's own list, ARM's table and the mark. That is not built |
| `page` | A `TLBI` for one page of a run, which has not changed, and then the whole run on three other vCPUs |
| `fill` | Up to 150 programs take turns, each with 243 pages at like addresses, which it had before: what one costs that a machine with tables of its own has to find again, because other programs came between, or `TLBI`s, or because the program was on another vCPU. Its `TLBI`s name a page that nobody has, which our monitor passes by: `missed` has those that it has to look through |
| `missed` | 60 programs take turns, each with 240 pages of libraries that all share by global pages. Meanwhile some of these pages get other memory, each with a `TLBI` for the program that ran last: what it costs to come back to a program that has missed 0 to 480 of them, and to one and all its pages behind up to 1,500. macOS's had missed 12 on average |
| `ends` | On each of four vCPUs 48 programs take turns, all with the same libraries by global pages in 120 tables, while others end, each with a `TLBI` for its ASID over all of these: a way back to a program, a page of a library behind it, and an end. The same while a few of the 120 tables are written before each end. Then ways back to programs that have changed two pages of their own meanwhile |
| `late` | A vCPU reads a device whose answer takes the VMM 200 ms, while another does a `TLBI` with its `dsb` each millisecond, a third takes a node off a list as often, and five sleep 10 ms at a time. Nobody's `dsb` has to wait for that read, and no pair of exclusives |
| `pairs` | Pairs of an exclusive load and store with another load between, on one vCPU, and what the code of seven others loses by them: pairs that get done, that are given up behind the first try, and that lose the CPU before each second store. Then all eight do such pairs at one address, and all of them get done |
| `slept` | A vCPU sleeps for 20 or 100 ms while three others do 15,000 `TLBI`s a second for a page that nobody has, and goes on in its program of 512 pages, which are as they were |
| `blocks`, `one-block` | A kernel writes to a page table through a large block that it maps memory by, for which a monitor that watches the tables gives the block an x86 table of its own, and a program that was forgotten by its ASID comes to its page again. In the first there are 9,000 such blocks, more than a vCPU has tables. In the second it is the same one each time, with a `TLBI` for it in between. A monitor that finds no table for the program stands there for good, so `cargo xtask vm` runs both too |
| `left-blocks` | The kernel reads from anywhere in 64 MiB by its blocks of 32 MiB: before there was a page table in them, with one in each 2 MiB, and once something else has come in its place |
| `relay` | 50 programs hand on to each other, and then 100, as when an application is opened. Each has code and numbers of its own, calls a library of all, and runs for 320 to 128,000 calls before the kernel, which has work for each change too. Beside each, a program that hands on to itself. An x86-64 kernel runs the same programs |
| `remainder` | A division and the remainder made from its quotient, as `%` is compiled, each needing the one before it: of 64 bits without a sign, as a hash table whose size is a prime does it, and of 32 bits with one |
| `words` | What it takes to translate code that nobody has run, for each instruction: 128 KiB of a real program's, always the same, copied to 64 places. Each of its functions is called, and returns at its second instruction, so that nearly nothing runs |
| `slide` | A program of 32 pages begins again and again at other addresses, on one vCPU and on four at once: its code is the same memory each time |
| `begins` | A large program of 256 pages of code begins again and again, whose pages come one by one and lead to each other: at the same address each time, or at others, on one vCPU and on four at once |
| `alive` | Up to 40 processes of one large program, 2,000 pages of code in the same memory, each at an address of its own: what a page costs as one more begins, as each runs again in turn, and as one ends beside the others and another begins |
| `opens-again` | A browser is closed and opened again: eight processes of 1,400 pages of code end, and eight others of the same pages begin at other addresses, on four vCPUs. Pages call functions of pages that the process has come to before. Once behind a rest of 400 ms, once without. |
| `forks` | A shell of 300 pages of code runs one command after the other, each with the same pages at other addresses: for each, all addresses of the shell are named by a `TLBI`, though it goes on. One, and then four, while another vCPU has nothing to do. |
| `turned` | A loop through 8,192 functions, one of eight in each of 256 pages of a library that has run whole, before 24 other programs have taken the memory for translated code and after that: what its first turn costs then, and each one behind it. With `--file` as in a machine's second start |
| `reopened` | A browser of 12,800 functions is closed and opened again, in the same memory, at other addresses, and in new memory, with one of fourteen other apps in between: what an opening costs, and what a loop through 128 pages takes behind it that was hot before, in its first round and later. There is room for all code |
| `reopened-full` | The same with more code than there is room for. What takes longer than in `reopened` is what the full memory costs. With `--counts` it fails if nothing went |
| `large` | 256, 512 and 1,024 functions of 256 instructions, one of eight in a library of 8 MiB that has run whole, after 16 other programs have taken the memory for translated code: what a call costs. With `--small-code` by turns in small and in large pages of the host; it fails if the monitor leads to its code by entries of 4 KiB |
| `in-use` | A library of 64 pages, each entered at 256 places, runs after every few pages of a browser that nobody has run before, and so do pages from before it now and then, all from a full translation file: more code than there is room for, in pieces that are longer than those that go. What a call of the library costs meanwhile. With `--counts` how many units went and why, and how many came again soon; it fails if they went for the places of their gates, or if more lay in the way than has to be |
| `products` | The innermost loop of a product of matrices in single precision, four, six and eight rows of input by eight columns of weights: 14, 20 and 26 vector registers in use, 8 to 16 of them sums. A CPU without AVX-512 has homes for 13 |
| `sparse` | 24 programs of 200 pages are each opened for the first time, and want 1, 2 or 8 functions of each page. With `--file` they were translated in a start before, and the host reads each piece of that from a disk that takes 0.1 ms: what it costs to go there |
| `tiny` | Two rows of numbers made into one, by a weight for each, with FPCR.FZ: ordinary numbers, denormal ones, the least normal ones, and NaNs |
| `stops` | The timer's interrupt somewhere in a long run of the kernel's, at another place each time, with warm and with cold caches. Then a loop over numbers, alone and with a tick each millisecond: what comes after the tick is to be as quick as what was before |
| `window` | On two vCPUs: a program goes to where the monitor has the other vCPU's registers, which the monitor for tests tells it. Each access is a fault, as on ARM |
| `inside` | Three calls, one in the other, and in the last one something that the monitor does: a register read or written, TTBR0 written, a `TLBI` |

The x86-64 kernel is in the monitor's self-tests, `src/selftest/cases.rs` of [`monitor`](../monitor), and has the parts of
`timer`, `wake`, `events`, `hash` and `relay` under the same names. `cargo xtask referee NAME`, on an ARM Mac, runs a case on that Mac's
chip and says what it takes there.

What some of them cost, by `cargo xtask case --x86` with `dist` on a Zen 4 with load 18 to 30, 27 December 2026, each the
middle of 5 starts:

| | here | an x86-64 kernel |
|---|---|---|
| A call and back | 95 ns | 22 ns |
| A program's fault and back | 237 ns | 152 ns |
| An interrupt to itself, taken and ended | 1,310 ns | 1,643 ns |
| A read of a device | 8,817 ns | 6,308 ns |
| Other tables, and a load by them | 567 ns | 54 ns |
| A `TLBI` of a page and a load, nobody else at it | 1,179 ns | 74 ns |
| The same with 3 others at it | 5,153 ns | 2,731 ns |
| An interrupt to another vCPU, until it is taken | 4,092 ns | 2,105 ns |
| A deadline that comes, taken, ended and put off | 8,569 ns | 4,282 ns |

A new case is a file in `src/cases/`, two lines in `src/cases.rs`, a line in `CASES` and one here. It does what it
measures some times before, as it is translated then, writes `begin NAME` where a measured part begins, and `end` and
a line with the times at its end, all by `Samples`, and takes some seconds at most. If it is about what something costs, it
says both times, with it and without. A difference stands only beside them and is never cut off at zero, or noise reads as
"costs nothing". One run with `--counts` shows that the monitor did what the case is about.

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
