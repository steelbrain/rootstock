//! Running a static arm64 Linux program.

use std::arch::x86_64::_rdtsc;
use std::fmt;
use std::ops::Range;
use std::thread;
use std::time::{Duration, Instant};

use cache::Cache;
use cache::store::Kept;
use linux_user::{Ending, LoadError, Machine, Os, Outcome, PageSize, Process, Program};
use runtime::{
    Access, AfterFault, CodePage, Exception, Fault, Frame, Host, Left, Memory, Next, PAGE_WORDS,
    Runtime, Stopped, SysReg, Translate, Undone,
};
use state::{Plan, Vcpu};
use unit::{Ctx, SpaceId};

use crate::end::{End, SIGBUS, SIGILL, SIGSEGV, SIGTRAP};
use crate::guest::{Guest, Translated};
use crate::{Code, Error, Thread};

/// What programs are told that they may use, as AT_HWCAP and AT_HWCAP2 say it: with each bit, by
/// arm64 Linux's numbers, instructions that `xlate` has and that were compared with a real CPU's.
pub const HWCAP: [u64; 2] = [
    bits(&[
        0, 1, // FP and ASIMD
        3, 4, 5, 6, 7, // AES, PMULL, SHA1, SHA2 and CRC32
        8, // ATOMICS
        9, 10, // FPHP and ASIMDHP
        12, 13, 14, // ASIMDRDM, JSCVT and FCMA
        15, 26, // LRCPC and ILRCPC
        17, 20, 21, 23, // SHA3, ASIMDDP, SHA512 and ASIMDFHM
        27, // FLAGM
    ]),
    0,
];

const fn bits(numbers: &[u32]) -> u64 {
    let (mut all, mut n) = (0, 0);
    while n < numbers.len() {
        all |= 1 << numbers[n];
        n += 1;
    }
    all
}

/// Where a program's memory is, but for what its file puts elsewhere: 64 GiB where neither Linux nor
/// macOS puts anything of a process. Lower down, macOS keeps addresses for itself.
const ARENA: Range<u64> = 0x180_0000_0000..0x190_0000_0000;
const CODE: usize = 256 << 20;
const TABLES: usize = 4 << 20;
const TABLE_ENTRIES: u32 = 1 << 16;
/// There is one process, so one address space.
const SPACE: SpaceId = SpaceId(0);
const PAGE: u64 = PageSize::K16.bytes();
const _: () = assert!(PAGE == PAGE_WORDS as u64 * 4);

/// Why a program did not run to its end.
#[derive(Debug)]
pub enum RunError {
    /// This process could not make room for it.
    Host(Error),
    /// Its file can't be loaded.
    Load(LoadError),
    /// The translator's units don't run.
    Stopped(Stopped),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Host(error) => error.fmt(f),
            RunError::Load(error) => error.fmt(f),
            RunError::Stopped(stopped) => {
                write!(f, "the translated code does not run: {stopped:?}")
            }
        }
    }
}

impl std::error::Error for RunError {}

impl From<Error> for RunError {
    fn from(error: Error) -> RunError {
        RunError::Host(error)
    }
}

/// Runs a program to its end.
///
/// `plan` is the one `translator` keeps to. `hwcap` is AT_HWCAP and
/// AT_HWCAP2: what it can translate. `kept` is where units of earlier runs are, if any are kept. A
/// process runs one program at a time, as the addresses are fixed.
///
/// # Errors
/// The program does not start, or its translation does not run.
pub fn run(
    program: &Program<'_>,
    hwcap: [u64; 2],
    os: &mut impl Os,
    translator: &mut impl Translate,
    plan: &Plan,
    kept: Option<&Kept<'_>>,
) -> Result<End, RunError> {
    run_then(program, hwcap, os, translator, plan, kept, |_| ()).map(|(end, ())| end)
}

