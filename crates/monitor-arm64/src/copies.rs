//! The pages of code that guest code runs from: each a copy of 4 KiB of the system's memory, with the words
//! that this CPU can't do, or would do otherwise, replaced as [`inplace`] says.
//!
//! A copy is of a frame, at an address, for one level. It holds until the system says that the code has
//! changed (`IC`), as an ARM CPU's instruction cache would. All vCPUs share them: one that maps a copy has
//! its own tables locked from when it asks for the copy, and so whoever takes a copy away can take it out of
//! every vCPU's tables before its memory is another's.
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering::*};

use inplace::{Fate, Guest, can_stay, is_as_program, load_through, loop_around, vet_page};

use crate::lock::Lock;
use crate::memory::{self, PAGE};
use crate::regions::{Made, Owner};
use crate::start::HERE;
use crate::{regions, start, tables, way};

/// What stands for a word that the monitor does: undefined on every CPU.
pub(crate) const TRAP: u32 = 0;
pub(crate) const ERET: u32 = 0xd69f_03e0;
/// More copies than this, half of the monitor's memory, and all go. An hour of macOS runs some 90,000 pages.
fn most() -> usize {
    (start::boot().own / 2 / PAGE) as usize
}

/// A page of the monitor's own.
#[repr(C, align(4096))]
pub(crate) struct Words(pub(crate) [u32; PAGE as usize / 4]);

impl Words {
    pub(crate) fn physical(&self) -> u64 {
        self.0.as_ptr().addr() as u64 - HERE
    }
}

/// The frame, the address, for whom ([`whose`]), and the region that its stubs are in: 0 if it has none, and 1 if it
/// does without.
type Key = (u64, u64, u8, u64);

/// How the code of a page is run. With no region: a page runs itself as long as its words are the CPU's, or trap. Only when
/// one of them does that another word could do, a copy with it is made.
enum Held {
    /// So many words of it have been done by hand since.
    Itself(u8),
    /// A copy is to be made, if there is none for the region. True: the one before had a loop that is done whole, and a
    /// vCPU may be in it still.
    Wanted(bool),
    Copy {
        words: Box<Words>,
        /// One of its words leads to a loop that is done whole in its stub.
        has_loop: bool,
    },
}

impl Held {
    /// Whether a vCPU may stay for long in a stub that the page's copy, or the one before, leads to.
    fn has_loop(&self) -> bool {
        matches!(self, Held::Copy { has_loop: true, .. } | Held::Wanted(true))
    }
}

/// What to run for a page.
pub(crate) enum Code {
    /// The page itself.
    Itself,
    /// The copy at this physical address.
    Copy(u64),
}

/// The loads of a page that have hit a copy, for which they were done by hand.
#[derive(Default)]
struct Loads {
    /// A bit for each word.
    words: [u64; PAGE as usize / 4 / 64],
    /// Whether the page's copy lacks the stub for one of them, and how often one was done by hand since.
    is_new: bool,
    by_hand: u8,
}

struct All {
    held: BTreeMap<Key, Held>,
    /// By the frame, the address, and for whom.
    loads: BTreeMap<(u64, u64, u8), Loads>,
}

static ALL: Lock<All> = Lock::new(All {
    held: BTreeMap::new(),
    loads: BTreeMap::new(),
});

/// So many words of a page are done by hand before it gets a copy, or another one, that does them faster. A word by hand
/// takes about a microsecond, and a copy 30 to 60. Most code that starts a kernel runs once.
const BY_HAND: u8 = 16;

/// Whether any copy has ever had one.
static HAS_LOOPS: AtomicBool = AtomicBool::new(false);

/// Whether the CPU's FPCR has been the guest's on every vCPU so far, so that the guest reads it there.
static SAME_FPCR: AtomicBool = AtomicBool::new(true);

