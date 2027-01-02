//! Whether a finished unit has every ARM register where its rows say, on every way through it.
//!
//! This reads what the translator has made, its code and its tables, and the ARM words: nothing of what the
//! translator itself thinks of its registers, so it can't share a mistake with it. It follows the host
//! instructions from the unit's entries and notes, for each ARM register, whether its place in the vCPU has the
//! value that it has now, and which host register has it. Where ways meet, only what all of them bring holds.
//!
//! It knows moves between the vCPU and host registers, and takes it from the rows and the ARM instructions when a
//! register gets a new value. It doesn't look at what is computed, and it doesn't notice if code uses a home for
//! something else in between.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::mem::offset_of;

use state::{BIAS, Cpu};
use unit::{Home, RegisterMap, Reloc, Row, Stub, Unit, locate};

/// X0 to X30 and SP, then V0 to V31.
type Set = u64;
/// The host's 16 general registers, then its 32 vector ones.
const HOSTS: usize = 48;
/// In [`Places::host`]: no ARM register's value.
const NOTHING: u8 = u8::MAX;
/// [`Row::commit`] of a row that can be started again all through.
const NEVER: u16 = u16::MAX;
/// The number of `rbp`, which points to the vCPU.
const RBP: u8 = 5;
/// `rax`, `rcx` and `rdx`, where no ARM register lives.
const SCRATCH: [usize; 3] = [0, 1, 2];

/// Where the values of the ARM registers are at some place in the code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Places {
    /// Those whose place in the vCPU has their value.
    vcpu: Set,
    /// The ARM register whose value each host register has.
    host: [u8; HOSTS],
    /// Those that got a value in a home that the row didn't name yet. The next row says which one.
    new: Set,
    /// Those that the instruction whose row this is in has written to the vCPU by now.
    written: Set,
    /// The upper halves of all vector registers were cleared, and none was written since.
    clear: bool,
}

impl Places {
    /// As every unit is entered: the plan's registers are in it, and everything else is in the vCPU.
    fn at_entry(plan: &RegisterMap) -> Places {
        let mut places = Places {
            vcpu: !0,
            host: [NOTHING; HOSTS],
            new: 0,
            written: 0,
            clear: false,
        };
        for (register, host) in homes(plan) {
            if let Some(host) = host {
                places.host[host] = register as u8;
                places.vcpu &= !(1 << register);
            }
        }
        places
    }

    /// What holds whether control comes from here or from there.
    fn meet(&mut self, other: &Places) {
        self.vcpu &= other.vcpu;
        self.new &= other.new;
        self.written &= other.written;
        self.clear &= other.clear;
        for (mine, theirs) in self.host.iter_mut().zip(other.host) {
            if *mine != theirs {
                *mine = NOTHING;
            }
        }
    }

    /// `register` has another value, which nothing here has.
    fn forget(&mut self, register: usize) {
        self.vcpu &= !(1 << register);
        self.new &= !(1 << register);
        for host in &mut self.host {
            if usize::from(*host) == register {
                *host = NOTHING;
            }
        }
    }
}

/// The registers with their homes, by the numbers in [`Places::host`], but for those that are nowhere.
fn homes(map: &RegisterMap) -> impl Iterator<Item = (usize, Option<usize>)> {
    let general = map.x.iter().map(|home| (home, 0));
    let vectors = map.v.iter().map(|home| (home, 16));
    let all = general.chain(vectors).enumerate();
    all.filter_map(|(register, (home, first))| match home {
        Home::Reg(host) => Some((register, Some(first + usize::from(*host)))),
        Home::Slot => Some((register, None)),
        Home::Smallest(_) => None,
    })
}

/// What is wrong in a unit.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Wrong {
    /// The host offset.
    pub at: u32,
    /// The ARM word of its row.
    pub word: u32,
    pub what: What,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum What {
    /// A register's place in the vCPU, which the row or an instruction takes for its value, has an old one on
    /// some way here.
    OldInVcpu(usize),
    /// A host register, which the row or a way out has a register in, doesn't have its value on some way here.
    NotInHost(usize, usize),
    /// The code writes something else than the register's value to its place.
    Overwritten(usize),
    /// An instruction for vectors without a VEX prefix, and on some way here the upper halves may not be clear, or it
    /// is not one of SHA's, which are the only ones that have no other form.
    Legacy,
    /// Bytes that this doesn't know, or a way to outside of the code.
    Code,
}

