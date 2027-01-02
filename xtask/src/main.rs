//! The repository's tooling, run as `cargo xtask <command>`.

mod arm64;
mod budget;
mod case;
mod check;
mod disk;
mod frames;
mod kept;
mod manifests;
mod programs;
mod referee;
mod slips;
mod speed;
mod vectors;
mod vm;

use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  arm64    build the tests that need an arm64 Linux machine; [HOST [NAME...]] runs them there, by ssh
  budget   what a run's time went to, from the log of a monitor that counts: LOG [FROM TO]
  case     how long the slow cases of real systems take, each as a small ARM program without a system: [NAME...],
           --before MONITOR to take turns with another monitor's file, --x86 for an x86-64 kernel beside it,
           --counts for what the time went to
  check    format, lints, docs and every test, side by side: what a commit must pass
           --part K/N is a share of it, for N machines side by side, each with some of the tests and of the rest;
           --lints is every step that only compiles or reads; --own takes a second, for what only reads the sources
  disk     what one read of a virtual machine's disk takes, beside an x86-64 machine: ROOTSTOCK_QEMU names a QEMU with the
           accelerator, ROOTSTOCK_QEMU_PC one for x86-64; [WAY...] says how QEMU reads, and `storm`
           looks for lost interrupts instead: crates/disk/README.md
  frames   what the functions of the monitor take of a stack, as users get it, and whether one takes too much
  programs real programs through run-user: `make DIR` on an ARM host, then `run DIR` or `speed DIR`
  referee  run the ARM programs of `bare` on an ARM Mac's own CPU; --record keeps what they say
  slips    whether the tests find mistakes that are planted in a copy: in which store-exclusives go by the value, in floating point, and in when
           a vCPU may run which code; [PACKAGE...] for those that its tests are to find
  speed    how fast translated programs are beside this CPU's own, on x86-64 Linux: [NAME...] for some
           alone, --hot NAME for where one's time goes, --vm [NAME...] for Linux on the monitor as well,
           --kernel [NAME...] for what its kernel does beside that of an ordinary machine,
           --where NAME... for what one of these leaves translated code for,
           --whole LINES DIRECTORY for whole programs, or behind --where
  vm       build the monitor and run its tests on KVM, on a Linux host with /dev/kvm: [--checks | --counts | --work | --late] and
           then nothing for all of them, [NAME...] for some, or --part K/N for a share of all, for N machines side by side
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() else {
        eprintln!("xtask: its package has no parent directory");
        return ExitCode::FAILURE;
    };
    match args.as_slice() {
        ["arm64", args @ ..] => arm64::run(root, args),
        ["budget", args @ ..] => budget::run(args),
        ["case", args @ ..] => case::run(root, args),
        ["check"] => check::run(root, check::Wanted::All),
        ["check", "--own"] => check::own(root),
        ["check", "--lints"] => check::run(root, check::Wanted::Lints),
        ["check", "--part", part] => match check::Part::parse(part) {
            Some(part) => check::run(root, check::Wanted::Part(part)),
            None => {
                eprintln!("xtask: --part takes a part and how many there are: 1/3");
                ExitCode::from(2)
            }
        },
        ["disk", ways @ ..] => disk::run(root, ways),
        ["frames"] => frames::run(root),
        ["programs", args @ ..] => programs::run(root, args),
        ["referee", args @ ..] => referee::run(root, args),
        ["slips", packages @ ..] => slips::run(root, packages),
        ["speed", rest @ ..] => speed::run(root, rest),
        ["vm", tests @ ..] => vm::run(root, tests),
        ["help" | "-h" | "--help"] => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
