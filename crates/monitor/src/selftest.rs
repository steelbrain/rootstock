//! Tests of the monitor's own machinery, on the machine itself. `run-vm`'s tests start the monitor
//! with [`ENTRY`] as the ARM entry and a test's number as X0, and read the log.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests' vCPUs wait for each other as they like"
)]
mod arm;
pub(crate) mod beside;
mod cases;
mod pages;
mod programs;
pub(crate) mod sharing;
mod units;
mod ways;

use alloc::vec;
use alloc::vec::Vec;

use crate::counts::{self, What};
use crate::layout::PAGE;
use crate::paging::{self, DATA, map};
use crate::patience::Own;
use crate::percpu::{self, me, taken};
use crate::rest::Cpu;
use crate::traps::Frame;
use crate::vcpus::{self, El};
use crate::{
    apart, apic, heap, hearing, hot, idle, log, patience, stands, start, store, system, x86,
};
use cache::Key;
use core::arch::asm;
use core::mem::offset_of;
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering::*};
use state::Vcpu;
use unit::Ctx;

/// No ARM system starts here: it is not even a multiple of 4.
pub(crate) const ENTRY: u64 = u64::MAX;

pub(crate) fn run(number: u32, test: u64) -> ! {
    match test {
        1 => machinery(number),
        2 => overflow(number),
        3 => nested(number),
        4 => x86::halt(),
        5 => together(),
        6 => windows(number),
        7 => ways::run(number),
        8 => ways::wild_kernel(number),
        9 => programs::run(number),
        10 => pages::run(number),
        11 => cases::timer(number),
        12 => cases::wake(number),
        13 => cases::events(number),
        14 => cases::hash(number),
        15 => both(number),
        16 => pages::left(number),
        17 => beside::own(number),
        18 => cases::relay(number),
        19 => in_places(number, false),
        20 => in_places(number, true),
        _ => log::crash(format_args!("no self-test {test}")),
    }
}

/// How many interrupts each vCPU had taken as a program without an ARM kernel last looked whether one ends its `wfi`, or as it began.
pub(crate) static HEARD: [AtomicU64; abi::MAX_CPUS as usize] =
    [const { AtomicU64::new(0) }; abi::MAX_CPUS as usize];

/// Lets nobody on before all are here. If somebody never comes, the test ends and says who, and how many interrupts those have taken. If one
/// of them sleeps in a `wfi` and has taken more than as it last looked, the monitor slept on over one. If not, none has reached it.
fn meet() {
    /// In seconds. Longer than a full host has made anybody wait.
    const MOST: u64 = 100;
    static HERE: AtomicU32 = AtomicU32::new(0);
    static CAME: [AtomicU32; abi::MAX_CPUS as usize] =
        [const { AtomicU32::new(0) }; abi::MAX_CPUS as usize];
    static AREAS: [AtomicPtr<percpu::PerCpu>; abi::MAX_CPUS as usize] =
        [const { AtomicPtr::new(null_mut()) }; abi::MAX_CPUS as usize];
    let cpus = start::boot().cpus;
    AREAS[percpu::number() as usize].store(ptr::from_ref(me()).cast_mut(), Relaxed);
    CAME[percpu::number() as usize].fetch_add(1, Relaxed);
    let round = HERE.fetch_add(1, AcqRel) / cpus;
    let since = x86::rdtsc();
    while HERE.load(Acquire) / cpus == round {
        // Who has not come yet may need the addresses of large pieces.
        apart::pass();
        core::hint::spin_loop();
        if x86::rdtsc().saturating_sub(since) / start::boot().tsc_hz >= MOST {
            let late = |cpu: &u32| CAME[*cpu as usize].load(Relaxed) <= round;
            let late: Vec<u32> = (0..cpus).filter(late).collect();
            for &cpu in &late {
                let area = AREAS[cpu as usize].load(Relaxed);
                if area.is_null() {
                    continue;
                }
                // SAFETY: an area stays, and these are counts that anybody may read at any time.
                let taken = unsafe { &(*area).taken };
                let taken: u64 = taken.iter().map(|taken| taken.load(Relaxed)).sum();
                // SAFETY: the field lies in that area.
                let marks = unsafe { &raw const (*area).marks };
                // SAFETY: a cell is as its value. That may be changing, and whatever is read is only told.
                let marks = unsafe { marks.cast::<u32>().read_volatile() };
                let heard = HEARD[cpu as usize].load(Relaxed);
                log::log!(
                    "vCPU {cpu} has taken {taken} interrupts, {heard} of them as it last looked for a wfi, and has the marks {marks:#x}"
                );
            }
            log::crash(format_args!("waited {MOST} s for vCPUs {late:?}"));
        }
    }
}

/// `n` rounds of something that each vCPU does and all wait for, or fewer where there are many: the host may
/// have fewer CPUs than that, and gives each its turn in every round.
fn rounds(n: u64) -> u64 {
    n * 4 / u64::from(start::boot().cpus).max(4)
}

/// The test went well, once all are here.
fn end(number: u32) -> ! {
    meet();
    if number == 0 {
        percpu::stacks();
        log::log!("all well");
        x86::call_vmm(abi::Call::Off);
    }
    x86::halt()
}

macro_rules! same {
    ($a:expr, $b:expr) => {
        let (a, b) = ($a as u64, $b as u64);
        if a != b {
            log::crash(format_args!("{}: {a:#x}, not {b:#x}", stringify!($a)));
        }
    };
}

