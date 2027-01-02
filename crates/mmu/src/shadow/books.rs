//! Whether each of a vCPU's frames is where it can be found again, for tests: at any moment between two calls of its [`Shadow`].
//!
//! A frame that is on no list is lost until the machine ends, and a table that no entry leads to until all others of its half go. Nothing
//! goes wrong by either at once: there is less and less room, and after days the vCPU does nothing but make some.
use super::{
    ADDRESS, Box, FILLED, GROUPS, LARGE, LINE, LINK, NONE, PAGE_BITS, PRESENT, SEEN, SPLIT, Shadow,
    TOP, WORDS, ones,
};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Whose a frame is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
    Nobodys,
    /// Of the high half that all sets share, or of the set of that number.
    Root(Option<usize>),
    Table(Option<usize>),
}

/// The owner of each frame.
struct Owners(Box<[Option<Whose>]>);

impl Owners {
    fn add(&mut self, frame: u64, whose: Whose) -> Result<usize, String> {
        let place = usize::try_from(frame).ok();
        let Some((frame, its)) = place.and_then(|n| Some((n, self.0.get_mut(n)?))) else {
            return Err(format!("{whose:?}: {frame:#x} is no frame"));
        };
        match its.replace(whose) {
            None => Ok(frame),
            Some(before) => Err(format!("frame {frame} is {before:?} and {whose:?}")),
        }
    }
}

impl Shadow {
    /// Whether each frame is free, a root, or on the list of one half, and once, and the sets are found by their ASIDs. `load` reads as
    /// [`Hardware::load`](super::Hardware::load) does on this vCPU.
    ///
    /// # Errors
    /// What is wrong.
    pub fn check_frames(&self, load: impl Fn(usize) -> u64) -> Result<(), String> {
        self.owners(&load).map(|_| ())
    }

    /// Which of the tables are [for the next ones of their half](super::Set::spare), so that no entry leads to them.
    fn spares(&self, owners: &Owners, load: &impl Fn(usize) -> u64) -> Result<Vec<bool>, String> {
        let mut spares = vec![false; self.shape.frames];
        let sets = self.sets.iter().enumerate();
        let sets = sets.map(|(n, set)| (set.spare, Some(n)));
        for (mut list, whose) in sets.chain([(self.high_spare, None)]) {
            while list != NONE {
                let frame = list as usize;
                let its = owners.0.get(frame).copied().flatten();
                // A list that comes to one of its own again ends here too.
                if its != Some(Whose::Table(whose)) || core::mem::replace(&mut spares[frame], true)
                {
                    return Err(format!(
                        "{frame} is spare for {whose:?} for the second time, or {its:?}"
                    ));
                }
                list = load(self.about(frame, SEEN));
            }
        }
        Ok(spares)
    }

    /// The same, and whether one entry leads to each table, and no entry to anything else. `first` is the physical address of
    /// the vCPU's first frame. How many blocks of 2 MiB are split.
    ///
    /// # Errors
    /// What is wrong.
    pub fn check_tables(&self, first: u64, load: impl Fn(usize) -> u64) -> Result<usize, String> {
        let mut split = 0;
        let owners = self.owners(&load)?;
        let mut led = vec![false; owners.0.len()];
        let sets = self.sets.iter().enumerate();
        let sets = sets.filter(|(_, set)| set.key.is_some());
        let sets = sets.map(|(n, set)| (set.root, Some(n)));
        for (root, whose) in sets.chain([(self.high_root, None)]) {
            let mut tables = vec![(root, TOP)];
            while let Some((table, level)) = tables.pop() {
                for line in ones(load(self.about(table, FILLED))) {
                    for index in line * LINE..(line + 1) * LINE {
                        let entry = load(self.word(table, index));
                        // A set's root has copies of what the high half has.
                        let is_others = level == TOP
                            && self.wide.is_none()
                            && (index >= WORDS / 2) != whose.is_none();
                        let is_reserved = level == TOP
                            && self.wide.is_none()
                            && self.reserved.is_some_and(|(reserved, _)| index == reserved);
                        if is_others || is_reserved || entry & PRESENT == 0 || entry & LARGE != 0 {
                            continue;
                        }
                        let to = (entry & ADDRESS).wrapping_sub(first) >> PAGE_BITS;
                        let its = owners.0.get(to as usize).copied().flatten();
                        let at = format!("entry {index} of frame {table}, level {level}");
                        if its != Some(Whose::Table(whose)) {
                            return Err(format!("{at}, of {whose:?}, leads to {to}: {its:?}"));
                        }
                        if core::mem::replace(&mut led[to as usize], true) {
                            return Err(format!("{at} is the second one that leads to frame {to}"));
                        }
                        split += usize::from(entry & SPLIT != 0);
                        if level > 2 {
                            tables.push((to as usize, level - 1));
                        }
                    }
                }
            }
        }
        let spares = self.spares(&owners, &load)?;
        for (frame, (whose, (led, spare))) in
            owners.0.iter().zip(led.into_iter().zip(spares)).enumerate()
        {
            let is_table = matches!(whose, Some(Whose::Table(_)));
            if is_table && led == spare || spare && !is_table {
                return Err(format!(
                    "frame {frame} is {whose:?}, spare: {spare}, an entry leads there: {led}"
                ));
            }
        }
        Ok(split)
    }

    fn owners(&self, load: &impl Fn(usize) -> u64) -> Result<Owners, String> {
        let mut owners = Owners(vec![None; self.shape.frames].into());
        let mut all = |mut list: u64, whose: Whose| {
            // A list that comes to one of its own again ends here too.
            while list != NONE {
                let frame = owners.add(list, whose)?;
                list = load(self.about(frame, LINK));
            }
            Ok::<_, String>(())
        };
        all(self.free, Whose::Nobodys)?;
        all(self.high_frames, Whose::Table(None))?;
        for (n, set) in self.sets.iter().enumerate() {
            all(set.frames, Whose::Table(Some(n)))?;
        }
        owners.add(self.high_root as u64, Whose::Root(None))?;
        let mut holders = [0; GROUPS];
        for (n, set) in self.sets.iter().enumerate() {
            if let Some(key) = set.key {
                owners.add(set.root as u64, Whose::Root(Some(n)))?;
                for top in self.tops(n) {
                    owners.add(top as u64, Whose::Root(Some(n)))?;
                }
                self.look_at_own(load, n)?;
                holders[usize::from(key.asid) % GROUPS] |= 1 << n;
            } else if set.frames != NONE {
                return Err(format!("set {n} is nobody's and has frames"));
            }
        }
        if holders != *self.holders {
            return Err(format!(
                "the sets by ASID are {holders:x?}, and are said to be {:x?}",
                self.holders
            ));
        }
        match owners.0.iter().position(Option::is_none) {
            None => Ok(owners),
            Some(frame) => Err(format!("frame {frame} is on no list")),
        }
    }
}
