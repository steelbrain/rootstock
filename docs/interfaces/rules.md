# 9. Rules that keep it correct

1. **Exact state.** At every host instruction that can fault, all ARM registers hold their values from before the ARM instruction, in the places the side table names. So inside one ARM
   instruction: first all memory accesses, then destination, write-back and flags. A fault means "not executed"; of a faulting store pair, one half may have been written, as ARM allows.
   Of a faulting load of two registers, either may have changed that its address isn't made of. An Apple CPU may well leave them alone, but nothing we know of reads them then: the load is
   done again, for which the address's registers stay as they were, or the program is told of the fault, and what the load was to overwrite is of no use to it.
2. **Interrupts** may arrive at any host byte. `Row.commit` is the first host byte after which the instruction must not be started again: behind its first store, atomic or register
   change. Before it: the state is the instruction's start. After it: single-step to the next row. A fused group counts as one instruction.
   The jump to a stub that is not called is past it too: the call in front of it has left a word on the return stack that only the stub takes off. `Unit::check` refuses a unit that has it otherwise.
   A row whose `commit` is 0 has no such byte at all: its first one is already past the start, so an interrupt is never taken there, and the steps go on to the next row.
   A step goes through `Frame`, which has neither `k1` nor the upper halves of `ymm`: from `commit` on, nothing that is still needed is in one of them, unless it is zero.
   **The upper halves of the vector registers are zero after every way into a unit that loads the registers from `Frame`**, as every such load has a VEX or EVEX prefix, which clears them: the monitor's `go` and `run-user`'s `enter`.
   A way back that loads none leaves them as they were: an interrupt that the monitor answers in its vector, and a signal after which the kernel goes on. A single step comes back by one or the other. So a register of 32 zero bytes that a store of
   the same ARM instruction read is good for the next one, wherever control was in between.
   After a fault that the runtime had mended, the row starts again from its first byte unless `commit` is past, for the same reason.
3. **A translation belongs to physical bytes and to an address, and each vCPU finds it by itself.** The code of a page is one for all programs that have the frame at the address, and for all vCPUs. **A vCPU runs it only after a walk of
   its own, by the tables of the space that it is in, with execute permission, under rule 6**, and until a TLBI that is for that walk. The mark of the page's run says that this is so (section 7), and nothing else does: not that the unit is in a lookup table, or linked, or was found by another.
   So lookup tables and links hold gates, which test the mark, and `Cache::follow` asks for it. The runtime uses the table as translated code does (`Cache::look_up`), and walks only for what is not there or shut. The return stack is the third way in, and asks for nothing: rule 5 says when it is emptied.
4. **Links** join two units of one context, whatever programs have them. **A link to a page of another run goes to the unit's gate. Inside a run it is straight**, once every vCPU has been quiet since either page came there: before that somebody may be in the run who has not found the page, or in the page who has not found the run.
   A TLBI leaves all links as they are. Whoever drops a unit, or puts its page to sleep, cuts every link into it, takes it out of the lookup table, and out of what `follow` finds, before the moment that it waits for. A page that goes to another run while it is awake keeps all ways that lead to a gate.
   Only links inside a page that goes to sleep stay, as its units come back together. Those that lead out of it are cut too: it may wake in another run.
   **A page comes to a run before the first way leads to its units, and leaves it after the last one is gone.** A vCPU gets a run's mark for the pages that are in it then, between any two steps of whoever has the cache's lock. If a page
   left first, one that has another page there would get the mark, and a link that is still to be cut would lead it into code that it does not have. So `Cache::join` puts the page into the run, takes the marks of the others, and only then says of
   the units which run they are of. A page that falls asleep or is cut has its table entries and links cut before it is taken out (`Inner::leave`). One that goes to another run has the straight links to it and from it go to gates, and only then do its gates ask for that run and its units say that they are of it: whoever has found the pages there may have its mark before. All that is while it is of both runs and the old one gives nobody its mark without a look at it (`Cache::part_on`). For making room and for units that give way it is the same `cut`.
   Tests, and monitors with `checks`, look at this each time a page leaves.
   Other vCPUs may be running a link while it is written, so only its aligned 4-byte displacement ever changes, in one store, to a unit or a gate or back to the stub. The same is so for the mark that a gate asks for.
