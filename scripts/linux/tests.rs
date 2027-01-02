//! What the first process of the Linux that `build.sh` makes runs: without an argument it lists the tests, and with a name it runs that
//! one. Each asks something of the kernel or of the CPU whose right answer is known.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::io::{Read, Write, pipe};
use std::os::unix::fs::FileExt;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use std::{arch::asm, ptr, thread};

unsafe extern "C" {
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
    fn signal(number: c_int, handler: extern "C" fn(c_int)) -> *mut c_void;
    fn raise(number: c_int) -> c_int;
    fn pthread_sigmask(how: c_int, which: *const [u64; 16], before: *mut [u64; 16]) -> c_int;
    fn setitimer(which: c_int, to: *const [i64; 4], before: *mut [i64; 4]) -> c_int;
    fn mmap(
        at: *mut c_void,
        len: usize,
        may: c_int,
        how: c_int,
        file: c_int,
        from: i64,
    ) -> *mut c_void;
    fn mprotect(at: *mut c_void, len: usize, may: c_int) -> c_int;
    fn madvise(at: *mut c_void, len: usize, what: c_int) -> c_int;
    fn getauxval(what: u64) -> u64;
    fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
    fn ftruncate(file: c_int, len: i64) -> c_int;
    fn sched_setaffinity(of: c_int, len: usize, cpus: *const u64) -> c_int;
}

const TESTS: [(&str, fn()); 11] = [
    ("numbers", numbers),
    ("memory", memory),
    ("threads", threads),
    ("switches", switches),
    ("processes", processes),
    ("copies-on-write", copies_on_write),
    ("signals", signals),
    ("signals-anywhere", signals_anywhere),
    ("own-code", own_code),
    ("moved-code", moved_code),
    ("time", time),
];

fn main() -> ExitCode {
    let Some(name) = std::env::args().nth(1) else {
        TESTS.iter().for_each(|(name, _)| println!("{name}"));
        return ExitCode::SUCCESS;
    };
    // What `processes` starts.
    if name == "seven" {
        return ExitCode::from(7);
    }
    let Some((_, test)) = TESTS.iter().find(|test| test.0 == name) else {
        eprintln!("no test {name}");
        return ExitCode::FAILURE;
    };
    test();
    ExitCode::SUCCESS
}

fn numbers() {
    let sum: f64 = (1..=100_000)
        .map(|n| 1.0 / f64::from(n) / f64::from(n))
        .sum();
    assert!((sum - 1.644_924_066_9).abs() < 1e-9, "{sum}");
    let mut state = 1_u64;
    for _ in 0..1_000_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
    }
    let mut again = 1_u64;
    // The same by halves of the product.
    for _ in 0..1_000_000 {
        let (low, high) = (again & 0xffff_ffff, again >> 32);
        let (by_low, by_high) = (
            6_364_136_223_846_793_005 & 0xffff_ffff,
            6_364_136_223_846_793_005 >> 32,
        );
        let product = (low * by_low).wrapping_add(
            (low.wrapping_mul(by_high)
                .wrapping_add(high.wrapping_mul(by_low)))
                << 32,
        );
        again = product.wrapping_add(1_442_695_040_888_963_407);
    }
    assert_eq!(state, again);
}

fn memory() {
    for round in 1..=4_u8 {
        let mut bytes = vec![0_u8; 32 << 20];
        assert!(
            bytes.iter().all(|&byte| byte == 0),
            "new memory isn't empty"
        );
        for (at, byte) in bytes.iter_mut().enumerate().step_by(4096) {
            *byte = round.wrapping_add((at >> 12) as u8);
        }
        let is_kept = |(at, &byte): (usize, &u8)| byte == round.wrapping_add((at >> 12) as u8);
        assert!(bytes.iter().enumerate().step_by(4096).all(is_kept));
    }
}

fn threads() {
    let (count, sum) = (AtomicU64::new(0), Mutex::new(0_u64));
    thread::scope(|scope| {
        for n in 1..=8 {
            let (count, sum) = (&count, &sum);
            scope.spawn(move || {
                for _ in 0..20_000 {
                    count.fetch_add(1, Relaxed);
                    *sum.lock().unwrap() += n;
                }
            });
        }
    });
    assert_eq!(
        (count.into_inner(), sum.into_inner().unwrap()),
        (160_000, 36 * 20_000)
    );
}

