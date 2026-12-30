//! Several vCPUs in one process, which run the same translated code on the same memory.

use std::mem::take;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst, fence};

use by_hand::Translator;
use cache::{Cache, Key};
use run_user::{Code, Thread};
use runtime::{
    AfterFault, CodePage, Exception, Fault, Frame, Host, Left, Memory, Next, PAGE_WORDS, Runtime,
    Stopped, SysReg, Translate, Undone,
};
use state::{Cpu, Features, Plan, Vcpu};
use unit::{Ctx, SpaceId, Words};

pub(crate) const VCPUS: usize = 4;
pub(crate) const CODE_AT: u64 = 0x100_0000_0000;
const INT3: u8 = 0xcc;
const SPACE: SpaceId = SpaceId(0);

/// A vCPU that begins at one of the words.
pub(crate) fn starting_at(word: usize) -> Box<Vcpu> {
    let mut vcpu = Box::new(Vcpu::RESET);
    vcpu.cpu.pc = CODE_AT + 4 * word as u64;
    vcpu
}

/// What the vCPUs have in common: they run the same units.
pub(crate) struct Machine {
    words: Vec<u32>,
    code: Code,
    cache: Cache,
    pub(crate) plan: Plan,
    pub(crate) meanwhile: Meanwhile,
    /// How many stops vCPUs have come to.
    pub(crate) passed: AtomicUsize,
    /// How often vCPUs went into units.
    pub(crate) entered: AtomicUsize,
    /// How many atomic accesses were done by hand.
    pub(crate) by_hand: AtomicUsize,
    /// The store-exclusives that went the strict way.
    pub(crate) exchanged: Mutex<Vec<Exchanged>>,
    /// Where [`Meanwhile::Changes`] puts what.
    pub(crate) change: (u64, u64),
    /// How many store-exclusives failed as others had stored something.
    pub(crate) refused: AtomicUsize,
    /// Where the programs' memory is, for those that can leave it.
    pub(crate) memory: Range<u64>,
}

/// A store-exclusive as it was done by hand.
#[allow(
    dead_code,
    reason = "most tests that share this ask only how many there were"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Exchanged {
    /// The instruction, the address, and what it stored.
    pub(crate) place: (u64, u64, u128),
    /// The registers as it came. A loop may do the same store twice, and then they tell which of the two it was.
    pub(crate) x: [u64; 31],
}

/// What another vCPU has done to the unit when the interrupt of one comes.
#[allow(
    dead_code,
    reason = "most tests that share this have nobody do anything"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Meanwhile {
    Nothing,
    /// The page's units are dropped, the one that the vCPU is in too.
    Drops,
    /// Another one has stored something, and put back what the vCPU's pair is about. There is no interrupt.
    Changes,
    /// There is a stop where each way of a conditional branch begins, and no interrupt: the vCPU goes on one instruction at a time, and
    /// goes by the stops that it comes to.
    Stops,
    /// The same, but the other one has taken all stops away when the vCPU is at its first.
    StopsAndGoesBy,
    /// The same, but the interrupt comes at the first stop.
    InterruptsAtStop,
}

/// One vCPU's host.
struct Vm<'a> {
    machine: &'a Machine,
    thread: Thread,
    /// Host instructions until an interrupt. Without it there is none, and nothing is stepped.
    interrupt_in: Option<u64>,
    interrupted: bool,
    /// Whether there are stops.
    stops: bool,
    /// How many it has come to.
    passed: usize,
    is_strict: bool,
    /// Another one has stored something since this was last asked.
    is_changed: bool,
    /// What is to be true where the interrupt is taken.
    check: &'a dyn Fn(&Cpu),
}

#[expect(clippy::unwrap_used, reason = "a helper of the tests here")]
impl Machine {
    pub(crate) fn new(words: impl Into<Vec<u32>>) -> Machine {
        let (code, [user, kernel]) = Code::new(1 << 16, 1 << 16).unwrap();
        Machine {
            words: words.into(),
            code,
            cache: Cache::new(user, kernel, VCPUS, 1 << 10),
            plan: Plan::new(Features::default()),
            meanwhile: Meanwhile::Nothing,
            passed: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
            by_hand: AtomicUsize::new(0),
            exchanged: Mutex::default(),
            change: (0, 0),
            refused: AtomicUsize::new(0),
            memory: 0..u64::MAX,
        }
    }

