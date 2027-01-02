# 12. Pages of code without a space: marks, and who takes them

**Built: pages have no space, each vCPU finds them by itself, and a run of pages has one mark** ([section 7](runs.md), [rules 3, 4 and 10](rules.md); steps 1 to 4 of [12.10](pages-without-a-space.md)). It has a simpler form than the text below, as whatever changes a page is under the cache's one lock. Finding one is not ([12.8](pages-without-a-space.md)). The rest is to come, and needs what is said here:

| | Built | To come |
|---|---|---|
| Marks (12.1, 12.2) | One byte for each run and vCPU, for the space that it is in: a switch takes those of one program out and puts those of the other in. That a page is global is noted with the page | Sets behind tables of their own (12.1), if a switch turns out to cost too much |
| Taking them (12.3), asking (12.4) | Under two short locks, the run's and the vCPU's, with the walks outside of them and a second look. A page that sleeps wakes under the cache's lock | Without that one, once each page has its own (step 7) |
| Doubt (12.5) | A set in doubt loses all it has found, at once and by whoever does the TLBI. It looks at a run's pages when it next comes there | The same |
| Runs ([12.12](pages-without-a-space.md)) | Several for the addresses of one last-level table. Pages that don't stand for who asks leave together, for one new run, and whoever has the mark of the old one gets that of the new. The log is under the run's lock | |
| Sleep, `Recent` ([12.9](pages-without-a-space.md)) | Kept for four: a page that nobody has been let into yet, one whose frame an `ic` named, one that may move, and one that is to make room if nobody comes back to it (12.5) | Gone |
| Moving ([12.7](pages-without-a-space.md)) | As taking over: a page that sleeps, or whose run nobody has a mark for, once all were quiet. Links in and out are cut | Links that are cut are remembered |
| Finding ([12.8](pages-without-a-space.md)) | By the page's record, with no lock: its place or its address gives the number, and the record the run, the entries, and `life` | The third index, by digest |
| Lookup tables | One for each context | One for each vCPU and context |

**Why.** At least 98 % of the lookups and links on a macOS desktop look for code that is there. What is missing is the word that this vCPU may run it, and that is asked for once for each link and each entry, while a TLBI and ARM's tables speak of pages. So it is asked for once for each page.

**The property that everything here serves: no vCPU is ever given what its own walk didn't find.** Every page of code that a vCPU runs, it has found by a walk of its own tables, with the right to execute, since the last TLBI that was for it. No other vCPU's walk counts. What it has found by a global mapping it has found for all spaces, as ARM's TLB has it.
That holds for the kernel's pages, the libraries' and a program's own.

## 12.1 What there is

- **A page of code** (`Code`) is what was made from one page of ARM code at one address in one context: units, gates, links. It has a **number**, below 2^17, and no space. All programs that have this page at this address have the same units.
- **Its place** is (frame, address, context), one at a time. It is a page of 16 KiB, or of 4 KiB where ARM's tables have those, as `CodePage.words` says now. **The size is part of the place** (bit 0 of the frame): four pages of 4 KiB that lie side by side are one of 16 KiB while ARM's tables say so, and are split again, and code for the words behind the first 4 KiB must not come along. With the MMU off, address and frame are the same, and there is a set of marks for that (`FLAT`). **Its words** are what each unit was made from, as now, and the digest of the whole page if it is known.
- **A mark** is one byte for a page's number: "this vCPU, in this space, has found the page by a walk of its own". 0: no. 1: found, for this ASID alone. 2: found, and global.
- **A set of marks** goes with each set of x86 tables that a vCPU has (`mmu::Key`: ASID and first table), so with a space, on one vCPU. EL1 has one set for each vCPU, as the high half is one for all spaces.
- **A gate** is in front of an entry that is reached from another page: `cmp byte [rbp + MARKS + number], 0; jne entry; mov rax, pc; jmp Walk`. Lookup tables and links between pages lead to gates. **Links inside a page are straight.**
  The `cmp` overwrites EFLAGS. **So an entry finds the ARM flags in their saved form**, as every entry does now; whoever changes that has to give the gate another test.

The record of a page, as it is meant to be. What there is now is in [`pages::record`](../../crates/cache/src/pages/record.rs): `life`, the place and `starts` as here, the page's run, and no lock, `good_for`, `asked`, `left` or `leaving` yet.