/// The boot block says where translated code begins, whatever the VMM wrote there.
fn border() {
    let boot = start::boot();
    let (heap, code) = (boot.heap, boot.cache);
    let Some([heap_len, code_len]) = start::divided() else {
        log::crash(format_args!("the monitor has not divided its memory"));
    };
    same!(heap.at + heap.len, code.at);
    same!(heap.len, heap_len);
    same!(code.len, code_len);
}

/// Says hello from each vCPU, takes a page fault and interrupts of each kind on a stack that has no
/// room below `rsp`, and ends the machine.
fn machinery(number: u32) -> ! {
    log::log!("hello from vCPU {number}");
    same!(me().number, number);
    meet();
    let stack = return_stack(number);
    fault(stack);
    meet();
    requests(number);
    meet();
    sets(number);
    meet();
    watches(number);
    meet();
    timer();
    naps(number);
    meet();
    beside::beside(number);
    meet();
    samples(number);
    meet();
    if number == 0 {
        border();
        deaf();
        listens();
        crate::alone::selftest(0);
        keeps_rbx();
    }
    meet();
    waits(number);
    meet();
    throws_out(number);
    meet();
    crumbs(number);
    meet();
    spares(number);
    meet();
    from_the_vmm(number);
    end(number)
}

/// One vCPU holds a lock on purpose until the others have seen for 5 ms that nobody runs ARM code. That is what the log is to say of it: how
/// long they waited, for which place, and that all stood.
fn waits(number: u32) {
    static WANTED: crate::lock::Lock<()> = crate::lock::Lock::new(());
    static IS_HELD: AtomicU32 = AtomicU32::new(0);
    if start::boot().cpus == 1 {
        return;
    }
    if number != 0 {
        while IS_HELD.load(Acquire) == 0 {
            core::hint::spin_loop();
        }
        drop(WANTED.lock());
        meet();
        return;
    }
    // What the tests before had.
    stands::tell();
    let held = WANTED.lock();
    let line = line!() - 1;
    IS_HELD.store(1, Release);
    let (began, enough) = (x86::rdtsc(), start::boot().tsc_hz / 200);
    while stands::longest().2 < enough {
        core::hint::spin_loop();
        let took = (x86::rdtsc() - began) / start::boot().tsc_hz;
        assert!(took < 20, "nobody sees that all stand");
    }
    drop(held);
    meet();
    let (waited, place, stood) = stands::longest();
    let holder = place.location();
    let is_it = holder.is_some_and(|at| at.file() == file!() && at.line() == line);
    assert!(is_it, "waited for {holder:?}, not line {line}");
    assert!(
        waited >= enough && stood >= enough,
        "{waited} and {stood} of {enough}"
    );
    log::log!("a lock was held on purpose");
    stands::tell();
}

/// Whoever hears that another vCPU [was out of the guest](patience::is_out) can rely on it, also while others ask for others. As the host then
/// empties that one's TLB too, it finds what an entry of its tables says by now, which nobody has told it. Had it been in the guest all the
/// time, it would go by the old one.
///
/// Every second vCPU asks for the one behind it.
fn throws_out(number: u32) {
    /// The rounds for which one has looked at its page, the other has changed the entry, and the first has looked again. And what it saw then.
    static WORDS: [[AtomicU64; 4]; abi::MAX_CPUS as usize] =
        [const { [const { AtomicU64::new(0) }; 4] }; abi::MAX_CPUS as usize];
    let its = number | 1;
    if its >= start::boot().cpus || !patience::can_throw_out() {
        return;
    }
    let [looked, changed, again, saw] = &WORDS[its as usize];
    let until = |word: &AtomicU64, round| {
        while word.load(Acquire) < round {
            core::hint::spin_loop();
        }
    };
    let frame = |mark: u64| {
        let frame = heap::zeroed(0).unwrap_or(0);
        assert!(frame != 0, "no frames");
        // SAFETY: the frame is new.
        unsafe { heap::reach(frame).cast::<u64>().write(mark) };
        frame
    };
    let rounds = rounds(500);
    if number == its {
        let page = percpu::window(frame(0)).cast::<u64>();
        for round in 1..=rounds {
            // SAFETY: a page of this vCPU's own window, and nobody writes to what it shows.
            let _ = unsafe { page.read_volatile() };
            looked.store(round, Release);
            until(changed, round);
            // SAFETY: as above.
            saw.store(unsafe { page.read_volatile() }, Relaxed);
            again.store(round, Release);
        }
        // What it is known to show isn't what it shows.
        percpu::window(frame(0));
        return;
    }
    let frames = [1, 2].map(|mark| (frame(mark), mark));
    for (round, (frame, mark)) in (1..=rounds).zip(frames.into_iter().cycle()) {
        until(looked, round);
        percpu::shows(its, frame);
        let mut turns = 0;
        while !patience::is_out(its as usize, turns) {
            turns += 1;
            core::hint::spin_loop();
        }
        changed.store(round, Release);
        until(again, round);
        same!(saw.load(Relaxed), mark);
    }
}

/// Asking the host to run another vCPU needs a value in RBX, which the compiler may have one of its own in, though it doesn't say so.
fn keeps_rbx() {
    extern "sysv64" fn asks() {
        x86::yield_to(0, x86::calls_as_intel());
    }
    if !patience::can_yield() {
        return;
    }
    const OWN: u64 = 0x1234_5678;
    let after: u64;
    // SAFETY: a call by the rules of its ABI, but that RBX has a value of ours meanwhile.
    unsafe {
        asm!("mov r12, rbx", "mov ebx, {OWN}", "call {asks}", "xchg r12, rbx",
            asks = sym asks, OWN = const OWN, out("r12") after, clobber_abi("sysv64"));
    }
    same!(after, OWN);
}

