//! `cargo xtask vm`: the tests that need KVM.

use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, ExitCode};

use crate::check::Part;
use crate::{frames, kept};

const SELFTEST: &str = "--features=selftest";
pub(crate) const TARGET: &str = "x86_64-unknown-none";
/// Of the ARM programs in `bare`.
pub(crate) const GUEST_TARGET: &str = "aarch64-unknown-none-softfloat";

/// Of the tests that also run on the monitor as users get it: those that look at how much of each stack was used.
const ON_DIST: &str = "binary(machinery) + test(bare_programs_see)";

/// The one that runs on the very file that users get, which has no tests of its own and none of what is only there for them.
const ON_USERS: &str = "test(a_program_has_all_that_macos_has)";

/// What the names of those begin with that start Linux.
const LINUX: &str = "linux_";

/// What the reason of an ignored test in run-vm ends with, one or the other: whether it also runs where `ROOTSTOCK_QEMU` has the machines made
/// in QEMU. Behind the second comes why not, and it is left out there.
const IN_QEMU: &str = "; in QEMU too";
const NOT_IN_QEMU: &str = "; not in QEMU: ";

/// The test that a monitor which counts is not asked, as it can't pass: it tells of what was hot in earlier starts like one that makes second
/// versions, but makes none and looks for nothing hot.
const NOT_WITH_COUNTS: &str = "what_was_hot_in_one_start_is_known_at_the_next";

