//! A translator in the instruction tests: it runs their words on this host's CPU.

use std::arch::asm;
use std::ops::Range;
use std::time::Duration;

use a64_tests::{Disturbance, Disturbed, Machine, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use cache::Cache;
use linux_user::Rights;
use runtime::{
    Access, AfterFault, CodePage, Exception, Fault, Frame, Hints, Host, Left, Memory, Next,
    PAGE_WORDS, Peek, Reach, Runtime, Stopped, SysReg, Translate, Undone,
};
use state::{Cpu, Flags, Plan, Vcpu, to_arm};
use unit::{Ctx, FlagsAt, SpaceId, Stub, Unit};

use crate::guest::Guest;
use crate::limit::Limit;
use crate::{Code, Error, Interrupter, Thread};

/// Bytes for the units of one run, which need far less.
const CODE: usize = 1 << 20;
const TABLE_ENTRIES: u32 = 1 << 10;
/// How long one run may take. Every real one is far quicker, even where other work holds it up.
const LIMIT: Duration = Duration::from_secs(5);
/// Far more host instructions than one ARM instruction takes.
const STEPS: u32 = 100_000;
/// Room for a table for each way that FPCR can have the units.
const TABLES: usize = 8 * 16 * TABLE_ENTRIES as usize;
/// There is one address space, and no address in it that the case does not name.
const SPACE: SpaceId = SpaceId(0);
const PAGE: u64 = PAGE_WORDS as u64 * 4;
const WINDOW: Range<u64> = WINDOW_AT..WINDOW_AT + WINDOW_BYTES as u64;
/// A page of the host.
const HOST_PAGE: u64 = 4096;
const PAGES: u32 = (WINDOW_BYTES as u64 / HOST_PAGE) as u32;
const ALL_PAGES: u32 = (1 << PAGES) - 1;

/// Runs instruction cases through a translator. A process has room for one at a time, as the window
/// has a fixed address.
pub struct Tester<T> {
    translator: T,
    plan: Plan,
    code: Code,
    cache: Cache,
    thread: Thread,
    vcpu: Box<Vcpu>,
    window: Guest,
    by_hand: bool,
    ctx: Ctx,
    limit: Limit,
    /// What the units in the cache were made from: the address, the words, and whether by [`Closed`].
    made_from: (u64, Vec<u32>, bool),
    interrupted: bool,
}

/// One run: the machine that has these words and this window, and nothing else.
struct Case<'a, 'd> {
    thread: &'a mut Thread,
    window: &'a mut Guest,
    cache: &'a Cache,
    /// The window's memory, if the CPU does not have it.
    by_hand: Option<&'a mut [u8; WINDOW_BYTES]>,
    limit: &'a Limit,
    /// The other vCPUs of the cache.
    others: &'a [Interrupter],
    /// How often it was interrupted for having taken too long.
    interruptions: u32,
    interrupted: bool,
    at: u64,
    words: &'a [u32],
    outcome: Outcome,
    disturbed: Option<Disturbing<'d>>,
}

/// What a run is disturbed with, and who is told.
struct Disturbing<'a> {
    seen: &'a mut dyn FnMut(&mut State, &[u8; WINDOW_BYTES]),
    by: Disturbance,
    /// The host instructions until the interrupt.
    steps: Option<u32>,
    /// It came, and the runtime has not said yet where it took it.
    pending: bool,
    /// The pages of the window that fault now, a bit for each.
    closed: u32,
    /// Where the frame was when it last came out.
    left_at: u64,
    /// If an access faulted and is to be tried again: the end of the ARM instruction it belongs to, or of
    /// a part of it. Before that a unit may have in registers what a [`Frame`] has no room for.
    again: Option<u64>,
}

impl<T: Translate> Tester<T> {
    /// `plan` is the one `translator` keeps to, for this host.
    ///
    /// # Errors
    /// [`Error::Taken`] if there is another one in this process, or what the system says.
    pub fn new(translator: T, plan: Plan) -> Result<Tester<T>, Error> {
        Tester::with_limit(translator, plan, LIMIT)
    }

    /// One whose window no unit reaches, as if it were a device: [`Translate::access`] does every access
    /// to it.
    ///
    /// # Errors
    /// As those of [`Tester::new`].
    pub fn by_hand(translator: T, plan: Plan) -> Result<Tester<T>, Error> {
        let mut tester = Tester::new(translator, plan)?;
        tester.window.unmap(WINDOW)?;
        tester.by_hand = true;
        Ok(tester)
    }