/// This vCPU's FPCR gets bits that the CPU has no room for: from now on every read of an FPCR traps.
pub(crate) fn distrust_fpcr() {
    if SAME_FPCR.swap(false, AcqRel) {
        // A copy that is being made was asked for before, and goes as well.
        forget_all();
    }
}

/// Whether an exclusive load was done by hand on any vCPU. Its reservation is ours, and the CPU's `CLREX` would leave it.
static SEES_CLREX: AtomicBool = AtomicBool::new(false);

/// From now on every `CLREX` traps.
pub(crate) fn see_clrex() {
    if !SEES_CLREX.swap(true, AcqRel) {
        forget_all();
    }
}

/// What the words depend on besides the page.
fn whose(guest: &Guest) -> u8 {
    let (code, data) = (guest.code_tags, guest.data_tags);
    [
        guest.kernel.is_none(),
        code.low,
        code.high,
        data.low,
        data.high,
        guest.has_other_view,
    ]
    .into_iter()
    .fold(0, |bits, bit| bits << 1 | u8::from(bit))
}

/// Makes room for more copies, if there is none. No vCPU's tables are locked by this one.
pub(crate) fn make_room() {
    if ALL.lock().held.len() >= most() {
        forget_all();
    }
}

/// Where words that need a stub get one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stubs {
    /// Nobody has looked for a place yet.
    Unasked,
    /// In the region at this address.
    At(u64),
    /// There is no place, so such words trap.
    Nowhere,
}

/// What a page needs before there can be a copy of it.
pub(crate) enum Needed {
    /// It has a word that needs a stub, and there are none to be had with [`Stubs::Unasked`].
    Stubs,
    /// The kernel uses the low half as its programs may: [`tables::keep_kernel_out`].
    ProgramsAlone,
}

