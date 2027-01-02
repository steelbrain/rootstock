//! `cargo xtask check`: every check a commit must pass, run side by side.

use std::io;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::manifests::{self, Library};
use crate::vectors;
use crate::vm;

/// One Cargo command. Cargo locks its target directory while it builds, so each step that builds
/// has a directory of its own and none waits for another.
struct Step {
    name: &'static str,
    args: &'static [&'static str],
    /// The packages it is for, as `-p` arguments; every one if `None`.
    packages: Packages,
    /// What follows `--`.
    rest: &'static [&'static str],
    target_dir: &'static str,
    env: &'static [(&'static str, &'static str)],
}

impl Step {
    /// Whether it only compiles or reads. Whatever is added to the list is one, unless it runs what it has built.
    fn is_lint(&self) -> bool {
        self.name == AUDIT || !matches!(self.args.first(), Some(&("nextest" | "test")))
    }
}

/// The step whose tests take as long as all others together.
const TESTS: &str = "tests";
/// The step that lints what is built for the machine it runs on.
const HOST: &str = "clippy";
/// The test that reads the sources for bounds that nobody counts.
const AUDIT: &str = "bounds";

/// Which steps to run.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Wanted {
    All,
    Part(Part),
    /// Those that only compile or read.
    Lints,
}

impl Wanted {
    fn has(self, step: &Step) -> bool {
        match self {
            Wanted::All => true,
            Wanted::Part(part) => part.has(step),
            Wanted::Lints => step.is_lint(),
        }
    }
}

/// A part of the check, so that machines can share it: each has a share of the workspace's tests, every Nth of their list, and of the
/// other steps. All N together are the check. The long tests stand side by side in that list, so each part has as many of them.
///
/// The tests are most of the work, so no part is without some: the slowest one says when a commit can land.
///
/// `cargo xtask vm` shares its tests in the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Part {
    number: usize,
    of: usize,
}

impl Part {
    /// From "2/3".
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (number, of) = text.split_once('/')?;
        let part = Self {
            number: number.parse().ok()?,
            of: of.parse().ok()?,
        };
        (1..=part.of).contains(&part.number).then_some(part)
    }

    pub(crate) fn is_first(self) -> bool {
        self.number == 1
    }

    /// Whether `step` is in this part. Those with one target directory stay together, as they share what they build.
    fn has(self, step: &Step) -> bool {
        let mut before: Vec<&str> = Vec::new();
        for other in STEPS {
            if other.target_dir == step.target_dir {
                break;
            }
            if !before.contains(&other.target_dir) {
                before.push(other.target_dir);
            }
        }
        step.name == TESTS || before.len() % self.of == self.number - 1
    }

    /// nextest's share of the tests. By `hash`, one of eight parts had five of the longest tests and took twice as long as others.
    pub(crate) fn share(self) -> String {
        format!("--partition=slice:{}/{}", self.number, self.of)
    }
}

/// Which packages a step is for. A step for none is left out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Packages {
    Workspace,
    Libraries,
    NoStd,
    /// The step's own arguments name them.
    Named,
}