```rust
struct Code {                     // one cache line of what is read without its lock, then the rest
    life: AtomicU32,              // even: it stands. Odd: it goes, or moves. Goes up at both ends of that
    good_for: AtomicU64,          // the change of the frame that its units were compared for (12.5)
    place: (Frame, VaPage, Ctx),  // written only while `life` is odd
    starts: *const Starts,        // sorted (word, host): never changed, a new one takes its place
    asked: AtomicU32,             // when it was last asked for, in units of 2^20 cycles of the TSC
    left: AtomicMoment,           // once this has passed, no vCPU runs what a mark or a unit of it was taken from (12.3)
    leaving: AtomicU32,           // how many are taking marks or units from it right now, and have not written `left` yet
    lock: Lock<Inside>,           // units, words, digest, gates, the links that lead here
}
```

**Marks lie at one distance from `rbp`, for both rings.** Each set of x86 tables has a root of its own already. It gets a third-level table of its own for the monitor's slot, the same as the others' but for one entry of 1 GiB, behind which its marks are. So a switch between programs does nothing for them but the CR3 write that is there,
and the entries of the TLB have the right tag where the CPU has PCID. Ring 3 may only read them. **These tables belong to a set's number for good**, on each vCPU, and are not frames of `Shadow`: neither a TLBI nor a set thrown away gives them back, so an entry of the TLB under that number's tag can lead to no other set's marks. The leaves are not global, as such an entry would outlive a write of CR3; and whoever looks through another vCPU's upper half does not go down that entry.
Where a TLBI of an ASID empties that ASID from the TLB, the marks' own entries go too, which costs a walk for each piece and no more. A 4 KiB piece without any mark is one page of zeros for all, so a set costs 12 KiB of tables and what its marks touch: some 36 KiB for 35,000 pages, as numbers are given out from the lowest free one.

## 12.2 Who writes what

| What | Who writes it | Who reads it without a lock |
|---|---|---|
| A mark, from 0 | Its own vCPU alone, in 12.4 | Gates; whoever takes it away |
| A mark, to 0 | Anybody, at any time, by the rule of 12.3: it costs an ask and is never wrong | |
| `doubt` of a set | Anybody sets it, its own vCPU clears it | Its vCPU, on the way into translated code |
| `place`, `life` | Whoever holds the page's lock | Asking, looking again |
| `starts` | The holder of the lock, by one store of the pointer. The old one is freed as units are, once all were quiet | Lookups |
| A lookup table | Its vCPU writes entries; whoever drops code empties them | Units, stubs |
| A link | The holder of the lock of the page it leads **to**, by one store of 4 bytes | Units |
| `changes` of a frame | An `ic`, by a locked add | Asking, translating |

## 12.3 Taking marks: one rule for everybody

A TLBI, an `ic`, doubt, a drop, a move and step 6 of 12.4 all take marks, from others' sets or from one's own. Each does it so, for a page or for several at once:

1. `leaving += 1` of the page, a locked add. 2. The marks to 0. 3. **Full barrier.** 4. Read `in_use` of the vCPUs whose sets had one. 5. `left` is raised to `moments.next()`, and never lowered: two takers may come to this step in the other order. 6. `leaving -= 1`.
Between 1 and 6 nobody waits, takes a lock or is interrupted.

- **A mark of 0 does not say that nobody is in the page.** Another may have taken it a moment ago, with its vCPU still on the way out. So a `dsb` or a move that depends on nobody being there asks for `left`, whoever wrote it: read the mark, then `leaving`, then `left`. If `leaving` is not 0, take a `moments.next()` of one's own, and spin on nothing: it is later than the mark that one has seen go.
  Then wait until every vCPU has been quiet since. If that has passed, or no set in use had a mark now or since `left`, there is nothing to wait for.
