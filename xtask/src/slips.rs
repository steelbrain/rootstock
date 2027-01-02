//! `cargo xtask slips [PACKAGE]`: whether the random programs and planned orders of some tests find a mistake in what they are there for. A copy
//! of the tree gets one mistake after the other.

use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};

struct Slips {
    /// Whose tests are to find them.
    package: &'static str,
    /// The file that gets them.
    file: &'static str,
    /// What Cargo is to test, and with what in the environment.
    test: &'static [&'static str],
    many: (&'static str, &'static str),
    /// What is wrong then, what stands there, and what in its place.
    all: &'static [(&'static str, &'static str, &'static str)],
}

const SLIPS: [Slips; 9] = [
    PAIRS, ZEROS, LANES, SHORT, NANS, MARKS, WAYS, NUMBERS, SENDER,
];

/// Which store-exclusives go by the value.
const PAIRS: Slips = Slips {
    package: "xlate",
    file: "crates/xlate/src/region.rs",
    test: &["--test=depends"],
    many: ("DEPENDS", "60"),
    all: &[
        (
            "a load by an address made of the value is as any other",
            "if by_it || loads && by_old {",
            "if by_it {",
        ),
        (
            "what is made of such a load is forgotten",
            "if by_it || loads && by_old {",
            "if loads && by_old {",
        ),
        (
            "the value is lost in memory",
            "by_old || loads && held.is_stored ||",
            "by_old ||",
        ),
        (
            "nothing is made of the value",
            "by_old || loads && held.is_stored ||",
            "loads && held.is_stored ||",
        ),
        (
            "FPSR is made of nothing",
            " || is_flags(&step.inst) {",
            " {",
        ),
        ("such a load may be stored", "|| stores && by_it {", "{"),
        (
            "such a load may choose between two stores",
            "!(by_it && leads(straight_on(steps, at)) && leads(step.to()))",
            "true",
        ),
        (
            "the value is lost in the system's registers",
            "Inst::Exc { .. } => !is_empty || by_old,",
            "Inst::Exc { .. } => !is_empty,",
        ),
        (
            "such a load is forgotten where it is reckoned with",
            "after.by_it = after.by_it | step.defs;",
            "if loads {\n            after.by_it = after.by_it | step.defs;\n        }",
        ),
    ],
};

const LEARNT: &[&str] = &["--release", "--lib", "learnt"];

/// What floating-point code does with numbers that x86 leaves to it.
const ZEROS: Slips = Slips {
    package: "xlate",
    file: "crates/xlate/src/fp.rs",
    test: LEARNT,
    many: ("LEARNT", "6000"),
    all: &[
        (
            "a quotient that may be of zeros is taken for a number",
            "number_bits(Lanes::One, size)));\n        self.write_float(vd, size, to, clean);\n        self.numbers_from_one(known == [true; 2] && !learnt,",
            "number_bits(Lanes::One, size)));\n        self.write_float(vd, size, to, clean);\n        self.numbers_from_one(known == [true; 2],",
        ),
        (
            "a product that may be of zero and infinity is taken for a number",
            "vn, vm);\n        self.write_float(vd, size, to, clean);\n        self.numbers_from_one(known == [true; 2] && !learnt,",
            "vn, vm);\n        self.write_float(vd, size, to, clean);\n        self.numbers_from_one(known == [true; 2],",
        ),
        (
            "half a large integer forgets its last bit",
            "Alu::And, RCX, 1)",
            "Alu::And, RCX, 0)",
        ),
        (
            "a number next to the limit is not rounded to it",
            "power_top(size, exponent) - u32::from(near)",
            "power_top(size, exponent)",
        ),
        (
            "a comparison under a condition loses the flags before it has looked at all",
            "self.flushes() && self.meets_nans();",
            "false && self.meets_nans();",
        ),
    ],
};

