# 12. Pages of code without a space: new pages, finding them, runs, and what is open

## 12.6 A new unit, a new page

A unit is made from bytes, so **only an `ic` can overtake it, no longer a TLBI**. 1. Read `life`, `place` and `changes[frame]`. 2. Copy the words. 3. Translate. 4. Under the page's lock: are `life` and `place` still those? If not, the page has moved or goes, and the unit has the wrong address in it: back to 1 of [12.4](page-marks.md). Is `changes[frame]` still that, and `good_for` too? If not, compare with a new copy; keep it if it is the same.
5. Put its links to units of the page, then the new `starts`, one store. 6. The vCPU that made it goes there by [12.4](page-marks.md) like anybody else.
An `ic` that comes after 4 finds the page by its frame, and takes the marks. `Recent`, the notes of the last 256 drops, goes.

**A new page is in the index by address first, then by digest, then by frame, and `life` is odd until it is in all.** It goes out in the opposite order. So whoever can find it by its frame knows that a TLBI finds it by its address.

## 12.7 The same page at another address

Programs at random addresses (PIE), and libraries too outside macOS, have the same bytes at another address: 90 % of the pages taken over in a macOS start. Code has its own address in it (`GuestPc`, gates), so it is not shared at two addresses at once.

A page is wanted at (digest, context) and another address, or in another frame:
1. **Move one that nobody uses.** Candidates are pages with this digest and context, the one asked for longest ago first. For each set that has a mark for it, walk *that set's* tables from its root: if they still lead to the page's frame, it is in use, and the next candidate's turn. If not, the program has ended or let go of it, and the mark is taken. The walk reads memory that may be another's by now, and can only be wrong in the choice.
   **A move takes two visits.** The first: its lock, `life` odd, its place taken away, full barrier, all marks taken once more, links in and out and entries taken away as in a drop, and then `left` raised to `moments.next()` whether there was a mark or not. For a vCPU without a mark runs a gate as well: it has read a link just before the cut, finds the gate shut, and takes the address from the gate.
   A later visit: if all have been quiet since that `left`, change its constants and its gates' addresses, give it the new place, put it into the indexes anew, and make `life` even. Pages that lost their place earlier need the second visit alone, so these are candidates first. For the one who asks now, if there is none of these:
2. **copy**: take the units from the file, or from those at hand, and place them, all at once. At most one in twelve needed that in a macOS start.

**A wrong link must not lead to a gate, not even a shut one**: `Walk` goes on at the address that the gate names, which is that of its own page. So a move cuts all links in both directions. **What is cut is remembered**, in a second step (12.10): the exit goes back to its stub, and the page at the *other* end of the link keeps a hint: the exit, the number of the page it led to, the word. Only a move can make two addresses fit again, so only a move looks: once `life` is even again, the page takes its own hints and tries each. It fits: linked. If not, the hint goes to the other end again.
A hint is never trusted. The exit's memory may be another unit's by now, or just being written, so linking by a hint **looks first**, under the lock of the page it is to lead to: is `life` of the exit's page even, the unit still in its `starts`, and the exit's own address the one of the word? Then as in 12.8, with the look behind the store. So nobody takes hints away when a page or a unit goes. A page has one for each exit, and 1,024 at most.
A build of 64 files makes 120,000 to 140,000 links anew and would make 11,000: counted with links that rest over a page's sleep, which is the same thing.

## 12.8 Finding without a lock, and a lock for each page

**The outline is agreed with whoever has `follow`; its text is theirs.**
- Three indexes, read without a lock: frame to its numbers, each with address and context; address to numbers; (digest, context) to numbers. What is taken out is freed once all were quiet, so a reader may hold a number until its own `quiet`.
  **Built, but for the third** (`pages`). An index has lines of 14 words, each with a number and some bits of the key, and the record says whether it is the one. A word never moves, so a reader needs no second look at the line.
  A reader takes from the record its `life` and place, the run, the entry, and what the entry's unit is called; then reads the run and `life` again. If they are the same, all of it was so at one moment, when the page was awake. If a drop comes behind that, it waits for this vCPU's `quiet`, as with a gate that was passed just before.
  `starts` is a sorted list and up to 16 entries that came later. What is there stays, but for the way in, by a gate or straight, which is one word. If there is no room for another entry the page gets a new list, and the old one is freed as units are. A new list is also what the page gets when some of its units go, so all that go for one reason go at once: a list has up to 16,384 entries of 12 bytes. If the allocator has no room for the new one, the whole page goes.
