//! `walk` against a plain model, on random page tables.
//!
//! The model is written the other way round from the walker: the tables of the ARM manual that say,
//! for each page size, which address bits index which level and which first level a width has, and
//! then one entry after the other, bit by bit, in the order the manual checks them.
#[cfg(test)]
mod tests {
    use mmu::{Access, Fault, Leaf, Reason, Refused, Regime, Registers, Tables, walk};
    use std::collections::HashMap;

    struct Random(u64);
    impl Random {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ z >> 31
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            from[self.below(from.len() as u64) as usize]
        }
    }

    #[derive(Default)]
    struct Memory(HashMap<u64, u64>);
    impl Tables for Memory {
        fn read(&self, at: u64) -> Option<u64> {
            assert!(at.is_multiple_of(8));
            self.0.get(&at).copied()
        }
    }

    /// For 4, 16 and 64 KiB pages: at each level, the lowest address bit of its index.
    const INDEX_FROM: [[Option<u32>; 4]; 3] = [
        [Some(39), Some(30), Some(21), Some(12)],
        [Some(47), Some(36), Some(25), Some(14)],
        [None, Some(42), Some(29), Some(16)],
    ];
    /// The first level for a width of addresses: from this many bits on.
    const FIRST_LEVEL: [[(u32, usize); 4]; 3] = [
        [(40, 0), (31, 1), (22, 2), (0, 3)],
        [(48, 0), (37, 1), (26, 2), (0, 3)],
        [(43, 1), (30, 2), (17, 3), (0, 3)],
    ];
    const MAY_BE_BLOCK: [[bool; 4]; 3] = [
        [false, true, true, false],
        [false, false, true, false],
        [false, false, true, false],
    ];

    /// What the model says of one address: where it is, who may do what (EL0 then EL1: read, write,
    /// fetch), whether for all address spaces, and the attribute byte.
    #[derive(Debug, PartialEq)]
    struct Answer {
        pa: u64,
        may: [bool; 6],
        global: bool,
        memory: u8,
        level: u8,
    }

    fn bit(value: u64, n: u32) -> bool {
        value & 1 << n != 0
    }

    fn bits(value: u64, high: u32, low: u32) -> u64 {
        value << (63 - high) >> (63 - high + low)
    }

    fn model(m: &Memory, r: &Registers, va: u64, el0: bool) -> Result<Answer, (Reason, usize)> {
        let high = bit(va, 55);
        let width = 64
            - if high {
                bits(r.tcr, 21, 16)
            } else {
                bits(r.tcr, 5, 0)
            } as u32;
        let page = match (
            high,
            if high {
                bits(r.tcr, 31, 30)
            } else {
                bits(r.tcr, 15, 14)
            },
        ) {
            (false, 0) | (true, 2) => 0,
            (false, 2) | (true, 1) => 1,
            (false, 1) | (true, 3) => 2,
            _ => unreachable!(),
        };
        if bit(r.tcr, if high { 23 } else { 7 }) || el0 && bit(r.tcr, if high { 56 } else { 55 }) {
            return Err((Reason::Translation, 0));
        }
        if (width..64).any(|n| bit(va, n) != high) {
            return Err((Reason::Translation, 0));
        }
        let widths = [32, 36, 40, 42, 44, 48, 48, 48];
        let physical = widths[bits(r.tcr, 34, 32) as usize].min(r.pa_bits);
        let too_wide = |a: u64| (physical..48).any(|n| bit(a, n));

        let mut level = FIRST_LEVEL[page]
            .iter()
            .find(|(from, _)| width >= *from)
            .unwrap()
            .1;
        let entries = 1u64 << (width - INDEX_FROM[page][level].unwrap());
        let base = bits(if high { r.ttbr1 } else { r.ttbr0 }, 47, 1) << 1;
        let mut table = base / (entries * 8).max(64) * (entries * 8).max(64);
        if too_wide(table) {
            return Err((Reason::AddressSize, 0));
        }
        let mut limits = Vec::new();
        let mut top = width;
        loop {
            let low = INDEX_FROM[page][level].unwrap();
            let index = bits(va, top - 1, low);
            top = low;
            let entry = m.read(table + 8 * index).ok_or((Reason::External, level))?;
            let next = bit(entry, 0) && bit(entry, 1) && level != 3;
            let last = bit(entry, 0)
                && if level == 3 {
                    bit(entry, 1)
                } else {
                    !bit(entry, 1) && MAY_BE_BLOCK[page][level]
                };
            if next {
                table =
                    bits(entry, 47, INDEX_FROM[page][3].unwrap()) << INDEX_FROM[page][3].unwrap();
                if too_wide(table) {
                    return Err((Reason::AddressSize, level));
                }
                if !bit(r.tcr, if high { 42 } else { 41 }) {
                    limits.push(entry);
                }
                level += 1;
                continue;
            }
            if !last {
                return Err((Reason::Translation, level));
            }
            let base = bits(entry, 47, low) << low;
            if too_wide(base) {
                return Err((Reason::AddressSize, level));
            }
            if !bit(entry, 10) {
                return Err((Reason::AccessFlag, level));
            }
            let limited = |n: u32| limits.iter().any(|l| bit(*l, n));
            let el0_access = bit(entry, 6) && !limited(61);
            let writable = !bit(entry, 7) && !limited(62);
            let wxn = bit(r.sctlr, 19);
            let el0_write = el0_access && writable;
            let el0_run = !bit(entry, 54) && !limited(60) && !(wxn && el0_write);
            let el1_run = !bit(entry, 53) && !limited(59) && !(wxn && writable) && !el0_write;
            return Ok(Answer {
                pa: base + bits(va, low - 1, 0),
                may: [el0_access, el0_write, el0_run, true, writable, el1_run],
                global: !bit(entry, 11),
                memory: r.mair.to_le_bytes()[bits(entry, 4, 2) as usize],
                level: level as u8,
            });
        }
    }

    fn answer(leaf: &Leaf, va: u64) -> Answer {
        let may = |access, user| leaf.check(access, user, false).is_ok();
        Answer {
            pa: leaf.at(va),
            may: [
                may(Access::Read, true),
                may(Access::Write, true),
                may(Access::Fetch, true),
                may(Access::Read, false),
                may(Access::Write, false),
                may(Access::Fetch, false),
            ],
            global: leaf.allows.global,
            memory: leaf.allows.memory,
            level: leaf.level,
        }
    }

    /// Registers with sizes in reach, everything else at random.
    fn registers(random: &mut Random, page: usize, tables: &[u64]) -> Registers {
        let size = |random: &mut Random, least: u64| {
            if random.one_in(2) {
                least
            } else {
                least + random.below(40 - least)
            }
        };
        let rare = |random: &mut Random, at: u32| u64::from(random.one_in(8)) << at;
        let (t0, t1) = (size(random, 16), size(random, 17));
        let mut tcr = t0 | t1 << 16 | [0u64, 2, 1][page] << 14 | [2u64, 1, 3][page] << 30;
        tcr |= random.pick(&[1, 2, 5, 5, 5]) << 32;
        for at in [7, 23, 22, 36, 37, 38, 41, 42, 51, 52, 55, 56] {
            tcr |= rare(random, at);
        }
        let table = |random: &mut Random| {
            let start = random.pick(tables)
                + if random.one_in(4) {
                    random.below(64) * 64
                } else {
                    0
                };
            start | random.below(1 << 16) << 48 | random.below(2)
        };
        Registers {
            sctlr: 1 | rare(random, 19),
            tcr,
            ttbr0: table(random),
            ttbr1: table(random),
            mair: random.next(),
            pa_bits: random.pick(&[36, 40, 48]),
            wide: false,
        }
    }

    fn entry(random: &mut Random, page: usize, tables: &[u64]) -> u64 {
        let grain = INDEX_FROM[page][3].unwrap();
        let kind = random.pick(&[3u64, 3, 3, 3, 3, 1, 1, 0, 2]);
        let mut address = random.pick(tables);
        if random.one_in(3) {
            address = random.below(1 << 36) >> grain << grain;
        }
        if random.one_in(60) {
            address |= 1 << (36 + random.below(12));
        }
        // Mostly what can be walked further: the access flag set, no limits in tables.
        let mut rest = random.next() & 0x07f0_0000_0000_0bfc;
        if !random.one_in(10) {
            rest |= 1 << 10;
        }
        if random.one_in(6) {
            rest |= random.below(16) << 59;
        }
        kind | address | rest
    }

    /// Any address, those near the ends of a half among them, and in half of the cases one that the
    /// tables' first entries lead to.
    fn address(random: &mut Random, r: &Registers) -> u64 {
        let high = random.one_in(2);
        let size = if high { r.tcr >> 16 & 63 } else { r.tcr & 63 };
        let mut va = random.next() >> size;
        if random.one_in(3) {
            va &= random.next();
        }
        if high {
            va |= !(u64::MAX >> size);
        }
        if random.one_in(20) {
            va ^= 1 << (46 + random.below(18));
        }
        va
    }

    #[test]
    fn a_walk_gives_what_the_manual_says() {
        let mut random = Random(7);
        let (mut found, mut faults) = (0u32, HashMap::<(Reason2, usize), u32>::new());
        for round in 0..600 {
            let page = round % 3;
            let bytes = 1u64 << INDEX_FROM[page][3].unwrap();
            let tables: Vec<u64> = (0..12).map(|n| (0x4000 + n * 3) * bytes).collect();
            let mut memory = Memory::default();
            for table in &tables[..11] {
                for at in (0..bytes).step_by(8) {
                    memory
                        .0
                        .insert(table + at, entry(&mut random, page, &tables));
                }
            }
            for _ in 0..2 {
                let r = registers(&mut random, page, &tables);
                let regime = Regime::new(&r).unwrap();
                for _ in 0..2000 {
                    let va = address(&mut random, &r);
                    let user = random.one_in(2);
                    let want = model(&memory, &r, va, user);
                    let got = walk(&memory, &regime, va, user);
                    match (got, want) {
                        (Ok(leaf), Ok(want)) => {
                            assert_eq!(answer(&leaf, va), want, "{va:#x} {r:x?}");
                            same_across(page, &leaf, &memory, &r, user, &mut random);
                            found += 1;
                        }
                        (Err(Fault { reason, level }), Err(want)) => {
                            assert_eq!((reason, usize::from(level)), want, "{va:#x} {r:x?}");
                            *faults.entry((Reason2(reason as u8), want.1)).or_default() += 1;
                        }
                        (got, want) => panic!("{va:#x} {r:x?}: {got:x?}, not {want:x?}"),
                    }
                }
            }
        }
        // The tables above are worth something only if they reach everything.
        assert!(found > 100_000, "{found} found");
        assert!(
            faults.len() >= 14 && faults.values().all(|n| *n > 5),
            "{faults:?}"
        );
    }

    #[derive(Debug, PartialEq, Eq, Hash)]
    struct Reason2(u8);

    /// Every address of a mapping that is one entry's has the same answer, at its own place.
    fn same_across(
        page: usize,
        leaf: &Leaf,
        m: &Memory,
        r: &Registers,
        user: bool,
        random: &mut Random,
    ) {
        if INDEX_FROM[page][usize::from(leaf.level)] != Some(leaf.bits) {
            return; // A run of entries: only its words say that they agree, and random ones don't.
        }
        let other = leaf.va + random.below(1 << leaf.bits);
        assert_eq!(model(m, r, other, user), Ok(answer(leaf, other)));
    }

    #[test]
    fn a_contiguous_run_is_one_mapping_where_its_addresses_agree() {
        // 16 KiB pages, 47 bits: 128 entries of level 3 make 2 MiB, 32 of level 2 make 1 GiB.
        let r = Registers {
            sctlr: 1,
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | 5 << 32,
            ttbr0: 0x1_0000,
            pa_bits: 40,
            ..Registers::default()
        };
        let regime = Regime::new(&r).unwrap();
        let mut m = Memory::default();
        m.0.insert(0x1_0000, 0x1_4003);
        m.0.insert(0x1_4000 + 8, 0x1_8003);
        for n in 0..128 {
            m.0.insert(
                0x1_8000 + 8 * (256 + n),
                (0x4020_0000 + n * 0x4000) | 1 << 52 | 0x403,
            );
            // The same, but lying across a 2 MiB border in physical memory.
            m.0.insert(
                0x1_8000 + 8 * (512 + n),
                (0x4030_0000 + n * 0x4000) | 1 << 52 | 0x403,
            );
        }
        let va = (1 << 25) + (4 << 20) + 0x5_4321;
        let leaf = walk(&m, &regime, va, false).unwrap();
        assert_eq!(
            (leaf.va, leaf.pa, leaf.bits),
            (va & !0x1f_ffff, 0x4020_0000, 21)
        );
        let leaf = walk(&m, &regime, va + (4 << 20), false).unwrap();
        assert_eq!((leaf.bits, leaf.at(va + (4 << 20))), (14, 0x4035_4321));
    }

    #[test]
    fn pan_keeps_the_kernel_off_what_a_program_may_touch() {
        let r = Registers {
            sctlr: 1,
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | 5 << 32,
            ttbr0: 0x1_0000,
            pa_bits: 40,
            ..Registers::default()
        };
        let regime = Regime::new(&r).unwrap();
        let mut m = Memory::default();
        m.0.insert(0x1_0000, 0x1_4003);
        m.0.insert(0x1_4000, 0x1_8003);
        let denied = Err(Fault {
            reason: Reason::Permission,
            level: 3,
        });
        // AP[2:1]: whether a program may read it, and whether it may be written.
        for (ap, user, write) in [
            (0, false, true),
            (1, true, true),
            (2, false, false),
            (3, true, false),
        ] {
            m.0.insert(0x1_8000, 0x4000_0403 | ap << 6);
            let leaf = walk(&m, &regime, 0x123, false).unwrap();
            for pan in [false, true] {
                let kept_off = pan && user;
                let want = |may: bool| if may { Ok(()) } else { denied };
                assert_eq!(leaf.check(Access::Read, false, pan), want(!kept_off));
                assert_eq!(
                    leaf.check(Access::Write, false, pan),
                    want(write && !kept_off)
                );
                assert_eq!(leaf.check(Access::Read, true, pan), want(user));
                assert_eq!(leaf.check(Access::Write, true, pan), want(user && write));
                // It says nothing about running code.
                assert_eq!(
                    leaf.check(Access::Fetch, false, pan),
                    want(!(user && write))
                );
            }
        }
    }

    #[test]
    fn a_fault_has_the_code_of_the_manual() {
        use Reason::{AccessFlag, AddressSize, External, Permission, Translation};
        for (reason, level, code) in [
            (AddressSize, 0, 0b00_0000),
            (AddressSize, 3, 0b00_0011),
            (Translation, 0, 0b00_0100),
            (Translation, 3, 0b00_0111),
            (AccessFlag, 2, 0b00_1010),
            (Permission, 3, 0b00_1111),
            (External, 1, 0b01_0101),
        ] {
            assert_eq!(Fault { reason, level }.status(), code);
        }
    }

    #[test]
    fn with_translation_off_addresses_are_physical() {
        let regime = Regime::new(&Registers {
            pa_bits: 40,
            ..Registers::default()
        })
        .unwrap();
        let m = Memory::default();
        let leaf = walk(&m, &regime, 0x4000_1234, false).unwrap();
        assert_eq!(leaf.at(0x4000_1234), 0x4000_1234);
        let fault = walk(&m, &regime, 1 << 40, false).unwrap_err();
        assert_eq!(
            fault,
            Fault {
                reason: Reason::AddressSize,
                level: 0
            }
        );
    }

    #[test]
    fn the_asid_is_in_the_register_that_tcr_names_and_has_as_many_bits_as_it_says() {
        for (a1, wide, asid) in [(0, 0, 0x34), (0, 1, 0x1234), (1, 0, 0x78), (1, 1, 0x5678)] {
            for on in [0, 1] {
                let regime = Regime::new(&Registers {
                    sctlr: on,
                    tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | a1 << 22 | wide << 36,
                    ttbr0: 0x1234 << 48,
                    ttbr1: 0x5678 << 48,
                    pa_bits: 40,
                    ..Registers::default()
                });
                assert_eq!(regime.unwrap().asid, asid);
            }
        }
    }

    #[test]
    fn another_program_makes_the_regime_that_its_registers_would() {
        let first = Registers {
            sctlr: 1,
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30,
            ttbr0: 0x1234_0000_4567_8000,
            ttbr1: 0x5678_0001_0000_0000,
            mair: 0xff,
            pa_bits: 40,
            wide: false,
        };
        // Each size and width, both ways to say the ASID and how long it is, the low half switched off, and all but the address bits set.
        for (size, granule) in (16..=39).flat_map(|size| [0, 1, 2].map(|granule| (size, granule))) {
            for more in [
                0,
                1 << 22,
                1 << 36,
                1 << 22 | 1 << 36,
                1 << 7,
                1 << 37 | 1 << 55,
            ] {
                let of = Registers {
                    tcr: size | 17 << 16 | granule << 14 | 1 << 30 | more,
                    ..first
                };
                let made = Regime::new(&of).unwrap();
                for ttbr0 in [
                    0,
                    !0,
                    of.ttbr0,
                    0x9abc_0000_4567_8000,
                    0x1234_0000_dead_bee1,
                ] {
                    let now = Registers { ttbr0, ..of };
                    let mut regime = made;
                    let before = regime.go_to_program(&of, &now);
                    assert_eq!(before.is_some(), made.low.is_some());
                    if let (Some(before), Some(low)) = (before, made.low) {
                        assert_eq!(before, (made.asid, low.table));
                        assert_eq!(regime, Regime::new(&now).unwrap());
                    }
                }
            }
        }
        let made = Regime::new(&first).unwrap();
        for now in [
            Registers {
                sctlr: 1 | 1 << 19,
                ..first
            },
            Registers {
                tcr: first.tcr | 1 << 36,
                ..first
            },
            Registers { ttbr1: 0, ..first },
            Registers { mair: 0, ..first },
            Registers {
                wide: true,
                ..first
            },
        ] {
            let mut regime = made;
            assert_eq!(
                regime.go_to_program(&first, &Registers { ttbr0: 0, ..now }),
                None
            );
            assert_eq!(regime, made);
        }
    }

    #[test]
    fn a_tag_is_no_part_of_an_address() {
        let tcr = 17 | 17 << 16 | 2 << 14 | 1 << 30 | 1 << 37 | 1 << 51;
        let r = Regime::new(&Registers {
            sctlr: 1,
            tcr,
            pa_bits: 40,
            ..Registers::default()
        })
        .unwrap();
        assert_eq!(r.untag(0xab00_1234_5678_9abc, false), 0x0000_1234_5678_9abc);
        assert_eq!(r.untag(0xab00_1234_5678_9abc, true), 0xab00_1234_5678_9abc);
        assert_eq!(r.untag(0xab80_1234_5678_9abc, false), 0xab80_1234_5678_9abc);
    }

    #[test]
    fn what_the_machine_does_not_offer_is_refused() {
        let base = Registers {
            sctlr: 1,
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30,
            pa_bits: 40,
            ..Registers::default()
        };
        let refused = |sctlr, tcr| {
            Regime::new(&Registers {
                sctlr: base.sctlr | sctlr,
                tcr: base.tcr ^ tcr,
                ..base
            })
        };
        assert!(refused(0, 0).is_ok());
        assert!(refused(0, 17 ^ 16).is_ok());
        assert_eq!(
            refused(0, 17 ^ 15),
            Err(Refused::Width { half: 0, bits: 49 })
        );
        assert_eq!(
            refused(0, (17 ^ 16) << 16),
            Err(Refused::Width { half: 1, bits: 48 })
        );
        assert_eq!(refused(1 << 25, 0), Err(Refused::BigEndian));
        assert_eq!(refused(0, 1 << 39), Err(Refused::HardwareFlags));
        assert_eq!(refused(0, 1 << 59), Err(Refused::Large));
        assert_eq!(refused(0, 1 << 30), Err(Refused::Granule));
        // A half whose walks are off may hold anything.
        assert!(refused(0, 1 << 30 | 1 << 23).is_ok());
    }

    #[test]
    fn a_refusal_says_what_the_kernel_uses_and_what_there_is() {
        let says = |refused: Refused| refused.to_string();
        assert_eq!(
            says(Refused::Width { half: 1, bits: 48 }),
            "this kernel uses 48 bits of address, and Rootstock has 47"
        );
        assert_eq!(
            says(Refused::Width { half: 0, bits: 49 }),
            "this kernel uses 49 bits of address for its programs, and Rootstock has 48"
        );
        assert_eq!(
            says(Refused::Width { half: 0, bits: 24 }),
            "this kernel uses 24 bits of address for its programs, and ARM's least is 25"
        );
    }
}
