# 7. Code cache (`cache`)

```rust
pub struct Key { pub frame: u64, pub va_page: u64, pub ctx: Ctx }        // no space: all programs that have the frame there have the same units
pub const fn frame(at: u64, words: usize) -> u64;       // `Key::frame`: which page of ARM memory, and of which size. All that takes a frame takes this
/// A unit as bytes, as the cache and the file have it, checked.
impl Image {
    pub fn new(u: &Unit, words: &[u32]) -> Result<Image, Malformed>;         // `words` are its page's
    pub fn is_of(&self, words: &[u32]) -> bool;                              // whether it was made from these
}
pub struct Asked { pub key: Key, pub found: Option<Mapping>, pub entry: Option<Said> }   // by which mapping a vCPU's own tables lead to a page, if they do, and the very word that says so
pub trait Walks { fn look(&mut self, pages: &mut [Asked]); fn compare(&mut self, looks: &mut [Look]); fn is_called(&mut self) -> bool; }   // the same, for a vCPU that can also say of a whole table whether it is as it was
pub struct Mapping { pub global: bool, pub bits: u32 }                    // its size is 1 << bits bytes
impl Cache {
    pub fn now(&self) -> Moment;                                             // taken before the walk and the copy of the page (rule 6)
    pub fn marking(self, sets: Box<[&'static MarkSet]>) -> Cache;            // each vCPU finds pages by itself: these are the marks of each. For all of the monitor's; `run-user` has one program and no marks
    /// The unit and the host address, which this vCPU may enter from now on. `None` if there is no unit, `look` does not find the page, or its bytes may have changed after `since` or wait for `compare`.
    pub fn find(&self, cpu: usize, k: &Key, word: u32, since: Moment, look: impl FnMut(&mut [Asked])) -> Option<Found>;
    pub fn find_by(&self, cpu: usize, k: &Key, word: u32, since: Moment, walks: &mut dyn Walks) -> Option<Found>;   // need not look at each page that the vCPU had before
    /// The same for a vCPU that no code sent there: where no unit begins, the last entries before it, and the row behind one of them to go on with. That is good as long as a unit that was found.
    pub fn find_back(&self, cpu: usize, k: &Key, word: u32, since: Moment, walks: &mut dyn Walks) -> Option<WayBack>;   // Entry(Found) or Near(Near)
    pub unsafe fn row_near(&self, near: &Near, word: u32) -> Option<(Middle, Origin)>;   // no lock
    pub unsafe fn left_at(&self, origin: &Origin) -> Option<Middle>;   // the same for the row that the vCPU has just left; no lock
    pub unsafe fn again(&self, cpu: usize, place: &Middle) -> bool;   // whether it may go there without a walk: that very unit still stands and the vCPU has its page's mark; no lock
    /// `compare` and `tagged` take the lock only for a frame that may have been dropped or met a tag, and `digest` only for a page without units.
    pub fn compare(&self, frame: u64, since: Moment, words: &[u32]) -> bool; // false: there was no reason to. After an `ic`, with a copy taken since then: `find` finds again what was made from the same words
    pub fn place(&self, k: Key, since: Moment, digest: Option<PageDigest>, u: &Image, at: &dyn Addresses) -> Result<(UnitId, u64), PlaceError>;   // the unit, and the address of its first byte. `Err(Later)`: much waits to be freed, and a part of it is; the vCPU takes its interrupts and then asks again
    /// The rest of a page's units that the translation file has, some at a time, once the first of them that is asked for is there: `is_new` says beforehand that the page has none.
    /// They take no room that others will need, and `link_page` links them to one another. `place_more` is false if the page changed, went or fell asleep since: it gets no more then.
    pub fn is_new(&self, k: &Key) -> bool;
    pub fn place_more(&self, k: Key, since: Moment, units: &[Image], at: &dyn Addresses) -> bool;
    pub fn link_page(&self, k: &Key);
    pub fn link(&self, exit: ExitId, to: Found) -> bool;                     // checked under the lock: false if either is gone, or rule 4 forbids it
    /// Where an exit goes, and the code there if this vCPU may enter its page: linked, without a walk. And the same for an address that was not in its table, entered there.
    /// They find it without the lock, and only link or enter it if they can have the lock at once, or once some have come there without. `link` and `enter` as well.
    pub unsafe fn follow(&self, cpu: usize, exit: ExitId) -> Option<(u64, Option<Found>)>;
    pub unsafe fn follow_in(&self, cpu: usize, t: Table, pc: u64) -> Option<Found>;
    pub fn guess(&self, site: SiteId, pc: u64, addresses: &dyn Addresses) -> Option<ExitId>;   // the exit for this address that a branch in a register has remembered, or remembers from now on: to `follow` or link. `None`: look it up
    pub fn table(&self, ctx: Ctx) -> Option<Table>;                          // address and mask for `lookup`: one table for a context, for all vCPUs and programs, made when first asked for. Every drop clears it
    /// The row at a host address, and all of the ARM state's places there; the next row, where an instruction's code ends. They take no lock: a vCPU asks
    /// at every stub and fault, about the unit it left, whose memory rule 5 keeps until it is quiet. Whoever asks for another address must know as much.
    pub unsafe fn origin(&self, host: u64) -> Option<Origin>;
    /// The page now of a unit that `origin` once named for a host address: it may have moved to another address. All else is as it was, so whoever keeps an answer
    /// need not ask again, which takes thousands of instructions. `None`: the address may be another unit's by now.
    pub unsafe fn still(&self, unit: UnitId, word: u32) -> Option<(Key, u64)>;   // and the ARM address of this word of it
    pub unsafe fn behind(&self, o: &Origin) -> Option<Origin>;              // behind a unit's last instruction there may be other code: compare `pc`
    pub fn met(&self, o: &Origin) -> bool;                                   // an access was done by hand for its tag, or a branch met another pointer; true: the unit is dropped, and others are to do without help
    pub fn met_unknown(&self, o: &Origin) -> bool;                           // the same for a branch by a pointer that couldn't be read when the unit was made: true at the first time
    pub fn tagged(&self, frame: u64, to: &mut Vec<u16>);                     // the words of a frame for which that is so, until its bytes change: for `translate`
    pub fn known(&self, k: &Key, to: &mut Words);                            // adds the words that the page's units can be entered at: for `translate`
    pub fn look_up(&self, t: Table, pc: u64) -> Option<u64>;                 // the host address that translated code would find in the table; takes no lock
    pub fn enter(&self, t: Table, to: Found) -> bool;               // writes an `Entry`; checked in the same way, as a drop can come between `find` and here
    pub fn drop_frame(&self, frame: u64) -> Moment;                          // the bytes may have changed: IC
    pub fn drop_frames(&self, frames: RangeInclusive<u64>) -> Moment;        // the same for all that begin in a range
    /// The same of some lines of 64 bytes in 16 KiB of memory, by who has come to the `dsb` behind its `ic ivau`s: drops each unit made from words in one of them, if any word that it was made from is another now, and
    /// nothing else. No page goes to sleep. `read` copies words from a physical address on, or says that it can't.
    pub fn drop_lines(&self, lines: &Lines, read: impl FnMut(u64, &mut [u32]) -> bool) -> Moment;   // Lines::of(pa), Lines::add(pa) -> bool
    pub fn is_written(&self, frame: u64) -> bool;                            // `drop_lines` was asked for the 16 KiB with the frame since they were last dropped by frame: a program writes code there itself
    /// `ic iallu`: has every page copied before it copied again, as if every frame had been dropped, then drops the units whose words differ from
    /// memory, a few at each taking of the lock.
    pub fn drop_changed(&self, read: impl FnMut(&Key, u32, &mut [u32]) -> bool) -> Moment;
    /// Addresses mean something else now, for all vCPUs, in every space or in these and wherever the mapping is global: a TLBI by address. Who wants to go there walks first. Nothing is dropped.
    /// With more than 64 pages of code there, whosever they are, all runs of these spaces with an address in the same tables of the last level are forgotten.
    pub fn unmark(&self, spaces: Option<&RangeInclusive<SpaceId>>, va: RangeInclusive<u64>) -> Moment;
    /// The same, but the vCPU that does the TLBI keeps its marks if its tables, those of the space that it goes by, still lead to all that is named.
    pub fn unmark_by(&self, sender: Option<Sender<'_>>, spaces: Option<&RangeInclusive<SpaceId>>, va: RangeInclusive<u64>) -> Moment;   // Sender { cpu, look }
    /// Whether such a TLBI has nothing to do, as no code is at these addresses. Without a lock.
    pub fn has_none_at(&self, va: &RangeInclusive<u64>) -> bool;
    /// All that was found in these spaces at these addresses is forgotten, by every vCPU or by one: a TLBI of an ASID or of everything, one of a vCPU for itself alone, or other tables for the space.
    pub fn forget(&self, cpu: Option<usize>, spaces: RangeInclusive<SpaceId>, va: RangeInclusive<u64>) -> Moment;
    pub fn go_to(&self, cpu: usize, space: SpaceId);                         // the vCPU goes by what it has found in that space, from now on. It is in no code, and EL0's return stack is empty
    pub fn backed(self, entries: u32) -> Cache;                              // with a second lookup table for each context of EL0's; `Table::second` and `second_offset` say where
    pub fn drop_table(&self, ctx: Ctx) -> Moment;                            // the lookup table of that level that was asked for longest ago, when there is no room for one more
    pub fn tally(&self) -> Tally;                                            // how full it is, and why units have gone
    /// No room, in the code area or in the bytes that the cache may take from the allocator for what it keeps about units (`Cache::taking`): drops a
    /// 64th of it, with what still waits to be freed, and twice as much for each of `tries`, the times that this was not enough for the same unit, up to an eighth.
    /// `len`: `PlaceError::Full` said that so many bytes of code were missing in one piece, and only the units that lie in the way go, or those of 32 KiB if it is less and another vCPU still waits for its own room. The piece is held for a unit of this page (12.5).
    /// Pages on trial go first (12.5), then those that have been asleep for longest, then those awake for longest, those that a vCPU has the mark of last. While the last eighth fills, `place` puts pages to sleep, until an eighth of them sleeps (12.5).
    /// Nothing they were made from has changed, so it overtakes no translation.
    pub fn make_room(&self, key: &Key, len: u32, tries: u32, is_called: &mut dyn FnMut() -> bool) -> Moment;
    pub fn make_room_ahead(&self) -> bool;                                   // for a vCPU without work: drops some pages if less than a 32nd of the room is left, or frees some that went. Whether there was any; `false` too while another vCPU is at it (12.5)
    pub fn give_back(&self, is_called: &mut dyn FnMut() -> bool) -> Moment;                                       // the same of the bytes alone, though there is room: when the host's memory is short
    pub fn free(&self);                                                      // frees what was dropped and what no vCPU can be in any more, which else goes by and by, as units are placed
    pub fn quiet(&self, cpu: usize);                                         // this vCPU runs no translated code now, and its return stacks are empty
                                                                             // from here on it uses no address, Found or ExitId from before
    pub fn tables_dropped(&self) -> u64;                                     // after a `quiet`: a Table asked for since this was the same number is still good
    pub fn away(&self, cpu: usize);                                          // the same, and it runs none until its next `quiet`
    pub fn passed(&self, m: Moment) -> bool;                                 // every vCPU has been quiet since: the memory may be used again
    pub fn go_in(&self, cpu: usize);                                         // before a unit is entered: from here on a `dsb` waits for this vCPU. Then a full barrier, then
    pub fn missed(&self, cpu: usize) -> Option<Moment>;                      // the latest moment that was waited for, if it was not quiet since
    pub fn come_out(&self, cpu: usize);                                      // out of translated code
    pub fn let_go(&self, m: Moment) -> bool;                                 // nobody is in translated code who has not been quiet since: the `dsb` may return
    pub fn is_behind(&self, cpu: usize, m: Moment) -> bool;                  // this one is there, and has not
    pub fn who_is_behind(&self, m: Moment) -> (u64, Moment);                 // those `let_go` says no for, and the moment each of them is behind until it has let go. After a TLBI by marks: only who lost one, and now and then who keeps a page from being used again. The caller interrupts them all
    pub fn new_for(user: Level, kernel: Level, cpus: usize, entries: u32, waits: Waits) -> Cache;   // `waits`: the name of the vCPU that asks, and a turn of a wait for the one that has a lock, by its name
    pub fn pause(&self);                                                     // and here, by whoever waits for others in a loop of its own
    pub fn find_host(&self, host: u64) -> Option<(UnitId, Row)>;             // for any address, under the lock; also in a dropped unit, until its memory is used again
}
```