5. **No memory of a dropped unit is reused** until every vCPU has called `quiet` since. The drop asks the others by an interrupt. A vCPU interrupted in translated code **leaves its unit at
   the next row** (rule 2), handles the request, calls `quiet` and is sent on through the lookup table. So a unit that loops inside itself for ever is left as well, and no loop needs a check.
   **What the cache knows of a unit stays as long as its memory**, and is freed in the same step. It changes only as the page moves to another address, once every vCPU has been quiet since nothing leads there any more. But for the number of its run, which changes with the lock held while others read it. So a vCPU that left a unit may read it without the lock until its own next
   `quiet` (`Cache::origin`, `Cache::behind`): before that the unit's place cannot be another's, whoever dropped it.
   **The return stack holds host addresses**, so a vCPU empties both of its own before each `quiet`: it points them at a sentinel pair that matches no
   ARM address, and a return there goes to `Lookup`. It does so too if anything was dropped while it looked for code, as the look may get it a mark: a unit that has gone may lead to a gate that this mark opens. When the space changes, it empties EL0's, and of EL1's the entries for the low half.
   EL0 and EL1 have a stack each, not two addresses of one: ring 0 never returns through an address that ring 3 could write.
   Each has an unmapped page at both ends. A push that runs into one is no ARM fault: the monitor empties the stack and repeats the push. It is the push alone that is done
   again, so BL and BLR may have written X30 by then.
   **A vCPU that waits for another must not keep a CPU from it.** The host may have put that one off its CPU, as it does whenever it has less CPUs than threads to run, and then a
   waiter that spins does so for milliseconds. KVM tells the monitor who does not run (steal time). The waiter then sleeps for some microseconds at a time, and so does a vCPU that
   has just answered one that does not run. While all run, a waiter spins.
   **The cache's locks** are held with interrupts off and never while waiting for another vCPU, so whoever waits for one waits a bounded time.
6. **A page-table fill can lose a race.** Walk, write the x86 entries, full barrier, read again what the walk has read, and take them back if a word is another one. Whoever removes an ARM mapping writes, has a
   full barrier, and then looks into the x86 tables of the others: so the fill sees the removal, or the look sees the entry. An answer that maps nothing, such as a fault, is looked for twice as
   well: no `dsb` waits for a fill's walk, so a table may be given up and used for something else under it.
   **So can a translation**: the code changes after its page was copied, and the `ic` or TLBI finds no unit to drop yet. So `Cache::now` is taken before the walk and the copy, every drop is
   noted, and `place` refuses a unit whose frame or mapping was dropped since. The caller starts again from the walk. A unit that it
   has made by then is right for the page that it finds there if its own words are the same (`Image::is_of`), and needs no making again. After some tries
   the vCPU takes its interrupts first: a program may write code beside code that others run for as long as it likes.
