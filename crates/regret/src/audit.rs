//! Looks for bounds that nobody counts, in the sources of the crates that have any.
//!
//! A constant is taken for a bound if a list or a table is as long as it, or if something stops, goes or begins there, by how it is used: see
//! [`is_length`] and [`is_limit`]. Of a bound that is no constant but a share of something, as a room is divided, the line is taken where
//! it is divided: see [`share`]. Code for tests, and what is there only to look at the rest, has none that matter.
extern crate std;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::string::{String, ToString};
use std::vec::Vec;
use std::{format, println};

use crate::CONSTANTS;

const CRATES: [&str; 5] = ["cache", "image", "mmu", "monitor", "runtime"];

/// Files that only look at the rest, by how their paths begin.
const LOOK: [&str; 15] = [
    "cache/checks",
    "cache/model",
    "cache/orders",
    "cache/tests",
    "monitor/checks",
    "monitor/counts",
    "monitor/deaf",
    "monitor/orders",
    "monitor/parts.rs",
    "monitor/quiet",
    "monitor/said",
    "monitor/samples",
    "monitor/selftest",
    "monitor/timeline",
    "monitor/tried",
];

/// Bounds that throw something away and don't say so yet.
const NOT_YET: &[&str] = &[
    // What is put off is counted by the cache's own tally.
    "cache/lib.rs PLACES",
    "cache/lib.rs MOST",
    "cache/lib.rs MOST",
    // The cache's tally has the units of such a page with those that made room for notes.
    "cache/lib.rs MOST_STARTS",
    // How much goes at once for room, and from when on. What comes back of it is in the cache's tally, but not what another share would cost.
    "cache/lib.rs BITE",
    "cache/lib.rs PAGES_AT_LEAST",
    "cache/lib.rs STEPS_ENOUGH",
    "cache/lib.rs LONG",
    "cache/lib.rs STRETCHES",
    "cache/stretch.rs LOOKED",
    "cache/stretch.rs TAKEN",
    "cache/extents.rs HELD",
    "cache/lib.rs LAST",
    "cache/trial.rs LAST",
    // A page gets no more of its units from the file at once if so little is free: they come one by one.
    "cache/lib.rs has_spare",
    "cache/lib.rs is_much",
    // A drop of more than so much takes the cache's lock, whether there is code or not.
    "cache/parts.rs FEW",
    "cache/parts.rs FEW_PAGES",
    "cache/runs.rs LOG",
    "cache/runs.rs MANY",
    // Without its table's word a run is walked to, page by page, and the asks count those.
    "cache/runs.rs TABLES",
    // A table more that lacks pages of a run has another forgotten, and the run is parted for that one's sake once more.
    "cache/runs.rs LACKED",
    // What was late before is waited for once more.
    "cache/store/fetch.rs LATE",
    // Who doesn't wait for the file makes the unit, which is in it.
    "cache/store/fetch.rs VAIN",
    "cache/store/kept.rs FOR_A_WORD",
    "cache/store/kept.rs OUTDATED",
    "cache/store/kept.rs REFUSED",
    // It leaves the file, and is made again.
    "cache/store/kept.rs STARTS",
    // What a start doesn't read ahead it waits for, and what nobody wants is read in vain.
    "cache/store/kept.rs AHEAD",
    // Where more was read of the file than its units were worth, a page's units are made again. The file's tally has how often.
    "cache/store/kept.rs WORTH",
    "cache/store/last.rs MOST",
    // A register map that is there already is noted once more.
    "image/join.rs LAST",
    // A page that has no place there, or that is written by more mappings, takes a look at all tables to be watched again.
    "mmu/shadow/watch.rs LET_GO",
    "mmu/shadow/watch.rs MAPS",
    "mmu/shadow/watch.rs OPEN",
    "mmu/shadow/watch.rs WANTED",
    // The same for all words of tables under registers that weren't seen for so long.
    "monitor/codes.rs MOST",
    // Of hot code: whoever wants the ways of a page that went asks it again, and what is met often is met again.
    "monitor/better.rs WAITING",
    "monitor/better.rs TRIES",
    "monitor/follow.rs WAITS",
    "monitor/follow.rs MOST",
    "monitor/hot.rs PAGES",
    "monitor/hot.rs ROOM",
    "monitor/spaces.rs MOST",
    // Who has how much of the monitor's memory. What goes for want of each is counted, but not what another division would have cost.
    "monitor/shares.rs KERNELS",
    "monitor/shares.rs code",
    "monitor/shares.rs kept",
    "monitor/shares.rs least",
    "monitor/shares.rs part",
    "monitor/shares.rs part",
    "monitor/shares.rs part",
    "monitor/shares.rs rest",
    "monitor/shares.rs rest",
    "monitor/shares.rs tables",
    "monitor/shares.rs work",
];

