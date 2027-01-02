//! Whether the monitor gives a program back what its vector registers had, by the code of the built file. The monitor's target has no
//! vector registers for Rust, so the program's stay in the CPU while the monitor answers a fault, an interrupt or a system register on a
//! short way (`way.rs` of the monitor). What still uses some is assembly: a hash, 16 bytes read at once, the C library's functions that the
//! compiler calls. Nothing in the sources says where that is inlined, or who calls it: up to beta 6 a hash could run on such a way, and lose
//! ten of them. So the disassembly is asked:
//!
//! 1. A function that writes such a register has kept all 256 bits of it before, and loads them again. Any other is named here, with why.
//! 2. No way from a short way's start leads to one that is named as it uses them for itself, but through `x86::keep_vectors`.
//!
//! A call by a pointer that no code on the way takes isn't seen. How many there are is told, so that a new one is.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::process::Command;

/// Parts of the names, as the linker has them, of those that write such registers for the program that goes on, and why.
const LOADS: &[(&str, &str)] = &[
    ("7monitor3way2go", "It loads the frame's, on the way in."),
    ("8selftest", "The tests' own, which play the program."),
    ("case_hash", "Another of theirs, in assembly alone."),
];
/// Those that write them for themselves, and keep nothing.
const USES: &[(&str, &str)] = &[(
    "6sha2566by_cpu",
    "Most who hash have no program's in the CPU. Whoever does goes through `keep_vectors`.",
)];
/// Where the short ways begin: their assembly calls these, with the program's still in the CPU.
const SHORT: &[&str] = &[
    "7monitor5traps4trap",
    "7monitor3way4eret",
    "7monitor3way3svc",
    "7monitor3way6tables",
    "7monitor3way5quick",
    "7monitor3way7to_stop",
];
/// It keeps them around what it calls.
const KEEPS: &str = "7monitor3x8612keep_vectors";
/// No program goes on behind these.
const ENDS: &[(&str, &str)] = &[
    (
        "_start",
        "The image's first byte, which addresses are told by.",
    ),
    (
        "__image",
        "The same byte's other name. Which of the two is shown isn't ours to say.",
    ),
    ("rust_begin_unwind", "A panic ends the monitor."),
    ("7monitor3log5crash", "So does this."),
    (
        "7Monitor5widen",
        "The machine goes on in another monitor, from what is in memory.",
    ),
];
/// Such registers that instructions without AVX-512 can name.
const ALL: u32 = 0xffff;

/// Looks at a built monitor. False if it may lose something of a program's, or can't be read.
pub(crate) fn are_kept(file: &Path) -> bool {
    let output = Command::new("objdump")
        .args(["-d", "-w", "-M", "intel", "--no-show-raw-insn"])
        .arg(file)
        .output();
    let text = match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        Ok(output) => {
            eprintln!(
                "xtask: objdump: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return false;
        }
        Err(error) => {
            eprintln!(
                "xtask: objdump, of GNU's binutils, says what the monitor does to vector registers: {error}"
            );
            return false;
        }
    };
    let functions = functions(&text);
    let by_pointer = by_pointer(&functions);
    let count: u32 = by_pointer.iter().map(|(_, count)| count).sum();
    println!(
        "xtask: the monitor's short ways have {count} calls by a pointer, in {} functions, which nobody follows here",
        by_pointer.len()
    );
    let problems = problems(&functions);
    for problem in &problems {
        eprintln!("xtask: a program's vector registers: {problem}");
    }
    problems.is_empty()
}

/// The functions on short ways that call what a pointer says, and how often.
fn by_pointer<'a>(functions: &BTreeMap<&'a str, Function<'a>>) -> Vec<(&'a str, u32)> {
    let starts = SHORT.iter().filter_map(|part| find(functions, part));
    let reached: BTreeSet<_> = starts
        .flat_map(|start| reached(functions, start).into_keys())
        .collect();
    let calls = reached
        .into_iter()
        .filter_map(|name| Some((name, functions.get(name)?.by_pointer)));
    calls.filter(|(_, count)| *count != 0).collect()
}

fn find<'a>(functions: &BTreeMap<&'a str, Function<'a>>, part: &str) -> Option<&'a str> {
    functions.keys().copied().find(|name| name.contains(part))
}

fn problems(functions: &BTreeMap<&str, Function<'_>>) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, function) in functions {
        let is_named = LOADS
            .iter()
            .chain(USES)
            .any(|(part, _)| name.contains(part));
        if let Some(loses) = function.loses
            && !is_named
        {
            problems.push(format!("{name} loses one, by `{loses}`"));
        }
    }
    // One that has another name now would no longer be looked at.
    let named = USES
        .iter()
        .map(|(part, _)| *part)
        .chain(SHORT.iter().copied());
    for part in named.chain([KEEPS, LOADS[0].0]) {
        if find(functions, part).is_none() {
            problems.push(format!(
                "no function is named {part}, as xtask/src/kept.rs has it"
            ));
        }
    }
    for start in SHORT.iter().filter_map(|part| find(functions, part)) {
        if let Some(way) = way(functions, start) {
            problems.push(format!(
                "a short way leads to one that keeps nothing: {way}"
            ));
        }
    }
    problems
}