/// A heap without any block of two frames gives lists that grow all the same. And what one vCPU writes to a large piece the others read, also
/// where they have read another one at the same address before.
fn crumbs(number: u32) {
    /// The window for such pieces has room for 128 of them at first, so the addresses come again.
    const LEN: usize = 512 << 10;
    /// The piece, whose words all have the number of the round.
    static PIECE: AtomicPtr<u64> = AtomicPtr::new(null_mut());
    static ROUND: AtomicU64 = AtomicU64::new(0);
    static READ: AtomicU32 = AtomicU32::new(0);
    let others = start::boot().cpus - 1;
    let rounds = rounds(400);
    if number != 0 {
        for round in 1..=rounds {
            while ROUND.load(Acquire) < round {
                apart::pass();
                core::hint::spin_loop();
            }
            for word in (0..LEN / 8).step_by(PAGE as usize / 8) {
                let at = PIECE.load(Relaxed).wrapping_add(word);
                // SAFETY: vCPU 0 keeps the piece until all have read it.
                let value = unsafe { at.read_volatile() };
                same!(value, round);
            }
            READ.fetch_add(1, AcqRel);
        }
        stands(number);
        return;
    }
    apart::in_crumbs(|| {
        let mut list = Vec::new();
        for n in 0..LEN {
            list.push(n);
        }
        assert!(list.iter().copied().eq(0..LEN));
        drop(list);
        for round in 1..=rounds {
            let mut piece = vec![round; LEN / 8];
            PIECE.store(piece.as_mut_ptr(), Relaxed);
            READ.store(0, Relaxed);
            ROUND.store(round, Release);
            while READ.load(Acquire) != others {
                core::hint::spin_loop();
            }
            drop(piece);
            apart::pass();
        }
        fills();
        stands(number);
    });
}

/// What goes to the translation file does so whole where it lies in more places than one list for the VMM can name, or its first bytes don't, if the
/// machine ends behind the first list.
fn in_places(number: u32, cut: bool) -> ! {
    const WORDS: u64 = 100 << 10;
    if number == 0 {
        apart::in_crumbs(|| store::writes(WORDS, cut));
    }
    end(number)
}

/// All memory that there is can be had in large pieces, and each has what was written to it.
fn fills() {
    /// Of a list that grew as macOS ran, for which there were no addresses side by side with a quarter of the heap left.
    const PIECE: usize = 144 << 10;
    const REST: u64 = 4 << 20;
    let left = || heap::left() * PAGE;
    let all = left();
    let mut pieces = Vec::new();
    while left() > REST {
        pieces.push(vec![pieces.len(); PIECE / 8]);
    }
    let are_right = (0..)
        .zip(&pieces)
        .all(|(n, piece)| piece.iter().all(|&word| word == n));
    assert!(are_right, "a large piece has not what was written to it");
    same!(pieces.len() as u64 * PIECE as u64 + 2 * REST > all, true);
}

/// The addresses of large pieces run out while the last vCPU stands and empties no TLB. The others wait for it, more than one at once, and
/// one of them has a lock that they all want. If it stands because the VMM has stopped it, nobody waits: it goes on only once they are through.
fn stands(number: u32) {
    /// In quarters of a second. The host has let one stand for nearly two seconds.
    const LONG: u64 = 4;
    /// Some eleven pages of the 1 GiB, which are enough for 23,831 of them.
    const PIECE: usize = 44 << 10;
    const PIECES: u32 = 50_000;
    static WANTED: crate::lock::Lock<()> = crate::lock::Lock::new(());
    static THROUGH: AtomicU32 = AtomicU32::new(0);
    let last = start::boot().cpus - 1;
    for (round, is_stopped) in (1..).zip([false, true]) {
        meet();
        if number == last && last != 0 {
            let since = x86::rdtsc();
            let stand = |is_over: &dyn Fn() -> bool| {
                while !is_over() {
                    core::hint::spin_loop();
                }
            };
            if is_stopped {
                apart::away(|| stand(&|| THROUGH.load(Acquire) == last * round));
            } else {
                stand(&|| x86::rdtsc() - since >= start::boot().tsc_hz / 4 * LONG);
            }
            continue;
        }
        for n in 0..PIECES / last.max(1) {
            let _held = (n % 2 == 0).then(|| WANTED.lock());
            drop(core::hint::black_box(Vec::<u8>::with_capacity(PIECE)));
        }
        THROUGH.fetch_add(1, AcqRel);
    }
    meet();
    #[cfg(feature = "checks")]
    by_the_store(PIECES, PIECE);
}

/// One vCPU has the store's lock and uses up the addresses under it, while the others wait for that lock: they empty their TLBs all the same.
#[cfg(feature = "checks")]
fn by_the_store(pieces: u32, piece: usize) {
    static KEPT: crate::lock::Once<cache::store::Kept> = crate::lock::Once::new();
    static HELD: AtomicU32 = AtomicU32::new(0);
    let is_first = me().number == 0;
    if is_first {
        KEPT.set(store::empty());
    }
    meet();
    let kept = KEPT.get();
    if is_first {
        kept.with_lock(|| {
            HELD.store(1, Release);
            for _ in 0..pieces {
                drop(core::hint::black_box(Vec::<u8>::with_capacity(piece)));
            }
        });
    } else {
        while HELD.load(Acquire) == 0 {
            apart::pass();
            core::hint::spin_loop();
        }
        kept.with_lock(|| ());
    }
    meet();
    rests_by_the_store(kept);
}