**A guess** is what a branch to an address in a register remembers: `mov rcx, pc; cmp rcx, rax; jne other; jmp code`, in memory of its own that goes with the unit. Its jump is an exit of the unit like any other, with a stub of its own
behind the comparisons: linked, straight or by a gate, cut and linked again by the same rules. A place has such a stub too, which calls `Site`; only one that has asked has a record elsewhere. A place asks at its first turns, twelve at most, and remembers an address that comes for the second time within three turns, four addresses at most;
from then on, what is no guess goes to the lookup and asks nobody. Whoever has the lock writes a guess where nobody runs, and leads there by one store of a displacement. No guess is written again, but where its page goes to another address: nobody is in the unit then, and the addresses move as far as
the page, as its exits do. The translation file has the places and no guesses.

**Each context has one lookup table** (`Entry`) of 65,536 entries, for all vCPUs and all programs. What is in it leads to gates, so a switch or a TLBI changes nothing there, and one program's entry is shut for another that has something else at the address. That one walks, and writes its own over it. A link is not written over: one that a program has made leads each other one to a gate that is shut, and by the lookup table on to its own page.
There are so few contexts that all their tables are always right: a drop takes the unit out of its table at once, as a gate only knows the run and not whether its own unit is still there. With the MMU off, an address is found as itself, in the same tables.
**A page of 4 KiB and one of 16 KiB that begin at the same place are two frames.** Kernels with 4 KiB pages say of 16 of them or of a block that they are one mapping, and later split it. What was made of the large page goes on behind the small one's end,
where another page may be then. So a host names a frame by its address and its size (`cache::frame`), and after an `ic` it drops both.