/// [`run`], and then a look at the units it made.
///
/// # Errors
/// As [`run`].
pub fn run_then<T>(
    program: &Program<'_>,
    hwcap: [u64; 2],
    os: &mut impl Os,
    translator: &mut impl Translate,
    plan: &Plan,
    kept: Option<&Kept<'_>>,
    then: impl FnOnce(&Cache) -> T,
) -> Result<(End, T), RunError> {
    let (code, [user, kernel]) = Code::new(CODE, TABLES)?;
    let cache = Cache::new(user, kernel, 1, TABLE_ENTRIES);
    let mut memory = Translated {
        guest: Guest::new(ARENA)?,
        cache: &cache,
    };
    let machine = Machine {
        page: PageSize::K16,
        arena: ARENA,
        hwcap: hwcap[0],
        hwcap2: hwcap[1],
    };
    let (process, start) =
        Process::load(&machine, program, &mut memory, os).map_err(RunError::Load)?;
    let mut vcpu = Box::new(Vcpu::RESET);
    (vcpu.cpu.pc, vcpu.cpu.sp) = (start.pc, start.sp);
    // As arm64 Linux has it: tags on, and a counter, which is the time stamp counter here.
    vcpu.shown.cntvct_mul = 1 << 32;
    vcpu.private.ctx = Ctx::TBI;
    let mut running = Running {
        thread: Thread::new(code, plan)?,
        memory,
        process,
        os,
        end: None,
    };
    let mut runtime = Runtime::new(&cache, &code, plan, 0);
    if let Some(kept) = kept {
        runtime = runtime.keeping(kept);
    }
    let stopped = runtime.run(&mut vcpu, &mut running, translator);
    if let Some(kept) = kept {
        // A batch that is not taken costs the next run time, and no more.
        kept.save();
    }
    match (stopped, running.end) {
        (Stopped::Left, Some(end)) => Ok((end, then(&cache))),
        (stopped, _) => Err(RunError::Stopped(stopped)),
    }
}

/// The kernel and the CPU around the program.
struct Running<'a, O> {
    thread: Thread,
    memory: Translated<'a>,
    process: Process,
    os: &'a mut O,
    end: Option<End>,
}

impl<O> Running<'_, O> {
    fn signal(&mut self, vcpu: &Vcpu, number: u8, va: Option<u64>) -> Next {
        let pc = vcpu.cpu.pc;
        self.end = Some(End::Signal {
            number,
            pc,
            va,
            undefined: None,
        });
        Next::Leave
    }
}

/// The system registers a program may read that are no field of the vCPU.
const CTR_EL0: SysReg = SysReg(0xd801);
const CNTFRQ_EL0: SysReg = SysReg(0xdf00);

/// Lines of 64 bytes. New code needs `ic` (DIC is 0), but no `dc` (IDC is 1).
const CACHES: u64 = 1 << 31 | 1 << 28 | 4 << 24 | 4 << 20 | 4 << 16 | 3 << 14 | 4;

/// `ic ivau`, but for its register.
const IC_IVAU: u32 = 0xd50b_7520;

fn counter() -> u64 {
    // SAFETY: every x86-64 CPU has it, and Linux and macOS let programs use it.
    unsafe { _rdtsc() }
}

/// How often the time stamp counter counts in a second.
fn frequency() -> u64 {
    let (start, before) = (Instant::now(), counter());
    thread::sleep(Duration::from_millis(20));
    let (count, time) = (counter() - before, start.elapsed());
    (u128::from(count) * 1_000_000_000 / time.as_nanos().max(1)) as u64
}