impl fmt::Display for Wrong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = |register: usize| match register {
            31 => "sp".to_string(),
            0..31 => format!("x{register}"),
            _ => format!("v{}", register - 32),
        };
        write!(f, "host {:#x}, word {}: ", self.at, self.word)?;
        match self.what {
            What::OldInVcpu(register) => write!(f, "{} in the vCPU is old", name(register)),
            What::NotInHost(register, host) => {
                write!(f, "{} is not in host register {host}", name(register))
            }
            What::Overwritten(register) => {
                write!(f, "something else goes to {}'s place", name(register))
            }
            What::Legacy => write!(f, "a legacy SSE instruction behind one with a VEX prefix"),
            What::Code => write!(f, "code that this test can't read"),
        }
    }
}

/// Finds registers that are not where the unit says, in a unit made from `words` for this plan.
#[must_use]
pub fn wrong(unit: &Unit, words: &[u32], plan: &RegisterMap) -> Vec<Wrong> {
    let mut check = Check {
        unit,
        words,
        plan,
        calls: BTreeMap::new(),
        reached: BTreeMap::new(),
        open: BTreeSet::new(),
        midway: BTreeSet::new(),
        found: BTreeSet::new(),
    };
    for reloc in &unit.relocs {
        if let Reloc::Stub { at, id } = *reloc {
            check.calls.insert(at, Some(id));
        } else if let Reloc::Known { at, .. } = *reloc {
            check.calls.insert(at, None);
        }
    }
    for entry in &unit.entries {
        check.come(None, entry.host, Places::at_entry(plan));
    }
    while let Some(at) = check.open.pop_first() {
        check.step(at);
    }
    check.found.into_iter().collect()
}

struct Check<'a> {
    unit: &'a Unit,
    words: &'a [u32],
    plan: &'a RegisterMap,
    /// Calls and jumps to the runtime, by where their displacement is.
    calls: BTreeMap<u32, Option<Stub>>,
    /// What all ways found so far bring to each host instruction.
    reached: BTreeMap<u32, Places>,
    /// Those to be gone on from.
    open: BTreeSet<u32>,
    /// The rows that do a part of an instruction which [another one](Check::goes_back_into) has begun.
    midway: BTreeSet<u32>,
    found: BTreeSet<Wrong>,
}