- **The number is the index of the record, the lock and the mark.**
- **A link** from an exit in page S to page T. It takes T's lock, and takes no lock of S. *Try* it; busy: go on without the link, the next pass makes it. 1. T's `life` still even, and the start still there; make the gate if there is none. 2. Claim the exit: compare-and-swap its `to` from none to T, as another vCPU may be linking it to another page at the same address, under another lock.
  3. Into T's list; store the 4 bytes. 4. **Full barrier.** 5. Read S's `life`, and whether the unit still stands: if not, take the link out again, under the same lock.
  **Who drops S** makes `life` odd, or marks the one unit as going; full barrier; and only then reads the `to` of each exit. If there is one, it takes that page's lock, reads `to` again, and takes the exit out of the list. So one of the two sees the other. Without that, T's list would keep an exit whose memory is somebody else's by the next cut.
  **A cut** writes the stub's distance first, and `to` = none last.
- **A unit is written before anybody can know of it** (built): `place` takes room from what is free, under a short lock of that alone, and writes the code, the relocations and the exits' stubs with no lock. Then it takes the cache's, looks whether the page changed since it was read, gives the exits their numbers and lets the entries be found. A unit that is refused there gives its room back at once. The lock of what is free is the last that anybody takes.
- **One lock at a time**, so there is no order of locks to keep. Held with interrupts off, never while waiting for another vCPU.
- Each vCPU has a piece of the code area and of the notes for itself. Only taking a new piece has a lock for all.
- `Known`'s key loses the space: (address, context) to entry and number, and the mark says whether it may be run.

## 12.9 What becomes of what there is

| Now | Then |
|---|---|
| `Key` with a space; units of a space, of a region, `GLOBAL` | A page's place, without a space |
| Regions, their parts, members and notes; `Shown.parts`, `second`, `Reloc::Region` | Gone. Programs share a library's page as they share any other |
| Sleep, waking, `by_age` of sleepers | Gone: a TLBI takes marks and touches no unit. That an `ic` finds the same words again is `good_for`; that what nobody uses makes room first is [12.5](page-marks.md) |
| Taking over a page from another space | At the same address there is nothing to take. At another one, 12.7 |
| Lookup tables for each space, `idle`, `drop_tables`; `Gone`, `clear_to` | One table for each vCPU and context. No switch and no TLBI changes it, and there are so few that a drop empties its entries in all of them at once |
| `drop_mapping`, `drop_spaces` | `unmark(addresses, asid)`, `doubt(asid)` |
| `drop_frame`, `compare` | `changes`, `good_for`, [12.5](page-marks.md) |
| `Recent` | `changes` and `life` |
| Numbers of spaces and their tickets (`Spaces`) | Only a set's `whose` |
| Rule 4's straight links in one part of a region | Straight inside a page, and nowhere else |

## 12.10 A gate is one way to ask, a mapping would be another

Everything above uses the marks by four operations: `mark(set, page)`, `unmark(set, page)`, `is_marked(set, page)`, and `way_in(page, entry)`, which gives the address that links and tables hold. With **a mapping**, a page's code lies at a place worked out from its ARM address, and a mark is the present bit of that place in the set's x86 tables:
`way_in` is the entry itself, a shut gate is a fetch fault, `unmark` also needs the vCPU's TLB, which it empties of it before it goes on, and links need no lists of who leads here. The pages, asking and its second look, `changes`, `life`, doubt, the `dsb` and [rule 5](rules.md) are the same.
A page then lies at one place for each address and context, so two frames at one address in two programs need two sets of tables below the root, as they have now. So nothing outside of these four may read a mark or build a gate.

With several x86 addresses for the same code, one for each distance between where it was made for and where it lies, programs that have a file at different addresses would share it. What has an ARM address in it now:

| Recipe | The address is |
|---|---|
| ADR, ADRP | The result |
| BL, BLR | What x30 gets, and the return stack |
| LDR of a literal | Where it reads |
| SVC | Behind it |
| A jump through a table of the unit's own | Taken off the table's entry |
| A gate; exits, faults and links | Where it goes; worked out from the page's key |

