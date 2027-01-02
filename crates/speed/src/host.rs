//! The yardstick. Each run is a process of its own, and the two sides take turns, so that both meet the
//! same noise; of each side the best of its runs counts.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use by_hand::Translator;
use cache::Cache;
use linux_user::{Program, StdOs};
use run_user::{End, HWCAP, features, run_then};
use runtime::{Hints, Host, Peek, Reach, Translate, Undone};
use speed::{PROGRAMS, ROOM, Room};
use state::{Cpu, Plan, Vcpu};
use unit::{Ctx, Row, Unit};

use crate::cost;
use crate::count::{CYCLES, Counter, INSTRUCTIONS, least, times};
use crate::{counted, hot, loads, vm};

/// Runs of each side.
const TURNS: u32 = 7;

pub(crate) fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let done = match arguments.as_slice() {
        ["--native", name] => native(name),
        ["--translated", file, name] => {
            translated(file, &[file, name], &[], |_| ()).map(|(run, ..)| run.print())
        }
        ["--loads", directory, list, "--hot", name] => {
            loads::hot(directory, list, name, hot::UNITS)
        }
        ["--loads", directory, list, "--hot", name, units] => units
            .parse()
            .map_err(|_| format!("{units} is no number of units"))
            .and_then(|units| loads::hot(directory, list, name, units)),
        ["--loads", directory, list, "--branches", name] => loads::branches(directory, list, name),
        ["--loads", directory, list, "--cost", names @ ..] => loads::cost(directory, list, names),
        ["--loads", directory, list, "--cost-of", name] => loads::cost_of(directory, list, name),
        ["--loads", directory, list, run_user, names @ ..] => {
            loads::compare(directory, list, run_user, names)
        }
        [file, "--cost", names @ ..] => {
            let wanted = |name: &&str| names.is_empty() || names.contains(name);
            let programs = PROGRAMS.iter().map(|program| program.name);
            cost::compare(&["--cost-of", file], programs.filter(wanted))
        }
        ["--cost-of", file, name] => cost::of(file, &[file, name], &[]),
        [file, "--hot", name] => hot::show(
            file,
            &[file, name],
            &[],
            200_003,
            hot::UNITS,
            &BTreeMap::new(),
            Path::new("/dev/null"),
        ),
        [file, "--vm", names @ ..] => vm::compare(file, names),
        [file, "--where", small, "--whole", lines, data, names @ ..] => {
            vm::account_whole(file, small, [lines, data], names)
        }
        [file, "--where", small, names @ ..] => names
            .iter()
            .try_for_each(|name| vm::account(file, small, name)),
        [file, "--whole", small, "--one-file", lines, data] => {
            vm::one_file(file, small, lines, data)
        }
        [file, "--whole", small, "--rounds", lines, data, names @ ..] => {
            vm::rounds(file, small, [lines, data], names)
        }
        [file, "--whole", small, "--memory", lines, data, names @ ..] => {
            counted::whole(&counted::MEMORY, file, small, [lines, data], names)
        }
        [
            file,
            "--whole",
            small,
            "--branches",
            lines,
            data,
            names @ ..,
        ] => counted::whole(&counted::BRANCHES, file, small, [lines, data], names),
        [file, "--whole", small, "--slots", lines, data, names @ ..] => {
            counted::whole(&counted::SLOTS, file, small, [lines, data], names)
        }
        [file, "--whole", small, lines, data, names @ ..] => {
            vm::whole(file, small, [lines, data], names)
        }
        [file, "--kernel", small, names @ ..] => vm::kernels(file, small, names),
        [file, names @ ..] => compare(file, names),
        [] => Err("usage: speed ARM_FILE [--cost | --hot | --vm] [NAME...]".to_owned()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("speed: {error}");
            ExitCode::FAILURE
        }
    }
}

// ---------------------------------------------------------------------- one run

/// What one run took. Counts are 0 where the system gives none.
#[derive(Clone, Copy, Default)]
pub(crate) struct Run {
    pub(crate) nanoseconds: u64,
    cycles: u64,
    instructions: u64,
    /// Of the translator: its time once it is warm, the ARM instructions it got, and the bytes it made.
    translating: u64,
    words: u64,
    bytes: u64,
}

impl Run {
    /// A line for [`Run::parse`].
    fn print(&self) {
        let Run {
            nanoseconds,
            cycles,
            instructions,
            translating,
            words,
            bytes,
        } = self;
        println!("{nanoseconds} {cycles} {instructions} {translating} {words} {bytes}");
    }

