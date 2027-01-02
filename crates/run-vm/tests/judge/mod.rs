//! The ARM programs of `bare` in a machine, and whether they saw what they see on a real chip: the same on every host.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "clippy sees no test in a file beside one"
)]
use abi::Span;
use bare::{LOAD, Program, RAM, RAM_LEN, differences};
use run_vm::{End, Machine, Outcome};
use std::fmt::Write;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::iter::repeat;

/// What is in the lines in which the monitor differs on purpose (docs/differences.md, section 6): the stack
/// pointer's alignment is not checked, nor an address's while the MMU is off, and programs may always
/// zero blocks and read the counter.
const KNOWN: &[&str] = &[
    "a misaligned sp_el0, ld",
    "with sp misaligned",
    " and 8: Some",
    "ldr q0, [x0] at 8",
    "el0 dc zva",
    "el0 cntvct_el0",
];

/// What is in the lines that may say "ok" where the chip has an alignment fault: in a device's memory,
/// under SCTLR_EL1.A, and for an ordered access over the edge of 16 bytes.
const UNALIGNED: &[&str] = &[
    "device: ldr",
    "checked: ldr",
    "  el0 ldr",
    "  ldp x at 4",
    "  dc zva",
    "  ldar over 16 bytes",
];

/// The chip's answer, with "ok" for each alignment fault that `given` may do without. What a program couldn't try on this host is no
/// difference either, but it is told.
fn excused(answer: &str, given: &str) -> String {
    let mut given = given.lines();
    let mut text = String::new();
    for line in answer.lines() {
        let got = given.next().unwrap_or_default();
        if let Some(what) = got.strip_suffix(": not tried")
            && line.starts_with(what)
        {
            println!("  {got}: the host had no CPUs for it");
            text += got;
            text.push('\n');
            continue;
        }
        let may = UNALIGNED.iter().any(|known| line.contains(known));
        for (word, got) in line.split(' ').zip(got.split(' ').chain(repeat(""))) {
            // The syndrome of a data abort, of a load or of a store.
            let unaligned = matches!(word, "96000021" | "96000061" | "92000021");
            text += if may && unaligned && got == "ok" {
                got
            } else {
                word
            };
            text.push(' ');
        }
        text.pop();
        text.push('\n');
    }
    text
}

fn compared(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.starts_with('#') && !KNOWN.iter().any(|known| line.contains(known)))
        .collect()
}

pub(crate) fn file(variable: &str) -> Vec<u8> {
    let path = std::env::var_os(variable).expect("run this by `cargo xtask vm`");
    std::fs::read(path).unwrap()
}

/// How much the monitor has beside translated code.
pub(crate) const HEAP: u64 = 64 << 20;

/// A machine that runs one of the ARM programs.
pub(crate) fn of_program(
    monitor: &[u8],
    programs: &[u8],
    number: usize,
    program: &Program,
) -> Machine<'static> {
    let mut machine = Machine::new(monitor.to_vec());
    machine.heap = HEAP;
    machine.cpus = program.cpus;
    machine.ram = Span {
        at: RAM,
        len: RAM_LEN,
    };
    machine.load.push((LOAD, programs.to_vec()));
    machine.arm_entry = LOAD;
    machine.arm_x0 = number as u64;
    machine
}

/// What a kernel with 48 bits of address wrote, as the chip's would have: those recordings are of one with 47, which has the same memory at
/// other addresses.
fn with_47_bits(text: &str) -> String {
    const APART: u64 = 0xff80_0000_0000;
    let is_digit = |letter: char| letter.is_ascii_hexdigit();
    text.split_inclusive(|letter| !is_digit(letter))
        .map(|part| {
            let (number, rest) = part.split_at(part.rfind(is_digit).map_or(0, |last| last + 1));
            match u64::from_str_radix(number, 16) {
                // Bits 56 to 63 may be a tag.
                Ok(at) if number.len() == 16 && at >> 47 & 511 == 0x1fe => {
                    format!("{:016x}{rest}", at + APART)
                }
                _ => part.to_owned(),
            }
        })
        .collect()
}

/// Without the addresses where the halves end: another one with 48 bits.
fn without_ends(text: &str) -> String {
    let ends = ["nothing above the low", "nothing below the high"];
    text.lines()
        .map(|line| match line.split_once(" far ") {
            Some((begin, rest)) if ends.iter().any(|end| line.contains(end)) => {
                let rest = rest.split_once(',').map_or("", |its| its.1);
                format!("{begin}{rest}\n")
            }
            _ => format!("{line}\n"),
        })
        .collect()
}

/// What the monitor's log says of a program that has gone out of its translated code. One that leaves its own return stack alone never does.
pub(crate) const ASTRAY: &str = "went out of its translated code";

/// Adds a line to the file that `ROOTSTOCK_BLIND` names if the monitor looked: which test it was, and how often it forgot which `ic`s there
/// were. `cargo xtask vm --checks` adds them up, as nobody reads what a test that passes has said.
pub(crate) fn note_forgotten(log: &str) {
    let Some(file) = std::env::var_os("ROOTSTOCK_BLIND").filter(|file| !file.is_empty()) else {
        return;
    };
    if let Some(times) = forgotten(log) {
        let thread = std::thread::current();
        let line = format!("{times} {}\n", thread.name().unwrap_or("?"));
        let file = OpenOptions::new().create(true).append(true).open(file);
        // At once, as other tests write there too.
        file.unwrap().write_all(line.as_bytes()).unwrap();
    }
}

/// How often the monitor forgot all `ic`s, by what it said last. `None` from one that doesn't look.
fn forgotten(log: &str) -> Option<u64> {
    let last = log.lines().rfind(|line| line.contains("checks: BLIND: "));
    let times = last.map(|line| {
        let words = line.split_whitespace().zip(line.split_whitespace().skip(1));
        let counts = words.filter(|&(_, next)| next == "times");
        counts
            .filter_map(|(count, _)| count.parse::<u64>().ok())
            .sum()
    });
    times.or_else(|| log.contains("checks: ").then_some(0))
}

/// Where a program's run is not what the chip's was, as text. `is_wide`: its kernel has 48 bits of address.
pub(crate) fn judge(program: &Program, outcome: &Outcome, is_wide: bool) -> Option<String> {
    let mut text = String::new();
    let mut given = compared(&outcome.console);
    let mut answer = compared(program.answer);
    if is_wide {
        (given, answer) = (without_ends(&with_47_bits(&given)), without_ends(&answer));
    }
    let expected = excused(&answer, &given);
    if let Some(difference) = differences(&expected, &given) {
        writeln!(text, "{difference}").unwrap();
    }
    // From a monitor that looks: `cargo xtask vm --checks`.
    note_forgotten(&outcome.log);
    for line in outcome.log.lines().filter(|line| line.contains(ASTRAY)) {
        writeln!(text, "{line}").unwrap();
    }
    for line in outcome.log.lines().filter(|line| line.contains("checks: ")) {
        println!("{line}");
        if line.contains("WRONG") {
            writeln!(text, "{line}").unwrap();
        }
    }
    if outcome.end != End::Off {
        // Behind the first line that differs may be what it found itself.
        writeln!(
            text,
            "ended by {:?}\n{}\n{}{}",
            outcome.end, outcome.console, outcome.log, outcome.cpus
        )
        .unwrap();
    }
    // Which variants went wrong, and how long some things took.
    let remarks = outcome.console.lines().filter(|line| line.starts_with('#'));
    remarks.for_each(|line| println!("  {line}"));
    (!text.is_empty()).then_some(text)
}