impl<O: Os> Host for Running<'_, O> {
    unsafe fn enter(&mut self, vcpu: &mut Vcpu, frame: &mut Frame) -> Left {
        // SAFETY: the caller's word. A wild access of the program can hit this process's own memory,
        // whose addresses it has no way to know: this is a test host, and no sandbox.
        unsafe { self.thread.enter(vcpu, frame) }
    }

    fn empty_returns(&self, _: bool) -> u64 {
        self.thread.empty_returns()
    }

    fn space(&mut self, _: &Vcpu) -> SpaceId {
        SPACE
    }

    fn code_page(&mut self, _: &Vcpu, va: u64) -> Result<CodePage, Fault> {
        let page = va & !(PAGE - 1);
        self.memory.guest.may_run(page).map_err(|_| Fault(0))?;
        Ok(CodePage {
            words: PAGE_WORDS,
            frame: page,
        })
    }

    fn copy_code(
        &mut self,
        _: &Vcpu,
        page: &CodePage,
        to: &mut [u32; PAGE_WORDS],
    ) -> Result<(), Fault> {
        let copied = self.memory.guest.code(page.frame, to);
        copied.map_err(|_| Fault(0))
    }

    fn word(&mut self, vcpu: &Vcpu, frame: u64) -> Option<u32> {
        let pc = vcpu.cpu.pc;
        let mut word = [0; 4];
        let is_there = pc & !(PAGE - 1) == frame && self.memory.guest.may_run(frame).is_ok();
        (is_there && self.memory.guest.read(pc, &mut word).is_ok())
            .then(|| u32::from_le_bytes(word))
    }

    fn peek(&mut self, _: &Vcpu, va: u64, to: &mut [u8]) -> bool {
        self.memory.guest.read(va, to).is_ok()
    }

    fn exception(&mut self, vcpu: &mut Vcpu, exception: Exception) -> Next {
        let (number, va) = match exception {
            Exception::Svc(_) => {
                let x = &mut vcpu.cpu.x;
                let arguments = [x[0], x[1], x[2], x[3], x[4], x[5]];
                let outcome = self
                    .process
                    .call(&mut self.memory, self.os, x[8], arguments);
                match outcome {
                    Outcome::Return(value) => {
                        x[0] = value;
                        return Next::Resume;
                    }
                    Outcome::Ended(Ending::Status(status)) => {
                        self.end = Some(End::Status(status));
                        return Next::Leave;
                    }
                    Outcome::Ended(Ending::Signal(number)) => (number, None),
                }
            }
            Exception::Brk(_) | Exception::Stepped(_) | Exception::Breakpoint => (SIGTRAP, None),
            Exception::Undefined(word) => {
                self.end = Some(End::Signal {
                    number: SIGILL,
                    pc: vcpu.cpu.pc,
                    va: None,
                    undefined: Some(word),
                });
                return Next::Leave;
            }
            Exception::Hvc(_) | Exception::Eret | Exception::FloatTrapped => (SIGILL, None),
            Exception::Fetch(_) => (SIGSEGV, Some(vcpu.cpu.pc)),
            Exception::Misaligned => (SIGBUS, Some(vcpu.cpu.pc)),
            Exception::Unaligned(access) => (SIGBUS, Some(access.va)),
        };
        self.signal(vcpu, number, va)
    }

    /// The pages have the guest's own rights, so what the CPU refuses, arm64 Linux refuses too.
    fn data_fault(&mut self, vcpu: &mut Vcpu, _: u32, va: u64, _: bool) -> AfterFault {
        self.signal(vcpu, SIGSEGV, Some(va)).into()
    }

    fn sys_read(&mut self, _: &mut Vcpu, register: SysReg) -> Option<u64> {
        match register {
            CTR_EL0 => Some(CACHES),
            CNTFRQ_EL0 => Some(frequency()),
            _ => None,
        }
    }

    fn sys_write(&mut self, _: &mut Vcpu, _: SysReg, _: u64) -> Option<Next> {
        None
    }

    fn maintain(&mut self, vcpu: &mut Vcpu, word: u32, value: u64) -> Next {
        if word & !31 == IC_IVAU {
            // The runtime lets go of what this drops before it enters code again.
            let _ = self.memory.cache.drop_frame(value & !(PAGE - 1));
        } else if word >> 16 & 7 != 3 {
            // Only those with op1 = 3 are for programs.
            return self.signal(vcpu, SIGILL, None);
        }
        Next::Resume
    }

    fn synchronize(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Resume
    }

    fn wait(&mut self, _: &mut Vcpu, _: u32) -> Next {
        Next::Resume
    }

    fn interrupted(&mut self, _: &mut Vcpu) -> Next {
        Next::Resume
    }

    /// A program has one thread.
    fn call_others(&mut self) {}
}

impl<O: Os> Memory for Running<'_, O> {
    fn read(&mut self, _: &Vcpu, va: u64, to: &mut [u8]) -> Result<(), u64> {
        self.memory.guest.read(va, to)
    }

    fn write(&mut self, _: &Vcpu, va: u64, from: &[u8]) -> Result<(), u64> {
        self.memory.guest.write(va, from)
    }

    fn exchange(
        &mut self,
        _: &Vcpu,
        va: u64,
        bytes: usize,
        old: u128,
        new: u128,
    ) -> Result<u128, Undone> {
        let exchanged = self.memory.guest.exchange(va, bytes, old, new);
        exchanged.map_err(|va| Undone::Fault(Access { va, write: true }))
    }
}