/// Builds the monitor with its self-tests and the ARM programs of `bare`, and runs the ignored tests of run-vm on them.
/// `tests` go to nextest as they are: a filter, or its options. But for a first `--counts`: then the monitor counts what
/// leaves translated code, and the tests that start Linux show it. With `--checks` it compares what vCPUs may enter with
/// ARM's tables instead, and the ARM programs fail where it finds something wrong. With `--better` it does that too, and makes second
/// versions of all code that runs, which no other monitor makes yet. With `--work` units count the ARM instructions they do.
///
/// `--part 1/4`, behind that and alone, is the first of four shares of all this, for machines side by side: of each monitor's tests a fourth.
/// Every share builds all of them, as nothing but tests takes long.
///
/// The tests that start Linux are left out if `ROOTSTOCK_LINUX` names no kernels to start. The last line says so, or with `--checks` and
/// `--better` in how many machines the checks were blind.
///
/// Without `tests` there is a second monitor beside the first, of the profile that users get: more is inlined there, so
/// its functions take other parts of the stacks. [`ON_DIST`] runs on that one too, and each function's part has a limit. That one has the
/// self-tests as well, so [`ON_USERS`] runs on a third.
pub(crate) fn run(root: &Path, tests: &[&str]) -> ExitCode {
    let target = root.join("target");
    let build_in = |target: &Path, what: &str, args: &[&str]| {
        let status = Command::new("cargo")
            .args(["build", "--release", "--locked"])
            .args(args)
            .env("CARGO_TARGET_DIR", target)
            .current_dir(root)
            .status();
        succeeded(what, status)
    };
    let build = |what: &str, args: &[&str]| build_in(&target, what, args);
    let (features, tests) = match tests {
        ["--counts", rest @ ..] => ("--features=selftest,counts", rest),
        ["--checks", rest @ ..] => ("--features=selftest,checks", rest),
        ["--better", rest @ ..] => ("--features=selftest,better", rest),
        ["--work", rest @ ..] => ("--features=selftest,work", rest),
        _ => (SELFTEST, tests),
    };
    let (part, tests) = match tests {
        ["--part", part] => match Part::parse(part) {
            Some(part) => (Some(part), &[][..]),
            None => {
                eprintln!("xtask: --part takes a part and how many there are: 1/4");
                return ExitCode::FAILURE;
            }
        },
        ["--part", ..] => {
            eprintln!("xtask: --part is a share of all tests, and takes none by name");
            return ExitCode::FAILURE;
        }
        _ => (None, tests),
    };
    let looks = features.contains("checks") || features.contains("better");
    // What the machines say of what they could not see, a line each.
    let blind = target.join(format!("blind-{}", std::process::id()));
    let _ = fs::remove_file(&blind);
    // An empty one names none either: for whoever wants to be without them where it is set.
    let linux = std::env::var_os("ROOTSTOCK_LINUX").filter(|from| !from.is_empty());
    let is_all = tests.is_empty();
    let mut tests = tests.to_vec();
    if linux.is_none() {
        if !tests.contains(&"--") {
            tests.push("--");
        }
        tests.extend(["--skip", LINUX]);
    }
    let mut left_out = Vec::new();
    let is_in_qemu = std::env::var_os("ROOTSTOCK_QEMU").is_some();
    if is_in_qemu {
        match of_run_vm(root) {
            Ok(tests) => {
                let others = tests.into_iter().filter(|test| !test.is_in_qemu());
                left_out.extend(others.map(|test| test.name));
            }
            Err(error) => {
                eprintln!("xtask: reading run-vm's tests: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    let in_qemu = left_out.len();
    let counts = features.contains("counts");
    if counts {
        left_out.push(NOT_WITH_COUNTS.to_owned());
    }
    // The programs' kernel is one with 48 bits of address there, and their file has the same name.
    let target_wide = target.join("wide");
    let [programs, wide_programs] =
        [&target, &target_wide].map(|target| target.join(GUEST_TARGET).join("release/bare"));
    let test = |monitor: &Path, tests: &[&str]| {
        let mut nextest = Command::new("cargo");
        nextest
            .args(["nextest", "run", "--locked", "--package=run-vm"])
            .arg("--run-ignored=only")
            .args(tests);
        if !left_out.is_empty() && !tests.contains(&"--") {
            nextest.arg("--");
        }
        for test in &left_out {
            nextest.args(["--skip", test]);
        }
        nextest
            .env("CARGO_TARGET_DIR", &target)
            .env("ROOTSTOCK_MONITOR", monitor)
            .env("ROOTSTOCK_BARE", &programs)
            .env("ROOTSTOCK_BARE_WIDE", &wide_programs)
            .env(
                "ROOTSTOCK_LINUX_EXAMPLE",
                target.join("release/examples/linux"),
            )
            .env(
                "ROOTSTOCK_BETTER",
                if features.contains("better") { "1" } else { "" },
            )
            .env(
                "ROOTSTOCK_CHECKS",
                if features.contains("checks") { "1" } else { "" },
            )
            .env(
                "ROOTSTOCK_BLIND",
                if looks {
                    blind.as_os_str()
                } else {
                    "".as_ref()
                },
            )
            .current_dir(root);
        nextest
    };
    let monitor = ["--package=monitor", features, &format!("--target={TARGET}")];
    let share = part.map(Part::share);
    let share: Vec<&str> = share.iter().map(String::as_str).collect();
    let run_beside = |what: &str, file: &Path, tests: &[&str]| {
        // Told at the end, or it would stand between the lines of the others.
        let output = test(file, tests).output();
        let (status, told) = match output {
            Ok(output) => (Ok(output.status), [output.stdout, output.stderr].concat()),
            Err(error) => (Err(error), Vec::new()),
        };
        eprintln!("xtask: on {what}:");
        eprintln!("{}", String::from_utf8_lossy(&told));
        succeeded(&format!("the tests on {what}"), status)
    };
    let of_users = || {
        // The next build has the same place for its file, so this comes first.
        let is_right = features != SELFTEST
            || frames::built(root, &[]).is_some_and(|file| {
                // What tests are built in may have other functions in one.
                let is_fine = frames::are_small(&file) & kept::are_kept(&file);
                // One test, so one of the parts has it.
                let has_it = part.is_none_or(Part::is_first);
                let tests = ["-E", ON_USERS];
                (!has_it || run_beside("the file that users get", &file, &tests)) && is_fine
            });
        let Some(file) = frames::built(root, &[features]) else {
            return false;
        };
        let passed = run_beside(
            "the monitor as users get it, with self-tests",
            &file,
            &[&share[..], &["-E", ON_DIST]].concat(),
        );
        frames::are_small(&file) & kept::are_kept(&file) && passed && is_right
    };
    let of_release = || {
        if !build("building the monitor", &monitor) {
            return false;
        }
        let file = target.join(TARGET).join("release/monitor");
        // Before the tests: behind a `--` it would be one's name.
        let tests = [&share[..], &tests].concat();
        let are_kept = kept::are_kept(&file);
        succeeded("the tests on KVM", test(&file, &tests).status()) && are_kept
    };
    let for_both = ["--package=bare", &format!("--target={GUEST_TARGET}")];
    let wide = ["--package=bare", "--features=wide", for_both[1]];
    if !build("building the ARM programs", &for_both)
        || !build_in(&target_wide, "building them with 48 bits of address", &wide)
    {
        return ExitCode::FAILURE;
    }
    let example = ["--package=run-vm", "--example=linux"];
    if linux.is_some() && !build("building the example that starts Linux", &example) {
        return ExitCode::FAILURE;
    }
    let passed = if is_all && is_in_qemu {
        // Each machine there takes a GiB and more for its monitor as it starts, so there are no more of them at once than nextest runs.
        let passed = of_users();
        of_release() && passed
    } else if is_all {
        std::thread::scope(|scope| {
            let beside = scope.spawn(of_users);
            let passed = of_release();
            beside.join().unwrap_or(false) && passed
        })
    } else {
        of_release()
    };
    if in_qemu != 0 {
        eprintln!("NOT RUN: {in_qemu} tests that say that they don't run in QEMU");
    }
    if counts {
        eprintln!("NOT RUN: {NOT_WITH_COUNTS}, which asks for second versions of hot code");
    }
    match linux {
        None => eprintln!("NOT RUN: Linux, as ROOTSTOCK_LINUX isn't set"),
        Some(from) => eprintln!(
            "xtask: Linux: from {}, initramfs {}",
            from.display(),
            checksum(&Path::new(&from).join("initramfs.cpio"))
        ),
    }
    if looks {
        let told = fs::read_to_string(&blind).unwrap_or_default();
        let _ = fs::remove_file(&blind);
        eprintln!("{}", how_blind(&told));
    }
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// What the checks could not see, by the lines that run-vm's tests wrote: for each machine how often it forgot which `ic`s there were, and the
/// test's name.
fn how_blind(told: &str) -> String {
    let machines = told.lines().filter_map(|line| line.split_once(' '));
    let machines: Vec<(u64, &str)> = machines
        .filter_map(|(times, name)| Some((times.parse().ok()?, name)))
        .collect();
    let all = machines.len();
    let mut blind: Vec<_> = machines
        .into_iter()
        .filter(|&(times, _)| times != 0)
        .collect();
    if all == 0 {
        return "BLIND: no machine said that it compared anything".to_owned();
    }
    if blind.is_empty() {
        return format!("xtask: none of {all} machines with checks forgot an ic");
    }
    blind.sort_unstable_by(|a, b| b.cmp(a));
    let names: Vec<String> = blind
        .iter()
        .take(5)
        .map(|(times, name)| format!("{name} {times} times"))
        .collect();
    format!(
        "BLIND: {} of {all} machines with checks forgot all ics at times, and a unit that should have gone by one of them is not found there: {}",
        blind.len(),
        names.join(", ")
    )
}

/// An ignored test of run-vm.
#[derive(Debug, PartialEq, Eq)]
struct Test {
    /// The file and line of its reason.
    at: String,
    name: String,
    reason: String,
}

impl Test {
    fn is_in_qemu(&self) -> bool {
        self.reason.ends_with(IN_QEMU)
    }

    fn says_whether(&self) -> bool {
        let why = self.reason.split_once(NOT_IN_QEMU);
        self.is_in_qemu() || why.is_some_and(|(_, why)| !why.is_empty())
    }
}

/// Every test that `cargo xtask vm` runs and that doesn't say whether it runs in QEMU, a line each.
pub(crate) fn problems(root: &Path) -> io::Result<Vec<String>> {
    let silent = of_run_vm(root)?
        .into_iter()
        .filter(|test| !test.says_whether());
    let told = silent.map(|test| {
        format!(
            "{}: {} is to end its reason with `{IN_QEMU}` or `{NOT_IN_QEMU}` and why: crates/run-vm/README.md",
            test.at, test.name
        )
    });
    Ok(told.collect())
}

/// Those in the files that are not for Windows alone.
fn of_run_vm(root: &Path) -> io::Result<Vec<Test>> {
    let mut tests = Vec::new();
    for entry in fs::read_dir(root.join("crates/run-vm/tests"))? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let source = fs::read_to_string(&path)?;
        if !source.contains("#![cfg(all(windows,") {
            let shown = path.strip_prefix(root).unwrap_or(&path).display();
            tests.extend(ignored(&shown.to_string(), &source));
        }
    }
    tests.sort_by(|a, b| a.at.cmp(&b.at));
    Ok(tests)
}

/// Those of one file, by themselves or as the parts of an `in_parts!`.
fn ignored(file: &str, source: &str) -> Vec<Test> {
    let mut tests = Vec::new();
    // The reason that the next function has, or all names up to the closing brace.
    let (mut of_next, mut of_all) = (None, None);
    for (line, number) in source.lines().map(str::trim).zip(1..) {
        let quoted = || line.split('"').nth(1).unwrap_or_default();
        let test = |name: &str, (at, reason): (usize, &str)| Test {
            at: format!("{file}:{at}"),
            name: name.to_owned(),
            reason: reason.to_owned(),
        };
        if line.starts_with("#[ignore") {
            of_next = Some((number, quoted()));
        } else if line.starts_with("in_parts! {") {
            of_all = Some((number, quoted()));
        } else if line == "}" {
            of_all = None;
        } else if let Some(reason) = of_all {
            tests.extend(
                line.split_whitespace()
                    .next()
                    .map(|name| test(name, reason)),
            );
        } else if let Some(function) = line.strip_prefix("fn ")
            && let Some(reason) = of_next.take()
            && let Some((name, _)) = function.split_once('(')
            && !name.starts_with('$')
        {
            tests.push(test(name, reason));
        }
    }
    tests
}

/// Which programs Linux ran decides what the times of two runs say of each other.
fn checksum(file: &Path) -> String {
    let output = Command::new("sha256sum").arg(file).output();
    let text = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    let sum = text.ok().and_then(|text| text.get(..12).map(str::to_owned));
    sum.unwrap_or_else(|| "without a checksum".into())
}

pub(crate) fn succeeded(what: &str, status: io::Result<std::process::ExitStatus>) -> bool {
    match status {
        Ok(status) if status.success() => return true,
        Ok(status) => eprintln!("xtask: {what}: {status}"),
        Err(error) => eprintln!("xtask: {what}: did not start: {error}"),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_says_in_how_many_machines_the_checks_were_blind() {
        assert!(how_blind("").starts_with("BLIND: no machine"));
        assert_eq!(
            how_blind("0 a\n0 b\n"),
            "xtask: none of 2 machines with checks forgot an ic"
        );
        let some = how_blind("0 a\n3 b\n12 c\n");
        assert!(some.starts_with("BLIND: 2 of 3 machines"), "{some}");
        assert!(some.ends_with(": c 12 times, b 3 times"), "{some}");
    }

    #[test]
    fn a_test_says_whether_it_runs_in_qemu_and_one_that_does_not_is_told() {
        let source = r#"
            macro_rules! in_parts {
                #[ignore = $needs]
                fn $name() {
            }
            #[test]
            #[ignore = "needs it; in QEMU too"]
            fn a() {
            }
            fn no_test() {
            #[ignore = "needs it; not in QEMU: it has none"]
            #[cfg(unix)]
            fn b() {
            }
            #[ignore = "needs it; not in QEMU: "]
            fn c() {
            }
            #[ignore]
            fn d() {
            }
            in_parts! { "needs it" these:
                e_1_of_2 0
                e_2_of_2 1
            }
            fn no_test_either() {
        "#;
        let tests = ignored("f", source);
        let names: Vec<_> = tests.iter().map(|test| &*test.name).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e_1_of_2", "e_2_of_2"]);
        let of = |is: fn(&Test) -> bool| tests.iter().map(is).collect::<Vec<_>>();
        assert_eq!(
            of(Test::is_in_qemu),
            [true, false, false, false, false, false]
        );
        assert_eq!(
            of(Test::says_whether),
            [true, true, false, false, false, false]
        );
        assert_eq!(tests[0].at, "f:7");
    }
}