fn switches() {
    let ((mut to_here, mut from_there), (mut to_there, mut from_here)) =
        (pipe().unwrap(), pipe().unwrap());
    let there = thread::spawn(move || {
        let mut byte = [0];
        while to_there.read(&mut byte).unwrap() == 1 {
            from_there.write_all(&[byte[0].wrapping_add(1)]).unwrap();
        }
    });
    for n in 0..5000_u32 {
        let mut byte = [n as u8];
        from_here.write_all(&byte).unwrap();
        to_here.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], (n as u8).wrapping_add(1));
    }
    drop(from_here);
    there.join().unwrap();
}

fn processes() {
    for _ in 0..50 {
        let status = Command::new("/proc/self/exe")
            .arg("seven")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(7));
    }
}

fn copies_on_write() {
    let mut bytes = vec![1_u8; 4 << 20];
    for round in 2..12 {
        // SAFETY: this process has one thread, and the child only writes to memory and ends.
        let child = unsafe { fork() };
        assert!(child >= 0, "no fork");
        bytes.fill(if child == 0 { 0 } else { round });
        let is_own = bytes
            .iter()
            .all(|&byte| byte == if child == 0 { 0 } else { round });
        if child == 0 {
            // SAFETY: it ends the child at once.
            unsafe { _exit(c_int::from(!is_own)) }
        }
        let mut status = -1;
        // SAFETY: `status` is what it fills in.
        assert_eq!(unsafe { waitpid(child, &raw mut status, 0) }, child);
        assert!(is_own && status == 0, "{status:#x}");
    }
}

static TAKEN: AtomicU64 = AtomicU64::new(0);

extern "C" fn take(_: c_int) {
    TAKEN.fetch_add(1, Relaxed);
}

fn signals() {
    const SIGUSR1: c_int = 10;
    // SAFETY: the handler only counts.
    unsafe { signal(SIGUSR1, take) };
    for n in 1..=10_000 {
        // SAFETY: it has a handler.
        assert_eq!(unsafe { raise(SIGUSR1) }, 0);
        assert_eq!(TAKEN.load(Relaxed), n);
    }
}

/// What a signal that comes anywhere must not change: sums that go by flags, by carries, by numbers alone in a register, and by lanes.
fn sums(seed: u64) -> [u64; 5] {
    let mut state = seed | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let text: Vec<u8> = (0..3000).map(|_| next() as u8).collect();
    let mut words = 0_u64;
    let (mut in_word, mut depth) = (false, 0_i32);
    for &byte in &text {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' if !in_word => {
                (in_word, words) = (true, words.wrapping_mul(31) + 1)
            }
            b'a'..=b'z' | b'A'..=b'Z' => words = words.wrapping_mul(33) ^ u64::from(byte | 32),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth > 0 => depth -= 1,
            b'0'..=b'9' => words = words.wrapping_mul(10).wrapping_add(u64::from(byte - b'0')),
            0..=32 => in_word = false,
            _ => words = words.rotate_left(u32::from(byte) & 31) ^ depth as u64,
        }
    }
    let mut wide = [seed as u128 | 1, 3, 5, 7];
    for n in 0..400_u128 {
        let [a, b, c, d] = wide;
        let (sum, carry) = a.overflowing_add(b.rotate_left(61));
        let (rest, borrow) = c.overflowing_sub(d ^ n);
        wide = [
            b.wrapping_mul(0x2545_f491_4f6c_dd1d),
            rest,
            sum ^ u128::from(borrow),
            d.wrapping_add(a) + u128::from(carry),
        ];
    }
    let carries = wide
        .iter()
        .fold(0, |all: u128, one| all.rotate_left(9) ^ one);
    let (mut one, mut two, mut small) = (1.0_f64, 0.5_f64, 1.0_f32);
    for n in 1..1500_u32 {
        let x = f64::from(n);
        one = one * 0.999 + (x * two).sqrt();
        two = if one > 1000.0 {
            one / x - 0.25
        } else {
            two.mul_add(1.5, 1.0 / x)
        };
        two = two.abs().min(1e6);
        small = (small * 1.25 + two as f32).max(x as f32 * 0.125) % 4096.0;
    }
    let numbers = one.to_bits() ^ two.to_bits().rotate_left(17) ^ u64::from(small.to_bits());
    let mut lanes = [0_u32; 64];
    for (at, row) in text.chunks_exact(64).enumerate() {
        for (lane, &byte) in lanes.iter_mut().zip(row) {
            *lane = (*lane).wrapping_mul(0x0100_0193) ^ (u32::from(byte) + at as u32);
        }
    }
    let lanes = lanes
        .iter()
        .fold(0_u64, |all, &one| all.rotate_left(7) ^ u64::from(one));
    let mut all: Vec<u64> = (0..300).map(|_| next()).collect();
    all.sort_unstable();
    let sorted = all.iter().fold(0_u64, |sum, one| sum.wrapping_mul(3) ^ one);
    [
        words,
        carries as u64 ^ (carries >> 64) as u64,
        numbers,
        lanes,
        sorted,
    ]
}