/// The same for lanes.
const LANES: Slips = Slips {
    package: "xlate",
    file: "crates/xlate/src/fp/lanes.rs",
    test: LEARNT,
    many: ("LEARNT", "6000"),
    all: &[
        (
            "zero times infinity is infinity",
            "self.asm.vector(VPANDN, to, t, factor);",
            "self.asm.vector(VPAND, to, t, factor);",
        ),
        (
            "what is rounded to zero is out of reach",
            "Round::N => (LESS, power(Size::S, -1) | sign)",
            "Round::N => (LESS_OR_EQUAL, power(Size::S, -1) | sign)",
        ),
        (
            "a lane out of reach is told to nobody",
            "self.asm.alu_imm(Width::B32, Alu::Or, fpsr, 1);",
            "self.asm.alu_imm(Width::B32, Alu::Or, fpsr, 0);",
        ),
        (
            "a number with bits behind the point is too large for them",
            "} else { 127 } - i32::from(fbits);",
            "} else { 127 };",
        ),
        (
            "half is not rounded away from zero",
            "        self.round_lanes_away(shape, t, n);\n        self.cut_doubles(shape, vd, t);",
            "        self.round_lanes_away(shape, t, n);\n        self.cut_doubles(shape, vd, n);",
        ),
        (
            "zero has no root",
            "const LESS_QUIET: u8 = 0x11;",
            "const LESS_QUIET: u8 = 0x12;",
        ),
        (
            "the root of a negative number is told to nobody",
            "Alu::And, RAX, 1)",
            "Alu::And, RAX, 0)",
        ),
        (
            "nor is that of the first lane alone",
            "Alu::Add, RAX, 15)",
            "Alu::Add, RAX, 14)",
        ),
    ],
};

/// And for numbers that are shortened to 16 bits.
const SHORT: Slips = Slips {
    package: "xlate",
    file: "crates/xlate/src/fp/products.rs",
    test: LEARNT,
    many: ("LEARNT", "6000"),
    all: &[(
        "what is lost is told if another bit of FPSR is not",
        "fpsr, 1 << INEXACT)",
        "fpsr, 1)",
    )],
};

/// And for NaNs that come often.
const NANS: Slips = Slips {
    package: "xlate",
    file: "crates/xlate/src/fp/nans.rs",
    test: LEARNT,
    many: ("LEARNT", "6000"),
    all: &[
        (
            "zeros above two lanes are left as they come",
            "Lanes::Low => !turned[1],",
            "Lanes::Low => true,",
        ),
        (
            "the factor's NaN goes before the addend's",
            "[(vn, turned[1]), (va, turned[0])]",
            "[(va, turned[0]), (vn, turned[1])]",
        ),
        (
            "zero times infinity is nothing beside a NaN",
            "Alu::Or, RCX, RDX)",
            "Alu::Or, RCX, RCX)",
        ),
        (
            "of two NaNs the second counts",
            "for from in [vm, vn] {",
            "for from in [vn, vm] {",
        ),
        (
            "a quiet NaN goes before a number",
            "            (n, m) = (t, u);\n",
            "",
        ),
        (
            "a comparison with a NaN is told to nobody",
            "        self.tell_invalid();\n        // It has compared",
            "        // It has compared",
        ),
        (
            "a quotient of zeros is told to nobody",
            "let valid = self.asm.skip_if(Cc::E);\n        self.tell_invalid();",
            "let valid = self.asm.skip_if(Cc::E);",
        ),
        (
            "a number out of reach is told to nobody",
            "let in_reach = self.asm.skip_if(Cc::E);\n        self.tell_invalid();",
            "let in_reach = self.asm.skip_if(Cc::E);",
        ),
        (
            "the least integer is out of reach",
            "self.asm.vector(VPANDN, w, u, w);\n        self.lanes_to_general(packed, RAX, w);",
            "self.lanes_to_general(packed, RAX, w);",
        ),
    ],
};

/// The orders of vCPUs that are planned, and next to no random ones: each mistake lets one run old code behind a `TLBI`.
const PLANNED: &[&str] = &[
    "--release",
    "--",
    "a_page_that_comes_back_to_its_run_is",
    "a_tlbi_that_finds_no_code_is_heard",
    "what_a_page_is_linked_to_goes_as_it_is_found",
    "what_a_vcpu_dropped_for_itself_does_not_come_back",
    "what_is_dropped_again_while_somebody_looks",
    "who_comes_as_a_page_is_cut",
    "who_finds_its_table_as_it_was_hears",
    "who_finds_the_first_larger_mapping_walks",
    "who_gets_the_mark_of_a_run_as_a_page_leaves",
    "who_has_the_mark_of_a_run_as_a_page_comes",
    "who_is_in_a_page_that_wakes_for_another_program",
    "who_stays_in_a_page_by_the_mark",
];

