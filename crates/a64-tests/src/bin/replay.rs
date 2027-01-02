//! Holds the CPU it runs on to the recordings: a guest's, or a real one of another make.
//!
//! ```sh
//! cargo build --release -p a64-tests --bin replay --target aarch64-unknown-linux-musl
//! replay [EVERY [FIRST]]
//! replay code EVERY FIRST PER_LINE FILE...
//! ```
//!
//! It is one file that needs nothing of the system it runs on, which is Linux or macOS on ARM. In a guest it
//! tests what no test of the translator alone does: the machine's own page tables, and a system that
//! interrupts and takes pages away. Each case's window loses its rights and gets them back first, so its
//! first access finds no translation.
//!
//! With `code` it runs the code in files as `found` says, of every EVERYth page from FIRST on, and
//! writes a hash of what came out for each PER_LINE pages: for a comparison with another machine. With
//! PER_LINE 0 it writes one for each stop.
//!
//! One in EVERY of the forms and blocks is run, from the number FIRST on, and all other cases. It ends with
//! 0 if all was right but for what `docs/differences.md`, section 6, says.

use std::error::Error;
use std::process::ExitCode;

#[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
fn main() -> Result<ExitCode, Box<dyn Error>> {
    use std::env;

    use a64_tests::answers::{Group, recording};
    use a64_tests::block::{Kind, Maker};
    use a64_tests::chip::Chip;
    use a64_tests::compare::{ACCEPTED, compare, compare_blocks};
    use a64_tests::forms;
    use a64_tests::table::Table;

    if env::args().nth(1).is_some_and(|what| what == "code") {
        return code(&env::args().skip(2).collect::<Vec<_>>());
    }
    let mut numbers = env::args().skip(1).map(|number| number.parse::<u32>());
    let every = numbers.next().transpose()?.unwrap_or(1).max(1);
    let first = numbers.next().transpose()?.unwrap_or(0);
    let table: &'static Table = Box::leak(Box::new(Table::new()));
    let mut chip = Chip::new()?;
    chip.cold = true;
    let mut wrong = 0;
    for group in Group::ALL {
        let (mut cases, mut unknown) = (0, 0);
        for score in compare(&mut chip, recording(group), table, |_| true)? {
            (cases, unknown) = (cases + score.cases, unknown + score.unknown);
            let accepted = ACCEPTED.iter().find(|(name, _)| *name == score.name);
            if score.wrong > accepted.map_or(0, |(_, cases)| *cases) {
                wrong += score.wrong;
                let example = score.example.unwrap_or_default();
                println!("WRONG {}: {}\n{example}", score.name, score.wrong);
            }
        }
        println!("{group:?}: {cases} cases, {unknown} unknown");
        let (mut cases, mut unknown, mut nearly) = (0, 0, 0);
        for score in forms::compare(&mut chip, table, group, first, every)? {
            (cases, unknown) = (cases + score.forms, unknown + score.unknown);
            nearly += score.nearly;
            wrong += score.wrong.len();
            if let Some(example) = score.example {
                println!("WRONG {} {:?}\n{example}", score.name, score.wrong);
            }
        }
        println!("{group:?}: {cases} forms, {unknown} unknown, {nearly} nearly");
    }
    let maker = Maker::new(table);
    for kind in Kind::ALL {
        let blocks = (first..kind.blocks()).step_by(every as usize);
        let score = compare_blocks(&mut chip, &maker, kind, blocks)?;
        println!(
            "{kind:?}: {} blocks, {} unknown",
            score.blocks, score.unknown
        );
        score
            .examples
            .iter()
            .for_each(|text| println!("WRONG {text}"));
        wrong += score.wrong;
    }
    println!("replay: {wrong} wrong");
    Ok(if wrong == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
fn code(arguments: &[String]) -> Result<ExitCode, Box<dyn Error>> {
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    use a64_tests::case::Hash;
    use a64_tests::chip::Chip;
    use a64_tests::found::{PAGE, Pages};

    let [every, first, per_line, files @ ..] = arguments else {
        return Err("replay code EVERY FIRST PER_LINE FILE...".into());
    };
    let [every, first, per_line]: [u64; 3] = [every.parse()?, first.parse()?, per_line.parse()?];
    let mut pages = Pages::new(Chip::new()?);
    let mut bytes = vec![0; PAGE];
    for (number, path) in files.iter().enumerate() {
        let file = File::open(path)?;
        let count = file.metadata()?.len() / PAGE as u64;
        let (mut line, mut done, mut from) = (Hash(0), 0, first);
        for page in (first..count).step_by(every.max(1) as usize) {
            file.read_exact_at(&mut bytes, page * PAGE as u64)?;
            let mut tell = |start: usize, at: u64, hash: u64| {
                if per_line == 0 {
                    println!("{number} {page} {start} {at:#x}: {hash:016x}");
                }
            };
            let Some(hash) = pages.run(&bytes, page, &mut tell) else {
                continue;
            };
            line.add(hash);
            done += 1;
            if done == per_line {
                println!("{number} {from} to {page}: {:016x}", line.0);
                (line, done, from) = (Hash(0), 0, page + 1);
            }
        }
        if done != 0 {
            println!("{number} {from} to the end: {:016x}", line.0);
        }
    }
    println!("replay: {}", pages.told());
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64")))]
fn main() -> Result<ExitCode, Box<dyn Error>> {
    Err("this runs on an ARM CPU only".into())
}