- **A `dsb` interrupts only those that lost a mark, and now and then those that keep a page from being used again** (built). Whoever takes a mark that gates read notes at the vCPU when that was, before it gives that vCPU's lock back. The `dsb` asks each vCPU that is in code and has not been quiet since *its own* last loss. So it doesn't matter who took the mark, or how long ago: a TLBI that finds a vCPU without one, still on its way out of the page, waits for it too. It waits for a loss of another run as well, which that TLBI's `dsb` has asked for just then or is about to. As a page follows others to their run, whoever has the mark of the one it leaves and not of the other is noted as well: it may be in the page, and has no mark that says so. Memory is still freed only when all have been quiet, and a page that was dropped or put to sleep still has one moment for all. The others are those of [section 7](cache.md)'s `Moments::want`: the first `dsb` that finds such a note asks for it, and waits for them as for its own.
- **A page stays in the indexes by address and by frame until its `left` has passed**, also one that is dropped, moves or has lost its place. A TLBI or an `ic` has to find it.
- **Whoever takes a mark of its own set in use** empties its return stacks, which lead past gates. And it does not go on in the unit where it was, but by the ARM address, through a gate or a lookup: links inside a page are straight, so a loop in it would never come to a gate again.
- The barrier of step 3 has its other half in a switch (`in_use = s`, full barrier, then gates read marks): either the taker sees the set in use, or the vCPU sees the mark gone.

## 12.4 Asking: a shut gate, or an address that no table has

`Walk` and `Lookup` come here with an ARM address. The set in use is `s`. **This is the only place where a mark is set.** Every walk here, and every read of ARM's entries for a set in doubt or for a log ([12.12](pages-without-a-space.md)), is a look in the sense of [rule 7](rules.md): no `dsb` waits for it, and it counts if no TLBI came since it began. So no word counts of a table that is another's by now.

1. Walk this vCPU's own tables with the right to execute: frame, global or not. A fault is walked for twice ([rule 6](rules.md)) and is ARM's. If the mapping is larger than a page, note its size with the page, as now.
2. Find the page for (frame, address, context). None: [12.6](pages-without-a-space.md) or [12.7](pages-without-a-space.md) gives one. Read `life`, then `place`: `life` odd, or `place` not what was looked for: this is not the page, look on. An index may have been read just before a move.
   **Nobody waits here for a page that goes**: a new one is made beside it. It goes only once this vCPU too has been quiet, and who asks again and again is not.
3. If `changes[frame]` is not its `good_for`: compare first (12.5).
4. `s[number] = 1 or 2`. If it is the first mark in its piece of 4 KiB: the piece is published for others before that, and this vCPU drops the page of zeros from its own TLB.
5. **Full barrier.**
6. Walk again; read `life`, `place` and `changes[frame]` again. Anything else than before: take the mark, by the rule of 12.3 with all it says of one's own set, and back to 1. The page may have been marked before, and a return stack lead into it.
7. Find the word in `starts`, or translate it ([12.6](pages-without-a-space.md)). Write the entry of the vCPU's own table, full barrier, read `life` again and look the word up in `starts` again: if `life` is another, or the word leads elsewhere now, empty the entry, back to 1.
   Who takes a unit away stores the new `starts`, has a full barrier, and then empties the entries that still lead to that unit.
8. Go to the entry, and not to its gate. **If this vCPU has been quiet since step 6**, as it may be when a translation needs room: only if the mark is still there and `s` is in no doubt. Otherwise back to 1.
   If another vCPU's TLBI took the mark behind step 4 and changed nothing for this one, it goes on with a mark of 0, rightly: its second walk was later, and that TLBI's `dsb` waits for this vCPU's next `quiet`, which empties the return stacks. From then on the page is asked for again.

**A shut gate never changes the link that led to it.** So where one link serves two programs that have different pages behind it, nothing goes to and fro. For the other program the runtime first looks into the vCPU's table: if that leads to a gate of another page whose mark is there, it goes to that, and asks for nothing.

## 12.5 What happens when

**A TLBI for all vCPUs, by address.** The guest has written its tables.
1. As now for the x86 tables: the log. 2. **Full barrier.** 3. Find the pages of code at these addresses, and those that were found by a larger mapping that has one of them, as now. Mostly there are none, and that is all. 4. For each of them take marks (12.3): in each set of each vCPU, in use or not, that is of the TLBI's ASID, or any set if the TLBI has none, or where the mark is 2. 5. The `dsb` waits for their `left`.
   EL1's set has the ASID that is in use, as code of one program alone may be in the high half too.
   A range with more pages than a set has marks goes over the marks instead.

**A TLBI for all vCPUs, by ASID or of everything.** 1 and 2 as above. 3. `doubt = 1` on every set of that ASID, or on all. 4. **Full barrier.** 5. Is one of them in use? Then `moments.next()`, and the `dsb` waits for that. A set not in use is waited for by nobody.