/// Constants that something is as long as, but nothing is thrown away for want of more, with the reason.
const OTHERS: &[(&str, &[&str])] = &[
    (
        "The size of something, or a number that stands for something",
        &[
            // As many as a vCPU has registers for them.
            "cache/breaks.rs BREAKPOINTS",
            "cache/chunks.rs EACH",
            "image/image.rs RELOC",
            "cache/extents.rs SHELF",
            "cache/lib.rs GATES",
            "cache/lines.rs LINE",
            "cache/lines.rs LINES",
            "cache/pages/record.rs ASLEEP",
            "cache/links.rs EACH",
            "cache/placed.rs EACH",
            "cache/placed.rs IS_REGION",
            "cache/placed.rs KEPT",
            "cache/queue.rs BLOCK",
            "cache/queue.rs EACH",
            "monitor/apart.rs ORDER",
            "monitor/joined.rs IN_TABLE",
            "cache/regions.rs WORDS",
            "image/sha256.rs BLOCK",
            "image/sha256.rs UNKNOWN",
            "image/side.rs LEN",
            "image/side.rs WIDE",
            "image/side.rs WIDE",
            "image/side/forms.rs COUNT",
            "image/side/forms.rs ONES",
            "image/source.rs DIGEST",
            "image/source.rs FEW",
            "image/trail.rs ALL",
            "cache/stops.rs MOST",
            "cache/store.rs ALIGN",
            "cache/store.rs FIXED",
            "cache/store.rs IDENTITY",
            "cache/store.rs TRANSLATOR",
            "cache/store.rs INDEX_ROW",
            "cache/store.rs LONGEST",
            "image/join.rs WORDS",
            "cache/store/kept.rs NEW",
            "cache/store/ends.rs LEN",
            "cache/store/ends.rs RUNS",
            "cache/store/ring.rs ALL",
            "cache/store/sums.rs BLOCK",
            "cache/store/table.rs LINE",
            "cache/store/table.rs WORDS",
            "cache/x86.rs CODE",
            "cache/x86.rs EACH",
            "cache/x86.rs EXIT_LEN",
            "cache/x86.rs FRONT_GATE_LEN",
            "cache/x86.rs GATE_LEN",
            "cache/x86.rs LEN",
            "cache/x86.rs REGION_FRONT",
            "cache/x86.rs SHUT_LEN",
            "mmu/shadow.rs LARGE_BITS",
            "mmu/shadow.rs PAGES",
            "mmu/shadow.rs WORDS",
            "mmu/shadow/origins.rs ENTRIES",
            "mmu/shadow/origins.rs QUARTERS",
            "mmu/shadow/watch.rs BITS",
            "mmu/shadow/watch.rs PAGES",
            "mmu/walk.rs LEVELS",
            "mmu/walk.rs TOGETHER",
            "monitor/calls.rs USUAL",
            "monitor/code.rs MEM",
            "monitor/shares.rs LARGE",
            "monitor/code.rs OP",
            "monitor/code.rs SHUT",
            "monitor/code.rs STUB",
            "monitor/frames.rs FRAME",
            "monitor/apart.rs NOWHERE",
            "monitor/host.rs PAGE",
            "monitor/hot.rs FATES",
            "monitor/idle.rs WORDS",
            "monitor/joined.rs TABLES",
            "monitor/layout.rs LARGE",
            "monitor/layout.rs PAGE",
            "monitor/path.rs PAGE",
            "monitor/path.rs PAGE_WORDS",
            "monitor/start.rs STACK_SIZE",
            "monitor/walk.rs ALL",
            "monitor/walk.rs PAGE_WORDS",
            "monitor/way.rs ALWAYS",
            "monitor/way.rs LOOK_UP_LEN",
            "monitor/way.rs SHUT_LEN",
            "runtime/host.rs PAGE_WORDS",
            "cache/lib.rs PAGE_NOTES",
            "cache/pages/record.rs OPEN",
            "cache/parts.rs PART",
            "monitor/code.rs RARE",
            "monitor/code.rs STUBS",
            "monitor/codes.rs KNOWN",
            "monitor/tables.rs LARGE",
            "runtime/lib.rs LOW_END",
        ],
    ),
    (
        "So much is done in one go, or so often is it tried",
        &[
            "cache/lib.rs COMPARED_AT_ONCE",
            "cache/lib.rs CHANGED_AT_ONCE",
            "cache/lib.rs LOOKED_AT",
            "cache/lib.rs STEPS_AT_LEAST",
            "cache/extents.rs LOOKS",
            "cache/lib.rs PAGES_AHEAD",
            "cache/lib.rs TIRED",
            "cache/lock.rs LEFT",
            "cache/lock.rs PAUSES",
            "cache/pages/starts.rs OTHERS",
            "cache/runs.rs FEW",
            "cache/runs.rs LOOKED_AT",
            "cache/runs.rs PIECE",
            "cache/runs.rs SEARCHED",
            "cache/runs.rs TOGETHER",
            "cache/stretch.rs WIDE",
            "image/side.rs MOST",
            "image/side.rs MOST",
            "cache/store.rs LOOKS",
            "cache/store.rs MOST",
            "cache/store.rs MOST",
            "cache/store.rs MOST_ROWS",
            "cache/store.rs RECORDS",
            "image/join.rs MOST",
            "cache/store/ring.rs HEADS",
            "cache/store/table.rs AT_ONCE",
            "cache/store/table.rs STEP",
            "cache/store/table.rs TAKEN",
            "cache/store/table.rs TOGETHER",
            "monitor/store.rs LONGEST",
            "cache/store/table.rs TRIES",
            "cache/store/kept.rs TABLE",
            "cache/store/kept.rs BYTES",
            "cache/store/kept.rs UNITS",
            "cache/store/last.rs FIRST",
            "cache/store/last.rs TURNS",
            "mmu/shadow.rs LOOKS",
            "mmu/shadow.rs MANY",
            "mmu/shadow/origins.rs PARTS",
            "mmu/shadow/places.rs MOST_UPPER",
            "mmu/shadow/watch.rs IN_PASS",
            "mmu/shadow/watch.rs MOST",
            "mmu/shadow/watch.rs WHOLE",
            "monitor/alone.rs AHEAD",
            "monitor/alone.rs MOST",
            "monitor/better.rs TIMES",
            "monitor/budget.rs SAVED",
            "monitor/codes.rs NAMED",
            "monitor/copies.rs LONG",
            "monitor/copies.rs SHORT",
            "monitor/copies.rs TURN",
            "monitor/follow.rs AT_HAND",
            "monitor/follow.rs DOORS",
            "monitor/host.rs LONGEST",
            "monitor/host.rs TRIES",
            "monitor/hot.rs MOST",
            "monitor/lock.rs MOST",
            "monitor/noted.rs FIRST",
            "monitor/noted.rs MOST",
            "monitor/path.rs JOINED",
            "monitor/path.rs LONGEST",
            "monitor/path.rs TIMES",
            "monitor/patience.rs LONG",
            "monitor/patience.rs SOON",
            "monitor/patience.rs TURNS",
            "monitor/patience.rs UNANSWERED",
            "monitor/percpu.rs CALLERS",
            "monitor/system.rs MOST",
            "monitor/tables.rs SLICE",
            "monitor/walk.rs DEEPEST",
            "monitor/walk.rs GOES",
            "monitor/walk.rs LONGEST",
            "monitor/walk.rs PAGES",
            "cache/lib.rs TURNS",
            "cache/runs.rs ROUNDS",
            "cache/runs.rs TRIES",
            "cache/store.rs MOST_RECORDS",
            "cache/store/kept.rs OLD",
            "cache/store/kept.rs PIECE",
            "cache/store/kept.rs SAVED",
            "runtime/lib.rs TRIES",
            "runtime/lib.rs STOPS",
        ],
    ),
    (
        "How things are spread over places that hold any number, or a number of them alone",
        &[
            "cache/frames.rs PLACES",
            "image/maps.rs RUN",
            "cache/pages/index.rs WORDS",
            "cache/parts.rs PAGES",
            "cache/parts.rs PLACES",
            "cache/store.rs USED",
            "cache/store/table.rs LINES",
            "cache/ways.rs PLACES",
            "mmu/shadow.rs GROUPS",
            "mmu/shadow.rs PIECES",
            "cache/pages/index.rs EACH",
            // The counts of `Traps`. The other of that name is in `bounds!`.
            "runtime/lib.rs PLACES",
        ],
    ),
    (
        "The kinds of block of the monitor's heap, and its slots in the address space",
        &[
            "monitor/code.rs RANGE_MAX",
            "monitor/frames.rs ORDERS",
            "monitor/sizes.rs CLASSES",
            "monitor/sizes.rs MOST",
            "monitor/slabs.rs LARGE",
            "monitor/sizes.rs LEAST",
        ],
    ),
    (
        "A branch keeps the guesses that it has, and goes by the lookup for every other address. The cache's tally says how many have all",
        &["cache/guesses.rs BLOCKS"],
    ),
    (
        "How long the end of a machine waits for the translation file. The monitor's log says what came of that",
        &["monitor/store.rs MOST", "monitor/store.rs PATIENT"],
    ),
    (
        "After so long a start divides its room without what the last ones ended with",
        &["monitor/store.rs PATIENT"],
    ),
    (
        "The machine does not start with more, or ends there",
        &[
            "monitor/idle.rs MOST",
            "monitor/layout.rs RAM_END",
            "monitor/percpu.rs len",
            "monitor/store.rs STORE_MAX",
        ],
    ),
    (
        "No cache has as many units: what is kept about them takes more than the room for it at its largest, so some go before",
        &["cache/placed.rs MOST_SLOTS"],
    ),
    (
        "Whoever makes a region ends it there, and goes on from it by a jump",
        &["image/lib.rs REGION_PAGES"],
    ),
    (
        "A table that is longer is read each time, and the guest is told that there are none",
        &["cache/runs.rs PARTS_OF_TABLE"],
    ),
    (
        "Of the feature `checks` alone, which sees less for want of it",
        &[
            "cache/runs.rs AGAIN",
            "cache/runs.rs MOST",
            "cache/runs.rs WALKED",
        ],
    ),
    (
        "From so much on something is worth its work, or is due. Until then it waits or stays as it is, and nothing goes",
        &[
            "cache/lib.rs most_notes",
            "cache/extents.rs LEAST",
            "cache/links.rs len",
            "cache/listed.rs FEW",
            "cache/store/kept.rs held",
            "cache/store/kept.rs held",
            "cache/store/kept.rs held",
            "cache/store/kept.rs index",
            "cache/store/kept.rs is_much",
            "cache/ways.rs FIRST",
            "cache/ways.rs MOST",
            "mmu/shadow/watch.rs LONGEST",
            "monitor/follow.rs ENOUGH",
            "monitor/follow.rs FEW",
            "monitor/hearing.rs LONG",
            "monitor/hearing.rs RESTED",
            "monitor/hearing.rs TELL",
            "monitor/hot.rs ENOUGH",
            "monitor/hot.rs FEW",
            "monitor/hot.rs HOT",
            "monitor/hot.rs part",
            "monitor/joined.rs MANY",
            "monitor/noted.rs STOPS",
            "monitor/path.rs TURNS",
            "monitor/rest.rs length",
            "monitor/shares.rs BETTER",
            "monitor/store.rs KERNELS",
            "monitor/store.rs MINUTE",
            "runtime/lib.rs MANY",
            "runtime/lib.rs OFTEN",
        ],
    ),
    (
        "The log says no more of them, and counts them all the same",
        &["monitor/hearing.rs TOLD"],
    ),
    (
        "Of a sample that is counted for the log. What it misses is missing there alone",
        &["cache/soon.rs MOST", "cache/soon.rs SOON"],
    ),
    (
        "What does not go to the file for it, or leaves it, is made again by the next start. The file's own tally says how much and why",
        &[
            "cache/store/kept.rs has_room",
            "cache/store/kept.rs has_room",
            "cache/store/kept.rs is_all",
            "cache/store/kept.rs most_waiting",
            "cache/store/kept.rs most_waiting",
            "cache/store/kept.rs most_waiting",
            "cache/store/kept.rs waiting",
        ],
    ),
    (
        "The file is another one, or begins anew",
        &["cache/store/ring.rs FEWEST", "cache/store/ring.rs LAST"],
    ),
    (
        "Of a fault that is planted for a test",
        &["monitor/plant.rs LATE", "monitor/plant.rs MOST"],
    ),
    (
        "No share: one unit of measure made into another, or two numbers in one word",
        &[
            "cache/marks.rs free",
            "cache/store/last.rs EACH",
            "image/side.rs count",
            "image/trail.rs code",
            "image/trail.rs how",
            "monitor/calls.rs to",
            "monitor/host.rs mib",
            "monitor/hot.rs bytes",
            "monitor/percpu.rs left",
            "monitor/start.rs left",
            "monitor/walk.rs to",
            "monitor/walk.rs to",
        ],
    ),
    (
        "After so many TLBIs a table counts as settled",
        &["monitor/tables.rs SETTLED"],
    ),
];