/// What to run for the page at `frame` at the address `va`. The page is the system's memory. This vCPU has its tables
/// locked, and the region is in use, by `owner`.
pub(crate) fn get(
    frame: u64,
    va: u64,
    guest: &Guest,
    stubs: Stubs,
    owner: Option<Owner>,
) -> Result<Code, Needed> {
    let whose = whose(guest);
    // A page without stubs is the same with any region.
    let places = match stubs {
        Stubs::Unasked => [0, 0],
        Stubs::At(at) => [0, at],
        Stubs::Nowhere => [0, 1],
    };
    let mut all = ALL.lock();
    let (mut is_wanted, mut had_loop) = (false, false);
    for at in places {
        match all.held.get(&(frame, va, whose, at)) {
            Some(Held::Itself(_)) => return Ok(Code::Itself),
            Some(Held::Copy { words, .. }) => return Ok(Code::Copy(words.physical())),
            Some(Held::Wanted(before)) => (is_wanted, had_loop) = (true, *before),
            None => {}
        }
    }
    // One whose stubs are in a region that is full by now. Another one would take their room once more.
    if let Some(owner) = owner {
        let of_it = (frame, va, whose, 2)..=(frame, va, whose, u64::MAX);
        for (&(_, _, _, at), held) in all.held.range(of_it) {
            if let Held::Copy { words, .. } = held
                && regions::is_open(owner, at)
            {
                return Ok(Code::Copy(words.physical()));
            }
        }
    }
    // Looked at under the lock, so that no copy with the old answer comes after `distrust_fpcr` or `see_clrex`.
    let guest = &Guest {
        same_fpcr: SAME_FPCR.load(Acquire),
        sees_clrex: SEES_CLREX.load(Acquire),
        ..*guest
    };
    if !is_wanted
        && let Some(at) = memory::ram(frame)
        && memory::all_words(frame, |word| can_stay(word, guest))
    {
        // SAFETY: a page of the system's memory, which is mapped for good.
        unsafe { way::fetch_again(at, PAGE as usize) };
        all.held.insert((frame, va, whose, 0), Held::Itself(0));
        return Ok(Code::Itself);
    }
    let page = memory::page(frame).unwrap_or_else(|| Box::new(Words([TRAP; PAGE as usize / 4])));
    let mut words = Box::new(Words(page.0));
    let mut has_stubs = false;
    let mut needed = None;
    // Words that take longer than the rest of a small loop around them.
    let mut in_loops = Vec::new();
    vet_page(&page.0, guest, |n, fate| {
        words.0[n] = match fate {
            Fate::Same => return true,
            Fate::Word(new) => new,
            // As undefined at EL0, and known at once where the CPU stops at it.
            Fate::Trap if page.0[n] == ERET => ERET,
            Fate::Trap => TRAP,
            Fate::Stub(stub) => {
                has_stubs = true;
                let word = page.0[n];
                let as_program = guest.kernel.is_some() && is_as_program(word);
                if as_program && !tables::is_kernel_kept_out() {
                    needed = Some(Needed::ProgramsAlone);
                }
                match stubs {
                    Stubs::Unasked => {
                        needed = needed.take().or(Some(Needed::Stubs));
                        TRAP
                    }
                    Stubs::Nowhere => TRAP,
                    Stubs::At(at) => {
                        // Of a kernel's only its copies to and from programs are worth the look. The others wait, or are
                        // done after a round or two.
                        if stub.borrows() && guest.kernel.is_none() || as_program {
                            in_loops.push(n);
                        }
                        let made = Made::One(word, *guest);
                        regions::add(at, va + 4 * n as u64, &stub, made).unwrap_or(TRAP)
                    }
                }
            }
        };
        needed.is_none()
    });
    let loads = all.loads.get(&(frame, va, whose));
    let loads = loads.map_or([0; 16], |loads| loads.words);
    let goes_through = |n: usize| loads[n / 64] >> (n % 64) & 1 != 0;
    if loads != [0; 16] {
        match stubs {
            Stubs::Unasked => needed = needed.or(Some(Needed::Stubs)),
            Stubs::Nowhere => {}
            Stubs::At(at) => {
                for n in (0..page.0.len()).filter(|&n| goes_through(n)) {
                    let (word, pc) = (page.0[n], va + 4 * n as u64);
                    let made = Made::Through(word, *guest);
                    if let Some(stub) = load_through(word, guest, pc)
                        && let Some(branch) = regions::add(at, pc, &stub, made)
                    {
                        words.0[n] = branch;
                        has_stubs = true;
                        if guest.kernel.is_none() {
                            in_loops.push(n);
                        }
                    }
                }
                in_loops.sort_unstable();
            }
        }
    }
    if let Some(needed) = needed {
        return Err(needed);
    }
    let mut has_loop = had_loop;
    if let (Stubs::At(at), true) = (stubs, has_stubs) {
        has_loop |= add_loops(&page, &in_loops, at, va, guest, goes_through, &mut words);
        regions::written(at);
    }
    if has_loop {
        HAS_LOOPS.store(true, Release);
    }
    // SAFETY: the copy's own memory.
    unsafe { way::fetch_again(words.0.as_ptr().cast(), PAGE as usize) };
    let at = words.physical();
    let key = (frame, va, whose, places[usize::from(has_stubs)]);
    all.held.insert(key, Held::Copy { words, has_loop });
    if let Some(loads) = all.loads.get_mut(&(frame, va, whose)) {
        loads.is_new = false;
    }
    Ok(Code::Copy(at))
}

/// The page at `frame`, which runs itself at `va`, has met a word that a copy would do faster, or with `can_wait` false
/// one that needs it. True: it is time for one, and the page does not run any more.
pub(crate) fn want(frame: u64, va: u64, guest: &Guest, can_wait: bool) -> bool {
    if let Some(held) = ALL.lock().held.get_mut(&(frame, va, whose(guest), 0))
        && let Held::Itself(count) = held
    {
        if can_wait && *count < BY_HAND {
            *count += 1;
            return false;
        }
        *held = Held::Wanted(false);
    }
    tables::all(|tables| tables.drop_page(va));
    true
}