    /// Runs until it goes past the last. Whether an interrupt came is the answer.
    pub(crate) fn run(
        &self,
        number: usize,
        vcpu: &mut Vcpu,
        interrupt_in: Option<u64>,
        check: &dyn Fn(&Cpu),
    ) -> bool {
        let mut translator = Translator::new(self.plan.clone());
        self.run_by(&mut translator, number, vcpu, interrupt_in, check)
    }

    /// The same with this translator.
    pub(crate) fn run_by(
        &self,
        translator: &mut impl Translate,
        number: usize,
        vcpu: &mut Vcpu,
        interrupt_in: Option<u64>,
        check: &dyn Fn(&Cpu),
    ) -> bool {
        let mut vm = Vm {
            machine: self,
            thread: Thread::new(self.code, &self.plan).unwrap(),
            interrupt_in,
            interrupted: false,
            stops: false,
            passed: 0,
            is_strict: false,
            is_changed: false,
            check,
        };
        let stopped = Runtime::new(&self.cache, &self.code, &self.plan, number)
            .run(vcpu, &mut vm, translator);
        assert_eq!(stopped, Stopped::Left);
        assert_eq!(vcpu.cpu.pc, self.end(), "it stopped at a word");
        self.passed.fetch_add(vm.passed, SeqCst);
        // Those that it hasn't come to.
        self.cache.go_by(&self.key(vcpu.private.ctx), &mut || ());
        vm.interrupted
    }

    /// The page, for code of this kind.
    fn key(&self, ctx: Ctx) -> Key {
        Key {
            frame: cache::frame(0, PAGE_WORDS),
            va_page: CODE_AT,
            ctx,
        }
    }

    pub(crate) fn end(&self) -> u64 {
        CODE_AT + 4 * self.words.len() as u64
    }
}