/// Names of what has a size that somebody may have a share of.
const SIZES: [&str; 24] = [
    "all",
    "at_hand",
    "bytes",
    "code",
    "count",
    "frames",
    "free",
    "heap",
    "held",
    "left",
    "len",
    "length",
    "most",
    "most_notes",
    "most_waiting",
    "notes",
    "pages",
    "part",
    "rest",
    "room",
    "size",
    "tables",
    "total",
    "waiting",
];

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Which of [`SIZES`] the text in front of a division ends with, as `self.most` or `u64::from(all.len())`.
fn size_before(before: &str) -> Option<&str> {
    let before = before.trim_end_matches([')', '(']);
    let name = &before[before.trim_end_matches(is_word).len()..];
    SIZES.contains(&name).then_some(name)
}

/// The name of the share that a line takes of something: that of the field or the variable that it is for, or of what is divided.
fn share(line: &str) -> Option<&str> {
    let code = line.split("//").next().unwrap_or_default();
    let divides = [" / ", " >> "].iter().flat_map(|by| code.match_indices(by));
    let is_number = |text: &str| text.starts_with(|c: char| c.is_ascii_digit());
    let mut divided = divides.filter_map(|(at, by)| {
        size_before(&code[..at]).filter(|_| is_number(&code[at + by.len()..]))
    });
    // `(2 * part).min(256 * MIB)`
    let ends = [".min(", ".clamp("]
        .iter()
        .find_map(|end| code.split_once(end));
    let ends = ends.filter(|(_, most)| {
        most.split(')')
            .next()
            .is_some_and(|most| most.contains(" * MIB"))
    });
    let ended = ends.and_then(|(before, _)| size_before(before));
    let divided = divided.next().or(ended)?;
    let code = code.trim_start();
    let code = code.strip_prefix("let ").unwrap_or(code);
    let code = code.strip_prefix("mut ").unwrap_or(code);
    let (name, rest) = code.split_at(code.find(|c| !is_word(c)).unwrap_or(code.len()));
    let is_for = !name.is_empty() && (rest.starts_with(": ") || rest.starts_with(" = "));
    Some(if is_for { name } else { divided })
}

