//! What is behind a fault that the host has mended, and behind what it has done for a unit.

use super::*;

/// Runs a program to its end with so many instructions in a unit, one after the other, and compares all that it leaves.
fn is_done(program: &'static [u32]) {
    for limit in 1..=program.len() {
        // The host mends it at once, or lets it happen once more.
        for tries in [1, 2] {
            let setup = Setup {
                program,
                limit,
                device: false,
                ..DEVICE
            };
            ready(setup, None, |machine, vcpu, runtime, translator| {
                machine.tries = tries;
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                let loads = program.iter().filter(|&&word| word >> 24 == LOAD);
                assert!(machine.faults >= loads.count() as u32 * tries);
            });
        }
    }
}

#[test]
fn an_access_whose_code_needs_what_a_fault_loses_is_done_from_its_start() {
    is_done(
        const {
            &[
                word(ADD, 8, 0),
                word(LOAD, 2, 2),
                word(ADD, 8, 0),
                word(LOAD, 2, 1),
                word(SVC, 2, 0),
            ]
        },
    );
}

#[test]
fn a_fault_of_a_rows_second_instruction_is_told_as_its_own() {
    is_done(
        const {
            &[
                word(ADD, 8, 0),
                word(ADD_LOAD, 5, 1),
                word(LOAD, 0, 2),
                word(SVC, 2, 0),
            ]
        },
    );
}

#[test]
fn what_the_host_has_worked_out_is_where_the_unit_looks_for_it() {
    is_done(
        const {
            &[
                word(ADD, 8, 0),
                word(OP, 1, 1),
                word(ADD, 1, 1),
                word(OP, 1, 2),
                word(SVC, 2, 0),
            ]
        },
    );
}

/// Longer than what a unit has all words of.
const LONG: [u32; 12] = long(word(LOAD, 0, 2));

/// X0 and X1 point to different places when `load` comes. All that it uses is in registers of the CPU.
const fn long(load: u32) -> [u32; 12] {
    [
        word(ADD, 8, 0),
        word(ADD, 80, 1),
        word(ADD, 1, 19),
        word(ADD, 1, 19),
        word(ADD, 1, 19),
        load,
        word(ADD, 1, 19),
        word(ADD, 8, 0),
        word(LOAD, 0, 19),
        word(ADD, 1, 19),
        word(ADD, 1, 19),
        word(SVC, 2, 0),
    ]
}

#[test]
fn a_load_whose_word_its_unit_does_not_have_is_done_whoever_tells_it() {
    for (device, tells) in [(false, false), (false, true), (true, false), (true, true)] {
        for tries in [1, 2] {
            let setup = Setup {
                program: &LONG,
                device,
                ..DEVICE
            };
            ready(setup, None, |machine, vcpu, runtime, translator| {
                (machine.tries, machine.tells) = (tries, tells);
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                assert_eq!(translator.made, 1);
                // Without a word from the host the page is copied, once for each load however often it faults.
                let copies = if tells { 1 } else { 3 };
                assert_eq!(machine.copies, copies);
            });
        }
    }
}

/// The CPU was refused what the unit's load is for, and meanwhile the program has written something else there without a word. An ARM CPU may do either.
#[test]
fn what_a_program_has_written_over_a_load_that_faults_is_done_whole_or_not_at_all() {
    // From the same place, but to another register; from another place; no load.
    const OTHERS: [[u32; 12]; 3] = [
        long(word(LOAD, 0, 1)),
        long(word(LOAD, 3, 2)),
        long(word(ADD, 5, 2)),
    ];
    for (others, is_same) in OTHERS.iter().zip([true, false, false]) {
        for (device, tells) in [(false, false), (false, true), (true, false), (true, true)] {
            let setup = Setup {
                program: &LONG,
                device,
                ..DEVICE
            };
            ready(setup, None, |machine, vcpu, runtime, translator| {
                machine.tells = tells;
                machine.rewrites = Some(others);
                let new = expected(others, seen(&vcpu.cpu));
                let ends = [machine.expected.last().copied(), new.last().copied()];
                machine.expected.extend(new);
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                let end = Some(seen(&vcpu.cpu));
                assert!(ends.contains(&end), "{end:x?}");
                // The word that is there now explains the fault or not. Then, or where nobody tells it, the unit is found to be of others.
                assert_eq!(translator.made, if is_same && tells { 1 } else { 2 });
            });
        }
    }
}