impl Host for Vm<'_> {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        let ctx = vcpu.private.ctx;
        self.machine.entered.fetch_add(1, SeqCst);
        // SAFETY: the caller's word, here and below. The programs reach nothing but a `Shared`.
        let mut enter = |frame: &mut Frame| unsafe { self.thread.enter(vcpu, frame) };
        let asked = frame.eflags & Frame::TRAP != 0;
        while let Some(left) = self.interrupt_in {
            if left == 0 && !asked {
                self.interrupt_in = None;
                match self.machine.meanwhile {
                    Meanwhile::Nothing => {}
                    Meanwhile::Changes => {
                        let (place, value) = self.machine.change;
                        // SAFETY: the test's own memory, at a multiple of 8, which nobody else reads now.
                        unsafe { (place as *mut u64).write_volatile(value) };
                        self.is_changed = true;
                        frame.eflags &= !Frame::TRAP;
                        break;
                    }
                    Meanwhile::Drops => {
                        self.machine.cache.drop_frame(0);
                    }
                    _ => {
                        let key = self.machine.key(ctx);
                        self.stops = self.machine.cache.stop_at_ways(
                            &key,
                            &self.machine.words,
                            [&Words::NONE; 2],
                            &mut || (),
                        );
                        self.interrupted = true;
                        break;
                    }
                }
                return Left::Interrupted;
            }
            self.interrupt_in = Some(left.saturating_sub(1));
            frame.eflags |= Frame::TRAP;
            let left = enter(frame);
            if left != Left::Interrupted || asked {
                return left;
            }
        }
        // One instruction at a time, as a stop is seen by that alone here.
        while self.stops {
            frame.eflags |= Frame::TRAP;
            let left = enter(frame);
            if left != Left::Interrupted {
                return left;
            }
            let at = frame.rip - 1;
            // SAFETY: the vCPU was there or before it, in the unit, which nobody has freed.
            if unsafe { (at as *const u8).read_volatile() } == INT3 {
                let how = self.machine.meanwhile;
                if how == Meanwhile::StopsAndGoesBy {
                    self.machine.cache.go_by(&self.machine.key(ctx), &mut || ());
                }
                // SAFETY: the same.
                assert!(unsafe { self.machine.cache.pass(at) }, "no stop of ours");
                self.passed += 1;
                frame.rip = at;
                if how == Meanwhile::InterruptsAtStop {
                    // The others go, as nothing else sees them.
                    self.machine.cache.go_by(&self.machine.key(ctx), &mut || ());
                    self.stops = false;
                    return Left::Interrupted;
                }
            }
            if asked {
                return Left::Interrupted;
            }
        }
        enter(frame)
    }

    fn empty_returns(&self, _: bool) -> u64 {
        self.thread.empty_returns()
    }

    fn space(&mut self, _: &Vcpu) -> SpaceId {
        SPACE
    }

    fn code_page(&mut self, _: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        if va == self.machine.end() {
            return Err(Fault(0));
        }
        Ok(CodePage {
            words: PAGE_WORDS,
            frame: 0,
        })
    }

    fn copy_code(
        &mut self,
        _: &Vcpu,
        _: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        to.fill(0);
        to[..self.machine.words.len()].copy_from_slice(&self.machine.words);
        Ok(())
    }

    fn exception(&mut self, _: &mut Vcpu, _: Exception) -> Next {
        Next::Leave
    }

    fn data_fault(&mut self, vcpu: &mut Vcpu, word: u32, va: u64, write: bool) -> AfterFault {
        println!(
            "fault at {va:#x}, write {write}, by {word:08x} at {:#x}, X {:x?}",
            vcpu.cpu.pc, vcpu.cpu.x
        );
        Next::Leave.into()
    }

    fn sys_read(&mut self, _: &mut Vcpu, _: SysReg) -> Option<u64> {
        None
    }

    fn sys_write(&mut self, _: &mut Vcpu, _: SysReg, _: u64) -> Option<Next> {
        None
    }

    fn maintain(&mut self, _: &mut Vcpu, _: u32, _: u64) -> Next {
        Next::Leave
    }

    fn synchronize(&mut self, _: &mut Vcpu, _: u32) -> Next {
        fence(SeqCst);
        Next::Resume
    }

    fn wait(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Leave
    }

    fn call_others(&mut self) {}

    fn interrupted(&mut self, vcpu: &mut Vcpu) -> Next {
        self.interrupted = true;
        (self.check)(&vcpu.cpu);
        Next::Resume
    }
}

impl Memory for Vm<'_> {
    fn read(&mut self, _: &Vcpu, va: u64, _: &mut [u8]) -> Result<(), u64> {
        Err(va)
    }

    fn write(&mut self, _: &Vcpu, va: u64, _: &[u8]) -> Result<(), u64> {
        Err(va)
    }

    /// The next exchange is that of a store-exclusive that doesn't go by the value alone.
    fn is_kept_alone(&mut self) -> bool {
        let is_alone = !take(&mut self.is_changed);
        self.is_strict = is_alone;
        if !is_alone {
            self.machine.refused.fetch_add(1, SeqCst);
        }
        is_alone
    }

    /// The programs' memory is the test's own, at the same address.
    fn exchange(
        &mut self,
        vcpu: &Vcpu,
        va: u64,
        bytes: usize,
        old: u128,
        new: u128,
    ) -> Result<u128, Undone> {
        self.machine.by_hand.fetch_add(1, SeqCst);
        let memory = &self.machine.memory;
        assert!(
            memory.contains(&va),
            "by hand at {va:#x}, outside {memory:x?}"
        );
        if take(&mut self.is_strict)
            && let Ok(mut exchanged) = self.machine.exchanged.lock()
        {
            exchanged.push(Exchanged {
                place: (vcpu.cpu.pc, va, new),
                x: vcpu.cpu.x,
            });
        }
        // SAFETY: the programs reach nothing but a `Shared`, whose size is a multiple of 16 bytes, as its place is. Those that could leave
        // it have its place in `memory`.
        Ok(unsafe { runtime::exchange(va as *mut u8, bytes, old, new) })
    }
}