The five recipes have one `mov` of 8 bytes for it, which is patched when a page moves. With one x86 address for each distance it would be a `lea` from `rip` and a subtraction. With the distance in memory it is a load and an addition more, about 3 to 5 % more instructions in all code (an estimate), and each gate has to write it, as each file has its own: not worth it.

**In what order.** Each step runs macOS and lands by itself.
1. Finding without the lock (`follow`), on the keys of now, and the size of a page in its place.
2. Marks and gates for programs' own code, one mark for each run (12.12), in place of sleep at a TLBI; keys still with a space.
3. Marks behind a table of each x86 set. By itself it changes nothing.
4. **The space goes out of the key**, for programs, libraries and the kernel in one step, and with it regions, parts, sleep and `Recent`; `doubt` comes. The cache keeps its one lock, the tables for each space and its comparing by frame, and a page moves as taking over does now: when nobody has a mark for it and all were quiet since `left`.
   **This is the smallest set after which macOS runs on these pages throughout.** What follows is speed, in any order.
5. Links that are cut by a move and remembered, and the choice of what moves (12.7).
6. A page's units placed all at once, from the file or from units at hand (12.6, 12.7).
7. The indexes without a lock, a lock for each page, memory for each vCPU (12.8).

## 12.11 What it costs, what can end it, what is open

- **Counted: how often a page would have to be asked for.** Over 10 million in 6 minutes of a desktop ends it. The only number so far: pages were put to sleep 3.96 million times in 6.5 minutes, and with a mark for each vCPU it is estimated at four times that at most, without what a switch to a space that has lost its set adds.
- **Measured: what gates cost** (12.12). In front of every link to another page they take 2 to 4 %, which is too much, with the test in the 16 or 64 bytes before a unit 0.5 to 2 %. In front of links between runs alone: python and lua 0.2 % by the lower quartile and 0.0 by the least, SQLite 0.8 and 0.5.
- **Memory, for 8 vCPUs and 100 programs**: at most 64 sets for each vCPU, each with 12 KiB of tables and up to 36 KiB of marks, so 24 MiB at most, and 8 to 16 where programs' marks lie in few pieces.
- **Open: how many gates are passed in a loop or a fall-through over a page's border.** Such a pair could do with one test for each round. Only if the trial shows it.
- **Open: a set in doubt with many marks.** One walk is a read or two. At 1,000 marks that may be 20 to 50 us, some hundred times a second on macOS. The count of marks for each such TLBI decides between looking through and keeping aside ([12.5](page-marks.md)).
- **Open: a process that goes to another vCPU** asks for its pages again there. An ARM CPU has the same misses, at a walk each. Setting the marks of a page's neighbours in the same go, one read each, would take most of it. Only after the count.
- **Open: the vCPU's one lookup table**, for programs that have different pages at one address: each has the entry written over by the other. The look at the table ([12.4](page-marks.md)) doesn't help there. If the count shows it, programs get tables by a few bits of their ASID. Now all vCPUs share one, so two programs that run at once on two of them write over each other's as well. A miss there costs a look into `Known` for a page whose mark is there, and no walk.

**How it is checked.** The order model has the property at the top as its rule: a vCPU runs a page only if its *own* TLB could have it. The allowance for what others' TLBs have goes, for all kinds of pages, and whole local flushes are among its histories. It gets a step at each load and store that [12.2](page-marks.md) calls lock-free.
**This text has a model of its own**, before there is code: [`orders::pages`](../../crates/monitor/src/orders/pages.rs), with a lock for each page and stores that others see late. Each step can be left out there, and some history goes wrong then. A change to [12.3](page-marks.md) to 12.8 or 12.12 goes into it first.
Histories to begin with: a mark set by a walk that a TLBI overtook; two TLBIs for one page, the second of which finds no mark while a vCPU is still in the page; the same with a drop for room, a move or an `ic` as the first; doubt set while a set is being looked through; a set taken for another space during a TLBI for the old one; a number given again with a mark still in a set not in use; an `ic` between a unit's copy and its `starts`; a page moved while a vCPU is still in it; an index read just before a move; a vCPU that takes a mark of the page whose loop it is in; code that changed while no program had it; a global page and a TLBI for another ASID.
The cache's random tests hold the units, links and constants to a plain model, and compare each unit's own address at every run.

## 12.12 A mark for a run of pages

**Why.** A gate behind every jump to another page costs 2 to 4 % (Core Ultra 9 275HX, whole programs in a process, both builds in turns, lower quartile: python 1.9, lua 3.2, SQLite 3.9, tcc 1.5, awk 3.1), nearly all of it for one more taken branch. Nearly all of these jumps lead to a page of the same file.