/// Whether something ends, goes or begins at a constant, by what stands in front of its name and behind it: it is compared by more or less,
/// a list is cut to it, or a size is divided by it. What the compiler looks at is no bound.
fn is_limit(before: &str, after: &str) -> bool {
    let statement = before.rsplit([';', '{', '}']).next().unwrap_or_default();
    if statement.contains("assert") {
        return false;
    }
    // `Self::MOST` is `MOST`.
    let before = if before.ends_with("::") {
        before.trim_end_matches(|c| is_word(c) || c == ':')
    } else {
        before
    };
    let after = [" as u32", " as u64", " as usize"]
        .iter()
        .find_map(|kind| after.strip_prefix(kind))
        .unwrap_or(after);
    let than = [" >= ", " > ", " <= ", " < "];
    let cuts = ["drain", "saturating_sub", "split_off", "truncate"];
    let divided = [" / ", " >> "]
        .iter()
        .find_map(|by| before.strip_suffix(by));
    than.iter()
        .any(|than| before.ends_with(than) || after.starts_with(than))
        || before.ends_with('(') && {
            let call = before.trim_end_matches('(');
            cuts.iter().any(|cut| call.ends_with(cut))
        }
        || divided.is_some_and(|before| size_before(before).is_some())
}

/// Whether a list or a table is as long as a constant, by what stands in front of its name and behind it.
fn is_length(before: &str, after: &str) -> bool {
    // `Self::MOST` is `MOST`.
    let is_path = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
    let path = before.trim_end_matches(is_path);
    let before = if before.ends_with("::") { path } else { before };
    let (words, is_end) = (before.trim_end(), |end: &str| before.ends_with(end));
    let is_array = words.ends_with(';') && {
        let end = after.find([']', ';', '{', ')']);
        end.is_some_and(|end| after[end..].starts_with(']'))
    };
    let is_compared = [" >= ", " > ", " == ", " < ", " <= "].iter().any(|than| {
        let what = before.strip_suffix(than);
        let what = what.map(|what| what.trim_end_matches(" as u64").trim_end_matches("()"));
        what.is_some_and(|what| {
            ["len", "count", "size", "bytes"]
                .iter()
                .any(|word| what.ends_with(word))
        })
    });
    // `Shape { log: LOG, .. }`
    let is_given = before.strip_suffix(": ").is_some_and(|name| {
        let name = &name[name.trim_end_matches(is_path).len()..];
        !name.is_empty() && !name.contains(':')
    }) && after.starts_with(',');
    let calls = [
        "% ",
        "% (",
        "0..",
        "new(",
        "with_capacity(",
        ".min(",
        ".take(",
        // `cache`'s own, which has less room in the tests of orders.
        "0..room(",
        "new(room(",
    ];
    is_array
        || is_compared
        || is_given
        || calls.iter().any(|call| is_end(call))
        || [".min(", ".ilog2("]
            .iter()
            .any(|call| after.starts_with(call))
}