    fn with_limit(translator: T, plan: Plan, limit: Duration) -> Result<Tester<T>, Error> {
        let mut window = Guest::new(WINDOW)?;
        window.map(WINDOW, Rights::READ_WRITE)?;
        let (code, [user, kernel]) = Code::new(CODE, TABLES)?;
        let thread = Thread::new(code, &plan)?;
        Ok(Tester {
            translator,
            plan,
            code,
            cache: Cache::new(user, kernel, 1, TABLE_ENTRIES),
            limit: Limit::new(limit, thread.interrupter())?,
            thread,
            vcpu: Box::new(Vcpu::RESET),
            window,
            by_hand: false,
            // As macOS has it for its programs.
            ctx: Ctx::TBI,
            made_from: (0, Vec::new(), false),
            interrupted: false,
        })
    }

    /// The same machine where arithmetic sets Intel's flags too, which [`State::nzcv`] has then in bits 26 and 27.
    #[must_use]
    pub fn with_intels_flags(mut self) -> Tester<T> {
        self.ctx = self.ctx.with(Ctx::INTEL_FLAGS);
        self
    }

    /// Interrupts the next run after this many host instructions, if it gets that far.
    pub fn interrupt_after(&mut self, instructions: u32) {
        self.thread.interrupt_after(instructions);
    }

    /// What makes the units, with what it has noted.
    pub const fn translator(&self) -> &T {
        &self.translator
    }

    /// What the last run's units have counted, in builds in which they do.
    pub fn work(&self) -> state::Work {
        self.vcpu.cpu.work[0]
    }

    /// Whether the last run was interrupted.
    #[must_use]
    pub fn was_interrupted(&self) -> bool {
        self.interrupted
    }
}

impl<T: Translate> Machine for Tester<T> {
    fn run(&mut self, words: &[u32], state: &mut State, memory: &mut Window<'_>) -> Outcome {
        self.start(words, state, memory, None)
    }
}

impl<T: Translate> Disturbed for Tester<T> {
    fn run_disturbed(
        &mut self,
        words: &[u32],
        state: &mut State,
        memory: &mut Window<'_>,
        disturbance: Disturbance,
        seen: &mut dyn FnMut(&mut State, &[u8; WINDOW_BYTES]),
    ) -> Outcome {
        let steps = match disturbance {
            Disturbance::Interrupt(after)
            | Disturbance::Interrupts(after)
            | Disturbance::Changes(after) => Some(after),
            Disturbance::Faults | Disturbance::Pages => None,
        };
        let disturbing = Disturbing {
            seen,
            by: disturbance,
            steps,
            pending: false,
            closed: 0,
            left_at: 0,
            again: None,
        };
        self.start(words, state, memory, Some(disturbing))
    }
}

impl<T: Translate> Tester<T> {
    fn start(
        &mut self,
        words: &[u32],
        state: &mut State,
        memory: &mut Window<'_>,
        disturbed: Option<Disturbing<'_>>,
    ) -> Outcome {
        let by = disturbed.as_ref().map(|disturbing| disturbing.by);
        let closed = matches!(by, Some(Disturbance::Interrupts(after)) if after % 2 == 0);
        if (self.made_from.0, &*self.made_from.1, self.made_from.2) != (state.pc, words, closed) {
            // Translated afresh, also where the words are the same: that they are to be translated in another
            // way may be all that the others say.
            self.cache.drop_changed(|_, _, _| false);
            self.made_from = (state.pc, words.to_vec(), closed);
        }
        assert_eq!(memory.at, WINDOW_AT, "where every case has it");
        if !self.by_hand {
            let copied = self.window.write(memory.at, memory.bytes);
            assert_eq!(copied, Ok(()), "the window went away");
        }
        load(&mut self.vcpu, self.ctx, state);
        let mut case = Case {
            thread: &mut self.thread,
            window: &mut self.window,
            cache: &self.cache,
            by_hand: self.by_hand.then_some(&mut *memory.bytes),
            limit: &self.limit,
            others: &[],
            interruptions: 0,
            interrupted: false,
            at: state.pc,
            words,
            outcome: Outcome::Done,
            disturbed,
        };
        let mut runtime = Runtime::new(&self.cache, &self.code, &self.plan, 0);
        self.limit.turn();
        let (vcpu, translator) = (&mut self.vcpu, &mut self.translator);
        let stopped = if closed {
            runtime.run(vcpu, &mut case, &mut Closed(translator))
        } else {
            runtime.run(vcpu, &mut case, translator)
        };
        self.limit.turn();
        assert_eq!(stopped, Stopped::Left, "the translator's units don't run");
        let outcome = case.outcome;
        case.close(0);
        self.interrupted = case.interrupted;
        *state = arm(&self.vcpu);
        if !self.by_hand {
            let copied = self.window.read(memory.at, memory.bytes);
            assert_eq!(copied, Ok(()), "the window went away");
        }
        outcome
    }
}