**A run** is the pages of code of one context that lie in one last-level table of ARM's (32 MiB with pages of 16 KiB) and always go together. **It has the number, not the page**, and a mark says: this vCPU, in this space, has found *every page of the run* by a walk of its own. So links inside a run are straight, and only lookup tables and links from other runs lead to gates.
The property of 12 stays as it is: no vCPU is given what its own walk didn't find.

**A run has a log** of its pages that somebody has to look at again: each entry is a page and nothing more, and each set of marks notes how far it has read. The log is a ring of 64. Whoever is 64 behind or more looks at every page of the run, also one that finds itself so far behind once it has read: who writes puts the new entry over the oldest before the end of the log says so.
**How far a set has read is a second mark**: it says that what is older in the log stands for this set. So whatever makes a set look at a run without its mark takes that back, and the set looks at every page before it gets the mark: doubt, looked through; a TLBI of its own for a page of the run; the set given to another space; the number given to another run. One reads where the log ends before one looks whether the mark is there.

| What | What it does to the run |
|---|---|
| A page comes to it, or wakes | It goes into the index by address and into the log; the marks of all sets but the one in use of the vCPU that brings it are taken, by [12.3](page-marks.md); full barrier; **then that vCPU walks to it again** and reads `changes` again, as it may have the run's mark already. Something else: the page leaves the run before anybody goes in. **A straight link to the page is made only once all have been quiet since the marks went**: until that, a vCPU may still be in the run that has not walked to it. Until then a link goes to its gate, which is shut for those. **And who finds the page before the others' marks are taken waits**: it could go to another of its sets, which still has the mark, and enter by the entry that it has just written. So the look behind writing an entry asks as well whether the page is still in the run and not about to leave |
| A TLBI by address for one of its pages | Into the log; all marks are taken, as a page's were in [12.5](page-marks.md). Nothing else: links, entries and units stay |
| `doubt`, a TLBI of everything | As in [12.5](page-marks.md), for every page of each run that has a mark |
| An `ic` for the frame of a page | Into the log, and the marks are taken. Who asks compares first |
| **Asking** ([12.4](page-marks.md)) for a page of a run whose mark is not there | Steps 1 to 3 for that page. Then for each other page of the log that this set hasn't read: one read of ARM's entry, in the last-level table that step 1 has found, still in the same walk as [rule 7](rules.md) sees it. If it still leads to the page's frame, with the right to execute, it stands. Then the mark, the barrier, and step 6 for the log: has anything come to it? Then back to 1 |
| Such a page does not stand, or the log names it 8 times | **It leaves the run**, for all. While it still has the run's number: cut the straight links to it and out of it, and empty its entries, as their gates test that number; full barrier; `left` of the run it gets = `moments.next()`; only then its number is that of a run of its own, and new gates are made. The asker needs not wait for anybody, but the next TLBI for this page does: a vCPU with the old run's mark may still be in it |
| A drop of the page for room | Its ways in and out are cut, `left` is raised, and it goes when that has passed, by [12.5](page-marks.md). The run keeps its number and its marks. A page that sleeps to find out whether it is used leaves its run, and as it wakes, the one that it comes to loses the marks of all others |

**The mark is 2 if any page of the run is global**, so that no TLBI for another ASID passes over it. That is kept with the run and stays so: whoever asks for a page that is not global writes 2 as well, and who brings the first global page to a run whose mark it has writes 2 over it, before the barrier.

**What it costs.** A TLBI for a page of code costs each vCPU in that space one ask at its next entry into the run, with a read for the page itself. That is the number of asks of [12.4](page-marks.md), and not more: a TLBI for *any* page of the run shuts all of it, but opens it again by one read.
What gets worse: the ask comes to a vCPU that runs in the run and would not have needed that page. The count that tells: asks for each TLBI that hits a page of code.

**Programs that differ.** Two programs can have the same page beside different others: a library's text beside another library. Then the run is right for one of them only. The second to ask finds a page that does not stand, and that page leaves the run. So runs get smaller until they are what always goes together, once and for good, and a run is never given to a program that has not all of it.
To begin with, a run is made for each (space, context, last-level table), as keys have a space in step 2. In step 3, for each (digest of the first page that came, context, table's address).
