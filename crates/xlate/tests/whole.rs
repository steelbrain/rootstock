//! What units count on and no maker promises (docs/interfaces/rules.md, rule 9): that a store or a load of 16, 32 or 64 bytes at any multiple of
//! 8 has each 8 bytes whole, over the end of a cache line or of a page too.
//!
//! One thread stores bytes that are all alike, other ones each time, and another looks for 8 of them that are not. So this says something
//! about the CPU, and nothing about the translator. `WHOLE_MS` is how long it looks at each of the 60 combinations, and of 56 more
//! with AVX-512, 15 if it doesn't say. On a CPU that is new to us give it 5000 and two cores (`taskset -c`), of each two kinds that it has, and two threads of one.
#![cfg(target_arch = "x86_64")]

use std::arch::asm;
use std::arch::x86_64::{
    __m128i, __m256i, __m512i, _mm_extract_epi64, _mm256_extracti128_si256, _mm512_set1_epi64,
    _mm512_storeu_si512,
};
use std::cell::UnsafeCell;
use std::env::var;
use std::hint::black_box;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

/// Three pages of 4 KiB.
#[repr(C, align(4096))]
struct Memory(UnsafeCell<[u8; 3 * 4096]>);
// SAFETY: only assembly touches it, and what one thread finds of another's stores is the question.
unsafe impl Sync for Memory {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    /// One access of 8 bytes.
    Eight,
    /// Two of 8.
    TwoOfEight,
    /// One of 16.
    Sixteen,
    /// One of 32.
    ThirtyTwo,
    /// One of 64.
    SixtyFour,
}

impl By {
    fn halves(self) -> usize {
        match self {
            By::Eight => 1,
            By::TwoOfEight | By::Sixteen => 2,
            By::ThirtyTwo => 4,
            By::SixtyFour => 8,
        }
    }
}

/// All bytes there = `byte`.
///
/// # Safety
/// The CPU has AVX2, or AVX-512 for 64 bytes, and as many bytes as `by` says are there.
#[target_feature(enable = "avx2")]
unsafe fn store(by: By, to: *mut u8, byte: u8) {
    let eight = u64::from(byte) * 0x0101_0101_0101_0101;
    let all: __m256i = std::arch::x86_64::_mm256_set1_epi64x(eight as i64);
    match by {
        // SAFETY: the caller has the memory.
        By::Eight => unsafe { asm!("mov [{}], {}", in(reg) to, in(reg) eight, options(nostack)) },
        // SAFETY: as above.
        By::TwoOfEight => unsafe {
            asm!("mov [{0}], {1}", "mov [{0} + 8], {1}", in(reg) to, in(reg) eight, options(nostack));
        },
        // SAFETY: as above.
        By::Sixteen => unsafe {
            asm!("vmovdqu [{}], {:x}", in(reg) to, in(ymm_reg) all, options(nostack));
        },
        // SAFETY: as above.
        By::ThirtyTwo => unsafe {
            asm!("vmovdqu [{}], {}", in(reg) to, in(ymm_reg) all, options(nostack));
        },
        // SAFETY: as above, and it has said that the CPU can.
        By::SixtyFour => unsafe { store_all(to, eight) },
    }
}

/// # Safety
/// The CPU has AVX-512, and 64 bytes are there.
#[target_feature(enable = "avx512f")]
unsafe fn store_all(to: *mut u8, eight: u64) {
    let all = _mm512_set1_epi64(eight as i64);
    // SAFETY: the caller has the memory.
    unsafe { asm!("vmovdqu64 [{}], {}", in(reg) to, in(zmm_reg) all, options(nostack)) };
}

/// # Safety
/// As for [`store_all`].
#[target_feature(enable = "avx512f")]
unsafe fn load_all(from: *const u8) -> [u64; 8] {
    let found: __m512i;
    // SAFETY: the caller has the memory.
    unsafe { asm!("vmovdqu64 {}, [{}]", out(zmm_reg) found, in(reg) from, options(nostack)) };
    let mut all = [0; 8];
    // SAFETY: that many bytes are there.
    unsafe { _mm512_storeu_si512(all.as_mut_ptr().cast(), found) };
    all
}