/// The places in `text` where a word stands by itself.
fn uses<'a>(text: &'a str, word: &str) -> Vec<(&'a str, &'a str)> {
    let all = text
        .match_indices(word)
        .map(|(at, _)| (&text[..at], &text[at + word.len()..]));
    all.filter(|(before, after)| !before.ends_with(is_word) && !after.starts_with(is_word))
        .collect()
}

/// The constants that something is as long as or ends at, and the shares, by file and name, and how many of that name.
fn found(sources: &BTreeMap<String, String>) -> BTreeMap<String, usize> {
    let mut all = BTreeMap::new();
    for (file, text) in sources {
        for name in text.lines().filter_map(share) {
            *all.entry(format!("{file} {name}")).or_default() += 1;
        }
        for (before, rest) in uses(text, "const") {
            let Some((name, rest)) = rest.trim_start().split_once(": ") else {
                continue;
            };
            let is_name = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
            let number = ["usize = ", "u8 = ", "u16 = ", "u32 = ", "u64 = "];
            let value = number.iter().find_map(|kind| rest.strip_prefix(kind));
            let value = value.and_then(|value| value.split(';').next());
            let is_none = |value: &str| value.ends_with("MAX") || value == "0";
            if !name.chars().all(is_name) || value.is_none_or(is_none) {
                continue;
            }
            let line = before.lines().next_back().unwrap_or_default();
            let krate = file.split('/').next().unwrap_or_default();
            // Only what is not private is used in other files.
            let places = sources.iter().filter(|(other, _)| {
                *other == file || line.contains("pub") && other.starts_with(&format!("{krate}/"))
            });
            let mut places = places.flat_map(|(_, text)| uses(text, name));
            if places.any(|(before, after)| is_length(before, after) || is_limit(before, after)) {
                *all.entry(format!("{file} {name}")).or_default() += 1;
            }
        }
    }
    all
}

