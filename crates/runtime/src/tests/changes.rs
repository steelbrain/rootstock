//! Another vCPU writes other code to the page while this one looks for a unit of it, makes one, or has them from the translation file. It says so
//! once it has written.
//!
//! This one may have gone on with the old code by then, but nothing that it makes of old words may stay as if it were of the new ones: none
//! of these units would ever be compared again, and the old program would run for as long as they are there.

use super::*;

const OLD: [u32; 8] = with(1);
const NEW: [u32; 8] = with(2);

/// The first two words are the same, so the page may keep their units and get others beside them.
const fn with(operand: u32) -> [u32; 8] {
    [
        word(ADD, 1, 1),
        word(ADD, 1, 0),
        word(ADD, operand, 2),
        word(SVC, 1, 0),
        word(ADD, operand, 0),
        word(SVC, 1, 0),
        word(ADD, operand, 1),
        word(SVC, 2, 0),
    ]
}

/// Has the page change at the `at`th moment of a run, and the program run once more. Whether there were so many moments.
fn is_changed(
    (at, change): (u32, Change),
    marking: bool,
    was_there: bool,
    limit: usize,
    kept: Option<&Kept<'_>>,
) -> bool {
    let setup = Setup {
        program: &OLD,
        limit,
        device: false,
        marking,
        ..DEVICE
    };
    ready(setup, kept, |machine, vcpu, runtime, translator| {
        let mut run = |machine: &mut Machine<'_>| {
            *vcpu = Vcpu::RESET;
            vcpu.cpu.pc = PAGE;
            machine.expected = expected(machine.program, seen(&vcpu.cpu));
            assert_eq!(runtime.run(vcpu, machine, translator), Stopped::Left);
            seen(&vcpu.cpu)
        };
        if was_there {
            run(machine);
            // Only its bytes say then that the units are as good as before.
            machine.cache.drop_frame(FRAME);
        }
        machine.wrong = Some(false);
        machine.change = Some((at, &NEW, change));
        run(machine);
        let is_changed = machine.change.take().is_none();
        machine.wrong = None;
        let last = run(machine);
        assert_eq!(Some(&last), machine.expected.last());
        is_changed
    })
}

/// The same at every moment of a run.
fn is_changed_everywhere(change: Change, marking: bool, limit: usize, kept: Option<&Kept<'_>>) {
    for was_there in [false, true] {
        let mut count = 0;
        while is_changed((count + 1, change), marking, was_there, limit, kept) {
            count += 1;
        }
        assert!(count > 4, "{count} moments");
    }
}

#[test]
fn what_is_made_of_a_page_that_changes_meanwhile_does_not_stay() {
    let disk = Disk::default();
    for limit in [1, OLD.len()] {
        for is_kept in [false, true] {
            let kept = is_kept.then(|| Kept::open(&disk, IDENTITY, Room::of(8 << 20)));
            if let Some(kept) = &kept {
                // It has units of both programs then, which a page gets at once.
                let first = (1, Change::Writes);
                assert!(is_changed(first, true, true, limit, Some(kept)));
            }
            for change in [Change::Writes, Change::Looks] {
                is_changed_everywhere(change, true, limit, kept.as_ref());
            }
        }
    }
}

#[test]
fn what_was_made_for_an_address_that_moves_meanwhile_is_not_run_there() {
    for (marking, limit) in [(false, 1), (false, OLD.len()), (true, 1), (true, OLD.len())] {
        is_changed_everywhere(Change::Moves, marking, limit, None);
    }
}