/// The holder of the store's lock stands still, as while the host reads a page of the monitor's from its disk. A vCPU without work, which hands
/// some of the store over before it sleeps, hears its timer all the same.
#[cfg(feature = "checks")]
fn rests_by_the_store(kept: &cache::store::Kept<'_>) {
    static STANDS: AtomicU32 = AtomicU32::new(0);
    const HOLDS: u32 = 1;
    const HEARD: u32 = 2;
    let ms = start::boot().tsc_hz / 1000;
    let number = me().number;
    if number == 0 && start::boot().cpus > 1 {
        kept.with_lock(|| {
            STANDS.store(HOLDS, Release);
            // The other one judges, as it knows for how long it had no CPU.
            let end = x86::rdtsc() + 5000 * ms;
            while STANDS.load(Acquire) != HEARD && x86::rdtsc() < end {
                apart::pass();
                core::hint::spin_loop();
            }
        });
    } else if number == 1 {
        while STANDS.load(Acquire) != HOLDS {
            apart::pass();
            core::hint::spin_loop();
        }
        let (due, before) = (x86::rdtsc() + ms, patience::stolen());
        let look = || {
            if x86::rdtsc() >= due {
                Ok(())
            } else {
                Err(due)
            }
        };
        patience::rest(look, || store::rest(kept));
        let late = (x86::rdtsc() - due) / (ms / 1000);
        STANDS.store(HEARD, Release);
        let without = (patience::stolen() - before) / 1000;
        log::log!(
            "beside a lock that stands still a timer came {late} us late, and the host had no CPU for {without} us"
        );
        assert!(
            late < 300_000 + without,
            "a timer waited for the store's lock"
        );
        apic::deadline(0);
        x86::interrupts_for_a_moment();
        me().way.take_noted();
        me().marks.set(0);
    }
    meet();
}

/// However many vCPUs have memory for reads of the file at once, what is to be free stays so. Once all is had, one piece is given back again and
/// again, and all want it: more than one gets it only if two saw the same room.
fn spares(number: u32) {
    /// As a large page's units are read.
    const LEN: usize = 512 << 10;
    static SPARE: AtomicU64 = AtomicU64::new(0);
    let left = || heap::left() * PAGE;
    // It takes of the heap too, and must not while the others look.
    let mut pieces = Vec::with_capacity(left() as usize / LEN);
    meet();
    SPARE.fetch_max(left() / 2, Relaxed);
    meet();
    let spare = SPARE.load(Relaxed);
    pieces.extend(core::iter::from_fn(|| store::zeros(LEN, spare)));
    let cpus = start::boot().cpus;
    for round in 0..rounds(200) as u32 {
        meet();
        let left = left();
        // And no less was had than there is.
        if !(spare..spare + LEN as u64).contains(&left) {
            log::crash(format_args!(
                "{left} bytes are free, not {spare}, in round {round}"
            ));
        }
        meet();
        if round % cpus == number {
            pieces.pop();
        }
        meet();
        pieces.extend(store::zeros(LEN, spare));
    }
    meet();
    drop(pieces);
}

/// One page of memory in the vCPU's own corner of the slot, between unmapped ones, which ARM code's
/// return stack would lie in. Gives its start.
fn return_stack(number: u32) -> u64 {
    let slot = start::image() >> 39 << 39;
    // Behind all that `layout` puts there, wherever it begins.
    let at = slot + (504 << 30) + u64::from(number) * 0x10000;
    let Some(frame) = heap::zeroed(0) else {
        log::crash(format_args!("no memory"))
    };
    static ONE: crate::lock::Lock<()> = crate::lock::Lock::new(());
    let _one = ONE.lock();
    // SAFETY: nothing else is in that part of the slot, and one vCPU at a time adds to the tables.
    let done = unsafe { map(x86::read_cr3() & paging::ADDRESS, at, frame, PAGE, DATA) };
    if let Err(e) = done {
        log::crash(format_args!("no return stack: {e:?}"));
    }
    at
}

/// A page fault where `rsp` is the very start of a page with nothing below: a push there would be a
/// double fault. Every register but the one that the handler changes keeps its value.
fn fault(stack: u64) {
    me().hook.set(Some(|f: &mut Frame| {
        if f.vector != 14 || f.error != 2 || f.rsp != x86::read_cr2() + PAGE - 8 {
            return false;
        }
        f.rip = f.rbx;
        f.rax += 1;
        true
    }));
    let mut a: u64 = 41;
    let missing = stack - PAGE + 8;
    let mut registers = [0u64; 12];
    // SAFETY: the store faults and is never done; the handler goes on behind it. `rsp` is put back,
    // and nothing uses the stack meanwhile.
    unsafe {
        asm!(
            "push rbx", "push rbp",
            "mov [r15 + 88], rsp",
            "mov rsp, rcx",
            "lea rbx, [rip + 2f]",
            "mov rbp, 5", "mov rsi, 6", "mov rdi, 7", "mov r8, 8", "mov r9, 9",
            "mov r10, 10", "mov r11, 11", "mov r12, 12", "mov r13, 13", "mov r14, 14",
            "mov qword ptr [rdx], 0",
            "ud2",
            "2:",
            "mov rsp, [r15 + 88]",
            "mov [r15], rbp", "mov [r15 + 8], rsi", "mov [r15 + 16], rdi", "mov [r15 + 24], r8",
            "mov [r15 + 32], r9", "mov [r15 + 40], r10", "mov [r15 + 48], r11",
            "mov [r15 + 56], r12", "mov [r15 + 64], r13", "mov [r15 + 72], r14",
            "pop rbp", "pop rbx",
            inout("rax") a,
            in("rcx") stack,
            in("rdx") missing,
            in("r15") &raw mut registers,
            out("rsi") _, out("rdi") _, out("r8") _, out("r9") _, out("r10") _, out("r11") _,
            out("r12") _, out("r13") _, out("r14") _,
        );
    }
    me().hook.set(None);
    same!(a, 42);
    for (n, value) in registers[..10].iter().enumerate() {
        same!(*value, n as u64 + 5);
    }
}