/// Who gets the mark of a run, and until when that is good.
const MARKS: Slips = Slips {
    package: "monitor",
    file: "crates/cache/src/runs.rs",
    test: PLANNED,
    many: ("ORDERS", "1"),
    all: &[
        (
            "a TLBI during the look of a vCPU doesn't matter",
            "if vcpu.times != times || is_noted {",
            "if is_noted {",
        ),
        (
            "nor one while it compares its table",
            "self.has_as_before((cpu, times, begun), (space, its, chances), (run, end), says)",
            "{\n            let times = self.vcpu(cpu).times;\n            self.has_as_before((cpu, times, begun), (space, its, chances), (run, end), says)\n        }",
        ),
        (
            "nor one while it has its marks given back",
            "let (who, says) = ((cpu, times, begun), &look.says);",
            "let (who, says) = ((cpu, self.vcpu(cpu).times, begun), &look.says);",
        ),
        (
            "nor one while it brings a page to a run",
            "if vcpu.times == times && (has || is_first) {",
            "if has || is_first {",
        ),
        (
            "a larger mapping that somebody notes meanwhile doesn't matter",
            "if vcpu.times != times || is_noted {",
            "if vcpu.times != times {",
        ),
        (
            "nobody is waited for who had lost a run's mark before a page came to it",
            "        if any || !self.moments.passed(run.left) {\n            run.left = self.moments.next();\n        }\n        {",
            "        _ = any;\n        {",
        ),
        (
            "nor who is in a page by the mark of the run that it left",
            "            if has_lost || !late.is_empty() {\n                to.left = self.moments.next();\n            }\n            for cpu in late {\n                self.moments.lose(cpu, to.left);\n            }",
            "            _ = (has_lost, late);",
        ),
        (
            "a page is of a run before others have lost the mark of that",
            "        inner.wake(key);\n        let (Some(mut run)",
            "        inner.wake(key);\n        if let Some(code) = inner.code_at(key) {\n            code.set_run(number);\n        }\n        step();\n        let (Some(mut run)",
        ),
        (
            "a page is out of its run before nothing asks for that one's mark",
            "        inner.renumber(&key, from, into);",
            "        runs.run(from)?.pages.take(&key);\n        inner.renumber(&key, from, into);",
        ),
    ],
};

/// The ways to code that ask for a mark without the cache's lock, and who may be in a page that sleeps.
const WAYS: Slips = Slips {
    package: "monitor",
    file: "crates/cache/src/lib.rs",
    test: PLANNED,
    many: ("ORDERS", "1"),
    all: &[
        (
            "a page that is of the same run again was so all the time",
            "                                && now == run\n                                && self.may(cpu)(run)",
            "                                && now == run",
        ),
        (
            "nobody is waited for who is in a page as it falls asleep",
            "            let slept = Retired::Units(key, NONE, wide);\n            inner.retired.push_back((moment, slept));",
            "            _ = wide;",
        ),
        (
            "what was found without the lock still stands",
            "let Some(target) = self.live(to.unit) else {",
            "let Some(target) = self.placed.get(to.unit.slot) else {",
        ),
    ],
};

/// What one thread is enough for.
const ALONE: &[&str] = &[
    "--features=orders",
    "--lib",
    "--",
    "pages_that_follow_another_to_a_run",
    "what_is_found_for_a_page_without_the_lock",
    "who_comes_to_a_page_as_it_moves",
    "who_sends_a_tlbi_keeps_no_mark",
];

/// How long a number is nobody else's.
const NUMBERS: Slips = Slips {
    package: "cache",
    file: "crates/cache/src/lib.rs",
    test: ALONE,
    many: ("ORDERS", "1"),
    all: &[
        (
            "a page's record is that of its address, whatever has moved",
            "let stays = code.run() == run && code.life() == life;",
            "_ = life;\n        let stays = code.run() == run;",
        ),
        (
            "a unit in the slot of another is that one",
            "let its = self.placed.generation(id.slot) == id.generation;",
            "let its = true;",
        ),
        (
            "a run's number is free as soon as the run is gone",
            "                inner.retired.push_back((moment, Retired::Number(number)));\n            }\n            if let Some(page) = inner.pages.get_mut(&key) {",
            "                _ = moment;\n                if let Some(runs) = &mut inner.runs {\n                    runs.give_back(number);\n                }\n            }\n            if let Some(page) = inner.pages.get_mut(&key) {",
        ),
    ],
};