/// A translator whose units are entered at their entries alone, so that others begin wherever a run is interrupted.
struct Closed<'a, T>(&'a mut T);

impl<T: Translate> Translate for Closed<'_, T> {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        let made = self.0.translate(words, entry, ctx, hints, peek, out);
        out.side.iter_mut().for_each(|row| row.enter = false);
        made
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.0.goes_on(word, ctx)
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.0.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.0.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.0.reach(vcpu, word)
    }
}

/// Where in the window an access is, or its first address outside.
fn inside(va: u64, len: usize) -> Result<Range<usize>, u64> {
    let outside = (0..len as u64)
        .map(|n| va.wrapping_add(n))
        .find(|va| !WINDOW.contains(va));
    let start = (va.wrapping_sub(WINDOW_AT)) as usize;
    outside.map_or_else(|| Ok(start..start + len), Err)
}

/// The address that an access is about, as macOS has it: the top byte is a tag in the low half.
fn untagged(va: u64) -> u64 {
    if va >> 55 & 1 == 0 {
        va & ((1 << 56) - 1)
    } else {
        va
    }
}

fn load(vcpu: &mut Vcpu, ctx: Ctx, state: &State) {
    *vcpu = Vcpu::RESET;
    vcpu.private.ctx = ctx;
    set(&mut vcpu.cpu, state);
}

fn set(cpu: &mut Cpu, state: &State) {
    (cpu.x, cpu.sp, cpu.pc) = (state.x, state.sp, state.pc);
    cpu.v = state.v.map(|v| [v as u64, (v >> 64) as u64]);
    cpu.flags = Flags::from_arm(state.nzcv);
    cpu.fpcr = state.fpcr;
    cpu.set_fpsr(state.fpsr);
}

/// The ARM CPU's registers.
fn arm(vcpu: &Vcpu) -> State {
    let cpu = &vcpu.cpu;
    let intels = if vcpu.private.ctx.has(Ctx::INTEL_FLAGS) {
        cpu.flags.intel()
    } else {
        0
    };
    State {
        x: cpu.x,
        sp: cpu.sp,
        pc: cpu.pc,
        nzcv: to_arm(FlagsAt::Saved, cpu.flags, 0) | intels,
        v: cpu
            .v
            .map(|[low, high]| u128::from(high) << 64 | u128::from(low)),
        fpcr: cpu.fpcr,
        fpsr: cpu.fpsr(),
    }
}

/// ESR for an exception of this class, by a 32-bit instruction.
const fn syndrome(class: u32, immediate: u16) -> Outcome {
    Outcome::Exception(class << 26 | 1 << 25 | immediate as u32)
}
/// ESR for an access that ARM wants aligned, from the level it faulted at: its class, and in WnR and
/// DFSC what it was. What else ESR says of an access is left 0, as for every other host.
const fn unaligned(access: Access) -> u32 {
    0x24 << 26 | 1 << 25 | (access.write as u32) << 6 | 0x21
}
const SVC: u32 = 0x15;
const BRK: u32 = 0x3c;