/// Every vCPU interrupts the next, a thousand times, and sleeps until its own has come.
fn requests(number: u32) {
    let next = (number + 1) % start::boot().cpus;
    let before = taken(apic::REQUEST);
    for round in 1..=1000 {
        apic::send(next, apic::REQUEST);
        while taken(apic::REQUEST) - before < round {
            x86::sleep();
        }
        meet();
    }
    same!(taken(apic::REQUEST) - before, 1000);
    // The VMM sees each of them.
    let numbers = log::shared().alive_at.load(Acquire);
    let own = heap::reach(numbers + u64::from(number) * abi::ALIVE_STEP);
    // SAFETY: the VMM is told where the numbers are, in the monitor's own memory, and this one is the vCPU's own.
    let seen = unsafe { &*own.cast::<AtomicU64>() };
    same!(seen.load(Relaxed), percpu::taken_all());
}

/// The first and the last vCPU interrupt sets of them with one call, and each member gets one, nobody else.
fn sets(number: u32) {
    let cpus = start::boot().cpus;
    let all = !0u64 >> (64 - cpus);
    for from in [0, cpus - 1] {
        for set in [
            all,
            all & 0x5555_5555_5555_5555,
            all & !(1 << from),
            1 << from,
            0,
        ] {
            let before = taken(apic::LOOK);
            meet();
            if from == number {
                apic::send_set(set, apic::LOOK);
            }
            meet();
            // What was sent waits at its vCPU by now. Where it doesn't, it is worth knowing whether it was lost or late.
            x86::interrupts_for_a_moment();
            let (since, second) = (x86::rdtsc(), start::boot().tsc_hz);
            let is_due = set >> number & 1 != 0;
            while is_due && taken(apic::LOOK) == before && x86::rdtsc() - since < second {
                x86::interrupts_for_a_moment();
            }
            let late = (x86::rdtsc() - since) * 1_000_000 / second;
            assert!(
                taken(apic::LOOK) - before == u64::from(is_due) && late < 100_000,
                "{} interrupts, not {}, {late} us after vCPU {from} sent to the set {set:#x}",
                taken(apic::LOOK) - before,
                u64::from(is_due),
            );
        }
    }
}

/// Two vCPUs hand a turn to and fro with nothing but [`system::wake`], at once or after so long that the other has
/// stopped to watch for it, and in between the timer comes. A turn that isn't seen would hang here.
fn watches(number: u32) {
    static TURN: AtomicU32 = AtomicU32::new(0);
    if start::boot().cpus < 2 || number > 1 {
        return;
    }
    let taken_before = taken(apic::LOOK);
    let mut seen = 0;
    for round in 0..rounds(20_000) as u32 {
        let mine = || TURN.load(Acquire) == 2 * round + number;
        patience::rest(
            || {
                seen += me().marks.take() >> (apic::LOOK - 0xe0) & 1;
                if mine() {
                    Ok(())
                } else {
                    Err(me().timer.get())
                }
            },
            || false,
        );
        if round % 16 == number {
            let until = x86::rdtsc() + u64::from(round) % 128 * start::boot().tsc_hz / 1_000_000;
            while x86::rdtsc() < until {
                core::hint::spin_loop();
            }
        }
        if round % 5 == number {
            apic::deadline(x86::rdtsc() + u64::from(round) * 7 % 90_000);
        }
        TURN.store(2 * round + number + 1, Release);
        system::wake(1 - number as usize);
    }
    // None is left for the next test.
    apic::deadline(0);
    x86::interrupts_for_a_moment();
    me().marks.set(0);
    log::log!(
        "{seen} calls seen, {} by interrupt",
        taken(apic::LOOK) - taken_before
    );
}

/// The timer comes, and not early.
fn timer() {
    for step in 1..=20 {
        let before = taken(apic::TIMER);
        let at = x86::rdtsc() + step * start::boot().tsc_hz / 100_000;
        apic::deadline(at);
        while taken(apic::TIMER) == before {
            x86::sleep();
        }
        if x86::rdtsc() < at {
            log::crash(format_args!("the timer came early"));
        }
    }
}