/// What is there, 8 bytes each, and after them what was given.
///
/// # Safety
/// As for [`store`].
#[target_feature(enable = "avx2")]
unsafe fn load(by: By, from: *const u8, or: [u64; 8]) -> [u64; 8] {
    let two = |of: __m128i| {
        [
            _mm_extract_epi64::<0>(of) as u64,
            _mm_extract_epi64::<1>(of) as u64,
        ]
    };
    let [mut a, mut b, c, d, rest @ ..] = or;
    let with = |[a, b, c, d]: [u64; 4]| {
        let [e, f, g, h] = rest;
        [a, b, c, d, e, f, g, h]
    };
    match by {
        By::Eight => {
            // SAFETY: the caller has the memory.
            unsafe { asm!("mov {}, [{}]", out(reg) a, in(reg) from, options(nostack)) };
            with([a, b, c, d])
        }
        By::TwoOfEight => {
            // SAFETY: as above.
            unsafe {
                asm!("mov {0}, [{2}]", "mov {1}, [{2} + 8]", out(reg) a, out(reg) b, in(reg) from, options(nostack));
            }
            with([a, b, c, d])
        }
        By::Sixteen => {
            let found: __m128i;
            // SAFETY: as above.
            unsafe { asm!("vmovdqu {}, [{}]", out(xmm_reg) found, in(reg) from, options(nostack)) };
            let [a, b] = two(found);
            with([a, b, c, d])
        }
        By::ThirtyTwo => {
            let found: __m256i;
            // SAFETY: as above.
            unsafe { asm!("vmovdqu {}, [{}]", out(ymm_reg) found, in(reg) from, options(nostack)) };
            let [a, b] = two(_mm256_extracti128_si256::<0>(found));
            let [c, d] = two(_mm256_extracti128_si256::<1>(found));
            with([a, b, c, d])
        }
        // SAFETY: as above, and it has said that the CPU can.
        By::SixtyFour => unsafe { load_all(from) },
    }
}

#[derive(Default, Debug)]
struct Found {
    loads: u64,
    /// Those that had something else than the one before.
    news: u64,
    /// 8 bytes of two stores.
    torn: u64,
}

/// Loads from there until it is time, while another thread stores there.
///
/// # Safety
/// The CPU has AVX2, or AVX-512 for 64 bytes.
#[target_feature(enable = "avx2")]
unsafe fn look(at: usize, stored: By, loaded: By, time: Duration) -> Found {
    let memory = Memory(UnsafeCell::new([0; 3 * 4096]));
    let (stop, together) = (AtomicBool::new(false), Barrier::new(2));
    let place = |memory: &Memory| memory.0.get().cast::<u8>().wrapping_add(at);
    let mut found = Found::default();
    thread::scope(|scope| {
        scope.spawn(|| {
            together.wait();
            let to = place(&memory);
            let mut byte = 0_u8;
            while !stop.load(Relaxed) {
                for _ in 0..1024 {
                    byte = byte.wrapping_add(1);
                    // SAFETY: the memory goes on for a page behind the last place.
                    unsafe { store(stored, to, byte) };
                }
            }
        });
        together.wait();
        let (from, end) = (place(&memory), Instant::now() + time);
        let halves = stored.halves().min(loaded.halves());
        let mut before = [0; 8];
        while Instant::now() < end {
            for _ in 0..4096 {
                // SAFETY: as above.
                let now = black_box(unsafe { load(loaded, from, before) });
                if now[..halves] != before[..halves] {
                    found.news += 1;
                    let is_torn = |half: &u64| *half != half.rotate_left(8);
                    found.torn += u64::from(now[..halves].iter().any(is_torn));
                }
                before = now;
            }
            found.loads += 4096;
        }
        stop.store(true, Relaxed);
    });
    found
}

#[test]
fn each_8_bytes_of_a_wide_access_are_whole() {
    if !is_x86_feature_detected!("avx2") {
        println!("no AVX2 here, and so no translation");
        return;
    }
    let told = var("WHOLE_MS").ok().and_then(|told| told.parse().ok());
    let time = Duration::from_millis(told.unwrap_or(15));
    let all = [By::TwoOfEight, By::Sixteen, By::ThirtyTwo, By::SixtyFour];
    let largest = is_x86_feature_detected!("avx512f");
    let mut wrong = 0;
    // From the start of a line; the last two go over the end of a page or begin 16 bytes before it.
    for at in [8, 16, 24, 40, 48, 56, 4096 - 16, 4096 - 8] {
        for stored in all {
            for loaded in all {
                if stored == By::TwoOfEight && loaded == By::TwoOfEight {
                    continue;
                }
                if !largest && (stored == By::SixtyFour || loaded == By::SixtyFour) {
                    continue;
                }
                // SAFETY: asked above.
                let found = unsafe { look(4096 + at, stored, loaded, time) };
                let is_wrong = found.torn != 0;
                wrong += u32::from(is_wrong);
                let said = if is_wrong { "WRONG" } else { "" };
                println!("at {at:4} by {stored:?}, seen by {loaded:?}: {found:?} {said}");
            }
        }
    }
    // An access that nothing promises to be whole shows whether halves would be seen at all. The threads may have to wait for a CPU.
    let began = Instant::now();
    loop {
        let mut torn = 0;
        for at in [60, 4096 - 4] {
            // SAFETY: asked above.
            let found = unsafe { look(4096 + at, By::Eight, By::Eight, time) };
            println!("at {at:4} by 8 bytes over an end: {found:?}, as it should be");
            torn += found.torn;
        }
        if torn != 0 {
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "the two threads never met"
        );
    }
    assert_eq!(wrong, 0, "stores of which a half was seen in part");
}
