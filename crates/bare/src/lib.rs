//! Small ARM programs that run without an operating system, each about one subject, and what a real
//! chip made of them.
//!
//! The programs are one flat file, `src/main.rs` built for `aarch64-unknown-none-softfloat`. It is
//! loaded at [`LOAD`] and entered there, at EL1 with the MMU off and interrupts masked, with the
//! program's number in the lower half of `x0`: its place in [`PROGRAMS`]. The 16 bits above say how many times
//! as much as usual those are to do that look for races, or 0. The program writes what it saw to the serial port and switches the machine off by PSCI.
//!
//! What it writes is to be the same on every correct machine. Where the architecture leaves a
//! choice, the program hides it or says so in a line with a `#` in front, and [`differences`] skips
//! those. `Program::answer` is what an M3 gave under Apple's hypervisor (`cargo xtask referee`).
#![no_std]

#[cfg(test)]
extern crate std;

use core::fmt;

pub mod halves;
pub mod relay;

/// Where everything is in a machine.
struct Board {
    ram: u64,
    serial: u64,
    distributor: u64,
    redistributors: u64,
}

/// QEMU's `virt`, which our own machines are like, or its `vmapple` with `BARE_BOARD=vmapple` at the build.
const BOARD: Board = match option_env!("BARE_BOARD") {
    None => Board {
        ram: 0x4000_0000,
        serial: 0x0900_0000,
        distributor: 0x0800_0000,
        redistributors: 0x080a_0000,
    },
    Some(_) => Board {
        ram: 0x1_0000_0000,
        serial: 0x2001_0000,
        distributor: 0x1000_0000,
        redistributors: 0x1001_0000,
    },
};

/// The machine: the memory, at least [`RAM_LEN`] bytes, the serial port, a PL011, and the interrupt
/// controller with 0x20000 bytes for each vCPU's redistributor.
pub const RAM: u64 = BOARD.ram;
pub const RAM_LEN: u64 = 256 << 20;
/// 512 MiB that the machine has for cases only. It starts with zeros, and no table of [`RAM`]'s has it.
pub const FAR: u64 = RAM + 0x4000_0000;
pub const FAR_LEN: u64 = 512 << 20;
pub const SERIAL: u64 = BOARD.serial;
pub const GICD: u64 = BOARD.distributor;
pub const GICR: u64 = BOARD.redistributors;
/// Where the file goes and its first instruction is. The memory before it and behind it is the
/// programs' own.
pub const LOAD: u64 = RAM + 0x20_0000;
/// The first instructions of a kernel whose own addresses have 48 bits, for anywhere in the memory. Then it waits for ever.
pub const TOO_WIDE: [u32; 8] = [
    0xd280_0200, // movz x0, #16
    0xf2b0_0200, // movk x0, #0x8010, lsl #16
    0xd518_2040, // msr tcr_el1, x0: 48 bits in both halves, with pages of 4 KiB
    0xd538_1001, // mrs x1, sctlr_el1
    0xb240_0021, // orr x1, x1, #1
    0xd518_1001, // msr sctlr_el1, x1: the MMU is on
    0xd503_3fdf, // isb
    0x1400_0000, // b .
];
/// The serial port's interrupt, an SPI from 0.
pub const SERIAL_SPI: u32 = 1;

/// How many vCPUs the programs have that look for races on several: 4, as in the recordings, or `BARE_CPUS=8` at the
/// build. Or 3, for a machine with 3 CPUs to spare: a race needs vCPUs that run at the same time.
pub const RACERS: usize = match option_env!("BARE_CPUS") {
    None => 4,
    Some(count) => match count.as_bytes() {
        [] | [b'4'] => 4,
        [b'3'] => 3,
        [b'8'] => 8,
        _ => panic!("BARE_CPUS is 3, 4 or 8"),
    },
};

/// The same for `order`, which has tests of 4.
pub const ORDERED: usize = if RACERS < 4 { 4 } else { RACERS };

pub struct Program {
    pub name: &'static str,
    /// How many vCPUs it needs.
    pub cpus: u32,
    /// What the chip answered, or nothing yet.
    pub answer: &'static str,
}

macro_rules! programs {
    ($($name:literal $cpus:tt)*) => {
        &[$(Program {
            name: $name,
            cpus: $cpus as u32,
            answer: include_str!(concat!("../answers/", $name, ".txt")),
        }),*]
    };
}