    fn parse(line: &str) -> Option<Run> {
        let mut numbers = line.split(' ').map(|number| number.parse().ok());
        let mut next = || numbers.next().flatten();
        Some(Run {
            nanoseconds: next()?,
            cycles: next()?,
            instructions: next()?,
            translating: next()?,
            words: next()?,
            bytes: next()?,
        })
    }

    /// The least of each.
    fn best(self, other: Run) -> Run {
        Run {
            nanoseconds: self.nanoseconds.min(other.nanoseconds),
            cycles: least(self.cycles, other.cycles),
            instructions: least(self.instructions, other.instructions),
            translating: self.translating.min(other.translating),
            ..self
        }
    }
}

fn measured<T>(work: impl FnOnce() -> T) -> (Run, T) {
    let counters = [CYCLES, INSTRUCTIONS].map(Counter::new);
    let start = Instant::now();
    let result = work();
    let nanoseconds = start.elapsed().as_nanos() as u64;
    let [cycles, instructions] = counters.map(|counter| counter.read().unwrap_or(0));
    (
        Run {
            nanoseconds,
            cycles,
            instructions,
            ..Run::default()
        },
        result,
    )
}

fn native(name: &str) -> Result<(), String> {
    let program = PROGRAMS.iter().find(|program| program.name == name);
    let program = program.ok_or_else(|| format!("no program {name}"))?;
    let mut zeros = vec![0; ROOM / 8];
    let zeros = zeros.as_mut_array().ok_or("no room")?;
    let (run, result) = measured(|| (program.run)(&mut Room::new(zeros)));
    println!("{result:016x}");
    run.print();
    Ok(())
}

/// Runs the program `file`, and looks at the cache after.
pub(crate) fn translated<T>(
    file: &str,
    arguments: &[&str],
    environment: &[&str],
    then: impl FnOnce(&Cache) -> T,
) -> Result<(Run, T, Vec<Made>), String> {
    let bytes = fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    fn all<'a>(texts: &[&'a str]) -> Vec<&'a [u8]> {
        texts.iter().map(|text| text.as_bytes()).collect()
    }
    // A static program of glibc's ends at once if what it finds under /proc/self/exe is no absolute path.
    let path = fs::canonicalize(file).map_err(|error| format!("{file}: {error}"))?;
    let program = Program {
        file: &bytes,
        path: path.as_os_str().as_encoded_bytes(),
        arguments: &all(arguments),
        environment: &all(environment),
    };
    let mut os = StdOs::new().map_err(|error| format!("the standard streams: {error}"))?;
    let plan = Plan::new(features());
    let mut translator = Watched::new(&plan);
    let (mut run, ended) =
        measured(|| run_then(&program, HWCAP, &mut os, &mut translator, &plan, None, then));
    let (end, seen) = ended.map_err(|error| format!("{file}: {error}"))?;
    if end != End::Status(0) {
        return Err(end.to_string());
    }
    run.translating = translator.again().as_nanos() as u64;
    (run.words, run.bytes) = (translator.words, translator.bytes);
    Ok((run, seen, translator.made))
}

/// What a unit was made from.
struct Asked {
    words: Vec<u32>,
    entry: u32,
    ctx: Ctx,
    peeked: Vec<Peeked>,
}

/// What a read of memory gave.
enum Peeked {
    Bytes(Option<Vec<u8>>),
    Pointer(Option<i64>),
}

/// Notes what is peeked at.
struct Noting<'a> {
    peek: &'a mut dyn Peek,
    peeked: Vec<Peeked>,
}

impl Peek for Noting<'_> {
    fn read(&mut self, at: i64, to: &mut [u8]) -> bool {
        let read = self.peek.read(at, to);
        self.peeked.push(Peeked::Bytes(read.then(|| to.to_vec())));
        read
    }

    fn pointer(&mut self, at: i64) -> Option<i64> {
        let pointer = self.peek.pointer(at);
        self.peeked.push(Peeked::Pointer(pointer));
        pointer
    }
}

/// Gives the same again, in order.
struct Again<'a>(core::slice::Iter<'a, Peeked>);

impl Peek for Again<'_> {
    fn read(&mut self, _: i64, to: &mut [u8]) -> bool {
        match self.0.next() {
            Some(Peeked::Bytes(Some(from))) if from.len() == to.len() => {
                to.copy_from_slice(from);
                true
            }
            _ => false,
        }
    }

    fn pointer(&mut self, _: i64) -> Option<i64> {
        match self.0.next() {
            Some(Peeked::Pointer(pointer)) => *pointer,
            _ => None,
        }
    }
}