7. **TLBI and `ic` are queued and finished at the `dsb`.** `ISB` has nothing left to do: such a `dsb` leaves the unit, and a write of a register that changes how code runs does, too. The host says which `dsb` that is: `Shown.unfinished` is not 0 from a TLBI or an `ic` on, of either level and whatever it dropped, until a `dsb` has finished it, or at once where no other vCPU has to be waited for. Any other `dsb`, of either level, is a locked operation in the unit: a program that writes code does one in front of each `ic`, for its stores. The `dsb` returns only when no vCPU uses what was dropped, or will.
   **It asks and waits only for vCPUs that are in translated code.** `enter` says that this vCPU is, in two words of its own: which x86 tables it uses, and that it is in units. Then it has a full barrier, works through the log of
   TLBIs, and compares the latest moment that a `dsb` has waited for with the one at which it was last quiet. If it was not quiet since, it ends at once with `Left::Interrupted`, and the runtime looks the unit up again. Every way out clears both words by plain
   stores, which come behind all of the unit's own loads and stores, as x86 keeps their order. A `dsb` says which moment it waits for, and has a full barrier before it reads the words. So either the `dsb` sees the
   vCPU there, and interrupts it and waits, or the vCPU sees the drop. One interrupt goes to all that are to be asked, for page tables and for code together.
   **Nor does it wait for one that the host keeps off its CPU, once that has the interrupt.** KVM marks a vCPU when it has left the guest (steal time), takes the mark away before it looks for interrupts, and hands
   those over before the guest's next instruction. The `dsb` sends, waits until that is done, and reads the mark. So whoever is marked then runs nothing of a unit before the interrupt: translated code runs with interrupts on,
   and every way into it with them off reaches a unit by `iretq`, `sysret` or a jump behind `sti`, where one that waits comes before the unit's first instruction. The marked vCPU's loads and stores are done, as a
   switch between threads is a full barrier. One case is left out: an access of which a byte is where the VM has no memory, or a store to memory that is read-only for it, by code that has it mapped as normal memory. KVM does that access itself, whatever of it is in RAM too, and may do so after the `dsb`. Only a kernel can map that.
   <a id="thrown-out"></a>**Nor for one that the host keeps out of the guest without a mark.** KVM marks no vCPU whose page the host has to fetch first, and with a disk behind that it takes from a millisecond to a second, for which everybody waited. So whoever has waited for 100 us makes the [call that empties that vCPU's TLB](vmm.md#hyper-v). KVM throws out a vCPU that is in the guest and waits until it is out, and it doesn't wait for one that is out already. When the call is over the vCPU has been outside since the interrupt was sent, so it is where a marked one is, and all that is said above holds for it. That its TLB is emptied isn't used. The call says yes too if it names a vCPU that there isn't, and naming none means all, so each vCPU asks KVM for its own number at the start. **An access by hand is waited for all the same**: it goes on behind the interrupt.
   A vCPU that came out in the middle of an instruction does the rest of it, step by step, in the unit where it began, even if a `dsb` has returned meanwhile: ARM too may end an instruction that was fetched before. What it still
   loads and stores goes through the x86 tables as they are now.
   **It waits for what was dropped earlier for another reason as well.** A unit or a page-table entry thrown away to make room is gone from the tables, but a vCPU that has not been asked
   since may still be using it. The same holds when two vCPUs drop one page and the second finds the entry gone. A TLBI or `ic` that then finds nothing to drop has not finished until that vCPU has let go. `Cache` counts this in the `Moment` it returns, and for marks in a word of each vCPU.
   For page tables there is no such case: what a vCPU removes from its tables it removes from its TLB before it goes back to translated code.
   **Two that wait for each other both get on**, as neither is in translated code.
   **It waits for accesses the monitor does by hand, too** (devices, rare instructions, kernel-only low pages): one walks ARM's tables and then uses the physical address, with nothing in
   the x86 tables to show for it. So it is announced before the walk and withdrawn after the access, and a `dsb` waits for those announced before its TLBI. `Memory::read` and `Memory::write` do
   that inside, so `Stub::Mem` goes through them alone.
   **But not for one at a device whose mapping stands.** The VMM may take seconds to answer. So where `Shadow::device` knows the way, the vCPU says each word of ARM's tables that led it there, with the number of its
   announcement, and then reads no more of them until it has withdrawn that. A `dsb` reads those words again. If all are what they were, the access is no other than one that begins now, whatever the TLBI names, and nobody waits. If one has
   changed, or nothing is said yet, it waits as for any other. Who changes a mapping stores before its TLBI, so its own `dsb` sees that. This is for an access within one page. `Shadow::wait_until_alone` waits for all.
   **It does not wait for a look**: a walk of ARM's tables that ends in no access, as before a page of code is let in, or for what an instruction is or what `AT` answers (`Shadow::look`). Two things
   could go wrong without the wait, and each has a cure of its own.
   *The table on its way is another one's by now.* Before a kernel uses the memory of a table for anything else there is a TLBI for the entry that led there, and that adds to the log's end behind the
   kernel's store. So a look reads the log's end, walks, and reads it again. x86 keeps loads of plain memory in order, and all of the ARM system's RAM is mapped as such for
   everybody; a fence before the second reading has the compiler keep them too. So whoever has read a word that was written after the TLBI finds another end behind it, and looks again. A
   page of memory that the look reads at the end of its walk is no different from a table. After three times in vain it is announced as an access is, so that it comes to an end.
   *What it found is out of date when it is used.* No wait ever helped here, as the look is over by then: the `dsb` returns, and only then comes the mark for the page. **So what a look finds is a hint,
   and the mark has the last word.** Whoever gives a mark (a) has read what the run and its own vCPU were told so far *before* the look; (b) compares that with now, and sets the mark; both in one hold of the locks
   under which a TLBI tells and takes. If the TLBI had the lock first, (b) finds that something was told since, and there is no mark. If the mark was first, the TLBI takes it, and its `dsb` waits for the
   vCPU, which lost one. Without a lock it takes the order mark, full barrier, compare: [12.4](page-marks.md) does so. A TLBI that takes no lock, as there is no code at its address, reads a count behind a
   full barrier: whoever brings the first code there raises that before its look, so either the count is seen, or the look is by the new entry.
8. **Code changes are seen by `ic`, not by watching writes.** EL1's `ic ivau` puts the units of the frame to sleep that the address is on, whatever address it was reached by, until they are compared (section 7). macOS's
   kernel does it for every page of code it brings in, and `ic iallu` only as a CPU starts. For `ic iallu(is)`, the words each unit was made from are compared with memory, and the units that
   differ are dropped. No dirty bit can stand in for that, as a device's writes set none. CTR_EL0.DIC reads 0, so that programs announce their code; IDC reads 1.
   **One `ic ivau` of EL1 does for the others of its page** until the next `dsb`. ARM puts an `ic` in no order with stores and other `ic`s but by a `dsb` between them, so the later ones may as well have been done with
   the first; whoever makes units of the page from then on has a copy of it that is no older. A kernel does 64 to 256 in a row. The host notes the page, by its address, in `Private.recalled`, and takes that back at a
   `dsb` and when the page tables become others; units of EL1 leave only for another page.
   **EL0's `ic ivau` only notes its line**, by its physical address, and the vCPU's next `dsb` works the lines off (`Cache::drop_lines`), before it waits for anybody. A program that writes code as it runs puts functions into pages
   that are run all the time: so the page stays awake, and whoever is in its other units doesn't notice.
   - Until that `dsb` has returned, every vCPU may run the old unit, the one that wrote included, as ARM lets it run what it had fetched. Who makes a unit meanwhile has the new words or the old ones: the first pass the comparison, and the
     second are found by it, or refused as the unit comes.
   - From that `dsb` on nobody enters the old unit, and it has waited for whoever was in it (rule 7). An `isb` has nothing to do, as the unit ended at the `dsb`; one without a `dsb` before it promises nothing in ARM either.
   - The lines stay noted until this vCPU does a `dsb`, of either level; another vCPU's does not count for them. ARM wants one of a kernel that takes a program to another CPU between the two. So that no kernel's mistake in that can lose a line, they are also
     worked off as the vCPU goes on by an `eret`, gets other page tables, or sleeps.
   - Lines of four different 16 KiB are noted at most. The next one has all of them worked off first, as if it had come behind their `dsb`.
9. **Order of memory.** Plain loads and stores are plain. LDAR and LDAPR are plain loads. STLR is `xchg`, or a store and a locked operation. DMB ISHLD and ISHST keep the compiler from
   moving accesses and emit nothing. DMB ISH and DSB are a locked operation. **The translator never moves, joins or drops a guest memory access**, except that all that one instruction
   accesses may be one access. Where such a store crosses into a page that faults, nothing is stored, and the instruction starts again. By-hand accesses to devices keep ARM's sizes.
   What leaves the unit keeps the same order: the runtime has a fence of its own at a `dsb`, as `syscall` and `sysret` wait for no store, and an STLR by hand has one before and behind it.
   **16 bytes at once.** The guest is told LSE2 (ID_AA64MMFR2_EL1.AT = 1), as every Mac has it and Apple's Objective-C runtime counts on it for its method caches. An aligned 16-byte
   `vmovdqa` (or `vmovdqu` to an aligned address) is atomic on every Intel and AMD CPU with AVX, by both makers' manuals. So LDP, STP and Q loads and stores use one 16-byte access (for a Q register that is more than ARM promises, which is each half, with LSE2 too), but for a base of SP or
   X29, which use two 8-byte moves: no other CPU reads a stack slot pair it was not given by an ordered store. An LDP of two 8-byte registers also uses two where bit 3 of its address is
   set, as ARM promises no more there, and the one access waits some 20 cycles if a half of it was just stored. Out of a vector
   register a value comes 5 cycles later than by a load of 8 bytes. So an LDP may have such loads beside its one access, to go on with sooner, if (1) that one alone decides: both are compared, and where they differ its value
   counts; (2) nothing that uses the value stands before the compare; (3) no register of ARM's that the address is made of has changed until all loads are done, and a fault of any is a fault of the whole instruction, which starts again or is done by hand;
   (4) the first load of all is at the lower address, as that is the one ARM tells. This is for memory only: a device's page is never in the tables, so it hears of none of them. CASP and 16-byte exclusives are `lock cmpxchg16b`. LSE2 also makes smaller unaligned
   accesses inside 16 bytes atomic. Intel promises that within a cache line. On AMD it is measured on
   Zen 3, 4 and 5, not promised: AMD promises it within 8 bytes only. `LITMUS_VARIANTS=200 LITMUS_ROUNDS=3000 cargo nextest run --release -p xlate --test litmus` shows it ("8 bytes at once"), so run that on another CPU before it is trusted.
   **8 bytes inside a wider access.** At an address that is a multiple of 8 and not of 16, ARM still promises that each 8 bytes of an STP or of a Q register are seen whole. We do such an STP or Q register in one x86 access of 16 bytes, and STP and ST1 of two Q registers, and LD2, LD4, ST2 and ST4 of whole ones, in accesses of 32. With AVX-512 LD4 and ST4 are one of 64, and LD3 and ST3 one of 32 and one of 16, but for elements of 64 bits. No maker promises anything of the parts of
   such an access, so we rely on what was measured: the test `whole` (crates/xlate/tests) has one thread store and another look, inside a line and over the end of one and of a page. It found no 8 bytes that were of two stores
   in 3 * 10^8 to 5 * 10^9 loads at each of eight places on Zen 4 (two cores, two threads of one) and Coffee Lake, and 10^8 on Raptor Lake (two large cores, two small ones, one of each), on
   28 December 2026, and none in 10^10 at each place on eight machines with a Zen 3 (EPYC 7763; two cores, two threads of one) the day after, nor in 10^9 at each
   place on four with a Zen 5 (EPYC 9V45) and seven with Xeons (6973P-C, 6975P-C, Platinum 8573C). It runs in the check for a second, so that a CPU that does otherwise tells us; on a new one, run it with `WHOLE_MS=5000`. The litmus shape "each half of 16 bytes at once"
   asks the same of translated code, at EL0 also over the end of a page whose next one lies elsewhere in memory. If a CPU fails, each of these accesses whose base isn't SP needs a test of its address and a second form: ten more tests
   for 1000 ARM instructions of macOS's programs, 1 % more x86-64 instructions.
10. **An address space is its ASID with the first table of its low half.** Our x86 tables and what each vCPU has found are a cache keyed by both: any of them may be thrown away at any time.
    An ARM CPU has a TLB of its own, so without `TTBR.CnP` two vCPUs may use one ASID for different programs at the same time, and one vCPU in turn, with a TLBI for itself alone in between. macOS does both, as
    its kernel for virtual machines has 8 bits of ASID and up to 2048 programs. **A TLBI speaks of ASIDs only, so it is for every space that the ASID has.** Nothing else says that a space has changed hands.
    `SpaceId::own` names a space by the ASID and a number that the monitor gives each of its low tables. A space owns no code: it is the name of what each vCPU has found there. A number is given again only after every vCPU
    has forgotten what it found in the space, with no vCPU in it: for a TLBI of all that the ASID has, or to make room, for the space that was used longest ago. **In EL1 the vCPU stays in the last space of EL0** until EL0 runs again, so the empty
    tables that kernels load in the middle of a switch are no space. EL0's `Ready` is `NOT` from the write that led elsewhere on, so that an ERET which stays in translated code does not go on with the last program's return stack.
    **EL1 has one space for all it runs, `GLOBAL`**, as the kernel's half is the same in all programs. What it has found by the tables of the low half, or by SCTLR, TCR and TTBR1 as they were, it forgets when these change, and what it has found in the high half when the ASID does, if some of it was for one ASID alone. It is in no code then: the write leaves the unit.

    **What a vCPU has found it keeps for each space that it was in**, so it comes back to a program with all it knew. The marks of the space it is in lie where gates read them, beside EL1's, and `Cache::go_to` puts others there. That is all a switch does to code.

    | A TLBI | What it takes, and from whom |
    |---|---|
    | By address, of an ASID, for all | The marks of the runs that have a page there, or one that any walk has found by a larger mapping with that address in it since the page last slept (`Mapping::bits`): of every vCPU for the ASID's spaces, and for EL1. And for every other space, if any walk has found the page's mapping global (`Asked::found`), as ARM has it that a TLBI of any ASID is for that |
    | By address, of every ASID, for all | The same, of every space |
    | Of an ASID or of everything, for all | All that every vCPU has found in these spaces. For an ASID also what EL1 has found by the low half's tables, and in the high half only where a kernel has code there that is one ASID's |
    | The same three, for this vCPU alone | Its own, for these addresses or spaces. It empties its return stacks and leaves the unit |

    **No TLBI touches a unit, a link or a table entry**, and none looks at what has changed: whoever wants to run the code again walks, the vCPU that does a TLBI by address for all at once. By address that is one walk for each vCPU that still uses the run, to the one page. After one of a whole space it is one for each page of a run, when the vCPU comes to that run again.
    ARM lets a kernel take a table out, do the TLBI, and only then clear the table and use its memory for others. So nothing that was found before a TLBI is good after it because the entry still says the same, and here nothing is: that walk begins at the first table.
    A `dsb` waits for a TLBI for all as for a drop, until every vCPU that may be in the code by a mark that was taken has been quiet. If no vCPU that is in one of the spaces has had a mark there since the last such wait, there is nobody to wait for.
    A vCPU that has not walked to a page before its entry changed doesn't get it afterwards, even if others still may run it, as each asks its own tables. One that had walked, and has not got the mark yet, looks a second time ([section 7](runs.md)): if the TLBI has come meanwhile, it walks again, and else the TLBI takes the mark.

    **A drop may be overtaken by another.** The cache gives its lock up between two pages, so a second drop of the same may begin, or somebody come back, before the first is done. What the first wrote down at its
    start is then not its own any more. So each mark that is read after the lock was given up says whose it is:

    | Mark | Whose it is, and what if another began meanwhile |
    |---|---|
    | A frame's bytes may be others, since some moment | Of every drop of the frame: the moment only goes up |
    | All pages of that frame are asleep, so the next drop need not look | Of the note itself, by its number. A drop says so at its end only if the note is the one it met first. A comparison takes the note away, and pages wake after it |
    | When the last unit that a drop is for was cut or put to sleep, which its `dsb` waits for | Nobody's. It is looked up at the end, over all that has not been freed, whoever dropped it |
    | How much still waits to be freed, when units make room | Nobody's. It is counted for all, so two that make room at once make it once |
    | A space is to be left, and its number free again | A ticket. The last drop that was announced has it, and a vCPU that comes to the space takes it away |
    | Which of a run's pages a vCPU has still to look at | How far the run's log went, and how often the vCPU was made to forget, both read before the walk and again before the mark |
    | A page's unit that a vCPU found before it asked for the run's mark | Nobody's. It is looked up again with the mark. If the unit was cut meanwhile its jumps are as they were, and one may go straight to a page that has left the run since, which the mark says nothing of. And behind that look the vCPU has to have the mark still: the page may have left the run and come back to it, for a vCPU whose tables still lead there, which took the mark |

11. **PAN forbids ring 0 the pages of ring 3**, the `Cpu` and the lookup tables among them. So those have two addresses, one for each ring, and `rbp` and
    `lookup` change with the level. Translated code does not notice.
    **Each vCPU sees its own `Cpu` and return stacks alone.** Every vCPU has top tables of its own, and the monitor's half of them has for ring 3 only the pages of this vCPU, the lookup tables and the code. So no program reaches
    another vCPU's registers, and no TLB entry for them can be left from anywhere, as no CPU runs on tables that have them. It costs 4 to 9 pages for each vCPU at the start, and nothing at a change of address space.
    **What ring 3 can write, the monitor believes no further than this.** It is the `Cpu` of this vCPU, EL0's return stack, and three words behind the `Cpu` for the way out:

    | What | What is made of it |
    |---|---|
    | `x`, `v`, `sp`, `tpidr_el0`, `flags`, `fpcr`, `fpsr`, `qc`, `excl_addr`, `excl_val` | Registers of the program's, which it can set by its own instructions. Of `flags` only N, Z, C and V are taken, and of `fpcr` the rounding and the modes, each by its own bits |
    | `dit` | The one bit, for SPSR |
    | `pc` | Written anew by the runtime before it is used, but where a program is astray (below): then it is the address in its exception |
    | `scratch`, `rounds`, `work` | Nothing. A unit writes what it reads there, in the same instruction of ARM's |
    | `seconds` | How soon a jump leaves for the runtime |
    | `rcx`, `r11` and the address behind a stub's call, and the same three for [`land`](../../crates/monitor/src/way.rs) | Registers of the program's frame. The address is good only if it is in EL0's code, and the exit or the site that it names only if the cache has one there: then the unit's own record says where it leads |
    | The return stack | Ring 3 alone goes by it. The monitor sets where it begins, and never reads what is on it |

    Nothing of it is an address, a length or a level for ring 0. `Shown`, the marks, the lookup tables and the code are to be read alone, and `Private` isn't there.
    **Ring 3 may run any code of x86's.** A program that writes to its own return stack can return to any byte that ring 3 may run. So each way into ring 0 takes nothing of what was there for granted: it loads its stack by the address of its own code, and uses no `gs`, whose
    base ring 3 can change; the flags that matter are cleared; and a debug exception, an NMI, a double fault and a machine check have stacks of their own, as they may come before the first instruction of another way in is done. Nothing goes to ring 3 by `iretq` at an address outside of EL0's code. A program
    that is where no code of ours leads, or that does what no unit does, has ended in `Left::Astray`, and gets the exception of an undefined instruction. So a wild store of a program is that program's misfortune, and nobody else's.
12. **The monitor's memory that ring 3 must reach** (the `Cpu`, the return stack, lookup tables, translated code) sits at an address chosen at random at each start, between unmapped pages.
    An ARM program can still hit its own part of it with a wild high address, which real ARM would refuse, and hurts itself alone by that (rule 11). On a wide machine none can, as each access asks ([section 8](wide-machines.md)).
    **A wild store of the ARM kernel (ring 0) can hit any of the monitor's memory.** What limits it: the monitor's text and tables of constants are read-only with CR0.WP set, its data and
    stacks lie between unmapped pages in the random slot, and a fault with an address in the slot stops the VM with a message. Test builds also check a sum of the monitor's text and a mark
    at both ends of each data block at every exit.
13. **What we do not know is an error, loudly.** An unknown word, system register or context bit ends in `Undefined` with a log line. Never a guess.
