//! Real programs beside themselves: each load of a list run as this CPU's own code and by `run-user`,
//! once with nothing translated yet and once with the translations of an earlier run.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use std::{env, iter, mem, process};

use crate::count::{CYCLES, Counter, INSTRUCTIONS, least, times};
use crate::hot;

/// Runs of each side.
const TURNS: u32 = 5;
/// Cycles from one look at where a load is to the next.
const PERIOD: u64 = 700_001;
/// All that a load finds in its environment.
const ENVIRONMENT: [&str; 6] = [
    "HOME=/",
    "LC_ALL=C",
    "PYTHONDONTWRITEBYTECODE=1",
    "PYTHONHASHSEED=1",
    "PYTHONHOME=python",
    "TZ=UTC0",
];

/// A line of the list: a name, a program, and its arguments.
pub(crate) struct Load {
    pub(crate) name: String,
    pub(crate) arguments: Vec<String>,
}

/// The loads of the list at `path` that `names` has, or all of them.
fn listed(path: &str, names: &[&str]) -> Result<Vec<Load>, String> {
    let list = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let load = |line: &str| {
        let mut words = line.split_whitespace().map(str::to_owned);
        Some(Load {
            name: words.next()?,
            arguments: words.collect(),
        })
    };
    let wanted = |load: &Load| names.is_empty() || names.contains(&load.name.as_str());
    Ok(list.lines().filter_map(load).filter(wanted).collect())
}

/// Where a load's program is, for a CPU.
fn program(cpu: &str, load: &Load) -> PathBuf {
    Path::new(cpu).join(load.arguments.first().map_or("", String::as_str))
}

#[derive(Clone, Copy)]
struct Took {
    nanoseconds: u64,
    /// Of it, the kernel's part, over all threads.
    kernel: u64,
    cycles: u64,
    instructions: u64,
}

impl Took {
    /// The least of each.
    fn best(self, other: Took) -> Took {
        Took {
            nanoseconds: self.nanoseconds.min(other.nanoseconds),
            kernel: self.kernel.min(other.kernel),
            cycles: least(self.cycles, other.cycles),
            instructions: least(self.instructions, other.instructions),
        }
    }
}

/// The time this process's children have spent in the kernel.
fn kernel_time() -> u64 {
    // SAFETY: a structure of numbers.
    let mut usage: libc::rusage = unsafe { mem::zeroed() };
    // SAFETY: it writes the structure, and has no other effect.
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &raw mut usage) };
    usage.ru_stime.tv_sec as u64 * 1_000_000_000 + usage.ru_stime.tv_usec as u64 * 1000
}

/// Runs a command in `directory`, with its output in the file `to`.
fn timed(mut command: Command, directory: &str, to: &Path) -> Result<Took, String> {
    let shown = |error: io::Error| error.to_string();
    let environment = ENVIRONMENT.iter().filter_map(|entry| entry.split_once('='));
    command
        .current_dir(directory)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(File::create(to).map_err(shown)?);
    let counters = [CYCLES, INSTRUCTIONS].map(Counter::of_children);
    let kernel = kernel_time();
    let start = Instant::now();
    let status = command.status().map_err(shown)?;
    let nanoseconds = start.elapsed().as_nanos() as u64;
    let [cycles, instructions] = counters.map(|counter| counter.read().unwrap_or(0));
    if !status.success() {
        return Err(format!("{status}"));
    }
    Ok(Took {
        nanoseconds,
        kernel: kernel_time() - kernel,
        cycles,
        instructions,
    })
}

/// Output without the words that are times, as `0.031s`.
fn without_times(output: &[u8]) -> Vec<&[u8]> {
    let is_time = |word: &[u8]| {
        word.strip_suffix(b"s").is_some_and(|number| {
            number.contains(&b'.')
                && number
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || *byte == b'.')
        })
    };
    output
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !is_time(word))
        .collect()
}

/// Whether a program wrote the same here as natively, but for the times.
fn same(ours: &Path, native: &Path) -> Result<(), String> {
    let read = |path: &Path| fs::read(path).map_err(|error| format!("{}: {error}", path.display()));
    let (ours, native) = (read(ours)?, read(native)?);
    let (ours, native) = (without_times(&ours), without_times(&native));
    if ours == native {
        return Ok(());
    }
    let same = ours.iter().zip(&native).take_while(|(our, its)| our == its);
    let at = same.count();
    let from = |words: &[&[u8]]| {
        let some = words.iter().skip(at).take(4);
        let some: Vec<_> = some.map(|word| String::from_utf8_lossy(word)).collect();
        some.join(" ")
    };
    Err(format!(
        "another output than natively, from word {at} on: {:?}, not {:?}",
        from(&ours),
        from(&native)
    ))
}

/// The best runs: natively, with nothing translated yet, and with everything.
fn turns(directory: &str, run_user: &str, load: &Load, room: &Path) -> Result<[Took; 3], String> {
    let [expected, output, store] = ["expected", "output", "store"].map(|name| room.join(name));
    let translated = |stored: bool| {
        let mut command = Command::new(run_user);
        if stored {
            command.arg("--store").arg(&store);
        }
        command.arg(program("aarch64", load));
        command.args(&load.arguments[1..]);
        timed(command, directory, &output)
    };
    let native = || {
        let mut command = Command::new(program("x86_64", load));
        command.args(&load.arguments[1..]);
        timed(command, directory, &expected).map_err(|error| format!("natively: {error}"))
    };
    let _ = fs::remove_file(&store);
    let as_natively = |stored: bool| {
        let took = translated(stored).map_err(|error| format!("translated: {error}"))?;
        same(&output, &expected).map(|()| took)
    };
    native()?;
    as_natively(true)?;
    let mut best: Option<[Took; 3]> = None;
    for _ in 0..TURNS {
        let native = native()?;
        let mut ours = [native; 2];
        for (took, stored) in ours.iter_mut().zip([false, true]) {
            *took = as_natively(stored)?;
        }
        let now = [native, ours[0], ours[1]];
        best = Some(best.map_or(now, |mut best| {
            for (best, now) in best.iter_mut().zip(now) {
                *best = best.best(now);
            }
            best
        }));
    }
    best.ok_or_else(|| "never run".to_owned())
}