/// The shortest way from `start` to one of [`USES`].
fn way(functions: &BTreeMap<&str, Function<'_>>, start: &str) -> Option<String> {
    let from = reached(functions, start);
    let end = from
        .keys()
        .find(|name| USES.iter().any(|(part, _)| name.contains(part)))?;
    let mut names = vec![*end];
    while let Some(Some(before)) = from.get(names[names.len() - 1]) {
        names.push(before);
    }
    names.reverse();
    Some(names.join(" > "))
}

/// All that code leads to from `start` on while a program's registers may be in the CPU, each with the one that it was first found by.
fn reached<'a>(
    functions: &BTreeMap<&'a str, Function<'a>>,
    start: &'a str,
) -> BTreeMap<&'a str, Option<&'a str>> {
    let mut from = BTreeMap::from([(start, None)]);
    let mut open = VecDeque::from([start]);
    while let Some(name) = open.pop_front() {
        let names = functions.get(name).map(|function| &function.names);
        for to in names.into_iter().flatten().copied() {
            let is_over = to.contains(KEEPS) || ENDS.iter().any(|(part, _)| to.contains(part));
            if !is_over && functions.contains_key(to) && !from.contains_key(to) {
                from.insert(to, Some(name));
                open.push_back(to);
            }
        }
    }
    from
}

#[derive(Default)]
struct Function<'a> {
    /// The first instruction after which something is lost.
    loses: Option<&'a str>,
    /// Whom it calls, jumps to or takes the address of.
    names: BTreeSet<&'a str>,
    /// How many calls and jumps it has to what a register or memory says.
    by_pointer: u32,
    /// The registers that it has kept, and those of them that have something else since the instruction of `last`: a bit for each.
    kept: u32,
    changed: u32,
    last: &'a str,
}

impl<'a> Function<'a> {
    fn take(&mut self, instruction: &'a str) {
        if let Some((_, name)) = instruction.rsplit_once('<')
            && let Some(name) = name.trim_end().strip_suffix('>')
        {
            self.names.insert(name.split('+').next().unwrap_or(name));
        }
        let (what, operands) = instruction.split_once(' ').unwrap_or((instruction, ""));
        let to = operands.trim_start();
        // Any other has a number there.
        if matches!(what, "call" | "jmp") && (to.starts_with('r') || to.contains('[')) {
            self.by_pointer += 1;
        }
        if what.starts_with("vzero") {
            return self.write(ALL, instruction);
        }
        let operands = operands.split('#').next().unwrap_or_default().trim();
        let first = operands.split(',').next().unwrap_or_default();
        let last = operands.rsplit(',').next().unwrap_or_default().trim();
        let is_move = what.starts_with("vmov");
        match register(first) {
            // These say something in the flags alone.
            _ if what.contains("comis") || what.contains("ptest") => {}
            None => {
                if let Some((n, true)) = register(last)
                    && is_move
                    && is_whole(first)
                {
                    self.kept |= bit(n);
                }
            }
            Some((n, true)) if is_move && is_whole(last) && self.kept & bit(n) != 0 => {
                self.kept &= !bit(n);
                self.changed &= !bit(n);
            }
            Some((n, _)) => self.write(bit(n), instruction),
        }
    }

    fn write(&mut self, registers: u32, instruction: &'a str) {
        self.changed |= registers & self.kept;
        self.last = instruction;
        if registers & !self.kept != 0 {
            self.loses.get_or_insert(instruction);
        }
    }

    fn end(&mut self) {
        if self.changed != 0 {
            self.loses.get_or_insert(self.last);
        }
    }
}

const fn bit(register: u32) -> u32 {
    1 << (register % 32)
}

/// Whether an operand is 32 bytes of memory.
fn is_whole(operand: &str) -> bool {
    operand.to_ascii_lowercase().contains("ymmword ptr")
}

/// The number of the vector register that an operand is, and whether it is one of 256 bits.
fn register(operand: &str) -> Option<(u32, bool)> {
    let operand = operand.trim();
    let is_wide = operand.starts_with("ymm");
    let number = ["xmm", "ymm", "zmm"]
        .iter()
        .find_map(|kind| operand.strip_prefix(kind))?;
    // Behind it may be a mask.
    let number = number.split('{').next()?;
    Some((number.parse().ok()?, is_wide))
}