static CAME: AtomicU64 = AtomicU64::new(0);

/// Leaves another value in every register that it may, and in the flags.
extern "C" fn spoil(_: c_int) {
    CAME.fetch_add(1, Relaxed);
    // SAFETY: it names all that it changes. FPSR has only what has happened.
    unsafe {
        asm!(
            "mov x9, #-1", "msr fpsr, x9", "msr nzcv, x9",
            "movi v0.16b, #255", "mov v1.16b, v0.16b", "mov v2.16b, v0.16b", "mov v3.16b, v0.16b", "mov v4.16b, v0.16b",
            "mov v5.16b, v0.16b", "mov v6.16b, v0.16b", "mov v7.16b, v0.16b", "mov v16.16b, v0.16b", "mov v17.16b, v0.16b",
            "mov v18.16b, v0.16b", "mov v19.16b, v0.16b", "mov v20.16b, v0.16b", "mov v21.16b, v0.16b", "mov v22.16b, v0.16b",
            "mov v23.16b, v0.16b", "mov v24.16b, v0.16b", "mov v25.16b, v0.16b", "mov v26.16b, v0.16b", "mov v27.16b, v0.16b",
            "mov v28.16b, v0.16b", "mov v29.16b, v0.16b", "mov v30.16b, v0.16b", "mov v31.16b, v0.16b",
            "mov x0, x9", "mov x1, x9", "mov x2, x9", "mov x3, x9", "mov x4, x9", "mov x5, x9", "mov x6, x9", "mov x7, x9", "mov x8, x9",
            "mov x10, x9", "mov x11, x9", "mov x12, x9", "mov x13, x9", "mov x14, x9", "mov x15, x9", "mov x16, x9", "mov x17, x9",
            out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
            clobber_abi("C"),
        );
    }
}

/// A timer's signal comes at any instruction of a thread, and the kernel goes back to the middle of its code. By hand it can have how many
/// milliseconds it takes and how many microseconds there are from one signal to the next.
fn signals_anywhere() {
    const SIGALRM: c_int = 14;
    const BLOCK: c_int = 0;
    const UNBLOCK: c_int = 1;
    const ALARM: [u64; 16] = {
        let mut all = [0; 16];
        all[0] = 1 << (SIGALRM - 1);
        all
    };
    let asked = |at| {
        let asked = std::env::args().nth(at)?;
        asked.parse().ok()
    };
    let lasts = Duration::from_millis(asked(2).unwrap_or(500));
    let each = asked(3).unwrap_or(1000).cast_signed();
    let seeds = || (1..=16_u64).map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let alone: Vec<_> = seeds().map(sums).collect();
    // SAFETY: the handler changes its own registers and a counter, and the two times are seconds and microseconds.
    let is_set = unsafe {
        signal(SIGALRM, spoil);
        // A thread that only waits would get them all.
        pthread_sigmask(BLOCK, &ALARM, ptr::null_mut());
        setitimer(0, &[0, each, 0, each], ptr::null_mut())
    };
    assert_eq!(is_set, 0);
    let (begun, rounds) = (Instant::now(), AtomicU64::new(0));
    let wrong: Mutex<Vec<String>> = Mutex::default();
    thread::scope(|all| {
        for _ in 0..thread::available_parallelism().map_or(1, usize::from) {
            all.spawn(|| {
                // SAFETY: a set of signals has 128 bytes here.
                unsafe { pthread_sigmask(UNBLOCK, &ALARM, ptr::null_mut()) };
                while begun.elapsed() < lasts {
                    let round = rounds.fetch_add(1, Relaxed);
                    for (number, (seed, alone)) in seeds().zip(&alone).enumerate() {
                        let now = sums(seed);
                        if now != *alone {
                            let told = format!("round {round}, {number}: {now:x?} for {alone:x?}");
                            wrong.lock().unwrap().push(told);
                        }
                    }
                }
            });
        }
    });
    // SAFETY: as above; it ends the timer.
    unsafe { setitimer(0, &[0; 4], ptr::null_mut()) };
    println!(
        "{} rounds, {} signals",
        rounds.load(Relaxed),
        CAME.load(Relaxed)
    );
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} wrong: {}",
        wrong.len(),
        wrong[..wrong.len().min(20)].join("\n")
    );
}