const STEPS: &[Step] = &[
    Step {
        name: "format",
        args: &["fmt", "--check"],
        packages: Packages::Workspace,
        rest: &[],
        target_dir: "target",
        env: &[],
    },
    Step {
        name: HOST,
        args: &["clippy", "--all-targets", "--locked"],
        packages: Packages::Workspace,
        rest: DENY_WARNINGS,
        target_dir: "target/check-clippy",
        env: &[],
    },
    // Code for Linux on x86-64, where the translator's code runs, checked from any host.
    Step {
        name: "linux",
        args: &[
            "clippy",
            "--all-targets",
            "--locked",
            "--target=x86_64-unknown-linux-gnu",
        ],
        packages: Packages::Workspace,
        rest: DENY_WARNINGS,
        target_dir: "target/check-linux",
        env: &[],
    },
    // Code for a Mac, where the ARM chip's answers are recorded, checked from any host.
    Step {
        name: "mac",
        args: &[
            "clippy",
            "--all-targets",
            "--locked",
            "--target=aarch64-apple-darwin",
        ],
        packages: Packages::Workspace,
        rest: DENY_WARNINGS,
        target_dir: "target/check-mac",
        env: &[],
    },
    // Clippy stops before the assembler, and a Mac's differs from others. Libraries need no linker, so any host can
    // build them for it.
    Step {
        name: "mac code",
        args: &[
            "build",
            "--lib",
            "--locked",
            "--target=aarch64-apple-darwin",
        ],
        packages: Packages::Libraries,
        rest: &[],
        target_dir: "target/check-mac-code",
        env: &[],
    },
    // Code for an arm64 host, checked from any other.
    Step {
        name: "arm64",
        args: &[
            "clippy",
            "--all-targets",
            "--locked",
            "--target=aarch64-unknown-linux-musl",
        ],
        packages: Packages::Workspace,
        rest: DENY_WARNINGS,
        target_dir: "target/check-arm64",
        env: &[],
    },
    // The crates that go into the monitor, for the bare CPU it runs on.
    Step {
        name: "bare",
        args: &[
            "clippy",
            "--lib",
            "--locked",
            "--target=x86_64-unknown-none",
        ],
        packages: Packages::NoStd,
        rest: DENY_WARNINGS,
        target_dir: "target/check-bare",
        env: &[],
    },
    // The monitor itself, which is a program and so not among the libraries above: as users get it, and
    // with its self-tests.
    Step {
        name: "monitor",
        args: &[
            "clippy",
            "--locked",
            "--target=x86_64-unknown-none",
            "--package=monitor",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-bare",
        env: &[],
    },
    Step {
        name: "selftest",
        args: &[
            "clippy",
            "--locked",
            "--target=x86_64-unknown-none",
            "--package=monitor",
            "--features=selftest,counts,checks,work,late",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-bare",
        env: &[],
    },
    // The same linked: its script refuses what takes more room than QEMU has for it.
    Step {
        name: "linked",
        args: &[
            "build",
            "--locked",
            "--target=x86_64-unknown-none",
            "--package=monitor",
            "--features=selftest,counts,checks,work,late",
        ],
        packages: Packages::Named,
        rest: &[],
        target_dir: "target/check-bare",
        env: &[],
    },
    Step {
        name: "monitor-arm64",
        args: &[
            "clippy",
            "--locked",
            "--target=aarch64-unknown-none-softfloat",
            "--package=monitor-arm64",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-bare",
        env: &[],
    },
    // `cargo xtask speed --cost` alone builds it.
    Step {
        name: "count",
        args: &[
            "clippy",
            "--locked",
            "--all-targets",
            "--target=x86_64-unknown-linux-gnu",
            "--package=speed",
            "--package=xlate",
            "--features=speed/count,xlate/count,xlate/work",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-linux",
        env: &[],
    },
    // The disk's program for a PC without a system.
    Step {
        name: "disk",
        args: &[
            "clippy",
            "--locked",
            "--target=x86_64-unknown-none",
            "--package=disk",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-bare",
        env: &[],
    },
    // The ARM programs, for the bare ARM CPU.
    Step {
        name: "guests",
        args: &[
            "clippy",
            "--locked",
            "--target=aarch64-unknown-none-softfloat",
            "--package=bare",
        ],
        packages: Packages::Named,
        rest: DENY_WARNINGS,
        target_dir: "target/check-guests",
        env: &[],
    },
    Step {
        name: TESTS,
        // The cache's have a step of their own: here they'd get the features that the monitor's tests want of it.
        args: &["nextest", "run", "--locked", "--exclude=cache"],
        packages: Packages::Workspace,
        rest: &[],
        target_dir: "target/check-tests",
        env: &[],
    },
    // With chunks of the size that users get, which `orders` makes smaller.
    Step {
        name: "cache tests",
        args: &[
            "nextest",
            "run",
            "--locked",
            "--package=cache",
            "--features=cache/checks",
        ],
        packages: Packages::Named,
        rest: &[],
        target_dir: "target/check-cache",
        // Otherwise what any crate of the workspace asks for is on for all (.cargo/config.toml).
        env: &[("CARGO_RESOLVER_FEATURE_UNIFICATION", "selected")],
    },
    // Counting is a feature, so the tests of all don't have it.
    Step {
        name: "count tests",
        args: &[
            "nextest",
            "run",
            "--locked",
            "--package=xlate",
            "--test=count",
            "--test=work",
            "--features=xlate/count,xlate/work",
            // They run translated code, so on an ARM Mac there are none, which nextest takes for a mistake.
            if cfg!(target_arch = "x86_64") {
                "--no-tests=fail"
            } else {
                "--no-tests=pass"
            },
        ],
        packages: Packages::Named,
        rest: &[],
        target_dir: "target/check-tests",
        env: &[],
    },
    // One of the tests above, but it only reads, so it belongs to the lints as well.
    Step {
        name: AUDIT,
        args: &[
            "test",
            "--quiet",
            "--lib",
            "--locked",
            "--package=regret",
            "audit",
        ],
        packages: Packages::Named,
        rest: &[],
        target_dir: "target/check-doctests",
        env: &[],
    },
    // Cargo fails a doctest run that finds no library.
    Step {
        name: "doctests",
        args: &["test", "--doc", "--locked"],
        packages: Packages::Libraries,
        rest: &[],
        target_dir: "target/check-doctests",
        env: &[],
    },
    Step {
        name: "docs",
        args: &[
            "doc",
            "--no-deps",
            "--document-private-items",
            "--locked",
            "--target=x86_64-unknown-linux-gnu",
        ],
        packages: Packages::Workspace,
        rest: &[],
        target_dir: "target/check-docs",
        env: &[("RUSTDOCFLAGS", "-Dwarnings")],
    },
];

/// Our own checks, which only read the sources and take a tenth of a second.
const OWN: [(&str, Problems); 3] = [
    ("manifests", manifests::problems),
    ("vectors", vectors::problems),
    ("in QEMU", vm::problems),
];

const DENY_WARNINGS: &[&str] = &["--", "-Dwarnings"];

struct Outcome {
    name: &'static str,
    /// What to show of a failure, or `None` for a pass.
    failure: Option<String>,
    took: Duration,
}

/// Runs the wanted checks, prints each one's result as it ends, and fails if any failed.
pub(crate) fn run(root: &Path, wanted: Wanted) -> ExitCode {
    let start = Instant::now();
    let part = match wanted {
        Wanted::Part(part) => Some(part),
        Wanted::All | Wanted::Lints => None,
    };
    let libraries = match manifests::libraries(root) {
        Ok(libraries) => libraries,
        Err(error) => {
            eprintln!("xtask: listing the crates: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = Vec::new();
    thread::scope(|scope| {
        let (sender, outcomes) = mpsc::channel();
        for step in STEPS {
            // Nothing here is for Windows, and what needs Unix doesn't compile for it. The steps that name their target do.
            if !wanted.has(step) || (cfg!(windows) && step.name == HOST) {
                continue;
            }
            let Some(mut packages) = package_args(step.packages, &libraries) else {
                continue;
            };
            if step.name == TESTS {
                packages.extend(part.map(Part::share));
            }
            let sender = sender.clone();
            // Of a part the tests take the longest by far, so whoever waits for it sees each failure as it comes.
            let live = part.is_some() && step.name == TESTS;
            scope.spawn(move || sender.send(run_step(root, step, &packages, live)));
        }
        for (name, problems) in OWN {
            if part.is_some_and(|part| part.number > 1) {
                continue;
            }
            let sender = sender.clone();
            scope.spawn(move || sender.send(look(root, name, problems)));
        }
        drop(sender);
        for outcome in outcomes {
            let seconds = outcome.took.as_secs_f64();
            match outcome.failure {
                None => println!("ok      {:<10} {seconds:6.1} s", outcome.name),
                Some(output) => {
                    println!("FAILED  {:<10} {seconds:6.1} s\n{output}", outcome.name);
                    failed.push(outcome.name);
                }
            }
        }
    });
    let seconds = start.elapsed().as_secs_f64();
    let what = match wanted {
        Wanted::All | Wanted::Part(_) => "check",
        Wanted::Lints => "lints",
    };
    if failed.is_empty() {
        println!("{what} passed in {seconds:.1} s");
        ExitCode::SUCCESS
    } else {
        println!("{what} failed in {seconds:.1} s: {}", failed.join(", "));
        ExitCode::FAILURE
    }
}

/// Runs our own checks alone: what to look at before the rest is worth its minutes.
pub(crate) fn own(root: &Path) -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    for (name, problems) in OWN {
        if let Some(problems) = look(root, name, problems).failure {
            println!("FAILED  {name}\n{problems}");
            code = ExitCode::FAILURE;
        }
    }
    code
}

/// Cargo's arguments that choose `packages`, or `None` where the workspace has none of them.
fn package_args(packages: Packages, libraries: &[Library]) -> Option<Vec<String>> {
    if packages == Packages::Workspace {
        return Some(vec!["--workspace".to_owned()]);
    }
    if packages == Packages::Named {
        return Some(Vec::new());
    }
    let args: Vec<String> = libraries
        .iter()
        .filter(|library| packages == Packages::Libraries || library.no_std)
        .map(|library| format!("--package={}", library.name))
        .collect();
    (!args.is_empty()).then_some(args)
}

/// `live`: its output can be read as it comes.
fn run_step(root: &Path, step: &Step, packages: &[String], live: bool) -> Outcome {
    let start = Instant::now();
    // `cargo fmt` alone calls the workspace `--all`.
    let fmt = step.args.first() == Some(&"fmt");
    let to = || {
        if live {
            Stdio::inherit()
        } else {
            Stdio::piped()
        }
    };
    let output = Command::new("cargo")
        .args(step.args)
        .args(
            packages
                .iter()
                .map(|arg| if fmt { "--all" } else { arg.as_str() }),
        )
        .args(step.rest)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join(step.target_dir))
        .envs(step.env.iter().copied())
        .stdin(Stdio::null())
        .stdout(to())
        .stderr(to())
        .output();
    let failure = match output {
        Ok(output) if output.status.success() => None,
        Ok(output) => {
            let [out, error] = [output.stdout, output.stderr]
                .map(|text| String::from_utf8_lossy(&text).into_owned());
            Some(missing(step, &error).unwrap_or(out + &error))
        }
        Err(error) => Some(format!("cargo did not start: {error}")),
    };
    Outcome {
        name: step.name,
        failure,
        took: start.elapsed(),
    }
}

/// What to do if the step failed for want of its target's libraries. rustup brings those that
/// `rust-toolchain.toml` lists with a new toolchain only, not with one that is already there.
fn missing(step: &Step, error: &str) -> Option<String> {
    let target = step
        .args
        .iter()
        .find_map(|argument| argument.strip_prefix("--target="))?;
    let lacks = error.contains(&format!("the `{target}` target may not be installed"));
    lacks.then(|| {
        format!("This machine's toolchain lacks {target}. Run `rustup target add {target}` in the repository.")
    })
}

/// What is wrong in the files under a directory, a line each.
type Problems = fn(&Path) -> io::Result<Vec<String>>;

fn look(root: &Path, name: &'static str, problems: Problems) -> Outcome {
    let start = Instant::now();
    let failure = match problems(root) {
        Ok(problems) if problems.is_empty() => None,
        Ok(problems) => Some(problems.join("\n")),
        Err(error) => Some(format!("reading the files: {error}")),
    };
    Outcome {
        name,
        failure,
        took: start.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_together_are_the_whole_check() {
        for of in 1..5 {
            let parts: Vec<Part> = (1..=of)
                .map(|number| Part::parse(&format!("{number}/{of}")).unwrap())
                .collect();
            for step in STEPS {
                let with = parts.iter().filter(|part| part.has(step)).count();
                // Each step once, and a share of the tests in each part.
                let expected = if step.name == TESTS { of } else { 1 };
                assert_eq!(with, expected, "{}", step.name);
            }
            let shares: Vec<String> = parts.iter().map(|part| part.share()).collect();
            let all: Vec<String> = (1..=of)
                .map(|share| format!("--partition=slice:{share}/{of}"))
                .collect();
            assert_eq!(shares, all);
        }
    }

    #[test]
    fn no_step_that_only_compiles_is_left_out_of_the_lints() {
        let (lints, others): (Vec<&Step>, Vec<&Step>) =
            STEPS.iter().partition(|step| Wanted::Lints.has(step));
        let is = |step: &Step, kind: &str| step.args.first() == Some(&kind);
        for kind in ["fmt", "clippy", "build", "doc"] {
            assert!(lints.iter().any(|step| is(step, kind)), "{kind}");
        }
        for step in others {
            assert!(is(step, "nextest") || is(step, "test"), "{}", step.name);
        }
        // And nothing that takes minutes to run.
        let tests = lints
            .iter()
            .filter(|step| is(step, "nextest") || is(step, "test"));
        assert_eq!(tests.map(|step| step.name).collect::<Vec<_>>(), [AUDIT]);
    }

    #[test]
    fn a_part_that_would_leave_something_out_is_refused() {
        for text in ["", "1", "0/3", "4/3", "1/0", "-1/3", "a/b"] {
            assert_eq!(Part::parse(text), None, "{text}");
        }
    }
}