/// As above, for a load that a stub does. A unit of few words has all of them, and one that the translation file has made of such ones doesn't have
/// this word.
#[test]
fn what_a_program_has_written_over_a_load_by_hand_is_done_whole_or_not_at_all() {
    const fn with(load: u32) -> [u32; 12] {
        let mut program = long(load);
        program[8] = word(ADD, 1, 19);
        program
    }
    const OLD: [u32; 12] = with(word(MEM, 0, 4));
    const OTHERS: [[u32; 12]; 2] = [with(word(MEM, 0, 5)), with(word(ADD, 5, 2))];
    let disk = Disk::default();
    let kept = || Kept::open(&disk, IDENTITY, Room::of(8 << 20));
    let setup = Setup {
        program: &OLD,
        limit: 4,
        ..DEVICE
    };
    let first = kept();
    ready(setup, Some(&first), |machine, vcpu, runtime, translator| {
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert_eq!(translator.made, 3);
    });
    assert!(first.save());
    for tells in [false, true] {
        ready(
            setup,
            Some(&kept()),
            |machine, vcpu, runtime, translator| {
                machine.tells = tells;
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                assert_eq!(translator.made, 0, "the file has them all");
                assert_eq!(machine.copies, if tells { 1 } else { 2 }, "{tells}");
            },
        );
        for (others, is_same) in OTHERS.iter().zip([true, false]) {
            ready(
                setup,
                Some(&kept()),
                |machine, vcpu, runtime, translator| {
                    machine.tells = tells;
                    machine.rewrites = Some(others);
                    let new = expected(others, seen(&vcpu.cpu));
                    let end = new.last().copied();
                    machine.expected.extend(new);
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    assert_eq!(Some(seen(&vcpu.cpu)), end);
                    assert_eq!(translator.made == 0, is_same && tells);
                },
            );
        }
    }
}

/// The kernel has written to the entry of a page of code and not said so yet, so the vCPU still runs what it has. Then a load of that code
/// faults whose word the unit doesn't have, and the page that has it isn't to be read, or is another by now. The second time the lookup table
/// has the load's own address, and leads to such a unit.
#[test]
fn a_load_that_faults_in_code_whose_page_has_gone_unsaid_comes_to_an_end() {
    const fn loads(from: u32) -> [u32; 12] {
        let mut program = [word(ADD, 1, 19); 12];
        program[0] = word(ADD, 8, 0);
        program[1] = word(LOAD, from, 2);
        program[11] = word(SVC, 2, 0);
        program
    }
    const PROGRAM: [u32; 12] = loads(0);
    const OTHER: [u32; 12] = loads(1);
    let unsaid = [
        // The last one comes first.
        [Unsaid::Shut, Unsaid::Shut],
        [Unsaid::Moved(&PROGRAM), Unsaid::Moved(&PROGRAM)],
        [Unsaid::Moved(&PROGRAM), Unsaid::Moved(&OTHER)],
        [Unsaid::Moved(&PROGRAM), Unsaid::Shut],
        [Unsaid::Shut, Unsaid::Moved(&PROGRAM)],
    ];
    for unsaid in unsaid {
        for (device, tells) in [(false, false), (false, true), (true, false), (true, true)] {
            let setup = Setup {
                program: &PROGRAM,
                device,
                ..DEVICE
            };
            ready(setup, None, |machine, vcpu, runtime, translator| {
                (machine.tries, machine.tells) = (3, tells);
                machine.unsaid = unsaid.to_vec();
                let ends = [&PROGRAM, &OTHER].map(|program| {
                    let new = expected(program, seen(&vcpu.cpu));
                    let end = new.last().copied();
                    machine.expected.extend(new);
                    end
                });
                assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                assert!(ends.contains(&Some(seen(&vcpu.cpu))), "{unsaid:?}");
                assert!(machine.unsaid.is_empty(), "it has faulted twice");
                let shut = unsaid.iter().filter(|its| matches!(its, Unsaid::Shut));
                let told = machine.fetches as usize;
                assert_eq!(told, shut.count(), "the kernel hears of each");
            });
        }
    }
}

/// The same for a load that a stub does, in a unit that the translation file has made of three.
#[test]
fn a_load_by_hand_in_code_whose_page_has_gone_unsaid_comes_to_an_end() {
    const PROGRAM: [u32; 12] = {
        let mut program = long(word(MEM, 0, 4));
        program[8] = word(ADD, 1, 19);
        program
    };
    let disk = Disk::default();
    let kept = || Kept::open(&disk, IDENTITY, Room::of(8 << 20));
    let setup = Setup {
        program: &PROGRAM,
        // The second one begins with it.
        limit: 5,
        ..DEVICE
    };
    let first = kept();
    ready(setup, Some(&first), |machine, vcpu, runtime, translator| {
        assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
        assert_eq!(translator.made, 3);
    });
    assert!(first.save());
    for unsaid in [Unsaid::Shut, Unsaid::Moved(&PROGRAM)] {
        for tells in [false, true] {
            ready(
                setup,
                Some(&kept()),
                |machine, vcpu, runtime, translator| {
                    machine.tells = tells;
                    machine.unsaid = vec![unsaid; 2];
                    assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
                    assert_eq!(Some(&seen(&vcpu.cpu)), machine.expected.last());
                    assert!(machine.unsaid.is_empty(), "it has left twice");
                    let told = if matches!(unsaid, Unsaid::Shut) { 2 } else { 0 };
                    assert_eq!(machine.fetches, told);
                },
            );
        }
    }
}