**A set in doubt** is looked through by its own vCPU before it runs code by it: `doubt.swap(0)`, a full barrier, and for each mark one walk at the page's address. If it leads to the page's frame, with the right to execute and as global as before, `life` is even and `good_for` is right, the mark stays; else it is taken (12.3). Looking through never sets a mark.
It speaks of the page that has the number *now*, so a mark from an earlier owner of the number is put right as well. A parent that forks keeps its marks so, and asks for nothing again.

**A TLBI for this vCPU alone.** By address: its own marks at these pages are looked at in that way, at once in the set in use, by `doubt` in the others. By ASID or of everything: `doubt` on its own sets, and the one in use is looked through at once. **Whatever its marks say, the vCPU lets go**: it empties its return stacks and goes on by the ARM address, through a gate. Another's TLBI may have taken its mark a moment ago, with this vCPU still in the page and that one's `dsb` not there yet. No other vCPU is concerned, and none has got anything by this one's walk.
macOS does one over the whole region of the libraries at a switch between programs of two regions. It costs one read of ARM's entry for each marked page, or, if the count says that this is too much, it takes the marks and keeps them aside, and the next ask for one of them needs that one read and no more.

**An `ic` for a frame.** 1. `changes[frame] += 1`, a locked add, and so a barrier. 2. For each page that has or had this frame, which the first index of [12.8](pages-without-a-space.md) gives by the frame alone: take the marks in all sets (12.3). 3. The `dsb` waits as above. No lock is taken. `changes` is a table of 2^16 counters by a hash of the frame, never freed: two frames with one counter cost a comparison.
**`ic iallu`**: one counter for all, which is part of every `changes`, and `doubt` on all sets.

**Comparing** (step 3 of 12.4), under the page's lock: read `changes`, copy the page, compare the words of each unit. The digest of the whole page is the short way. Same words: all units, links and entries are as they were: macOS does an `ic` for each page of code it brings in.
Other words: if there is a page with this digest, address and context that nobody has a mark for, the frame becomes *its* place, and the old one stays without a place, for when its bytes come back. A place is given and taken with `life` odd, so that step 6 of 12.4 sees it. If there is none, and some units still match, these stay and the others go: code that a program adds to a page as it runs. If none matches, the frame gets a new page.
**`good_for` is the last store**: behind the new `starts`, the cut of straight links to units that go, and the emptied entries. Whoever sees it right goes in at once.
**A page without a place is given to nobody and found by its digest alone.**

**A switch to another program.** 1. `in_use = s`. 2. **Full barrier.** 3. `s.doubt`? Look through it. 4. Empty EL0's return stack. 5. CR3. No link, no entry and no unit changes.
If the vCPU has no set for the space, it takes the one used longest ago: `whose = nobody`, all marks to 0, `whose = the new one`, full barrier. Nothing is asked of others. `doubt` is never cleared but by a swap before looking through. **The memory of a piece of marks stays one for good**: a TLBI for the old space may still write a 0 there.
If EL1 has marks of value 1, which are code of one space, they are taken at a switch. A write of TTBR1, TCR or SCTLR is `doubt` on EL1's set.

**A vCPU that stops** has `in_use` at 0, and nobody waits for it. So it has let go first, as at a switch: its return stacks are empty and it keeps no address of the host's. When it goes on, it does steps 1 to 5 of a switch, to the set it had.

**After every `quiet`**, and before a vCPU enters translated code again, it reads `doubt` of the sets in use. Doubt about EL0's set while EL1 runs makes `Ready` for EL0 `NOT`, so that an `ERET` in translated code comes here first, as it does now.