impl Check<'_> {
    fn complain(&mut self, at: u32, what: What) {
        let word = locate(&self.unit.side, at).map_or(u32::MAX, |row| row.word);
        self.found.insert(Wrong { at, word, what });
    }

    fn map(&self, row: &Row) -> RegisterMap {
        let own = row.map.index().and_then(|index| self.unit.maps.get(index));
        own.unwrap_or(self.plan).clone()
    }

    /// Those that the words from `row`'s first up to `end` write.
    fn defs(&self, row: &Row, end: u32) -> Set {
        let words = row.word..end.min(row.word + u32::from(row.len));
        words.fold(0, |all, word| {
            let defs = a64::decode(self.words[word as usize]).defs();
            all | u64::from(defs.x) | u64::from(defs.v) << 32
        })
    }

    /// Whether the row is of a loop whose loads leave registers out: the first round, or all behind the loads. It
    /// does several instructions, and those behind a branch in it only on some of its ways.
    fn is_search(&self, row: &Row) -> bool {
        let side = &self.unit.side;
        let at = side.partition_point(|other| other.host < row.host);
        let beside = [at.checked_sub(1), Some(at + 1)];
        let mut beside = beside.into_iter().flatten().filter_map(|at| side.get(at));
        let left_out = |row: &Row| homes(&self.map(row)).count() < 64;
        row.len > 1 && !left_out(row) && beside.any(left_out)
    }

    /// The last row of one. It is never started again, so what its instructions write need not be in its place
    /// before it ends.
    fn ends_search(&self, row: &Row) -> bool {
        row.commit == 0 && self.is_search(row)
    }

    /// Whether the row's instruction is done in it, and not only prepared for or cleaned up after; and whether
    /// the runtime does it.
    fn does(&self, row: &Row) -> (bool, bool) {
        let end = self.end(row);
        let calls = || self.calls.range(row.host..end);
        // What the first two of these read is in `rax` then, and only what comes behind them takes it from there: in the row that has the
        // call, or in another one that is gone back to. Behind the third the instruction begins again.
        let in_vcpu = |id: Stub| !matches!(id, Stub::SysRead | Stub::Quick | Stub::Tables);
        let by_runtime = calls().any(|(_, id)| id.is_some_and(in_vcpu));
        // Such a row has a commit only as nothing may be started again between the call and the runtime.
        let is_for_another = calls()
            .next_back()
            .is_some_and(|(at, id)| *id == Some(Stub::SysRead) && at + 4 == end);
        let by_code =
            row.commit != 0 && row.commit != NEVER && !is_for_another || self.ends_search(row);
        (by_code || by_runtime, by_runtime)
    }

    /// Where the row after this one begins.
    fn end(&self, row: &Row) -> u32 {
        let next = self
            .unit
            .side
            .partition_point(|other| other.host <= row.host);
        self.unit.side.get(next).map_or(u32::MAX, |row| row.host)
    }

    /// Whether a row off the main way ends with a jump into the middle of the other one, or behind it: it does a part of an instruction
    /// that has begun there, and may not be started again as a register has changed.
    fn goes_back_into(&self, row: &Row, other: &Row) -> bool {
        let (end, mut at) = (self.end(row), row.host);
        while at < end
            && let Some(inst) = self.unit.code.get(at as usize..).and_then(Host::read)
        {
            at += inst.len;
            if let Goes::To(distance) = inst.goes {
                let to = at.wrapping_add_signed(distance);
                return to > other.host && to <= self.end(other);
            }
        }
        false
    }

    /// Control goes from the row `from` to the host offset `to`, or enters there.
    fn come(&mut self, from: Option<Row>, to: u32, mut places: Places) {
        let Some(row) = locate(&self.unit.side, to).copied() else {
            return self.complain(to, What::Code);
        };
        if to as usize >= self.unit.code.len() {
            return self.complain(to, What::Code);
        }
        if from.is_none_or(|from| from.host != row.host) {
            if let Some(from) = from {
                // Rows off the main way for an instruction that has not been done, or not all of it.
                let words = from.word..from.word + u32::from(from.len);
                let is_its = to > from.host && words.contains(&row.word);
                if is_its && row.commit == 0 && self.goes_back_into(&row, &from) {
                    self.midway.insert(row.host);
                }
                let waits = is_its && (row.commit != 0 || self.midway.contains(&row.host));
                let end = if waits { row.word } else { u32::MAX };
                // It has done the rest where it goes on with the next instruction.
                let has_ended = from.word != row.word && self.midway.contains(&from.host);
                self.leave(&from, end, has_ended, &mut places);
            }
            self.enter(&row, to, &mut places);
        }
        match self.reached.get_mut(&to) {
            Some(known) => {
                let before = *known;
                known.meet(&places);
                if *known == before {
                    return;
                }
            }
            None => {
                self.reached.insert(to, places);
            }
        }
        self.open.insert(to);
    }

    /// The row's instructions before the word `end` are done: what they write has new values. `has_ended`: they are, though the row
    /// does not say so.
    fn leave(&self, row: &Row, end: u32, has_ended: bool, places: &mut Places) {
        let (done, by_runtime) = self.does(row);
        if done || has_ended {
            let map = self.map(row);
            let defs = self.defs(row, end);
            // One that was nowhere is in a home that the next row names.
            let mut nowhere = defs;
            for (register, host) in homes(&map).filter(|(at, _)| defs >> at & 1 != 0) {
                nowhere &= !(1 << register);
                let is_written = places.written >> register & 1 != 0;
                if is_written || host.is_none() && self.is_search(row) {
                    continue;
                }
                places.forget(register);
                match host {
                    Some(host) => places.host[host] = register as u8,
                    None if by_runtime => places.vcpu |= 1 << register,
                    None => places.new |= 1 << register,
                }
            }
            places.new |= nowhere;
        }
        places.written = 0;
    }

    /// Holds the places to the row's map.
    fn enter(&mut self, row: &Row, at: u32, places: &mut Places) {
        let mut host = [NOTHING; HOSTS];
        let map = self.map(row);
        let missing = if self.ends_search(row) {
            self.defs(row, u32::MAX)
        } else {
            0
        };
        let mut nowhere: Set = !0;
        for (register, home) in homes(&map) {
            nowhere &= !(1 << register);
            match home {
                Some(home) if missing >> register & 1 != 0 => host[home] = register as u8,
                None if missing >> register & 1 != 0 => {}
                Some(home) => {
                    if places.new >> register & 1 == 0 && usize::from(places.host[home]) != register
                    {
                        self.complain(at, What::NotInHost(register, home));
                    }
                    host[home] = register as u8;
                }
                None if places.vcpu >> register & 1 == 0 => {
                    self.complain(at, What::OldInVcpu(register));
                }
                None => {}
            }
        }
        // Whatever else there is may be overwritten. Each mistake is told where it is made, and once.
        places.host = host;
        places.new = 0;
        // Of these the row says what they follow from.
        places.vcpu &= !nowhere;
    }

    /// Control leaves the unit from here.
    fn go_out(&mut self, row: &Row, at: u32, mut places: Places) {
        self.leave(row, u32::MAX, false, &mut places);
        let out = Row {
            map: unit::MapId::PLAN,
            ..*row
        };
        self.enter(&out, at, &mut places);
    }

    /// Goes on from the instruction at `at`.
    fn step(&mut self, at: u32) {
        let mut places = self.reached[&at];
        let Some(row) = locate(&self.unit.side, at).copied() else {
            return self.complain(at, What::Code);
        };
        let Some(inst) = Host::read(&self.unit.code[at as usize..]) else {
            return self.complain(at, What::Code);
        };
        let next = at + inst.len;
        match inst.halves {
            Halves::Stay => {}
            Halves::Cleared => places.clear = true,
            Halves::Written => places.clear = false,
            Halves::Sha if places.clear => {}
            Halves::Sha | Halves::Legacy => self.complain(at, What::Legacy),
        }
        if let Some(memory) = inst.memory {
            self.access(at, &row, &inst, memory, &mut places);
        }
        let target = |distance: i32| next.wrapping_add_signed(distance);
        let is_exit = |unit: &Unit| unit.exits.iter().any(|exit| exit.host + 5 == next);
        match inst.goes {
            Goes::On => {}
            Goes::Either(_) if is_exit(self.unit) => self.go_out(&row, at, places),
            Goes::Either(distance) => self.come(Some(row), target(distance), places),
            Goes::To(distance) => {
                // Only where it has a distance of four bytes can this be one of theirs.
                match self.calls.get(&next.wrapping_sub(4)) {
                    Some(Some(stub)) if stub.behind().is_some() => {
                        places.clear = false;
                        return self.come(Some(row), next, places);
                    }
                    // One that has the runtime do the instruction, with the registers where its row says.
                    Some(Some(stub)) if !matches!(stub, Stub::Lookup | Stub::Walk | Stub::Link) => {
                    }
                    None if !is_exit(self.unit) => self.come(Some(row), target(distance), places),
                    _ => self.go_out(&row, at, places),
                }
                return;
            }
            // Only for the address of what is behind.
            Goes::Call(0) if !self.calls.contains_key(&(next - 4)) => {}
            // An ARM call. It comes back as units are entered.
            Goes::Call(_) if is_exit(self.unit) => {
                self.go_out(&row, at, places);
                return self.come(None, next, Places::at_entry(self.plan));
            }
            Goes::Call(distance) => match self.calls.get(&(next - 4)) {
                // The same by way of a jump off the main way.
                None => {
                    self.come(Some(row), target(distance), places);
                    return self.come(None, next, Places::at_entry(self.plan));
                }
                // A function, and a stub that goes on behind the call.
                Some(None | Some(Stub::Quick)) => places.clear = false,
                Some(Some(_)) => return,
            },
            Goes::Away => return self.go_out(&row, at, places),
            Goes::Switch => {
                for place in self.table(at) {
                    self.come(Some(row), place, places);
                }
                return;
            }
        }
        self.come(Some(row), next, places);
    }

    /// The instruction at `at` accesses memory: is that a register's place?
    fn access(&mut self, at: u32, row: &Row, inst: &Host, memory: Access, places: &mut Places) {
        let general = memory.at - offset_of!(Cpu, x) as i64;
        let vector = memory.at - offset_of!(Cpu, v) as i64;
        let register = match (general, vector) {
            (0..256, _) => general as usize / 8,
            (_, 0..512) => 32 + vector as usize / 16,
            _ => return,
        };
        let (bit, all) = (1 << register, if register < 32 { 8 } else { 16 });
        if memory.reads && places.vcpu & bit == 0 {
            self.complain(at, What::OldInVcpu(register));
        }
        if !memory.writes {
            // An instruction may load it into a scratch register, and overwrite that where this doesn't see it.
            let stays = |&host: &usize| {
                memory.bytes == all
                    && !SCRATCH.contains(&host)
                    && (register < 32 || !self.does(row).0)
            };
            if let Some(host) = inst.moves.filter(stays) {
                places.host[host] = register as u8;
            }
            return;
        }
        let holds = |host: usize| usize::from(places.host[host]) == register;
        if inst.moves.is_some_and(holds) && memory.bytes == all {
            places.vcpu |= bit;
        } else if self.does(row).0 && self.defs(row, u32::MAX) & bit != 0 {
            if places.written & bit == 0 {
                places.forget(register);
            }
            places.vcpu |= bit;
            places.written |= bit;
        } else {
            self.complain(at, What::Overwritten(register));
        }
    }

    /// The places that the jump at `at` by a table goes to. Before it come `cmp index, last`, `ja`, `lea rcx,
    /// table`, a load and an `add`.
    fn table(&mut self, at: u32) -> Vec<u32> {
        let code = &self.unit.code;
        let start = locate(&self.unit.side, at).map_or(0, |row| row.host);
        let (mut last, mut table) = (None, None);
        let mut here = start;
        while here < at {
            let bytes = &code[here as usize..];
            let Some(inst) = Host::read(bytes) else { break };
            here += inst.len;
            if let Some(value) = inst.compares {
                last = Some(value);
            }
            if let [0x48, 0x8d, 0x0d, a, b, c, d, ..] = *bytes {
                table = Some(here.wrapping_add_signed(i32::from_le_bytes([a, b, c, d])));
            }
        }
        let (Some(last), Some(table)) = (last, table) else {
            self.complain(at, What::Code);
            return Vec::new();
        };
        let mut places = Vec::new();
        for entry in 0..=last {
            let from = (table + entry * 4) as usize;
            let Some(bytes) = code.get(from..from + 4) else {
                self.complain(at, What::Code);
                break;
            };
            let distance = i32::from_le_bytes(bytes.try_into().unwrap_or_default());
            places.push(table.wrapping_add_signed(distance));
        }
        places
    }
}