/// A nap ends though the vCPU's timer comes before it has fallen asleep, and the vCPU lets interrupts in behind it if it did before. It loses no
/// [timer](naps_over_timers), also not where another vCPU's call comes at about its end.
fn naps(number: u32) {
    apic::deadline(0);
    patience::GAP.store(5 * Own.moment() / 2, Relaxed);
    for lets_in in [false, true] {
        if lets_in {
            x86::interrupts_on();
        }
        patience::nap();
        assert!(
            x86::lets_interrupts_in() == lets_in,
            "a nap has changed whether interrupts are let in"
        );
        x86::interrupts_off();
    }
    // The others are through as well.
    meet();
    patience::GAP.store(0, Relaxed);
    naps_over_timers(|| ());
    meet();
    /// When vCPU 0 began its last nap. The last word is that there are no more.
    static NAP: AtomicU64 = AtomicU64::new(0);
    if number == 0 {
        let early = naps_over_timers(|| NAP.store(x86::rdtsc(), Relaxed));
        NAP.store(u64::MAX, Relaxed);
        log::log!("{early} naps with a call at their end were told of too early");
    } else if number == 1 {
        let (mut last, mut round) = (0, 0);
        while last != u64::MAX {
            let nap = NAP.load(Relaxed);
            if nap == last || nap == u64::MAX {
                last = nap;
                core::hint::spin_loop();
                continue;
            }
            (last, round) = (nap, round + 1);
            let at = nap + Own.moment() / 2 + round * 7919 % (3 * Own.moment() / 4);
            while x86::rdtsc() < at {
                core::hint::spin_loop();
            }
            apic::send(0, apic::LOOK);
        }
    }
    meet();
    nothing_waits();
}

/// Neither the timer nor an interrupt that has come is left for what follows.
fn nothing_waits() {
    apic::deadline(0);
    x86::interrupts_for_a_moment();
    me().marks.set(0);
}

/// Naps of a vCPU whose timer is to come before each, in it, at its end or after it: it always comes. `begins` runs right before each.
///
/// If another interrupt comes at about the nap's end, the vCPU may be told of its timer too early: the nap's own is taken beside that one, or comes
/// just behind the nap. Whoever is told goes by the clock and asks again, so that costs a look and no more. How many were is returned. Without
/// another interrupt nobody is.
fn naps_over_timers(begins: impl Fn()) -> u64 {
    let marked = || me().marks.take() >> (apic::TIMER - 0xe0) & 1 != 0;
    let others = || percpu::taken_all() - taken(apic::TIMER);
    let mut early = 0;
    for step in 0..2000 {
        nothing_waits();
        let before = others();
        let at = x86::rdtsc() + step * 7919 % (3 * Own.moment());
        apic::deadline(at);
        // Some have come before the nap, and wait to be taken.
        while step % 4 == 0 && x86::rdtsc() < at {
            core::hint::spin_loop();
        }
        begins();
        patience::nap();
        let mut is_late = false;
        loop {
            let told = marked();
            if told && x86::rdtsc() >= at {
                break;
            }
            if told {
                if others() == before {
                    log::crash(format_args!("told of a nap's own end"));
                }
                early += 1;
                apic::deadline(at);
            } else if is_late {
                log::crash(format_args!("a nap lost the timer"));
            }
            // Asked before the look, as the host may take the CPU away in between for as long as it likes.
            is_late = x86::rdtsc() > at + start::boot().tsc_hz;
            x86::interrupts_for_a_moment();
        }
    }
    early
}

/// vCPUs that sleep count the samples that all write, each on from where the last one was stopped by an interrupt, and nothing is lost or counted twice.
fn samples(number: u32) {
    let cpus = start::boot().cpus;
    let key = Key {
        frame: u64::from(number + 1) << 20,
        va_page: 0xffff_fe00_0000_0000 | u64::from(number) << 14,
        ctx: Ctx::EL1,
    };
    let mut written = 0;
    for round in 0..rounds(4000) {
        for piece in 0..64.min(hot::ROOM - 1 - hot::waits()) {
            hot::write(hot::Sample {
                key,
                word: piece as usize,
                host: 0,
                call: [0; 2],
            });
            written += 1;
        }
        // Until another one's call or the timer comes, which is soon and at any place of the work.
        apic::deadline(x86::rdtsc() + round * 7919 % 100_000);
        let before = percpu::taken_all();
        let look = || {
            let come = percpu::taken_all() != before || me().marks.take() != 0;
            if come { Ok(()) } else { Err(me().timer.get()) }
        };
        patience::rest(look, || false);
        system::wake(((number + 1) % cpus) as usize);
    }
    meet();
    apic::deadline(0);
    x86::interrupts_for_a_moment();
    me().marks.set(0);
    meet();
    // Nobody else works now, as nobody sleeps.
    while number == 0 && hot::has_work() {
        idle::go_on();
        me().way.take_noted();
    }
    meet();
    same!(hot::counted(&key) + hot::waits(), written);
    meet();
    if number == 0 {
        assert!(
            idle::test::asks_for_too_much(),
            "work goes on that had no memory"
        );
    }
    meet();
}

/// Where a vCPU looks for interrupts between two pieces of its work, each piece is counted by itself.
fn listens() {
    let half = start::boot().tsc_hz / 1_000_000 * 150;
    let is_deaf = |looks_between: bool| {
        let before = counts::deaf_to(What::Spare)?;
        counts::listens(What::Spare);
        for _ in 0..2 {
            let until = x86::rdtsc() + half;
            while x86::rdtsc() < until {
                core::hint::spin_loop();
            }
            if looks_between {
                counts::listens(What::Spare);
            }
        }
        counts::listens(What::Spare);
        Some(counts::deaf_to(What::Spare)? != before)
    };
    assert_ne!(is_deaf(false), Some(false), "300 us in one piece");
    // The host may have stopped the vCPU in one of them without saying so.
    let is_never_heard = (0..100).all(|_| is_deaf(true) == Some(true));
    assert!(!is_never_heard, "300 us in two pieces count as one");
}