**Room is made ahead of need**, so that hardly anybody waits for it: a vCPU that has nothing to do drops the pages that would go next, one at a time, while less than a 32nd of the room is left, and frees what went (`Cache::make_room_ahead`). All of it takes the cache's lock, so one such vCPU at a time does it: more of them would stand in the way of those that have work. Whoever places the first unit of a page drops up to two if less than a 64th is left, and doesn't wait. Only who finds no room all the same drops for room, has all vCPUs let go, and waits for them. That is a 64th of all: with 4 GiB some 2,000 pages, which take milliseconds, and the vCPU hears nothing meanwhile. So once 16 pages have gone it stops as soon as it is called (`Host::is_called`), here and in the wait for the others, takes its interrupts, and asks for the place again. By then there mostly is room, and else it goes on: what went and isn't free yet counts.
**Room in one piece** is made where it is to be (`Cache::make_room` with the bytes that were missing): the units of a page were made at different times and lie all over the area, so dropping old pages leaves short pieces, and one unit of 128 KiB once threw out nearly all others before a long one came about. So the units that lie next to each other go, whatever their pages, in the next stretch of the area that is long enough, and the search goes on behind it the next time. All vCPUs have to let go before any of it can be used, which takes some 300 microseconds on a host with fewer CPUs than vCPUs. So if another vCPU asks while that lasts, its stretch has 32 KiB at least, and the next units find room there without a wait. While one is alone at it no more goes than it needs: much of what lies in a stretch is still in use, unlike what the oldest pages have. What gets free there is held for a unit of the page and the length that it was made for, or whoever comes back late would find that others took a piece out of it, again and again. It counts as free, and nobody has to come for it: for the 16 that asked last something is held, and if no stretch is left for another one nobody has. As a program begins, several vCPUs come to the same long unit at once: whoever asks for a piece that is held for this page and length already, and only waits for vCPUs to let go, gets that one's moment, and nothing more goes. From the ninth time for the same unit on the oldest pages go. If less than a 64th is free in all, the oldest pages go as well, until as much is, so that not each unit needs this.
**A drop for room** takes whole pages, a 64th of the room at a time, and twice as much each time that this was not enough for the same unit, up to an eighth. That is counted by what it throws out itself, as others free it meanwhile. A page that somebody has asked for since they were last looked through is passed over once (`used`). But a page that is used all the time is asked for once and never again, and would look old. So pages sleep ahead of need:
**whoever places the first unit of a page puts up to four others to sleep, those awake for longest, while too few sleep**: none are wanted as long as an eighth of the room is left, and an eighth of all when nothing is, evenly in between. What is used wakes, at the price of a walk and of one ask for its run by each vCPU, and is young then. What goes are the pages asleep for longest, and those that are awake only if none sleeps. Of those awake, the ones that a vCPU has the mark of go last: eight are looked at under one hold of the lock, and nothing is put to sleep for it. If pages fell asleep only when room is short, all of them would wake at once.
**Before a page sleeps or goes for room, the links from other pages to it are cut 32 at a time**, and others may have the lock in between; whoever places a unit cuts 128 of such a page and leaves the rest to who comes next. Thousands may lead to one page: a library's in the case `rush` had 16,175, all undone in one hold. **Whoever makes room may leave the rest for later** when its vCPU is called: after 16 such steps, or after 4 if those took over 0.1 ms, as where all want room each step may wait for one of every other vCPU.
**One that went and comes back is on trial if the page that would go now has been used since**: a user who goes round more programs than fit needs next what nobody has used for longest, so each round would make all of its pages anew. Of those on trial a 32nd of all pages stay, and the oldest goes before any other, so a round keeps nearly all that fits. One of 16 stays in any case, and one that is there for as long as it was away is like any other. A page counts as used when it wakes or is asked for, and until it falls asleep, as a vCPU that has its mark asks nobody. What is known of a page that went, 128 bytes, is a part of the bytes for notes.
The page may have a vCPU in it as it falls asleep, and nobody waits for that: its code stays, and its ways out ask again. Whoever drops, moves or changes it later, or does a `TLBI` for it, waits for the moment that it fell asleep at.
What follows is how a page goes once each has its own lock:
1. Its lock; `life` odd; its place is taken away, so that who asks for it makes a new page. TLBIs and `ic` still find this one by the indexes. 2. **Full barrier.** 3. Its marks are taken in all sets of all vCPUs. 4. Links that lead here back to their stubs; entries for its starts emptied in each vCPU's tables; its own links out of the lists of the pages they lead to, one lock at a time ([12.8](pages-without-a-space.md)). 5. Out of the index by digest. 6. `left` is raised to `moments.next()`.
7. **When all have been quiet since: out of the indexes by frame and by address, and its memory, its record and its number are free.** Nothing else is needed for the number: whoever set a mark late has seen `life` in step 6 of 12.4 and has taken it back, before its own `quiet`.

**One unit goes alone** (`met`, a comparison): steps 4 and 6 for that unit, inside links as well. Marks stay.