/// Where a host instruction leads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Goes {
    On,
    /// On, or so far from its end.
    Either(i32),
    To(i32),
    Call(i32),
    /// To an address in a register, or back to a caller.
    Away,
    /// To `rax`, which only switches do.
    Switch,
}

/// An access to the vCPU.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Access {
    /// How far from its start.
    at: i64,
    reads: bool,
    writes: bool,
    bytes: u32,
}

/// What an instruction does to the upper halves of the vector registers, or has to find there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Halves {
    Stay,
    Cleared,
    /// It has operands of more than 128 bits. Zeros count too: the CPU doesn't look at the value.
    Written,
    /// One of SHA's instructions, which have no VEX form.
    Sha,
    /// Another one for vectors without a VEX prefix.
    Legacy,
}

/// What there is to know about a host instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Host {
    len: u32,
    goes: Goes,
    memory: Option<Access>,
    /// It is a move between memory and this host register, by the numbers in [`Places::host`].
    moves: Option<usize>,
    /// It compares something with this.
    compares: Option<u32>,
    halves: Halves,
}

/// The opcodes, by the bytes before them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    One,
    /// Behind 0F, 0F 38 and 0F 3A.
    Two,
    Three,
    ThreeA,
}

impl Host {
    /// The instruction that `code` begins with, if it is one of those that the translator emits.
    fn read(code: &[u8]) -> Option<Host> {
        let byte = |at: usize| code.get(at).copied();
        let mut at = 0;
        let (mut half, mut repeat) = (false, 0);
        loop {
            match byte(at)? {
                0x66 => half = true,
                prefix @ (0xf2 | 0xf3) => repeat = prefix,
                // LOCK, and padding.
                0xf0 | 0x2e => {}
                _ => break,
            }
            at += 1;
        }
        let (mut wide, mut high, mut vex, mut long) = (false, 0, false, 16);
        let mut page = Page::One;
        match byte(at)? {
            0xc5 => {
                let bits = byte(at + 1)?;
                (vex, page, high) = (true, Page::Two, (!bits >> 7) << 3);
                (half, repeat) = (bits & 3 == 1, [0, 0, 0xf3, 0xf2][usize::from(bits & 3)]);
                long = 16 << (bits >> 2 & 1);
                at += 2;
            }
            first @ (0xc4 | 0x62) => {
                let [a, b] = [byte(at + 1)?, byte(at + 2)?];
                page = match a & 7 {
                    1 => Page::Two,
                    2 => Page::Three,
                    3 => Page::ThreeA,
                    _ => return None,
                };
                (vex, wide) = (true, b >> 7 != 0);
                high = (!a >> 7) << 3;
                (half, repeat) = (b & 3 == 1, [0, 0, 0xf3, 0xf2][usize::from(b & 3)]);
                if first == 0x62 {
                    high |= (!a >> 4 & 1) << 4;
                    long = 16 << (byte(at + 3)? >> 5 & 3);
                    at += 4;
                } else {
                    long = 16 << (b >> 2 & 1);
                    at += 3;
                }
            }
            first => {
                if first & 0xf0 == 0x40 {
                    (wide, high) = (first & 8 != 0, (first >> 2 & 1) << 3);
                    at += 1;
                }
                if byte(at)? == 0x0f {
                    page = Page::Two;
                    at += 1;
                    match byte(at)? {
                        0x38 => (page, at) = (Page::Three, at + 1),
                        0x3a => (page, at) = (Page::ThreeA, at + 1),
                        _ => {}
                    }
                }
            }
        }
        let opcode = byte(at)?;
        at += 1;
        let operands = has_operands(page, opcode, vex)?;
        let extension = byte(at).map_or(0, |modrm| modrm >> 3 & 7);
        let mut slot = None;
        let mut memory = false;
        let mut register = usize::from(high);
        if operands {
            let modrm = byte(at)?;
            at += 1;
            register |= usize::from(extension);
            if modrm >> 6 != 3 {
                memory = true;
                let base = if modrm & 7 == 4 {
                    at += 1;
                    byte(at - 1)? & 7
                } else {
                    modrm & 7
                };
                let bytes = match modrm >> 6 {
                    1 => 1,
                    2 => 4,
                    _ if base == 5 => 4,
                    _ => 0,
                };
                let mut disp = 0;
                if bytes == 1 {
                    disp = i64::from(byte(at)? as i8);
                } else if bytes == 4 {
                    disp = i64::from(word(code, at)?);
                }
                at += bytes;
                // No other register than `rbp` has this number without REX.B, and R13 has it with that.
                let plain = modrm & 7 == RBP && modrm >> 6 != 0;
                if plain && !is_r13(code) {
                    slot = Some(disp + BIAS as i64);
                }
            }
        }
        let size = immediate(page, opcode, extension, half, wide);
        let value = match size {
            1 => i32::from(byte(at)? as i8),
            4 => word(code, at)?,
            _ => 0,
        };
        at += size;
        if at > code.len() {
            return None;
        }
        let goes = match (page, opcode) {
            (Page::One, 0x70..=0x7f | 0xe3) | (Page::Two, 0x80..=0x8f) if !vex => {
                Goes::Either(value)
            }
            (Page::One, 0xe9 | 0xeb) => Goes::To(value),
            (Page::One, 0xe8) => Goes::Call(value),
            (Page::One, 0xc3) => Goes::Away,
            (Page::One, 0xff) if extension == 4 && !memory && code[at - 1] & 7 == 0 => Goes::Switch,
            (Page::One, 0xff) if extension == 4 => Goes::Away,
            _ => Goes::On,
        };
        let is_general = page == Page::One && matches!(opcode, 0x89 | 0x8b);
        let is_vector = vex
            && page == Page::Two
            && (matches!(opcode, 0x10 | 0x11) && repeat == 0
                || matches!(opcode, 0x28 | 0x29)
                || matches!(opcode, 0x6f | 0x7f));
        let bytes = if vex {
            long
        } else if wide {
            8
        } else if half {
            2
        } else {
            4
        };
        let (reads, writes) = direction(page, opcode, extension, repeat);
        let compares = page == Page::One && matches!(opcode, 0x81 | 0x83) && extension == 7;
        Some(Host {
            len: at as u32,
            goes,
            memory: slot.map(|at| Access {
                at,
                reads,
                writes,
                bytes,
            }),
            moves: match (is_general, is_vector) {
                (true, _) => Some(register),
                (_, true) => Some(16 + register),
                _ => None,
            },
            compares: compares.then_some(value as u32),
            halves: halves(page, opcode, vex, long),
        })
    }
}