/// Overwrites what a unit may have had in registers and [`Frame`] has no room for, as another host's way out
/// may lose it. This one's leaves it alone. The way in clears the upper halves of the vector registers.
fn forget() {
    // SAFETY: every host has AVX2, as units use it, and all that changes is named.
    unsafe {
        asm!(
            ".irp n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
            "vpcmpeqb ymm\\n, ymm\\n, ymm\\n",
            ".endr",
            out("ymm0") _, out("ymm1") _, out("ymm2") _, out("ymm3") _,
            out("ymm4") _, out("ymm5") _, out("ymm6") _, out("ymm7") _,
            out("ymm8") _, out("ymm9") _, out("ymm10") _, out("ymm11") _,
            out("ymm12") _, out("ymm13") _, out("ymm14") _, out("ymm15") _,
            options(nomem, nostack, preserves_flags),
        );
    }
    if is_x86_feature_detected!("avx512f") {
        // SAFETY: it has the registers, which are named as changed.
        unsafe {
            asm!(
                ".irp n, 0, 1, 2, 3, 4, 5, 6, 7",
                "kxnorw k\\n, k\\n, k\\n",
                ".endr",
                out("k0") _, out("k1") _, out("k2") _, out("k3") _,
                out("k4") _, out("k5") _, out("k6") _, out("k7") _,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}

impl Case<'_, '_> {
    /// Whether the instruction at `pc` is one of the words.
    fn has(&self, pc: u64) -> bool {
        let offset = pc.wrapping_sub(self.at);
        offset.is_multiple_of(4) && offset / 4 < self.words.len() as u64
    }

    fn end(&mut self, outcome: Outcome) -> Next {
        self.outcome = outcome;
        Next::Leave
    }

    /// Lets accesses to these pages of the window fault, and to the others work, in a run that is disturbed by
    /// that.
    fn close(&mut self, closed: u32) {
        const CLOSED: Rights = Rights {
            read: false,
            write: false,
            execute: false,
        };
        let Some(disturbing) = &mut self.disturbed else {
            return;
        };
        let faults = matches!(disturbing.by, Disturbance::Faults | Disturbance::Pages);
        if !faults || self.by_hand.is_some() {
            return;
        }
        let changed = disturbing.closed ^ closed;
        disturbing.closed = closed;
        let mut protect = |range, closed| {
            let rights = if closed { CLOSED } else { Rights::READ_WRITE };
            let done = self.window.protect(range, rights);
            assert!(done.is_ok(), "the window's rights: {done:?}");
        };
        if changed == ALL_PAGES && matches!(closed, 0 | ALL_PAGES) {
            return protect(WINDOW, closed != 0);
        }
        for page in (0..PAGES).filter(|page| changed >> page & 1 != 0) {
            let start = WINDOW.start + u64::from(page) * HOST_PAGE;
            protect(start..start + HOST_PAGE, closed >> page & 1 != 0);
        }
    }

    /// Tells what a disturbance found.
    fn show(&mut self, vcpu: &mut Vcpu) {
        self.close(0);
        let Some(disturbing) = &mut self.disturbed else {
            return;
        };
        let mut memory = [0; WINDOW_BYTES];
        if let Some(bytes) = &self.by_hand {
            memory = **bytes;
        } else {
            let copied = self.window.read(WINDOW_AT, &mut memory);
            assert_eq!(copied, Ok(()), "the window went away");
        }
        let mut state = arm(vcpu);
        (disturbing.seen)(&mut state, &memory);
        if matches!(disturbing.by, Disturbance::Changes(_)) {
            set(&mut vcpu.cpu, &state);
        }
    }

    /// Lets the frame run until the interrupt that is to come, or, with the window open, until the
    /// instruction whose access faulted has been done again.
    ///
    /// # Safety
    /// That of [`Host::enter`].
    unsafe fn step(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        let asked = frame.eflags & Frame::TRAP != 0;
        loop {
            let mut again = None;
            if let Some(disturbing) = &mut self.disturbed {
                if disturbing.steps == Some(0) {
                    (disturbing.steps, disturbing.pending) = (None, true);
                    return Left::Interrupted;
                }
                again = disturbing.again.take();
                if let Some(end) = again {
                    self.thread.interrupt_at(end);
                } else if let Some(steps) = disturbing.steps {
                    self.thread.interrupt_after(steps);
                }
            }
            if again.is_none() {
                self.close(ALL_PAGES);
            }
            forget();
            // SAFETY: the caller's word. That a unit reaches nothing but the window is the translator's.
            let left = unsafe { self.thread.enter(vcpu, frame) };
            let mut counted = false;
            if let Some(disturbing) = &mut self.disturbed {
                disturbing.left_at = frame.rip;
                if let Some(steps) = &mut disturbing.steps {
                    *steps = self.thread.instructions_left();
                    counted = *steps == 0;
                }
            }
            let ours = counted || again.is_some();
            if left != Left::Interrupted || asked || !ours || self.limit.is_over() {
                return left;
            }
        }
    }
}

impl Host for Case<'_, '_> {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        // SAFETY: the caller's word.
        let left = unsafe { self.step(vcpu, frame) };
        if left == Left::Interrupted {
            self.interrupted = true;
        }
        if left == Left::Interrupted && self.limit.is_over() {
            self.interruptions += 1;
            // The runtime steps to the next instruction before it takes an interruption. Where there is
            // none, this gets it out: it takes this for a jump and asks what to do.
            if self.interruptions > STEPS {
                return Left::Stub(Stub::Lookup);
            }
        }
        left
    }

    fn empty_returns(&self, _: bool) -> u64 {
        self.thread.empty_returns()
    }

    fn space(&mut self, _: &Vcpu) -> SpaceId {
        SPACE
    }

    fn code_page(&mut self, _: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        if !self.has(va) {
            return Err(Fault(0));
        }
        Ok(CodePage {
            words: PAGE_WORDS,
            frame: va & !(PAGE - 1),
        })
    }

    /// What is on the page beside the words is 0, which is undefined.
    fn copy_code(
        &mut self,
        _: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        for (word, pc) in to.iter_mut().zip((page.frame..).step_by(4)) {
            let index = pc.wrapping_sub(self.at) / 4;
            *word = if self.has(pc) {
                self.words[index as usize]
            } else {
                0
            };
        }
        Ok(())
    }

    fn peek(&mut self, _: &Vcpu, va: u64, to: &mut [u8]) -> bool {
        match &self.by_hand {
            Some(bytes) => inside(va, to.len()).is_ok_and(|at| {
                to.copy_from_slice(&bytes[at]);
                true
            }),
            None => {
                // In a run that is disturbed by faults the window may be closed.
                let open = self
                    .disturbed
                    .as_ref()
                    .is_none_or(|disturbing| disturbing.closed == 0);
                open && self.window.read(va, to).is_ok()
            }
        }
    }

    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next {
        let outcome = match exception {
            _ if !self.has(vcpu.cpu.pc) => Outcome::Done,
            Exception::Svc(immediate) => syndrome(SVC, immediate),
            Exception::Brk(immediate) => syndrome(BRK, immediate),
            Exception::Unaligned(access) => Outcome::Exception(unaligned(access)),
            // The last two can't be: `has` answered for them. Nor can the third.
            Exception::Undefined(_)
            | Exception::Hvc(_)
            | Exception::FloatTrapped
            | Exception::Eret
            | Exception::Fetch(_)
            | Exception::Misaligned => Outcome::Undefined,
        };
        self.end(outcome)
    }

    fn data_fault(&mut self, vcpu: &mut Vcpu, _: u32, tagged: u64, write: bool) -> AfterFault {
        let va = untagged(tagged);
        if self.by_hand.is_some() && WINDOW.contains(&va) {
            return AfterFault::ByHand;
        }
        let page = 1 << (va.wrapping_sub(WINDOW_AT) / HOST_PAGE).min(31);
        let closed = self.disturbed.as_ref();
        let closed = closed.map_or(0, |disturbing| disturbing.closed);
        if closed & page != 0 {
            self.show(vcpu);
            if let Some(disturbing) = &mut self.disturbed {
                // SAFETY: the vCPU just left the unit there, and is quiet later.
                let instruction = unsafe { self.cache.origin(disturbing.left_at) };
                // SAFETY: the same.
                let next = instruction.and_then(|last| unsafe { self.cache.behind(&last) });
                // Without a next one it leaves the unit.
                disturbing.again = Some(next.map_or(u64::MAX, |next| next.start));
                if disturbing.by == Disturbance::Pages {
                    self.close(closed & !page);
                }
            }
            return Next::Resume.into();
        }
        if va != tagged && WINDOW.contains(&va) {
            return Next::Resume.into();
        }
        self.end(Outcome::Fault { va: tagged, write }).into()
    }

    fn sys_read(&mut self, _: &mut Vcpu, _: SysReg) -> Option<u64> {
        None
    }

    fn sys_write(&mut self, _: &mut Vcpu, _: SysReg, _: u64) -> Option<Next> {
        None
    }

    fn maintain(&mut self, _: &mut Vcpu, word: u32, _: u64) -> Next {
        // Only those with op1 = 3 are for EL0.
        if word >> 16 & 7 == 3 {
            Next::Resume
        } else {
            self.end(Outcome::Undefined)
        }
    }

    fn synchronize(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Resume
    }

    fn wait(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Resume
    }

    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next {
        if self.limit.is_over() {
            return self.end(Outcome::Endless);
        }
        if let Some(disturbing) = &mut self.disturbed
            && std::mem::take(&mut disturbing.pending)
        {
            if let Disturbance::Interrupts(after) = &mut disturbing.by {
                *after += 1;
                disturbing.steps = Some(*after);
            }
            self.show(vcpu);
        }
        Next::Resume
    }

    fn call_others(&mut self) {
        self.others.iter().for_each(Interrupter::interrupt);
    }
}

impl Memory for Case<'_, '_> {
    fn read(&mut self, _: &Vcpu, tagged: u64, to: &mut [u8]) -> Result<(), u64> {
        let va = untagged(tagged);
        let outside = |at| tagged.wrapping_add(at - va);
        match &self.by_hand {
            Some(bytes) => to.copy_from_slice(&bytes[inside(va, to.len()).map_err(outside)?]),
            None => self.window.read(va, to).map_err(outside)?,
        }
        Ok(())
    }

    fn write(&mut self, _: &Vcpu, tagged: u64, from: &[u8]) -> Result<(), u64> {
        let va = untagged(tagged);
        let outside = |at| tagged.wrapping_add(at - va);
        match &mut self.by_hand {
            Some(bytes) => bytes[inside(va, from.len()).map_err(outside)?].copy_from_slice(from),
            None => self.window.write(va, from).map_err(outside)?,
        }
        Ok(())
    }

    fn exchange(
        &mut self,
        _: &Vcpu,
        tagged: u64,
        bytes: usize,
        old: u128,
        new: u128,
    ) -> Result<u128, Undone> {
        let va = untagged(tagged);
        let fault = |at| {
            Undone::Fault(Access {
                va: tagged.wrapping_add(at - va),
                write: true,
            })
        };
        let Some(memory) = &mut self.by_hand else {
            return self.window.exchange(va, bytes, old, new).map_err(fault);
        };
        // Nobody else has it.
        let at = &mut memory[inside(va, bytes).map_err(fault)?];
        let mut found = [0; 16];
        found[..bytes].copy_from_slice(at);
        if found == old.to_le_bytes() {
            at.copy_from_slice(&new.to_le_bytes()[..bytes]);
        }
        Ok(u128::from_le_bytes(found))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
    use std::thread;

    use a64_tests::CODE_AT;
    use runtime::{Hints, Peek, Reach};
    use state::{Cpu, Features};
    use unit::{Ctx, EntryPoint, MapId, Row, Unit};

    use super::*;
    use crate::guest::tests::{data, nowhere};
    use crate::small::Small;
    use crate::words::{add, b, ldr, ldrh, str, subs};

    struct Bench {
        tester: Tester<Small>,
        state: State,
        window: Box<[u8; WINDOW_BYTES]>,
        /// Tests may share a process, which has one window.
        _alone: MutexGuard<'static, ()>,
    }

    impl Bench {
        /// Every register has a value of its own.
        fn new() -> Bench {
            static ALONE: Mutex<()> = Mutex::new(());
            let alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
            let plan = Plan::new(Features::default());
            let count = |at: usize| 0x0101_0101_0101_0101 * (at as u64 + 1);
            Bench {
                tester: Tester::new(Small(plan.clone()), plan).unwrap(),
                state: State {
                    x: std::array::from_fn(count),
                    sp: 0x7000,
                    pc: CODE_AT,
                    nzcv: 0b1010 << 28,
                    v: std::array::from_fn(|at| u128::from(count(at)) << 64 | at as u128),
                    fpcr: 0b11 << 22,
                    fpsr: 1 << 27 | 1 << 4,
                },
                window: Box::new(std::array::from_fn(|at| at as u8)),
                _alone: alone,
            }
        }

        fn run(&mut self, words: &[u32]) -> Outcome {
            let mut memory = Window {
                at: WINDOW_AT,
                bytes: &mut self.window,
            };
            self.tester.run(words, &mut self.state, &mut memory)
        }
    }

    #[test]
    fn an_instruction_changes_its_register_and_the_pc_and_nothing_else() {
        let mut bench = Bench::new();
        let mut expected = bench.state;
        for _ in 0..3 {
            assert_eq!(bench.run(&[add(2, 1, 5)]), Outcome::Done);
            expected.x[2] = expected.x[1] + 5;
            expected.pc += 4;
            assert_eq!(bench.state, expected);
        }
    }

    #[test]
    fn other_words_at_the_same_address_are_other_instructions() {
        let mut bench = Bench::new();
        for immediate in 0..50 {
            (bench.state.x[0], bench.state.pc) = (0, CODE_AT);
            assert_eq!(bench.run(&[add(0, 0, immediate)]), Outcome::Done);
            assert_eq!(bench.state.x[0], u64::from(immediate));
        }
    }

    #[test]
    fn loads_and_stores_reach_the_window() {
        let mut bench = Bench::new();
        bench.state.x[1] = WINDOW_AT + 8;
        let words = [ldr(0, 1), add(1, 1, 3), str(0, 1), ldrh(9, 1)];
        assert_eq!(bench.run(&words), Outcome::Done);
        assert_eq!(
            bench.window[..20],
            [
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 8, 9, 10, 11, 12, 13, 14, 15, 19
            ]
        );
        assert_eq!(bench.state.x[9], 0x0908);
        assert_eq!(bench.state.pc, CODE_AT + 16);
    }

    #[test]
    fn an_access_outside_the_window_leaves_the_state_from_before_it() {
        let end = WINDOW_AT + WINDOW_BYTES as u64;
        let mut bench = Bench::new();
        // The last two are addresses for which x86 tells none.
        for (at, va) in [
            (end - 1, end),
            (end, end),
            (WINDOW_AT - 1, WINDOW_AT - 1),
            (1 << 63 | 5, 1 << 63 | 5),
            ((1 << 47) - 7, (1 << 47) - 7),
        ] {
            for (word, write) in [(ldr(0, 1), false), (str(0, 1), true), (ldrh(0, 1), false)] {
                (bench.state.x[1], bench.state.pc) = (at, CODE_AT);
                let mut expected = bench.state;
                let outcome = bench.run(&[add(2, 2, 1), word, add(2, 2, 1)]);
                assert_eq!(outcome, Outcome::Fault { va, write }, "{word:x} at {at:x}");
                expected.x[2] += 1;
                expected.pc += 4;
                assert_eq!(bench.state, expected);
            }
        }
    }

    #[test]
    fn a_rare_operation_works_on_the_registers_and_flags() {
        let mut bench = Bench::new();
        for (value, nzcv) in [
            (0, 0b0110 << 28),
            (1 << 63, 0b1010 << 28),
            (1, 0b0010 << 28),
        ] {
            (bench.state.x[1], bench.state.pc) = (value, CODE_AT);
            assert_eq!(bench.run(&[subs(0, 1), add(0, 0, 1)]), Outcome::Done);
            assert_eq!((bench.state.x[0], bench.state.nzcv), (value + 1, nzcv));
        }
    }

    #[test]
    fn only_an_undefined_word_of_the_case_is_undefined() {
        let mut bench = Bench::new();
        assert_eq!(bench.run(&[add(0, 0, 1), 0]), Outcome::Undefined);
        assert_eq!(bench.state.pc, CODE_AT + 4);
        bench.state.pc = CODE_AT;
        assert_eq!(bench.run(&[add(0, 0, 1)]), Outcome::Done);
        assert_eq!(bench.state.pc, CODE_AT + 4);
    }

    #[test]
    fn what_asks_the_level_above_ends_with_arms_syndrome() {
        let mut bench = Bench::new();
        for (word, outcome) in [
            (0xd400_0001 | 0x1234 << 5, Outcome::Exception(0x5600_1234)),
            (0xd420_0000 | 7 << 5, Outcome::Exception(0xf200_0007)),
            // There is nobody to ask at EL0.
            (0xd400_0002, Outcome::Undefined),
        ] {
            bench.state.pc = CODE_AT;
            let mut expected = bench.state;
            assert_eq!(bench.run(&[b(1), word]), outcome);
            expected.pc += 4;
            assert_eq!(bench.state, expected);
        }
    }

    #[test]
    fn a_branch_out_of_the_words_ends_the_run_where_it_goes() {
        let mut bench = Bench::new();
        for words in [-5000_i64, -1, 2, 7, 5000] {
            bench.state.pc = CODE_AT;
            assert_eq!(bench.run(&[b(1), b(words as i32 - 1)]), Outcome::Done);
            assert_eq!(bench.state.pc, CODE_AT.wrapping_add_signed(words * 4));
        }
    }

    #[test]
    fn words_may_stand_across_two_pages() {
        let mut bench = Bench::new();
        (bench.state.x[0], bench.state.pc) = (0, CODE_AT + PAGE - 8);
        assert_eq!(bench.run(&[add(0, 0, 1); 5]), Outcome::Done);
        assert_eq!((bench.state.x[0], bench.state.pc), (5, CODE_AT + PAGE + 12));
    }

    #[test]
    fn a_process_has_one_window() {
        let bench = Bench::new();
        let plan = Plan::new(Features::default());
        let second = Tester::new(Small(plan.clone()), plan);
        assert!(matches!(second, Err(Error::Taken(_))));
        drop(bench);
    }

    /// One unit for whatever there is: this code, which has no exit, and whose instruction must not be
    /// started again after its first byte.
    struct Stuck(&'static [u8]);

    impl Translate for Stuck {
        fn translate(
            &mut self,
            _: &[u32],
            entry: u32,
            _: Ctx,
            _: &Hints<'_>,
            _: &mut dyn Peek,
            out: &mut Unit,
        ) -> bool {
            out.code.extend(self.0);
            out.used.push(entry..entry + 1);
            out.entries.push(EntryPoint {
                word: entry,
                host: 0,
            });
            out.side.push(Row {
                host: 0,
                word: entry,
                len: 1,
                flags: FlagsAt::Saved,
                map: MapId::PLAN,
                commit: 1,
                enter: true,
            });
            true
        }

        fn operate(&mut self, _: u16, _: &mut Cpu, _: u32) {}

        fn access(&mut self, _: u16, _: &mut Vcpu, _: u32, _: &mut dyn Host) -> Result<(), Undone> {
            Ok(())
        }

        fn reach(&mut self, _: &Vcpu, _: u32) -> Option<Reach> {
            None
        }
    }

    const SHORT: Duration = Duration::from_millis(20);

    #[test]
    fn a_case_without_an_end_is_ended_and_the_next_one_runs() {
        let mut bench = Bench::new();
        bench.tester.limit = Limit::new(SHORT, bench.tester.thread.interrupter()).unwrap();
        for _ in 0..3 {
            bench.state.pc = CODE_AT;
            assert_eq!(bench.run(&[add(0, 0, 1), b(-1)]), Outcome::Endless);
            (bench.state.x[0], bench.state.pc) = (0, CODE_AT);
            assert_eq!(bench.run(&[add(0, 0, 1)]), Outcome::Done);
            assert_eq!((bench.state.x[0], bench.state.pc), (1, CODE_AT + 4));
        }
    }

    #[test]
    fn a_unit_that_never_ends_its_instruction_is_ended_too() {
        let bench = Bench::new();
        let Bench {
            tester,
            mut state,
            mut window,
            _alone,
        } = bench;
        drop(tester);
        // nop; jmp to itself
        let stuck = Stuck(&[0x90, 0xeb, 0xfe]);
        let plan = Plan::new(Features::default());
        let mut tester = Tester::with_limit(stuck, plan, SHORT).unwrap();
        let mut memory = Window {
            at: WINDOW_AT,
            bytes: &mut window,
        };
        let outcome = tester.run(&[add(0, 0, 1)], &mut state, &mut memory);
        assert_eq!(outcome, Outcome::Endless);
    }

    /// Room for few units, for two vCPUs.
    fn small_cache() -> (Code, Cache) {
        let (code, [user, kernel]) = Code::new(4096, 4096).unwrap();
        (code, Cache::new(user, kernel, 2, 16))
    }

    /// Runs `words`, with this in X1, as one of the vCPUs of `cache`. Each has its words at an address of
    /// its own, as they are in one space.
    fn run_beside(
        (code, cache): &(Code, Cache),
        number: usize,
        (thread, others): (&mut Thread, &[Interrupter]),
        (words, x1): (&[u32], u64),
        translator: &mut impl Translate,
    ) -> Outcome {
        let mut vcpu = Box::new(Vcpu::RESET);
        let at = CODE_AT + number as u64 * PAGE;
        (vcpu.cpu.pc, vcpu.cpu.x[1]) = (at, x1);
        let limit = Limit::new(LIMIT, thread.interrupter()).unwrap();
        let plan = Plan::new(Features::default());
        let mut case = Case {
            thread,
            window: &mut data(nowhere(), 4096),
            cache,
            by_hand: None,
            limit: &limit,
            others,
            interruptions: 0,
            interrupted: false,
            at,
            words,
            outcome: Outcome::Done,
            disturbed: None,
        };
        let mut runtime = Runtime::new(cache, code, &plan, number);
        let stopped = runtime.run(&mut vcpu, &mut case, translator);
        assert_eq!(stopped, Stopped::Left);
        case.outcome
    }

    fn small() -> Small {
        Small(Plan::new(Features::default()))
    }

    /// Each word is a unit, and together they are more than [`small_cache`] holds.
    const MANY: [u32; 200] = [b(1); 200];

    #[test]
    fn a_full_cache_is_emptied_while_another_vcpu_loops_inside_a_unit() {
        for _ in 0..5 {
            let shared = small_cache();
            let at = nowhere();
            let page = data(at, 4096);
            let (sender, receiver) = mpsc::channel();
            thread::scope(|scope| {
                let looping = scope.spawn(|| {
                    let mut thread = Thread::new(shared.0, &small().0).unwrap();
                    sender.send(thread.interrupter()).unwrap();
                    // Back: mov rax, [rsi]; jmp back. It ends when there is nothing to load any more. A
                    // loop through an exit would end by itself, as a dropped unit's links are cut.
                    let mut inside = Stuck(&[0x48, 0x8b, 0x06, 0xeb, 0xfb]);
                    let from = (&[0][..], at);
                    run_beside(&shared, 1, (&mut thread, &[]), from, &mut inside)
                });
                let others = [receiver.recv().unwrap()];
                let mut thread = Thread::new(shared.0, &small().0).unwrap();
                for _ in 0..5 {
                    let this = (&mut thread, &others[..]);
                    let outcome = run_beside(&shared, 0, this, (&MANY, 0), &mut small());
                    assert_eq!(outcome, Outcome::Done);
                }
                assert!(!looping.is_finished());
                drop(page);
                let fault = Outcome::Fault {
                    va: at,
                    write: false,
                };
                assert_eq!(looping.join().unwrap(), fault);
            });
        }
    }

    #[test]
    fn two_vcpus_that_empty_one_cache_again_and_again_both_get_on() {
        let shared = small_cache();
        let shared = &shared;
        let (senders, receivers): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
        thread::scope(|scope| {
            for (number, others) in receivers.into_iter().enumerate() {
                let to = senders[1 - number].clone();
                scope.spawn(move || {
                    let mut thread = Thread::new(shared.0, &small().0).unwrap();
                    to.send(thread.interrupter()).unwrap();
                    let others = [others.recv().unwrap()];
                    for _ in 0..30 {
                        let this = (&mut thread, &others[..]);
                        let outcome = run_beside(shared, number, this, (&MANY, 0), &mut small());
                        assert_eq!(outcome, Outcome::Done);
                    }
                });
            }
        });
    }
}