/// Writes a function to the same place again and again, and calls it each time, as an engine for JavaScript does.
fn own_code() {
    const LEN: usize = 64 << 10;
    const READ: c_int = 1;
    const WRITE: c_int = 2;
    const EXECUTE: c_int = 4;
    const OF_ITS_OWN: c_int = 2;
    const OF_NO_FILE: c_int = 0x20;
    // SAFETY: new memory, wherever the kernel likes.
    let at = unsafe {
        mmap(
            ptr::null_mut(),
            LEN,
            READ | WRITE,
            OF_ITS_OWN | OF_NO_FILE,
            -1,
            0,
        )
    };
    assert_ne!(at.addr(), usize::MAX, "no memory");
    for n in 0..2000_u32 {
        // SAFETY: the memory is this function's own, and nobody runs it now.
        assert_eq!(unsafe { mprotect(at, LEN, READ | WRITE) }, 0);
        // MOVZ W0, #n; RET
        // SAFETY: it may be written, and is as long as that.
        unsafe {
            at.cast::<[u32; 2]>()
                .write_volatile([0x5280_0000 | n << 5, 0xd65f_03c0])
        };
        // SAFETY: as Arm's manual asks of who writes instructions.
        unsafe { asm!("dc cvau, {0}", "dsb ish", "ic ivau, {0}", "dsb ish", "isb", in(reg) at) };
        // SAFETY: as above.
        assert_eq!(unsafe { mprotect(at, LEN, READ | EXECUTE) }, 0);
        // SAFETY: that is what stands there.
        let code = unsafe { std::mem::transmute::<*mut c_void, extern "C" fn() -> u32>(at) };
        assert_eq!(code(), n);
    }
}