fn word(code: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?))
}

/// Whether the prefix says that the base is one of the upper registers.
fn is_r13(code: &[u8]) -> bool {
    let start = code
        .iter()
        .take_while(|&&byte| matches!(byte, 0x66 | 0xf0 | 0xf2 | 0xf3));
    match code[start.count()..] {
        [0xc5, ..] => false,
        [0xc4 | 0x62, bits, ..] => bits & 0x20 == 0,
        [rex, ..] => rex & 0xf1 == 0x41,
        [] => false,
    }
}

fn halves(page: Page, opcode: u8, vex: bool, long: u32) -> Halves {
    match (page, opcode) {
        (Page::Two, 0x77) if vex => Halves::Cleared,
        _ if vex && long > 16 => Halves::Written,
        _ if vex => Halves::Stay,
        (Page::Three, 0xc8..=0xcd) | (Page::ThreeA, 0xcc) => Halves::Sha,
        (Page::Two, 0x10..=0x17 | 0x28..=0x2f | 0x50..=0x7f | 0xc2 | 0xc4..=0xc6 | 0xd0..=0xff)
        | (Page::Three, 0x00..=0xef)
        | (Page::ThreeA, _) => Halves::Legacy,
        _ => Halves::Stay,
    }
}

/// Whether a ModRM byte comes behind the opcode. `None`: this one is not known.
fn has_operands(page: Page, opcode: u8, vex: bool) -> Option<bool> {
    Some(match (page, opcode) {
        (Page::One, 0x00..=0x3f) => match opcode & 7 {
            0..=3 => true,
            4 | 5 => false,
            _ => return None,
        },
        (
            Page::One,
            0x63
            | 0x69
            | 0x6b
            | 0x80
            | 0x81
            | 0x83..=0x8d
            | 0x8f
            | 0xc0
            | 0xc1
            | 0xc6
            | 0xc7
            | 0xd0..=0xd3
            | 0xf6
            | 0xf7
            | 0xfe
            | 0xff,
        ) => true,
        (
            Page::One,
            0x50..=0x5f
            | 0x68
            | 0x6a
            | 0x70..=0x7f
            | 0x90..=0x99
            | 0x9c..=0x9f
            | 0xa8
            | 0xa9
            | 0xb0..=0xbf
            | 0xc3
            | 0xcc
            | 0xe3
            | 0xe8
            | 0xe9
            | 0xeb
            | 0xf4
            | 0xf5
            | 0xf8..=0xfd,
        ) => false,
        (Page::One, _) => return None,
        (Page::Two, 0x05 | 0x0b | 0x31 | 0x77 | 0xa2 | 0xc8..=0xcf) => false,
        (Page::Two, 0x80..=0x8f) => vex,
        (Page::Two | Page::Three | Page::ThreeA, _) => true,
    })
}