/// A unit that counts.
pub(crate) struct Made {
    /// The ARM page it is from.
    pub(crate) words: Vec<u32>,
    pub(crate) code: Vec<u8>,
    pub(crate) rows: Vec<Row>,
}

/// A translator that remembers what it was asked for.
struct Watched {
    translator: Translator,
    asked: Vec<Asked>,
    /// With the feature `count` alone.
    made: Vec<Made>,
    words: u64,
    bytes: u64,
}

impl Watched {
    fn new(plan: &Plan) -> Watched {
        Watched {
            translator: Translator::new(plan.clone()),
            asked: Vec::new(),
            made: Vec::new(),
            words: 0,
            bytes: 0,
        }
    }

    /// The time that all it was asked for takes, once the CPU has seen it before.
    fn again(&mut self) -> Duration {
        const TIMES: u32 = 20;
        let mut unit = Unit::default();
        let mut all = || {
            let start = Instant::now();
            for asked in &self.asked {
                unit = Unit::default();
                let mut peek = Again(asked.peeked.iter());
                self.translator.translate(
                    &asked.words,
                    asked.entry,
                    asked.ctx,
                    &Hints::NONE,
                    &mut peek,
                    &mut unit,
                );
            }
            start.elapsed()
        };
        (0..TIMES).map(|_| all()).min().unwrap_or_default()
    }
}

impl Translate for Watched {
    fn translate(
        &mut self,
        words: &[u32],
        entry: u32,
        ctx: Ctx,
        hints: &Hints<'_>,
        peek: &mut dyn Peek,
        out: &mut Unit,
    ) -> bool {
        let mut noting = Noting {
            peek,
            peeked: Vec::new(),
        };
        let done = self
            .translator
            .translate(words, entry, ctx, hints, &mut noting, out);
        self.asked.push(Asked {
            words: words.to_vec(),
            entry,
            ctx,
            peeked: noting.peeked,
        });
        if cfg!(feature = "count") {
            self.made.push(Made {
                words: words.to_vec(),
                code: out.code.clone(),
                rows: out.side.clone(),
            });
        }
        self.words += out
            .used
            .iter()
            .map(|used: &Range<u32>| used.len() as u64)
            .sum::<u64>();
        self.bytes += out.code.len() as u64;
        done
    }

    fn goes_on(&self, word: u32, ctx: Ctx) -> bool {
        self.translator.goes_on(word, ctx)
    }

    fn learns(&self, word: u32) -> bool {
        self.translator.learns(word)
    }

    fn operate(&mut self, number: u16, cpu: &mut Cpu, word: u32) {
        self.translator.operate(number, cpu, word);
    }

    fn access(
        &mut self,
        number: u16,
        vcpu: &mut Vcpu,
        word: u32,
        host: &mut dyn Host,
    ) -> Result<(), Undone> {
        self.translator.access(number, vcpu, word, host)
    }

    fn reach(&mut self, vcpu: &Vcpu, word: u32) -> Option<Reach> {
        self.translator.reach(vcpu, word)
    }
}

// ---------------------------------------------------------------------- all of them