/// All programs. `x0` at the start is a place in this list.
pub const PROGRAMS: &[Program] = programs! {
    "exceptions" 1
    "registers" 1
    "psci" 4
    "paging-16k" 1
    "paging-4k" 1
    "floating" 1
    "timers" 1
    "interrupts" 1
    "interrupts-smp" 4
    "exclusives" 4
    "code" 4
    "order" ORDERED
    "order-first" ORDERED
    "order-last" ORDERED
    "order-all" ORDERED
    "order-el0" ORDERED
    "order-el0-first" ORDERED
    "order-el0-last" ORDERED
    "order-el0-all" ORDERED
    "remap" RACERS
    "overtaken" 2
    "recode" RACERS
    "regions" RACERS
    "straddle-16k" 4
    "straddle-4k" 4
    "signed" 1
    "again" 1
    "again-smp" 2
    "endings" RACERS
    "wakes" RACERS
    "handoff" RACERS
    "threads" RACERS
    "devices" 1
    "tables" 1
    "whole" 1
    "keys" RACERS
    "pieces" 1
    "gaps" RACERS
    "evicted" RACERS
    "wide" RACERS
    "pointers" 2
    "hot" RACERS
    "allocator" RACERS
    "messages" 4
    "kicked" RACERS
    "rests" 2
    "steps" 1
    "halves" 1
    "points" 2
};

/// A program that measures, for `cargo xtask case`. Nobody compares what it writes.
pub struct Case {
    pub name: &'static str,
    pub cpus: u32,
    /// MiB that the monitor needs for its code and notes, if that is more than for the others.
    pub room: u64,
    /// The monitor's self-test, if there is one, that does the same as an x86-64 kernel: what an ordinary guest pays for it.
    pub x86: &'static [u64],
}

/// The case that needs a machine with a disk: `cargo xtask disk`.
pub const DISK: &str = "disk";
/// In the number of its rounds: beside writes to the flash memory.
pub const BESIDE_FLASH: u64 = 1 << 31;
/// The one that needs a machine with the AES engine of `vmapple`, and from which number in the upper half of `x0` on it is a test.
pub const ENGINE: &str = "engine";
pub const COMPARED: u64 = 16;

macro_rules! cases {
    ($($name:literal $cpus:literal $(room $room:literal)? $(x86 $x86:literal)?)*) => {
        &[$(Case { name: $name, cpus: $cpus, room: 0 $(+ $room)?, x86: &[$($x86)?] }),*]
    };
}

/// In the upper half of a case's `x0`: the monitor counts, and is to tell of each part by itself.
pub const COUNTED: u64 = 2;
/// The word of `hlt #0x7a15`: the monitor for tests has in X0 behind it how often this vCPU has left translated code. To others it is undefined.
pub const ASK_LEFT: u32 = 0xd440_0000 | 0x7a15 << 5;
/// The word of `hlt #0x7a16`: behind it X0 is the address by which a program would come to where the vCPU whose number was there has its registers,
/// if the monitor is that for tests. To others it is undefined.
pub const ASK_WINDOW: u32 = 0xd440_0000 | 0x7a16 << 5;

/// All cases. Their places for `x0` are behind those of [`PROGRAMS`].
pub const CASES: &[Case] = cases! {
    "all" 1
    "apps" 1
    "atomics" 4
    "back" 8 room 3840
    "branches" 1
    "calls" 1
    "day" 2
    "device" 1
    "engine" 2
    "disk" 1
    "exits" 1
    "timer" 1 x86 11
    "wake" 2 x86 12
    "events" 4 x86 13
    "hash" 1 x86 14
    "invalid" 1
    "stops" 1
    "inside" 1
    "far" 1
    "prefetch" 1
    "full" 8
    "rush" 8
    "kernel-calls" 1
    "kernel-code" 1 room 1024
    "kicks" 4
    "late" 8
    "lookup" 1
    "numbers" 1
    "own-page" 4
    "click" 4
    "opening" 4
    "send" 1
    "switch" 1
    "range" 2
    "relay" 2 x86 17
    "remainder" 1
    "words" 1
    "page" 4
    "parts" 1
    "asks" 4
    "window" 2
    "clash" 2
    "clock" 4
    "products" 1
    "fill" 4
    "missed" 1
    "ends" 4
    "slept" 4
    "slide" 4
    "begins" 4
    "alive" 1 room 2048
    "opens-again" 4 room 2048
    "forks" 5
    "tiny" 1
    "begin" 4
    "jit" 4
    "aged" 4
    "imports" 1
    "sides" 1
    "straight" 1
    "ways" 1
    "crowd" 8
    "copies" 1
    "queue" 14
    "queue-of-8" 8
    "retain" 8
    "retain-on-14" 14
    "take" 8
    "write" 8
    "drag" 4
    "blocks" 1
    "one-block" 1
    "left-blocks" 1
    "pairs" 8
    "starts" 8 room 1024
    "turned" 1
    "large" 1
    "in-use" 1
    "sparse" 1
    "reopened" 1 room 2048
    "reopened-full" 1
};

