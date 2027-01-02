//! Whether units of real code have every register where their rows say (`a64_tests::places`).
//!
//! `CODE=FILE[:FILE...] [EVERY=n] cargo test --release -p xlate --test places -- --ignored --nocapture` translates
//! whatever is in the files, page by page, and runs nothing of it: programs as they are, or a system's libraries.

use std::sync::atomic::{AtomicU64, Ordering};

use a64::{Flow, Inst, decode};
use a64_tests::places::wrong;
use runtime::NoPeek;
use state::{Features, Plan};
use unit::{Ctx, Unit};
use xlate::{Request, translate};

/// The words of 16 KiB.
const PAGE: usize = 4096;

/// Whether a unit may begin at `at`: at a function, behind a call, or behind what never goes on.
fn begins(words: &[u32], at: usize) -> bool {
    let Some(before) = at.checked_sub(1) else {
        return true;
    };
    matches!(
        decode(words[before]).flow(),
        Flow::Call(_) | Flow::CallReg | Flow::Ret | Flow::JumpReg | Flow::Jump(_)
    )
}

/// Whether most of it is code. Other data has words that are no instruction.
fn is_code(words: &[u32]) -> bool {
    let known = |word: &&u32| !matches!(decode(**word), Inst::Undefined(_));
    words.iter().filter(known).count() * 10 > words.len() * 9
        && words.iter().any(|&word| decode(word).flow() == Flow::Ret)
}

#[test]
#[ignore = "reads the files that CODE names"]
fn every_unit_of_a_file_has_its_registers_where_it_says() {
    let files = std::env::var("CODE").unwrap();
    let every: usize = std::env::var("EVERY").map_or(1, |every| every.parse().unwrap());
    let all = Features::AVX512.with(Features::GFNI).with(Features::SHA);
    let plans = [Plan::new(Features::default()), Plan::for_macos(all)];
    let [units, bad] = [0, 0].map(AtomicU64::new);
    for file in files.split(':') {
        let bytes = std::fs::read(file).unwrap();
        let (words, _) = bytes.as_chunks();
        let words: Vec<u32> = words.iter().copied().map(u32::from_le_bytes).collect();
        let pages: Vec<_> = words.chunks(PAGE).enumerate().step_by(every).collect();
        let threads = std::thread::available_parallelism().unwrap().get();
        std::thread::scope(|scope| {
            for pages in pages.chunks(pages.len() / threads + 1) {
                scope.spawn(|| {
                    for &(number, words) in pages.iter().filter(|(_, words)| is_code(words)) {
                        for entry in (0..words.len()).filter(|&at| begins(words, at)) {
                            // Programs, and a kernel, whose accesses with a program's rights need more.
                            let (ctx, plan) = match entry % 3 {
                                0 => (Ctx(0), &plans[0]),
                                1 => (Ctx::TBI, &plans[1]),
                                _ => (Ctx::EL1, &plans[1]),
                            };
                            let request = Request {
                                words,
                                entry: entry as u32,
                                ctx,
                                tagged: &[],
                                ends: &unit::Words::NONE,
                                splits: &unit::Words::NONE,
                                plan,
                                limit: 512,
                            };
                            let mut unit = Unit::default();
                            translate(&request, &mut NoPeek, &mut unit);
                            units.fetch_add(1, Ordering::Relaxed);
                            let wrong = wrong(&unit, words, &plan.map);
                            let Some(first) = wrong.first() else { continue };
                            if bad.fetch_add(1, Ordering::Relaxed) < 40 {
                                println!(
                                    "{file}, page {number}, from word {entry}, {ctx:?}: {first}, and {} more",
                                    wrong.len() - 1
                                );
                            }
                        }
                    }
                });
            }
        });
    }
    let [units, bad] = [units, bad].map(AtomicU64::into_inner);
    println!("{units} units, {bad} wrong");
    assert!(units != 0 && bad == 0);
}
