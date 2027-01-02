//! Interrupts: whether one is taken now.
//!
//! The interrupt controller says what waits, with its priority mask and the priority that runs taken
//! into account; PSTATE's I and F say whether the vCPU lets it in. `gic`'s docs have the protocol by
//! which no interrupt is missed. The flag it calls *look* is [`LOOK`].

use a64::{SysOp, SysReg};
use gic::{Gic, Kicks, Signal};
use state::Vcpu;

use crate::exception::enter;
use crate::place::{Place, psr};
use crate::{Machine, timer};

/// In `private.pending`: the interrupt controller may have something for this vCPU. Whoever is kicked
/// sets it. They are the bits of PSTATE that can keep both kinds out, so that whoever writes those sees at
/// once whether one is let in.
pub const LOOK: u32 = (psr::I | psr::F) as u32;

/// The offset of each kind of interrupt among four vectors.
const IRQ: u64 = 0x80;
const FIQ: u64 = 0x100;

/// Takes the vCPU's own bit out of `kicks`, as its [`LOOK`], and leaves the others.
pub(crate) fn kicked(vcpu: &mut Vcpu, number: usize, kicks: Kicks) -> Kicks {
    if kicks.contains(number) {
        vcpu.private.pending |= LOOK;
    }
    Kicks(kicks.0 & !(1 << number))
}

/// Whether [`interrupt()`] could have something to do. It is cheap, and to be asked after every call that
/// may let interrupts in, so after all of this crate's.
#[must_use]
pub fn due(vcpu: &Vcpu) -> bool {
    vcpu.private.pending & LOOK & !(Place::Pstate.get(vcpu) as u32) != 0
}

/// Takes the interrupt that waits, if there is one and it is let in. Then the vCPU goes on at the
/// address given. `cpu.pc` is that of the next instruction, whose registers are all there.
#[must_use]
pub fn interrupt(vcpu: &mut Vcpu, machine: &Machine<'_>) -> Option<u64> {
    if !due(vcpu) {
        return None;
    }
    let (mask, vector) = match ask(vcpu, machine.gic, machine.number)? {
        Signal::Irq => (psr::I, IRQ),
        Signal::Fiq => (psr::F, FIQ),
        Signal::Wake => return None,
    };
    if Place::Pstate.get(vcpu) & mask != 0 {
        return None;
    }
    let from = vcpu.cpu.pc;
    Some(enter(vcpu, vector, from))
}

/// Whether something waits that ends a `wfi`, whether or not it is let in. To be asked again after
/// every kick, and after [`timer::update`] at the deadline.
#[must_use]
pub fn wakes(vcpu: &mut Vcpu, machine: &Machine<'_>) -> bool {
    let _ = timer::update(vcpu, machine);
    vcpu.private.pending & LOOK != 0 && ask(vcpu, machine.gic, machine.number).is_some()
}

/// Whether the vCPU takes no interrupt at all, whatever waits.
#[must_use]
pub fn masks_all(vcpu: &Vcpu) -> bool {
    u64::from(LOOK) & !Place::Pstate.get(vcpu) == 0
}

/// Whether [`quick()`] may do what `MRS` or `MSR` of this register does. Handlers of interrupts use these again and again, and each
/// goes in one direction alone.
#[must_use]
pub fn is_quick(register: SysReg) -> bool {
    use SysReg as R;
    matches!(
        register,
        R::ICC_IAR0_EL1 | R::ICC_IAR1_EL1 | R::ICC_EOIR0_EL1 | R::ICC_EOIR1_EL1 | R::ICC_SGI1R_EL1
    )
}

/// The same for a `TLBI`: one by address, for all vCPUs, which is what a kernel does for a page that it changes.
#[must_use]
pub fn is_quick_tlbi(op: SysOp) -> bool {
    op.op1() == 0 && matches!(op.crn(), 8 | 9) && matches!(op.crm(), 1..=3 | 5) && op.op2() & 1 != 0
}

/// `MRS` or `MSR` of `register` at EL1, by vCPU `number` itself: what is read, and whom it kicks beside this one. `None`: nothing
/// is done, as this vCPU might have to take an interrupt behind it. Whatever waits behind what is done, [`LOOK`] says.
///
/// A hot path, and one that finds its code in no cache: what it runs is to be little, and in one place.
pub fn quick(
    vcpu: &mut Vcpu,
    gic: &Gic<'_>,
    number: usize,
    register: SysReg,
    value: u64,
) -> Option<(u64, Kicks)> {
    let masked = masks_all(vcpu);
    let kicks = match register {
        SysReg::ICC_IAR0_EL1 if masked => {
            return Some((acknowledge(vcpu, gic, number, 0), Kicks::NONE));
        }
        SysReg::ICC_IAR1_EL1 if masked => {
            return Some((acknowledge(vcpu, gic, number, 1), Kicks::NONE));
        }
        SysReg::ICC_EOIR0_EL1 if masked => gic.end(number, 0, value),
        SysReg::ICC_EOIR1_EL1 if masked => gic.end(number, 1, value),
        SysReg::ICC_SGI1R_EL1
            if masked || gic.numbering().receivers(number, value) >> number & 1 == 0 =>
        {
            gic.send(number, value, true)
        }
        _ => return None,
    };
    Some((0, kicked(vcpu, number, kicks)))
}

/// Behind this, [`LOOK`] says whether anything else waits: mostly it doesn't, and the handler may let interrupts in as it likes.
pub(crate) fn acknowledge(vcpu: &mut Vcpu, gic: &Gic<'_>, number: usize, group: usize) -> u64 {
    let intid = gic.acknowledge(number, group);
    let _ = ask(vcpu, gic, number);
    intid
}

fn ask(vcpu: &mut Vcpu, gic: &Gic<'_>, number: usize) -> Option<Signal> {
    vcpu.private.pending &= !LOOK;
    let signal = gic.signal(number)?;
    vcpu.private.pending |= LOOK;
    Some(signal)
}