/// A vCPU that lets nothing in is told of, whether it does what is known to take long or not, and once.
fn deaf() {
    let ms = start::boot().tsc_hz / 1000;
    let wait = |time: u64| {
        let until = x86::rdtsc() + time * ms;
        while x86::rdtsc() < until {
            core::hint::spin_loop();
        }
    };
    apic::deadline(x86::rdtsc() + ms);
    hearing::during(hearing::What::Spare, || {
        wait(110);
        hearing::tells_again();
    });
    x86::interrupts_for_a_moment();
    // The first ones were told as what they were in; this is in nothing.
    apic::deadline(x86::rdtsc() + ms);
    wait(130);
    hearing::tells_again();
    x86::interrupts_for_a_moment();
    hearing::say();
    hearing::say();
    // One that comes late in a nap is told as that, in spare work too, and behind it as spare work again.
    let late = |time: u64| {
        apic::deadline(x86::rdtsc() + ms);
        wait(time);
        x86::interrupts_for_a_moment();
        hearing::tells_again();
        hearing::say();
    };
    hearing::within(hearing::What::Spare, || {
        hearing::within(hearing::What::Nap, || late(150));
        late(170);
    });
    // One that slept on though its timer was over, and one that was woken before that.
    let mut rest = hearing::Rest::default();
    rest.begins(x86::rdtsc() + ms);
    // With a CPU for that long, or it would be the host's fault.
    let (from, stolen) = (x86::rdtsc(), patience::stolen());
    while (x86::rdtsc() - from) / ms < 100 + (patience::stolen() - stolen) / 1_000_000 {
        core::hint::spin_loop();
    }
    hearing::tells_again();
    rest.ends(|| true);
    rest.ends(|| true);
    rest.begins(x86::rdtsc() + 400 * ms);
    wait(80);
    rest.ends(|| true);
    rest.begins(0);
    wait(80);
    rest.ends(|| true);
    hearing::tell_all();
    me().marks.set(0);
}

/// The VMM raises a line; the vCPU it is sent to finds the bit.
fn from_the_vmm(number: u32) {
    let cpus = start::boot().cpus;
    if number == 0 {
        log::shared().irq_cpu.store(cpus - 1, Release);
        log::log!("raise line 70");
    }
    if number == cpus - 1 {
        while taken(abi::VECTOR) == 0 {
            x86::sleep();
        }
        same!(log::shared().raised[1].swap(0, AcqRel), 1 << 6);
        same!(log::shared().level[1].load(Acquire), 1 << 6);
        log::log!("line 70 is up");
    }
}

/// A stack that runs over ends in a crash with a message.
fn overflow(number: u32) -> ! {
    #[expect(unconditional_recursion, reason = "running out of stack is the test")]
    fn deeper(n: u64) -> u64 {
        core::hint::black_box(deeper(core::hint::black_box(n) + 1)) + 1
    }
    if number == 0 {
        log::log!("depth {}", deeper(0));
    }
    x86::halt()
}

/// A fault inside the handler of a fault ends in a crash that names the second.
fn nested(number: u32) -> ! {
    if number == 0 {
        me().hook.set(Some(|_: &mut Frame| {
            // SAFETY: the address is not canonical; the load faults, as the test wants.
            let _ = unsafe { ((1u64 << 63) as *const u8).read_volatile() };
            true
        }));
        // SAFETY: raises the exception the hook is there for.
        unsafe { asm!("ud2") };
    }
    x86::halt()
}

/// An interrupt that comes in the handler of another ends in a crash that says so.
fn both(number: u32) -> ! {
    if number == 0 {
        // SAFETY: nobody else is on that stack, as interrupts are off, and nothing comes back from the one that is made here.
        unsafe {
            asm!(
                "mov rsp, {}",
                "int {}",
                "ud2",
                in(reg) percpu::interrupts_top() - 256,
                const apic::LOOK,
                options(noreturn),
            )
        };
    }
    x86::halt()
}

/// Every vCPU crashes at once, with a message that takes the first one 5 ms to write.
fn together() -> ! {
    struct Slow;
    impl core::fmt::Display for Slow {
        fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
            let until = x86::rdtsc() + start::boot().tsc_hz / 200;
            while x86::rdtsc() < until {
                core::hint::spin_loop();
            }
            f.write_str("to the last word")
        }
    }
    meet();
    log::crash(format_args!("{Slow}"))
}

/// How the monitor itself touches a byte in [`refused`].
#[derive(Clone, Copy)]
enum Touch {
    Read,
    Write,
}