/// The bytes of the constant at an instruction's end.
fn immediate(page: Page, opcode: u8, extension: u8, half: bool, wide: bool) -> usize {
    let full = if half { 2 } else { 4 };
    match (page, opcode) {
        (Page::One, 0x00..=0x3f) => match opcode & 7 {
            4 => 1,
            5 => full,
            _ => 0,
        },
        (Page::One, 0x6a | 0x6b | 0x70..=0x80 | 0x83 | 0xa8 | 0xb0..=0xb7 | 0xc0 | 0xc1)
        | (Page::One, 0xc6 | 0xe3 | 0xeb) => 1,
        (Page::One, 0x68 | 0x69 | 0x81 | 0xa9 | 0xc7) => full,
        (Page::One, 0xe8 | 0xe9) => 4,
        (Page::One, 0xb8..=0xbf) if wide => 8,
        (Page::One, 0xb8..=0xbf) => full,
        (Page::One, 0xf6) if extension < 2 => 1,
        (Page::One, 0xf7) if extension < 2 => full,
        (Page::Two, 0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6) => 1,
        (Page::Two, 0x80..=0x8f) => 4,
        (Page::ThreeA, _) => 1,
        _ => 0,
    }
}

/// Whether an instruction with an operand in memory reads it, and whether it writes it.
fn direction(page: Page, opcode: u8, extension: u8, repeat: u8) -> (bool, bool) {
    const READS: (bool, bool) = (true, false);
    const WRITES: (bool, bool) = (false, true);
    const BOTH: (bool, bool) = (true, true);
    match (page, opcode) {
        (Page::One, 0x8d) | (Page::Two, 0x18..=0x1f) => (false, false),
        (Page::One, 0x88 | 0x89 | 0x8f | 0xc6 | 0xc7) => WRITES,
        (Page::One, 0x38 | 0x39) => READS,
        (Page::One, 0x00..=0x37) if opcode & 7 < 2 => BOTH,
        (Page::One, 0x80 | 0x81 | 0x83) if extension != 7 => BOTH,
        (Page::One, 0x86 | 0x87 | 0xc0 | 0xc1 | 0xd0..=0xd3) => BOTH,
        (Page::One, 0xf6 | 0xf7) if matches!(extension, 2 | 3) => BOTH,
        (Page::One, 0xfe | 0xff) if extension < 2 => BOTH,
        (Page::Two, 0x7e) if repeat == 0xf3 => READS,
        (Page::Two, 0x11 | 0x13 | 0x17 | 0x29 | 0x2b | 0x7e | 0x7f | 0x90..=0x9f) => WRITES,
        (Page::Two, 0xd6 | 0xe7) => WRITES,
        (Page::Two, 0xb0 | 0xb1 | 0xc0 | 0xc1 | 0xa4 | 0xa5 | 0xac | 0xad) => BOTH,
        (Page::Two, 0xba) if extension > 4 => BOTH,
        // What keeps a part of each element, and masked stores.
        (Page::Three, 0x10..=0x15 | 0x20..=0x25 | 0x30..=0x35) if repeat == 0xf3 => WRITES,
        (Page::Three, 0x2e | 0x2f | 0x8e) => WRITES,
        (Page::ThreeA, 0x14..=0x17 | 0x19 | 0x1b | 0x1d | 0x39 | 0x3b) => WRITES,
        _ => READS,
    }
}