/// Runs a function while the pages that it loads from are taken away, and its own page is marked as not used for long, or goes to another frame with the
/// same words in it. A kernel that is short of memory does all of that to programs that run. Each load ends all the same, with what it always was.
fn moved_code() {
    const READ: c_int = 1;
    const WRITE: c_int = 2;
    const EXECUTE: c_int = 4;
    const SHARED: c_int = 1;
    const RIGHT_THERE: c_int = 0x10;
    const AWAY: c_int = 4;
    const COLD: c_int = 20;
    const SIZE_OF_PAGES: u64 = 6;
    /// As large as the largest page that a kernel may have.
    const PAGE: usize = 64 << 10;
    const PAGES: usize = 64;
    // SAFETY: a new file, without a name for others.
    let file = unsafe { memfd_create(c"moved".as_ptr(), 0) };
    // SAFETY: it is this function's own.
    assert!(
        file >= 0 && unsafe { ftruncate(file, ((PAGES + 2) * PAGE) as i64) } == 0,
        "no file"
    );
    let map = |at: *mut c_void, len: usize, may, how, from: usize| {
        // SAFETY: new memory, or in the place of what this function has mapped.
        let at = unsafe { mmap(at, len, may, how, file, from as i64) };
        assert_ne!(at.addr(), usize::MAX, "no memory");
        at
    };
    let data = map(ptr::null_mut(), PAGES * PAGE, READ | WRITE, SHARED, 0);
    let copies = map(
        ptr::null_mut(),
        2 * PAGE,
        READ | WRITE,
        SHARED,
        PAGES * PAGE,
    );
    for page in 0..PAGES {
        // SAFETY: it is within the file.
        unsafe {
            data.byte_add(page * PAGE)
                .cast::<u64>()
                .write(1 << (page % 32))
        };
    }
    // ADD X0, X0, X3; LDR X2, [X0]; ADD X1, X1, X2 for each page, then MOV X0, X1; RET.
    let mut words = [0x8b03_0000_u32, 0xf940_0002, 0x8b02_0021].repeat(PAGES);
    words.extend([0xaa01_03e0, 0xd65f_03c0]);
    for copy in 0..2 {
        // SAFETY: as above, and nobody runs it yet.
        unsafe {
            ptr::copy_nonoverlapping(
                words.as_ptr(),
                copies.byte_add(copy * PAGE).cast(),
                words.len(),
            )
        };
        for at in (0..words.len() * 4).step_by(16) {
            // SAFETY: as Arm's manual asks of who writes instructions.
            unsafe {
                asm!("dc cvau, {0}", "dsb ish", "ic ivau, {0}", "dsb ish", "isb", in(reg) copies.byte_add(copy * PAGE + at))
            };
        }
    }
    // Where the kernel is told of a page to mark: a bit for each frame, in words of 64. It takes the access flag off all that map the frame, with no `TLBI`.
    // SAFETY: it only reads what the kernel gave this process.
    let size = unsafe { getauxval(SIZE_OF_PAGES) } as usize;
    let frames = File::open("/proc/self/pagemap").unwrap();
    let marks = File::options()
        .read(true)
        .write(true)
        .open("/sys/kernel/mm/page_idle/bitmap")
        .unwrap();
    let cpus = thread::available_parallelism().unwrap().get().min(64);
    let on = |cpus: u64| {
        // SAFETY: it reads the one word.
        assert_eq!(unsafe { sched_setaffinity(0, 8, &cpus) }, 0, "no such CPU");
    };
    let marks = [0, 1].map(|copy| {
        let (mut entry, at) = ([0; 8], copies.addr() + copy * PAGE);
        frames
            .read_exact_at(&mut entry, (at / size * 8) as u64)
            .unwrap();
        let frame = u64::from_le_bytes(entry) & ((1 << 55) - 1);
        assert_ne!(frame, 0, "no frame");
        let (marks, bit, at) = (&marks, 1_u64 << (frame % 64), frame / 64 * 8);
        let mark = move || marks.write_all_at(&bit.to_le_bytes(), at).unwrap();
        let (mut is_marked, began) = ([0; 8], Instant::now());
        for cpu in (0..cpus).cycle() {
            assert!(began.elapsed() < Duration::from_secs(10), "no mark stays");
            // It marks none that waits for its place in the kernel's lists, and this ends that, on the CPU alone that it is called on. The page waits
            // on the one where it was written first, which this thread may have left since.
            on(1 << cpu);
            // SAFETY: the page stays as it is.
            assert_eq!(unsafe { madvise(copies, 2 * PAGE, COLD) }, 0);
            mark();
            marks.read_exact_at(&mut is_marked, at).unwrap();
            if u64::from_le_bytes(is_marked) & bit != 0 {
                break;
            }
        }
        mark
    });
    on(!0);
    let code = map(ptr::null_mut(), PAGE, READ | EXECUTE, SHARED, PAGES * PAGE);
    // SAFETY: that is what stands there, at any time but for what the kernel does within one call.
    let sum = unsafe {
        std::mem::transmute::<*mut c_void, extern "C" fn(usize, u64, u64, usize) -> u64>(code)
    };
    let (done, ends) = (AtomicU64::new(0), AtomicU64::new(0));
    let base = data.addr() - PAGE;
    thread::scope(|scope| {
        // One alone: another one that takes the fault of the page of code would free the first.
        scope.spawn(|| {
            while ends.load(Relaxed) == 0 {
                assert_eq!(sum(base, 0, 0, PAGE), 2 * u64::from(u32::MAX));
                done.fetch_add(1, Relaxed);
            }
        });
        let began = Instant::now();
        for round in 1_usize.. {
            // SAFETY: a file's pages stay in the file.
            assert_eq!(unsafe { madvise(data, PAGES * PAGE, AWAY) }, 0);
            if round % 16 == 0 {
                let from = (PAGES + round / 16 % 2) * PAGE;
                map(code, PAGE, READ | EXECUTE, SHARED | RIGHT_THERE, from);
            }
            marks[round / 16 % 2]();
            let (had, since) = (done.load(Relaxed), Instant::now());
            // The second one began behind the mark.
            while done.load(Relaxed) < had + 2 {
                if since.elapsed() > Duration::from_secs(10) {
                    eprintln!("it stands in round {round}, after {had} times");
                    std::process::exit(1);
                }
                std::hint::spin_loop();
            }
            if began.elapsed() > Duration::from_secs(1) {
                break;
            }
        }
        ends.store(1, Relaxed);
    });
}

fn time() {
    let mut last = Instant::now();
    for _ in 0..100_000 {
        let now = Instant::now();
        assert!(now >= last, "the clock went back");
        last = now;
    }
    for wait in [1, 5, 20].map(Duration::from_millis) {
        let began = Instant::now();
        thread::sleep(wait);
        assert!(began.elapsed() >= wait);
    }
}