/// The code of a crate without its tests, by file.
fn read(krate: &str, from: &Path, to: &mut BTreeMap<String, String>) {
    for file in fs::read_dir(from).unwrap() {
        let path = file.unwrap().path();
        if path.is_dir() {
            read(krate, &path, to);
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let code = text
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default();
        let shown = path.to_string_lossy().replace('\\', "/");
        let shown = shown.rsplit_once(&format!("/{krate}/src/")).unwrap().1;
        let shown = format!("{krate}/{shown}");
        if !LOOK.iter().any(|look| shown.starts_with(look)) && !shown.contains("/tests") {
            to.insert(shown, code.to_string());
        }
    }
}

/// A new one belongs in `bounds!`, or in [`OTHERS`] with a reason. One that is gone is taken off.
#[test]
fn every_bound_says_what_it_throws_away() {
    let mut sources = BTreeMap::new();
    for krate in CRATES {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(krate);
        read(krate, &from.join("src"), &mut sources);
    }
    let mut left = found(&sources);
    let others = OTHERS.iter().flat_map(|(_, names)| *names);
    let mut gone = Vec::new();
    for name in CONSTANTS
        .iter()
        .copied()
        .flatten()
        .chain(NOT_YET)
        .chain(others)
    {
        match left.get_mut(*name) {
            Some(times) if *times > 0 => *times -= 1,
            _ => gone.push(name),
        }
    }
    left.retain(|_, times| *times > 0);
    left.keys().for_each(|name| println!("in no list: {name}"));
    gone.iter()
        .for_each(|name| println!("no such bound: {name}"));
    assert!(left.is_empty() && gone.is_empty());
}

#[test]
fn a_bound_is_known_by_how_it_is_used() {
    let text = "
        const RING: usize = 8;
        const PLACES: usize = 1 << 4;
        const MOST: usize = 5;
        const LOG: usize = 6;
        const SHIFT: u32 = 3;
        const NONE: u32 = u32::MAX;
        struct A { ring: [u8; RING] }
        fn a() { self.places[hash % PLACES]; if all.len() >= Self::MOST {} Shape { log: LOG, none: NONE, }; 1 << SHIFT; }";
    let sources = [("cache/a.rs".to_string(), text.to_string())].into();
    let names: Vec<String> = found(&sources).into_keys().collect();
    assert_eq!(
        names,
        ["LOG", "MOST", "PLACES", "RING"].map(|name| format!("cache/a.rs {name}"))
    );
}

#[test]
fn a_bound_is_known_by_what_ends_or_begins_there() {
    let text = "
        const RANGES: usize = 48;
        const AHEAD: usize = 4 << 30;
        const BITE: u32 = 6;
        const TIMES: u32 = 3;
        const FITS: usize = 7;
        const STEP: usize = 9;
        fn a() { gaps.truncate((gaps.len() + 1).saturating_sub(RANGES)); end.saturating_sub((AHEAD / ALIGN) as u64); }
        fn b() { while tries < TIMES {} let much = inner.most_notes >> BITE; assert!(FITS < 8); at + STEP; }";
    let sources = [("cache/a.rs".to_string(), text.to_string())].into();
    let names: Vec<String> = found(&sources).into_keys().collect();
    assert_eq!(
        names,
        ["AHEAD", "BITE", "RANGES", "TIMES"].map(|name| format!("cache/a.rs {name}"))
    );
}

#[test]
fn a_share_has_the_name_of_what_it_is_for() {
    let names = [
        ("    profiles: bytes / 32,", Some("profiles")),
        ("let mut half = self.at_hand.most / 2;", Some("half")),
        ("if size > self.most / 2 {", Some("most")),
        ("let left = u64::from(area.len()) / 4;", Some("left")),
        ("let kept = (2 * part).min(256 * MIB);", Some("kept")),
        (
            "(work, lost) = (part.clamp(UNIT, 32 * MIB), part);",
            Some("part"),
        ),
        // What is no size, or is not divided by a number.
        ("let word = pc / 4;", None),
        ("let grain = bytes / GRAIN;", None),
        ("// bytes / 32", None),
    ];
    for (line, name) in names {
        assert_eq!(share(line), name, "{line}");
    }
}
