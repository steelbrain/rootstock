//! `cargo xtask case`: the measuring programs of `bare` on the monitor.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::vm::{GUEST_TARGET, TARGET, succeeded};

/// `arguments`: `--counts` for a monitor that counts, and shows that in place of a comparison; `--small-pages` for turns in
/// which the host has only small pages for the ARM memory; `--small-code` for turns with small and with large ones for the monitor's, where the translated code is; `--code` to have the CPU count in ARM's code alone; `--file` for turns
/// with a translation file that an earlier start has filled; `--forgotten` for the same beside turns in which the host has to read that
/// from the disk again 20 times a second, as one with little memory does; `--rest` to start each case on an empty one, with some seconds of rest in it
/// and without, and then on what each left there; `--rounds N` to compare the others' times with the first `--before` one's round by round,
/// which holds on a host with other work too, and with `--file` beside it each on the file that a start of its own filled; `--wide` for wide machines, whose kernels have
/// 48 bits of address, as well as any of these; `--x86` for an x86-64 kernel that does the same beside them; `--before FILE` for another monitor to take turns with this tree's, as often as wanted; and the
/// names of cases, or none for all.
pub(crate) fn run(root: &Path, arguments: &[&str]) -> ExitCode {
    let (mut counts, mut small, mut code, mut x86) = (false, false, false, false);
    let mut small_code = false;
    let (mut stored, mut rest, mut forgotten) = (false, false, false);
    let mut wide = false;
    let (mut others, mut names) = (Vec::new(), Vec::new());
    let mut rounds = None;
    let mut arguments = arguments.iter();
    while let Some(&argument) = arguments.next() {
        match argument {
            "--counts" => counts = true,
            "--small-pages" => small = true,
            "--small-code" => small_code = true,
            "--code" => code = true,
            "--file" => stored = true,
            "--forgotten" => forgotten = true,
            "--rest" => rest = true,
            "--x86" => x86 = true,
            "--wide" => wide = true,
            "--rounds" => rounds = arguments.next(),
            "--before" => others.extend(arguments.next().copied()),
            name => names.push(name),
        }
    }
    // Not where `cargo xtask vm` has a monitor with self-tests.
    let target = root.join("target/case");
    // The kernel is a part of the monitor's self-tests, and this tree's own monitor stays what it is.
    let target_x86 = root.join("target/case-x86");
    let build_in = |target: &Path, what: &str, args: &[&str]| {
        let mut cargo = Command::new("cargo");
        cargo.args(["build", "--quiet", "--locked"]).args(args);
        let status = cargo
            .env("CARGO_TARGET_DIR", target)
            .current_dir(root)
            .status();
        succeeded(what, status)
    };
    let build = |what: &str, args: &[&str]| build_in(&target, what, args);
    let features = if counts {
        "--features=counts"
    } else {
        "--features="
    };
    let of_programs = if wide {
        "--features=wide"
    } else {
        "--features="
    };
    let for_monitor = format!("--target={TARGET}");
    let for_guest = format!("--target={GUEST_TARGET}");
    if !build(
        "building the monitor",
        &[
            "--profile=dist",
            "--package=monitor",
            features,
            &for_monitor,
        ],
    ) || !build(
        "building the ARM programs",
        &["--release", "--package=bare", of_programs, &for_guest],
    ) || !build(
        "building what starts them",
        &["--release", "--package=run-vm", "--example=case"],
    ) || x86
        && !build_in(
            &target_x86,
            "building the x86-64 kernel",
            &[
                "--profile=dist",
                "--package=monitor",
                "--features=selftest",
                &for_monitor,
            ],
        )
    {
        return ExitCode::FAILURE;
    }
    let file = |parts: [&str; 3]| -> PathBuf { target.join(parts.iter().collect::<PathBuf>()) };
    let mut cases = Command::new(file(["release", "examples", "case"]));
    if wide {
        cases.arg("--wide");
    }
    cases.arg(file([GUEST_TARGET, "release", "bare"]));
    if counts {
        cases.arg("--counts");
    } else if small {
        cases.arg("--small-pages");
    } else if small_code {
        cases.arg("--small-code");
    } else if code {
        cases.arg("--code");
    } else if stored && rounds.is_none() {
        cases.arg("--file");
    } else if forgotten {
        cases.arg("--forgotten");
    } else if rest {
        cases.arg("--rest");
    } else if let Some(rounds) = rounds {
        cases.args(["--rounds", rounds]);
        if stored {
            cases.arg("--file");
        }
    } else if x86 {
        let kernel: PathBuf = [TARGET, "dist", "monitor"].iter().collect();
        cases.arg("--x86").arg(target_x86.join(kernel));
    }
    // The others first: this tree's is told as a part of the first one's.
    cases
        .args(others)
        .arg(file([TARGET, "dist", "monitor"]))
        .arg("--")
        .args(names);
    if succeeded("the cases", cases.status()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