/// All functions of what `objdump` says of a file.
fn functions(text: &str) -> BTreeMap<&str, Function<'_>> {
    let mut functions = BTreeMap::new();
    let mut now: Option<(&str, Function<'_>)> = None;
    for line in text.lines() {
        if let Some((_, instruction)) = line.split_once(":\t") {
            if let Some((_, function)) = &mut now {
                function.take(instruction.trim());
            }
        } else if let Some(name) = line
            .strip_suffix(">:")
            .and_then(|line| line.split_once(" <"))
            && let Some((name, mut function)) = now.replace((name.1, Function::default()))
        {
            function.end();
            functions.insert(name, function);
        }
    }
    if let Some((name, mut function)) = now {
        function.end();
        functions.insert(name, function);
    }
    functions
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with a function for each name, and these lines in them.
    fn file(functions: &[(&str, &[&str])]) -> String {
        let mut text = "\nmonitor:     file format elf64-x86-64\n".to_owned();
        for (name, lines) in functions {
            text += &format!("\n0000000000089590 <{name}>:\n");
            for line in *lines {
                text += &format!("   89590:\t{line}\n");
            }
        }
        text
    }

    /// All that has a name in the lists, and `others`.
    fn with(others: &[(&str, &[&str])]) -> Vec<String> {
        const GO: &[&str] = &["vmovaps xmm0,XMMWORD PTR [rdi]"];
        const HASH: &[&str] = &[
            "vzeroupper",
            "movdqa xmm8,XMMWORD PTR [rip+0x10]        # 1000 <swap>",
        ];
        let mut all: Vec<(&str, &[&str])> = vec![(LOADS[0].0, GO), (USES[0].0, HASH), (KEEPS, &[])];
        all.extend(SHORT.iter().map(|name| (*name, &[][..])));
        all.retain(|(name, _)| !others.iter().any(|(other, _)| other == name));
        all.extend(others);
        problems(&functions(&file(&all)))
    }

    #[test]
    fn what_is_kept_and_loaded_again_is_no_loss() {
        let kept: &[&str] = &[
            "vmovups YMMWORD PTR [rdx],ymm0",
            "vmovdqa xmm0,XMMWORD PTR [rcx]",
            "vmovq  rsi,xmm0",
            "vmovups ymm0,YMMWORD PTR [rdx]",
            "vmovups XMMWORD PTR [rdx],xmm3",
            "ret",
        ];
        assert_eq!(with(&[("reads", kept)]), <[String; 0]>::default());
        // As LLVM's writes it.
        let small = kept
            .iter()
            .map(|line| line.to_lowercase())
            .collect::<Vec<_>>();
        let small = small.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(with(&[("reads", &small)]), <[String; 0]>::default());
    }

    #[test]
    fn a_register_that_is_written_and_not_as_it_was_is_told_of() {
        let lost: [&[&str]; 6] = [
            &["movups xmm0,XMMWORD PTR [rsi]"],
            &["pxor   xmm1,xmm1"],
            &["vzeroupper"],
            // The upper half is lost.
            &[
                "vmovups XMMWORD PTR [rdx],xmm0",
                "vmovdqa xmm0,XMMWORD PTR [rcx]",
                "vmovups xmm0,XMMWORD PTR [rdx]",
            ],
            &[
                "vmovups YMMWORD PTR [rdx],ymm0",
                "vmovdqa xmm0,XMMWORD PTR [rcx]",
                "ret",
            ],
            &[
                "vmovups YMMWORD PTR [rdx],ymm0",
                "vmovdqa xmm1,XMMWORD PTR [rcx]",
                "vmovups ymm0,YMMWORD PTR [rdx]",
            ],
        ];
        for lines in lost {
            let told = with(&[("memcpy", lines)]);
            assert!(
                matches!(&told[..], [one] if one.starts_with("memcpy loses one")),
                "{lines:?}: {told:?}"
            );
        }
    }

    #[test]
    fn a_short_way_to_a_hash_goes_through_who_keeps_them() {
        let start = SHORT[0];
        let hashes: &[&str] = &["call   89590 <6sha2566by_cpu>"];
        let works: &[&str] = &["jmp    89590 <hashes+0x10>"];
        let told = with(&[
            (start, &["call   89590 <works>"]),
            ("works", works),
            ("hashes", hashes),
        ]);
        assert_eq!(
            told,
            [format!(
                "a short way leads to one that keeps nothing: {start} > works > hashes > 6sha2566by_cpu"
            )]
        );
        let kept: String = format!("lea    rdi,[rip+0x20]        # 1000 <{KEEPS}>");
        let ended = "call   89590 <rust_begin_unwind>";
        let address = "lea    rcx,[rip+0x20]        # 1000 <__image>";
        let fine: &[(&str, &[&str])] = &[
            (start, &[&kept, ended, address]),
            (KEEPS, hashes),
            ("__image", hashes),
            ("rust_begin_unwind", hashes),
        ];
        assert_eq!(with(fine), <[String; 0]>::default());
    }

    #[test]
    fn calls_by_a_pointer_are_counted_on_short_ways_alone() {
        let calls: &[&str] = &[
            "call   rax",
            "jmp    QWORD PTR [rip+0x18]        # 2d4f20 <words+0xe0>",
            "call   89590 <works>",
            "jmp    a9590",
        ];
        let text = file(&[
            (SHORT[1], &["call   89590 <works>"]),
            ("works", calls),
            ("others", calls),
        ]);
        assert_eq!(by_pointer(&functions(&text)), [("works", 2)]);
    }

    #[test]
    fn a_name_that_nobody_has_is_told_of() {
        let told = problems(&functions(&file(&[("other", &["ret"])])));
        assert_eq!(told.len(), USES.len() + SHORT.len() + 2, "{told:?}");
    }
}