/// Reads or writes the byte at `at`, with EFLAGS.AC set if `user`, which lets ring 0 at ring 3's
/// pages. `None`: it went well; or the page fault's error code. A byte that can be written ends up
/// as it was.
fn refused(at: u64, touch: Touch, user: bool) -> Option<u64> {
    const NONE: u64 = u64::MAX;
    me().hook.set(Some(|f: &mut Frame| {
        if f.vector != 14 || f.rcx != x86::read_cr2() {
            return false;
        }
        (f.rax, f.rip) = (f.error, f.rdx);
        true
    }));
    let mut error = NONE;
    let write = u64::from(matches!(touch, Touch::Write));
    // SAFETY: if the access faults, the handler goes on behind it with its error code in `rax`. AC is
    // clear again at the end.
    unsafe {
        asm!(
            "test {user}, {user}",
            "jz 3f",
            "stac",
            "3:",
            "lea rdx, [rip + 2f]",
            "test {write}, {write}",
            "jnz 4f",
            "mov {byte}, [rcx]",
            "jmp 2f",
            "4:",
            "lock or byte ptr [rcx], 0",
            "2:",
            "clac",
            user = in(reg) u64::from(user),
            write = in(reg) write,
            byte = out(reg_byte) _,
            in("rcx") at,
            out("rdx") _,
            inout("rax") error,
        );
    }
    me().hook.set(None);
    (error != NONE).then_some(error)
}

/// Each part of a vCPU's memory can be reached as rules 5 and 11 say, by either ring's address, and
/// both addresses are of one memory.
fn windows(number: u32) -> ! {
    use Touch::{Read, Write};
    const FINE: Option<u64> = None;
    // Page faults say: 1, the page is there; 2, a write.
    const ABSENT: Option<u64> = Some(0);
    const FORBIDDEN: Option<u64> = Some(1);
    const READ_ONLY: Option<u64> = Some(3);
    let [user, kernel] = [El::El0, El::El1].map(|el| vcpus::vcpu(number, el) as u64);
    let (cpu, shown, private) = (0, offset_of!(Vcpu, shown), offset_of!(Vcpu, private));
    for part in [cpu, shown] {
        let at = user + part as u64;
        assert_eq!(refused(at, Read, false), FORBIDDEN);
        assert_eq!(refused(at, Read, true), FINE);
    }
    assert_eq!(refused(user, Write, true), FINE);
    assert_eq!(refused(user + shown as u64, Write, true), READ_ONLY);
    assert_eq!(refused(user + private as u64, Read, true), ABSENT);
    let marks = user - vcpus::VCPU + vcpus::MARKS;
    for at in [marks, marks + size_of_val(vcpus::marks(number)) as u64 - 1] {
        assert_eq!(refused(at, Read, true), FINE);
        assert_eq!(refused(at, Write, true), READ_ONLY);
    }
    let theirs = kernel - vcpus::VCPU + vcpus::MARKS;
    assert_eq!(refused(theirs, Read, false), FINE);
    assert_eq!(refused(theirs, Write, false), READ_ONLY);
    vcpus::marks(number)[1].store(5, Relaxed);
    for marks in [marks, theirs] {
        assert_eq!(peek(marks) >> 8 & 0xff, 5);
    }
    vcpus::marks(number)[1].store(0, Relaxed);
    for part in [cpu, shown, private] {
        assert_eq!(refused(kernel + part as u64, Write, false), FINE);
    }
    for (el, user) in [(El::El0, true), (El::El1, false)] {
        let stack = vcpus::returns(number, el);
        for at in [stack.start, stack.end - 1] {
            assert_eq!(refused(at, Write, true), FINE);
            assert_eq!(refused(at, Write, false) == FINE, !user);
        }
        for at in [stack.start - 1, stack.end] {
            assert_eq!(refused(at, Read, true), ABSENT);
        }
        let mark = 0x1000 + u64::from(number) * 2 + u64::from(user);
        // SAFETY: the last pair of a stack that nobody uses.
        unsafe { vcpus::last_pair(number, el).write([0, mark]) };
        meet();
        same!(peek(stack.end - 8), mark);
    }
    // SAFETY: this vCPU's own registers, which nobody else uses.
    unsafe { (*vcpus::vcpu(number, El::El1)).cpu.x[3] = u64::from(number) + 7 };
    meet();
    same!(
        peek(user + offset_of!(Vcpu, cpu.x) as u64 + 24),
        u64::from(number) + 7
    );
    // SAFETY: this vCPU's own registers, which nobody else uses.
    let own = unsafe { &*vcpus::vcpu(number, El::El1) };
    // SAFETY: this vCPU, which is not in a call.
    unsafe { vcpus::show(number, 1, Some((own, own.cpu.pc))) };
    // The window shows the page asked for last, whatever it showed before.
    let frames = [1, 2].map(|mark| (heap::zeroed(0).unwrap_or(0), mark));
    assert!(frames.iter().all(|&(frame, _)| frame != 0), "no frames");
    for (frame, mark) in frames {
        // SAFETY: the window has a frame of ours, which nobody reaches in another way.
        unsafe { percpu::window(frame + 8).cast::<u64>().write_volatile(mark) };
    }
    for (frame, mark) in [frames[0], frames[0], frames[1], frames[0]] {
        // SAFETY: as above.
        let there = unsafe { percpu::window(frame + 8).cast::<u64>().read_volatile() };
        same!(there, mark);
    }
    let shared = log::shared();
    let told =
        shared.registers_at.load(Acquire) + shared.registers_size.load(Acquire) * u64::from(number);
    // SAFETY: the VMM is told where they are shown, in the monitor's own memory.
    let shown = unsafe { &*heap::reach(told).cast::<abi::Registers>() };
    same!(shown.x[3], u64::from(number) + 7);
    end(number)
}

/// The 8 bytes at one of ring 3's addresses.
fn peek(at: u64) -> u64 {
    let value;
    // SAFETY: the caller has an address that ring 3 can read, and AC is clear again behind it.
    unsafe { asm!("stac", "mov {}, [{}]", "clac", out(reg) value, in(reg) at) };
    value
}