/// The load that is the word number `n` of the page at `frame`, which runs at `va`, was done by hand as it has hit a copy.
/// After a few such, the page gets a copy in which they go through the other view. No vCPU's tables are locked by this one.
pub(crate) fn load(frame: u64, va: u64, guest: &Guest, n: usize) {
    let whose = whose(guest);
    let gone: Vec<_> = {
        let all = &mut *ALL.lock();
        let loads = all.loads.entry((frame, va, whose)).or_default();
        let (word, bit) = (&mut loads.words[n / 64], 1 << (n % 64));
        loads.is_new |= *word & bit == 0;
        *word |= bit;
        loads.by_hand = loads.by_hand.saturating_add(1);
        if !loads.is_new || loads.by_hand < BY_HAND {
            return;
        }
        loads.by_hand = 0;
        let of_it = (frame, va, whose, 0)..=(frame, va, whose, u64::MAX);
        let gone: Vec<_> = all.held.extract_if(of_it, |_, _| true).collect();
        let had_loop = gone.iter().any(|(_, held)| held.has_loop());
        let wanted = Held::Wanted(had_loop);
        all.held.insert((frame, va, whose, 0), wanted);
        gone
    };
    tables::all(|tables| tables.drop_page(va));
    drop(gone);
}

/// Has the first word of each loop around one of the words `slow` lead to a stub of the whole loop, in the region at
/// `at`. False: there is none.
fn add_loops(
    page: &Words,
    slow: &[usize],
    at: u64,
    va: u64,
    guest: &Guest,
    goes_through: impl Fn(usize) -> bool + Copy,
    to: &mut Words,
) -> bool {
    let mut done = 0;
    for &n in slow {
        if n < done {
            continue;
        }
        let Some(found) = loop_around(&page.0, n, guest, goes_through) else {
            continue;
        };
        let first = found.words.start;
        let made = Made::Loop(Box::new(found.stub.clone()));
        if let Some(branch) = regions::add(at, va + 4 * first as u64, &found.stub, made) {
            to.0[first] = branch;
            done = found.words.end;
        }
    }
    done != 0
}

/// Whether any code has a loop that is done whole. A vCPU can go on in one when no table has its code any more.
pub(crate) fn has_loops() -> bool {
    HAS_LOOPS.load(Acquire)
}

/// Forgets the copies of the page at `frame`. True: a vCPU may still be in a loop of its code.
pub(crate) fn forget(frame: u64) -> bool {
    let mut all = ALL.lock();
    let of_it = (frame, 0, 0, 0)..=(frame, u64::MAX, u8::MAX, u64::MAX);
    let gone: Vec<_> = all.held.extract_if(of_it, |_, _| true).collect();
    let of_it = (frame, 0, 0)..=(frame, u64::MAX, u8::MAX);
    all.loads.extract_if(of_it, |_, _| true).for_each(drop);
    drop(all);
    if !gone.is_empty() {
        tables::all(|tables| {
            gone.iter()
                .for_each(|((_, va, _, _), _)| tables.drop_page(*va))
        });
    }
    gone.iter().any(|(_, held)| held.has_loop())
}

/// Forgets all copies. A vCPU may still be in a loop of one.
pub(crate) fn forget_all() {
    forget_all_and(|| {});
}

/// The same, and does `also` while there is none and nobody makes one.
pub(crate) fn forget_all_and(also: impl FnOnce()) {
    let gone = {
        let mut all = ALL.lock();
        all.loads.clear();
        let gone = core::mem::take(&mut all.held);
        also();
        gone
    };
    tables::clear_all();
    drop(gone);
}

/// Whether each copy that has stubs has them in a region that is there.
pub(crate) fn all_lead_to(is_there: impl Fn(u64) -> bool) -> bool {
    let all = ALL.lock();
    all.held
        .keys()
        .all(|&(_, _, _, at)| at <= 1 || is_there(at))
}