/// The first line in which two answers differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Difference<'a> {
    /// The two lines before it, the first of them empty where there is only one.
    pub before: [&'a str; 2],
    /// `None`: the answer has ended.
    pub expected: Option<&'a str>,
    pub given: Option<&'a str>,
}

impl fmt::Display for Difference<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for line in self.before.iter().filter(|line| !line.is_empty()) {
            writeln!(f, "         {line}")?;
        }
        writeln!(f, "expected {}", self.expected.unwrap_or("(the end)"))?;
        write!(f, "got      {}", self.given.unwrap_or("(the end)"))
    }
}

/// Where `given` is first not what `expected` is. Lines that begin with `#` do not count.
#[must_use]
pub fn differences<'a>(expected: &'a str, given: &'a str) -> Option<Difference<'a>> {
    let lines = |text| str::lines(text).filter(|line| !line.starts_with('#'));
    let (mut wanted, mut got) = (lines(expected), lines(given));
    let mut before = [""; 2];
    loop {
        let (expected, given) = (wanted.next(), got.next());
        if expected != given {
            return Some(Difference {
                before,
                expected,
                given,
            });
        }
        before = [before[1], expected?];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;
    use std::vec::Vec;

    #[test]
    fn equal_answers_differ_in_nothing_but_their_remarks() {
        assert_eq!(differences("a\n# one\nb\n", "# two\na\nb\n"), None);
    }

    #[test]
    fn the_first_other_line_is_shown_with_those_before_it() {
        let text = |a, b| differences(a, b).map(|d| d.to_string());
        let shown = "         b\n         c\nexpected d\ngot      e";
        assert_eq!(text("a\nb\nc\nd\n", "a\nb\nc\ne\n").as_deref(), Some(shown));
        let shown = "         a\nexpected b\ngot      (the end)";
        assert_eq!(text("a\nb\n", "a\n").as_deref(), Some(shown));
        assert!(differences("a\n", "a\nb\n").is_some());
    }

    /// A unit ends where a page does, so a small loop across two of them pays for that in each turn: one took 38 instructions in place of 21 as
    /// other cases were added, and looked like a slower monitor. The code of a case that is copied to a page of its own is `global_asm!`.
    #[test]
    fn loops_that_cases_time_are_aligned_so_that_no_page_ends_in_them() {
        let cases = concat!(env!("CARGO_MANIFEST_DIR"), "/src/cases");
        let (mut loops, mut wrong) = (0, Vec::new());
        let mut left = Vec::from([std::path::PathBuf::from(cases)]);
        while let Some(path) = left.pop() {
            if path.is_dir() {
                let inside = std::fs::read_dir(path).unwrap();
                left.extend(inside.map(|entry| entry.unwrap().path()));
                continue;
            }
            // Beside them lies what some include.
            if path.extension().is_none_or(|kind| kind != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (at, _) in text
                .match_indices(" asm!(")
                .chain(text.match_indices("::asm!("))
            {
                let code = &text[at..];
                let code = &code[..code
                    .find("options(")
                    .or(code.find("=> _"))
                    .unwrap_or(code.len())];
                // A jump back to a local label, as in "b.ne 2b". A store-exclusive that is tried again goes by `cbnz`, and is no loop.
                let goes_back = code.split('"').any(|line| {
                    let label = line
                        .rsplit(' ')
                        .next()
                        .and_then(|last| last.strip_suffix('b'));
                    let is_local = |label: &str| {
                        !label.is_empty() && label.bytes().all(|c| c.is_ascii_digit())
                    };
                    line.starts_with("b.") && label.is_some_and(is_local)
                });
                loops += usize::from(goes_back);
                if goes_back && !code.contains(".balign") {
                    let line = text[..at].lines().count();
                    wrong.push(std::format!("{}:{line}", path.display()));
                }
            }
        }
        assert!(loops > 6, "{loops} loops");
        assert_eq!(wrong, [""; 0]);
    }
}