/// Whether who sends a `TLBI` keeps the mark that it has.
const SENDER: Slips = Slips {
    package: "cache",
    file: "crates/cache/src/runs.rs",
    test: ALONE,
    many: ("ORDERS", "1"),
    all: &[(
        "a mapping that somebody notes while it looks doesn't matter",
        "found.map(|found| !is_noted && found.iter().all(stays))",
        "found.map(|found| (is_noted || true) && found.iter().all(stays))",
    )],
};

/// Those that the tests of the packages in `args` are to find, or all.
pub(crate) fn run(root: &Path, args: &[&str]) -> ExitCode {
    if let Some(none) = (args.iter()).find(|&&name| SLIPS.iter().all(|slips| slips.package != name))
    {
        eprintln!("xtask: slips: none are for the tests of \"{none}\"");
        return ExitCode::FAILURE;
    }
    let asked = SLIPS.iter();
    let asked = asked.filter(|slips| args.is_empty() || args.contains(&slips.package));
    let asked: Vec<&Slips> = asked.collect();
    let missed = match find(root, &asked) {
        Ok(missed) => missed,
        Err(error) => {
            eprintln!("xtask: slips: {error}");
            return ExitCode::FAILURE;
        }
    };
    let all: usize = asked.iter().map(|slips| slips.all.len()).sum();
    if missed == 0 {
        println!("slips: all {all} found");
        ExitCode::SUCCESS
    } else {
        eprintln!("xtask: slips: {missed} of {all} not found");
        ExitCode::FAILURE
    }
}

/// How many weren't found.
fn find(root: &Path, asked: &[&Slips]) -> Result<usize, String> {
    let copy = root.join("target/slips");
    copy_tree(root, &copy)?;
    let mut missed = 0;
    for slips in asked {
        missed += some(root, &copy, slips)?;
    }
    Ok(missed)
}

fn some(root: &Path, copy: &Path, slips: &Slips) -> Result<usize, String> {
    let Slips {
        package,
        file,
        test,
        many,
        ..
    } = slips;
    let path = copy.join(file);
    let right = fs::read_to_string(&path).map_err(|e| format!("reading {file}: {e}"))?;
    let write = |text: &str| fs::write(&path, text).map_err(|e| format!("writing {file}: {e}"));
    let test = |more: &[&str]| {
        Command::new("cargo")
            .args(["test", "--quiet", "--locked", "--package", package])
            .args(more)
            .args(*test)
            .env("CARGO_TARGET_DIR", root.join("target/slips-built"))
            .env(many.0, many.1)
            .current_dir(copy)
            .output()
            .map_err(|e| format!("starting cargo: {e}"))
    };
    let mut missed = 0;
    // A test that falls anyway would find them all.
    let as_it_is = test(&[])?;
    if !as_it_is.status.success() {
        let said = String::from_utf8_lossy(&as_it_is.stdout);
        return Err(format!(
            "the tests of {file} fall without any mistake:\n{said}"
        ));
    }
    for (what, there, wrong) in slips.all {
        if right.matches(there).count() != 1 {
            return Err(format!("{file} doesn't have this once: {there}"));
        }
        write(&right.replace(there, wrong))?;
        let built = test(&["--no-run"])?;
        if !built.status.success() {
            let said = String::from_utf8_lossy(&built.stderr);
            return Err(format!("with \"{what}\" it doesn't build:\n{said}"));
        }
        let is_found = !test(&[])?.status.success();
        println!("{}: {what}", if is_found { "found" } else { "NOT FOUND" });
        missed += usize::from(!is_found);
    }
    write(&right)?;
    Ok(missed)
}

/// All files that git knows, as they are now.
fn copy_tree(root: &Path, to: &Path) -> Result<(), String> {
    let listed = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("starting git: {e}"))?;
    let listed = String::from_utf8(listed.stdout).map_err(|e| format!("git's list: {e}"))?;
    for file in listed.split('\0').filter(|file| !file.is_empty()) {
        let (from, to) = (root.join(file), to.join(file));
        // Deleted, and git hasn't been told yet, or a link to a directory.
        if !from.is_file() {
            continue;
        }
        let directory = to.parent().map_or(Ok(()), fs::create_dir_all);
        directory
            .and_then(|()| fs::copy(&from, &to))
            .map_err(|e| format!("copying {file}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// So whoever changes the code changes the mistakes with it.
    #[test]
    fn each_mistake_has_its_place() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for slips in &SLIPS {
            let text = fs::read_to_string(root.join(slips.file)).unwrap();
            for (what, there, _) in slips.all {
                assert_eq!(text.matches(there).count(), 1, "{what}: {there}");
            }
        }
    }
}