pub(crate) fn compare(
    directory: &str,
    list: &str,
    run_user: &str,
    names: &[&str],
) -> Result<(), String> {
    let load_now = || {
        let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
        load.split(' ').next().unwrap_or("?").to_owned()
    };
    let room = env::temp_dir().join(format!("speed-loads-{}", process::id()));
    fs::create_dir(&room).map_err(|error| format!("{}: {error}", room.display()))?;
    println!(
        "best of {TURNS}: ms in all, and of it in the kernel; cold: nothing translated yet; warm: from the store"
    );
    println!(
        "load         native          cold            warm         % of native   cycles instructions  machine"
    );
    println!(
        "                                                         cold   warm     warm         warm     load"
    );
    let mut shares = [Vec::new(), Vec::new(), Vec::new()];
    let mut failed = Vec::new();
    for load in listed(list, names)? {
        let [native, cold, warm] = match turns(directory, run_user, &load, &room) {
            Ok(best) => best,
            Err(error) => {
                println!("{:<8} WRONG: {error}", load.name);
                failed.push(load.name);
                continue;
            }
        };
        let ms = |nanoseconds: u64| nanoseconds as f64 / 1e6;
        let of = |a: u64, b: u64| a as f64 / b as f64;
        let share = [
            of(native.nanoseconds, cold.nanoseconds),
            of(native.nanoseconds, warm.nanoseconds),
            times(native.cycles, warm.cycles),
        ];
        for (all, share) in shares.iter_mut().zip(share) {
            all.push(share);
        }
        print!("{:<8}", load.name);
        for took in [native, cold, warm] {
            print!(" {:7.0} {:6.0} ", ms(took.nanoseconds), ms(took.kernel));
        }
        println!(
            " {:6.1} {:6.1}   {:6.1}         {:4.2} {:>8}",
            100.0 * share[0],
            100.0 * share[1],
            100.0 * share[2],
            times(warm.instructions, native.instructions),
            load_now(),
        );
    }
    let _ = fs::remove_dir_all(&room);
    if !failed.is_empty() {
        return Err(format!("wrong, and no mean: {}", failed.join(", ")));
    }
    let [cold, warm, cycles] = shares.map(|shares| {
        let sum: f64 = shares.iter().map(|share: &f64| share.ln()).sum();
        100.0 * (sum / shares.len() as f64).exp()
    });
    println!(
        "geometric mean {:42} {cold:6.1} {warm:6.1}   {cycles:6.1}",
        ""
    );
    Ok(())
}

/// Which kinds of ARM instructions cost most over these loads, or all of them.
pub(crate) fn cost(directory: &str, list: &str, names: &[&str]) -> Result<(), String> {
    let loads = listed(list, names)?;
    let names = loads.iter().map(|load| load.name.as_str());
    crate::cost::compare(&["--loads", directory, list, "--cost-of"], names)
}

/// One load's lines for [`cost`].
pub(crate) fn cost_of(directory: &str, list: &str, name: &str) -> Result<(), String> {
    let (file, load) = here(directory, list, name)?;
    crate::cost::of(&file, &arguments(&file, &load), &ENVIRONMENT)
}

/// Goes to the directory, and gives the ARM program of a load, and the load.
fn here(directory: &str, list: &str, name: &str) -> Result<(String, Load), String> {
    let load = listed(list, &[name])?.pop();
    let load = load.ok_or_else(|| format!("no load {name}"))?;
    env::set_current_dir(directory).map_err(|error| format!("{directory}: {error}"))?;
    let file = program("aarch64", &load).into_os_string().into_string();
    Ok((file.map_err(|_| "a name that is not text")?, load))
}

fn arguments<'a>(file: &'a str, load: &'a Load) -> Vec<&'a str> {
    let rest = load.arguments.iter().skip(1).map(String::as_str);
    iter::once(file).chain(rest).collect()
}

/// Shows where the time of one goes that is translated here, and that many units of it.
pub(crate) fn hot(directory: &str, list: &str, name: &str, units: usize) -> Result<(), String> {
    let (file, load) = here(directory, list, name)?;
    let mut native = Command::new(program("x86_64", &load));
    native.args(&load.arguments[1..]).env_clear();
    native.envs(ENVIRONMENT.iter().filter_map(|entry| entry.split_once('=')));
    let written = |by| env::temp_dir().join(format!("speed-{by}-{}", process::id()));
    let (expected, output) = (written("natively"), written("translated"));
    let samples = hot::natively(native, PERIOD, &expected)?;
    let shown = hot::show(
        &file,
        &arguments(&file, &load),
        &ENVIRONMENT,
        PERIOD,
        units,
        &samples,
        &output,
    );
    let right = shown.and_then(|()| same(&output, &expected));
    let _ = fs::remove_file(&output);
    let _ = fs::remove_file(&expected);
    right
}

/// Shows which kinds of branches one of them takes that is translated here, and how the CPU foretells them.
pub(crate) fn branches(directory: &str, list: &str, name: &str) -> Result<(), String> {
    let (file, load) = here(directory, list, name)?;
    let output = env::temp_dir().join(format!("speed-branches-{}", process::id()));
    let shown = crate::branches::show(&file, &arguments(&file, &load), &ENVIRONMENT, &output);
    let _ = fs::remove_file(&output);
    shown
}