/// Runs this program again with these arguments: the program's result, and what it took.
pub(crate) fn child(arguments: &[&str]) -> Result<(String, Run), String> {
    let this = env::current_exe().map_err(|error| error.to_string())?;
    let output = Command::new(this)
        .args(arguments.iter().map(OsStr::new))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let (result, run) = (lines.next(), lines.next().and_then(Run::parse));
    match (output.status.success(), result, run) {
        (true, Some(result), Some(run)) => Ok((result.to_owned(), run)),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

/// The best runs of both sides.
fn turns(file: &str, name: &str) -> Result<[Run; 2], String> {
    let mut best: Option<[Run; 2]> = None;
    for _ in 0..TURNS {
        let (expected, native) = child(&["--native", name])?;
        let (result, ours) = child(&["--translated", file, name])?;
        if result != expected {
            return Err(format!("WRONG: {result} and not {expected}"));
        }
        best = Some(best.map_or([native, ours], |[a, b]| [a.best(native), b.best(ours)]));
    }
    best.ok_or_else(|| "never run".to_owned())
}

fn compare(file: &str, names: &[&str]) -> Result<(), String> {
    println!("best of {TURNS}            time              cycles  instructions");
    println!("program    native ms   ours ms    share     share   ours/native");
    let wanted = |name: &&str| names.is_empty() || names.contains(name);
    let (mut shares, mut cycles, mut all) = (Vec::new(), Vec::new(), Run::default());
    for name in PROGRAMS.iter().map(|program| program.name).filter(wanted) {
        let [native, ours] = match turns(file, name) {
            Ok(runs) => runs,
            Err(error) => {
                println!("{name:<10} {error}");
                continue;
            }
        };
        let share = native.nanoseconds as f64 / ours.nanoseconds as f64;
        let by_cycles = times(native.cycles, ours.cycles);
        shares.push(share);
        cycles.push(by_cycles);
        println!(
            "{name:<10} {:9.1} {:9.1} {:6.1} % {:7.1} % {:13.2}",
            native.nanoseconds as f64 / 1e6,
            ours.nanoseconds as f64 / 1e6,
            share * 100.0,
            by_cycles * 100.0,
            times(ours.instructions, native.instructions),
        );
        all.translating += ours.translating;
        all.words += ours.words;
        all.bytes += ours.bytes;
    }
    println!(
        "geometric mean of {:<2}         {:6.1} % {:7.1} %",
        shares.len(),
        mean(&shares),
        mean(&cycles)
    );
    println!(
        "translating: {:.0} ns for an ARM instruction, {:.2} bytes for each of its bytes",
        all.translating as f64 / all.words as f64,
        all.bytes as f64 / all.words as f64 / 4.0
    );
    Ok(())
}

/// The geometric mean, in per cent.
pub(crate) fn mean(shares: &[f64]) -> f64 {
    100.0 * (shares.iter().map(|share| share.ln()).sum::<f64>() / shares.len() as f64).exp()
}

#[cfg(test)]
mod tests {
    use std::{env, fs, process};

    use by_hand::Translator;
    use run_user::features;
    use runtime::Translate;
    use state::Plan;
    use unit::Ctx;

    use super::{Watched, translated};

    /// Else it shows and times code that users don't get.
    #[test]
    fn a_translator_that_is_watched_answers_as_it_does_alone() {
        const FSQRT: u32 = 0x1e21_c000; // fsqrt s0, s0
        const NOP: u32 = 0xd503_201f;
        const UDF: u32 = 0;
        let plan = Plan::new(features());
        let (watched, alone) = (Watched::new(&plan), Translator::new(plan.clone()));
        assert!(watched.learns(FSQRT) && watched.goes_on(NOP, Ctx::default()));
        for word in [FSQRT, NOP, UDF] {
            assert_eq!(watched.learns(word), alone.learns(word));
            let ctx = Ctx::default();
            assert_eq!(watched.goes_on(word, ctx), alone.goes_on(word, ctx));
        }
    }

    /// It ends with 0 if the first letter that it reads under `/proc/self/exe` is a slash.
    #[test]
    fn a_program_named_by_a_relative_path_finds_its_absolute_one() {
        const CODE: [u32; 11] = [
            0x1000_0161, // adr x1, NAME, which is behind the code
            0x9280_0c60, // mov x0, #-100
            0xd100_43ff, // sub sp, sp, #16
            0x9100_03e2, // mov x2, sp
            0xd280_0023, // mov x3, #1
            0xd280_09c8, // mov x8, #78: readlinkat
            0xd400_0001, // svc #0
            0x3940_03e0, // ldrb w0, [sp]
            0x5100_bc00, // sub w0, w0, #'/'
            0xd280_0ba8, // mov x8, #93: exit
            0xd400_0001, // svc #0
        ];
        const NAME: &[u8] = b"/proc/self/exe\0";
        const BASE: u64 = 0x40_0000;
        let size = (64 + 56 + size_of_val(&CODE) + NAME.len()) as u64;
        let mut file = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
        file.extend([2, 183, 1, 0].map(u16::to_le_bytes).concat());
        file.extend([BASE + 64 + 56, 64, 0].map(u64::to_le_bytes).concat());
        file.extend([0, 0, 64, 56, 1, 64, 0, 0].map(u16::to_le_bytes).concat());
        file.extend([1u32, 5].map(u32::to_le_bytes).concat());
        file.extend(
            [0, BASE, BASE, size, size, 0x4000]
                .map(u64::to_le_bytes)
                .concat(),
        );
        file.extend(CODE.map(u32::to_le_bytes).concat());
        file.extend(NAME);
        let path = env::temp_dir().join(format!("speed-path-{}", process::id()));
        fs::write(&path, file).unwrap();
        let up = env::current_dir()
            .unwrap()
            .components()
            .skip(1)
            .map(|_| "..")
            .collect::<Vec<_>>();
        let relative = format!("{}{}", up.join("/"), path.display());
        let ran = translated(&relative, &[&relative], &[], |_| ()).map(|_| ());
        fs::remove_file(&path).unwrap();
        assert_eq!(ran, Ok(()));
    }
}