**In the monitor each context of EL0 has a second table behind it**, of up to 262,144 entries, where the code of `Lookup` looks when the first has nothing. It is for two kinds of addresses. One is what others have pushed out of the first table, as its place there goes by the 16 lowest bits of the address in words, and by more of them in the second (`second_offset`).
The other is units that nobody has gone to yet: each unit that is placed in a page that is awake is written there by the gate in front of it, if the place is free. Otherwise the first call through a register to each one costs a way out, though the unit may be there since its page came from the file. Whoever gets to an address by the runtime writes both tables. A drop takes an entry out of both.
Ring 3 can only read them. So a jump that finds its address in the second goes there and leaves the first as it is, but each 128th one leaves for the runtime (`Cpu::seconds`), which writes the first. What is jumped to often is there soon, and what isn't pushes nothing out. EL1 has no second one: it leaves for want of an entry 25 times less often on macOS, and has 16 contexts.

**An `ic` of EL1 drops no unit, it puts the frame's pages to sleep** (EL0's: [section 9](rules.md), rule 8): the links from and to other pages, the table entries and every `Found` of them are cut, and the vCPUs let go of them, as if they were dropped. A page that is asleep has no run and no gates. The first to come there compares the words that each unit was made from with a new copy of the page, for all
that was made from the frame, and those that differ are dropped. So a host that puts other bytes in a frame says so with `drop_frames`: `unmark` and `forget` are for an address that means another frame. Kernels do both far more often than code changes: Linux with each fork, and macOS with `ic ivau` for each page of code it brings in.
A new page is asleep too until its first `find`. A cache without marks can't tell who has found what, so there `unmark` and `forget` put the pages to sleep as well.
**A page moves to where it is wanted next.** Programs are loaded at another address each time, and the next process with the same program would have all of it made anew. So when `find` has nothing for a frame at an address, it takes a page of the frame that is
asleep at another one, in the same context, once every vCPU has been quiet since it fell asleep. Those that are awake, but that no vCPU has a mark for or can still be in, are put to sleep at the same time: the next that comes has one. There may be some with thousands of links, so the vCPU asks in between whether it is called, and leaves the rest to the next that comes. If some vCPU has not been quiet since the page fell asleep, or since the last mark went for one that is awake, `find` notes that (`Moments::want`), and the next `dsb` with a moment to wait for interrupts those vCPUs too, once: a vCPU that stays in its code is quiet at no other time. So a frame has as many copies as programs run with it at once, and up to two more. The page gets the new key, and each `Reloc::GuestPc` in its code goes up by the difference. Links inside
the page stay. It is still asleep then, and `find` asks of it what it asks of each: that the vCPU's tables lead there, and bytes that nobody has said to have changed. Nothing leads to the page by its old key any more:

| What knew it | Why nobody follows it |
|---|---|
| Lookup tables, gates, links from other pages, a `Found` or an `ExitId` somebody holds, return stacks | Gone since it fell asleep, or not used after a `quiet` |
| Lists of pages by address, for a TLBI | A page that is asleep is in none; it comes in by its new key as it wakes |
| Its old run, and what vCPUs have read of it | It left the run as it fell asleep, and comes to one by its new key |
| The drop that waits for it to be left, by the old key | It has passed, so whoever finds it waits for nothing |
| A program that comes back to the old address | It finds nothing, as after making room, or another page of the frame. It has the page whole or not at all, as a page moves under the lock |
| Marks of a frame: changed bytes, digests, words that met tags; `Kept`'s | They go by frame and digest, and are the same for all |

**Of the words that a unit was made from, the cache keeps their SHA-256 digest** and compares that; of up to 8, the words themselves. `Origin.instruction` is there only for what the CPU or a stub may leave the unit for: system and
floating-point instructions and any with a `Reloc::Stub` in its row; `None` for other arithmetic and branches. A host that shows code reads the memory for those.

**The word of any other load or store is read again at the fault** (`Host::word`), as few of them ever fault and all of them were a tenth of what the cache kept. It
is the one that a fetch would find then, in the frame that the unit is from. That is the unit's word unless the guest has written another one and not said so yet, and then ARM lets
the vCPU do either. So all that is done for the fault goes by the word that was read, but it has to be a load or store that reaches the address and goes in the direction that the CPU was refused, or the guest would be
told of a fault that neither instruction has, again and again. If it isn't, the page is copied and compared with the unit's digest: the unit is right, and with it the copy's word, or it goes and
the vCPU goes on in another at the same address.

**Two addresses, two areas.** The cache writes code and tables through an address of its own and hands out another, where both rings can only read (and run) them. EL0's and EL1's
code are in separate areas, as SMEP keeps ring 0 from running ring 3's pages. No link crosses from one to the other. Units are placed at multiples of 64.

**What a vCPU places is run by others.** Its code, relocations and stubs are written before anybody can come there; then, by a store of 4 aligned bytes, a link or a gate leads to it, and x86 lets no CPU see the second store without the first. The memory may have been code before: it was given back only when every vCPU had been quiet since the last way there was cut. A CPU may still have fetched the old bytes by a wrong guess. So a vCPU that goes into units runs a serializing instruction, `iretq`, if any code was written, or a jump cut or sent to a gate, since it went in last, as both makers' manuals ask for (`Cache::go_in`, and `cache`'s `fresh`, which says too why one that comes there from another unit needs none).
