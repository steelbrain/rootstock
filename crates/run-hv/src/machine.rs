//! One run of one program: a thread for each vCPU, the serial port, and PSCI.
//!
//! PSCI here is by Arm's specification (DEN 0022) and no chip's answer.
use std::io::Write;
use std::path::Path;
use std::sync::{Barrier, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bare::{BY_RULES, CASES, GICD, GICR, LOAD, PROGRAMS, Program, RAM, RAM_LEN, SERIAL};

use crate::hv::{self, CANCELED, CPSR, EXCEPTION, Error, Exit, PC, Vcpu, Vm};

const LIMIT: Duration = Duration::from_secs(20);
/// PSTATE at a start: EL1 on its own stack, all masked.
const START: u64 = 0x3c5;

/// Runs the programs, all if none is named. True if every one answered as recorded, or was recorded. Of a case that is named it
/// writes what that says of this chip.
pub(crate) fn referee(
    image: &Path,
    answers: &Path,
    names: &[String],
    record: bool,
) -> Result<bool, Error> {
    let image = std::fs::read(image).map_err(|e| format!("{}: {e}", image.display()))?;
    if let Some(name) = names
        .iter()
        .find(|name| PROGRAMS.iter().all(|p| p.name != **name) && cases(name).next().is_none())
    {
        return Err(format!("there is no program {name}").into());
    }
    let mut good = true;
    for (number, cpus) in names.iter().flat_map(|name| cases(name)) {
        let (text, end) = run(&image, number, cpus)?;
        good &= end == End::Off;
        println!("{text}ended by {end:?}");
    }
    for (number, program) in PROGRAMS.iter().enumerate() {
        if !names.is_empty() && names.iter().all(|name| name != program.name) {
            continue;
        }
        let (text, end) = run(&image, number, program.cpus)?;
        let Program { name, answer, .. } = program;
        if end != End::Off {
            good = false;
            println!("{name}: ended by {end:?}\n{text}");
        } else if record && !answer.starts_with(BY_RULES) {
            let path = answers.join(format!("{name}.txt"));
            std::fs::File::create(path)?.write_all(text.as_bytes())?;
            println!("{name}: recorded {} lines", text.lines().count());
        } else if let Some(difference) = bare::differences(answer, &text) {
            good = false;
            println!(
                "{name}: not as recorded\n{difference}\nThat is the first difference. --record writes all lines to {}",
                answers.join(format!("{name}.txt")).display()
            );
        } else {
            println!("{name}: as recorded");
        }
    }
    Ok(good)
}

/// The number of the case with a name, and its vCPUs.
fn cases(name: &str) -> impl Iterator<Item = (usize, u32)> {
    let all = CASES.iter().enumerate();
    all.filter(move |(_, case)| case.name == name)
        .map(|(n, case)| (PROGRAMS.len() + n, case.cpus))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Off,
    Reset,
    Late,
    Broken(String),
}

/// What a vCPU that is off waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Power {
    Off,
    /// The first instruction, and x0 there.
    Started(u64, u64),
    On,
}

struct Shared {
    text: Vec<u8>,
    /// The serial port's.
    rate: [u64; 2],
    power: Vec<Power>,
    ids: Vec<u64>,
    /// How many there are.
    made: usize,
    end: Option<End>,
}

struct Machine {
    vm: Vm,
    shared: Mutex<Shared>,
    changed: Condvar,
}

fn run(image: &[u8], number: usize, cpus: u32) -> Result<(String, End), Error> {
    let cpus = cpus as usize;
    let vm = Vm::new(RAM, RAM_LEN as usize, (LOAD - RAM) as usize, image)?;
    vm.interrupts(GICD, GICR)?;
    let mut power = vec![Power::Off; cpus];
    power[0] = Power::Started(LOAD, number as u64);
    let shared = Shared {
        text: Vec::new(),
        rate: [0; 2],
        power,
        ids: vec![0; cpus],
        made: 0,
        end: None,
    };
    let machine = Machine {
        vm,
        shared: Mutex::new(shared),
        changed: Condvar::new(),
    };
    let ready = Barrier::new(cpus);
    std::thread::scope(|scope| {
        for n in 0..cpus {
            let (machine, ready) = (&machine, &ready);
            scope.spawn(move || {
                if let Err(error) = machine.vcpu(n, ready) {
                    machine.end(End::Broken(format!("vCPU {n}: {error}")));
                }
            });
        }
        let shared = machine.lock();
        let waited = machine
            .changed
            .wait_timeout_while(shared, LIMIT, |s| s.end.is_none());
        let late = waited.unwrap_or_else(PoisonError::into_inner).1.timed_out();
        if late {
            machine.end(End::Late);
        }
    });
    let shared = machine.lock();
    let text = String::from_utf8_lossy(&shared.text).into_owned();
    Ok((text, shared.end.clone().unwrap_or(End::Late)))
}

impl Machine {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self, how: End) {
        let mut shared = self.lock();
        shared.end.get_or_insert(how);
        hv::call_back(&shared.ids);
        self.changed.notify_all();
    }

    fn vcpu(&self, n: usize, ready: &Barrier) -> Result<(), Error> {
        // One by one: the framework gives them their parts of the interrupt controller in the order in which they are made.
        let turn = |s: &mut Shared| s.made != n;
        let made = {
            let shared = self.lock();
            let mut shared =
                (self.changed.wait_while(shared, turn)).unwrap_or_else(PoisonError::into_inner);
            let made = Vcpu::new(&self.vm);
            if let Ok(vcpu) = &made {
                shared.ids[n] = vcpu.id;
            }
            shared.made += 1;
            made
        };
        self.changed.notify_all();
        // The framework wants to know every vCPU's affinity before the first one runs.
        let set = made.and_then(|vcpu| {
            vcpu.set_system(hv::MPIDR_EL1, 1 << 31 | n as u64)?;
            Ok(vcpu)
        });
        ready.wait();
        let vcpu = set?;
        loop {
            let shared = self.lock();
            let waiting = |s: &mut Shared| s.end.is_none() && s.power[n] == Power::Off;
            let mut shared = self
                .changed
                .wait_while(shared, waiting)
                .unwrap_or_else(PoisonError::into_inner);
            let (Power::Started(pc, x0), None) = (shared.power[n], &shared.end) else {
                return Ok(());
            };
            shared.power[n] = Power::On;
            drop(shared);
            // No MMU and no caches, as PSCI has it.
            vcpu.set_system(hv::SCTLR_EL1, 0x30d0_0980)?;
            vcpu.set(PC, pc)?;
            vcpu.set(0, x0)?;
            vcpu.set(CPSR, START)?;
            self.run(n, &vcpu)?;
        }
    }

    /// Runs a vCPU until it is off or the machine has ended.
    fn run(&self, n: usize, vcpu: &Vcpu) -> Result<(), Error> {
        loop {
            {
                let shared = self.lock();
                if shared.end.is_some() || shared.power[n] != Power::On {
                    return Ok(());
                }
            }
            let exit = vcpu.run()?;
            match exit.reason {
                CANCELED => (),
                EXCEPTION => self.exception(n, vcpu, &exit)?,
                _ => return Err(format!("{exit:x?}").into()),
            }
        }
    }

    fn exception(&self, n: usize, vcpu: &Vcpu, exit: &Exit) -> Result<(), Error> {
        const WAIT: u64 = 0x01;
        const HVC: u64 = 0x16;
        const SMC: u64 = 0x17;
        const REGISTER: u64 = 0x18;
        const DATA_ABORT: u64 = 0x24;
        let step = || vcpu.set(PC, vcpu.get(PC)? + 4);
        match exit.syndrome >> 26 & 0x3f {
            WAIT => {
                std::thread::yield_now();
                step()
            }
            HVC => self.firmware(n, vcpu),
            // This machine has no EL3, and no register but EL1's own.
            SMC | REGISTER => undefined(vcpu),
            DATA_ABORT => {
                self.device(vcpu, exit)?;
                step()
            }
            _ => Err(format!("{exit:x?} at {:#x}", vcpu.get(PC)?).into()),
        }
    }

    /// A load or store outside of memory: the serial port. Of its registers those of the rate keep what is written.
    fn device(&self, vcpu: &Vcpu, exit: &Exit) -> Result<(), Error> {
        let syndrome = exit.syndrome;
        let register = (syndrome >> 16 & 31) as u32;
        let (known, write) = (syndrome >> 24 & 1 != 0, syndrome >> 6 & 1 != 0);
        let offset = exit.physical_address.wrapping_sub(SERIAL);
        if !known || offset >= 0x1000 {
            return Err(format!("nothing is at {:#x}", exit.physical_address).into());
        }
        if write {
            let value = if register == 31 {
                0
            } else {
                vcpu.get(register)?
            };
            match offset {
                0 => self.lock().text.push(value as u8),
                0x24 => self.lock().rate[0] = value & 0xffff,
                0x28 => self.lock().rate[1] = value & 0x3f,
                _ => (),
            }
            return Ok(());
        }
        let value = match offset {
            // The flags: nothing to read, all sent.
            0x18 => 0x90,
            0x24 => self.lock().rate[0],
            0x28 => self.lock().rate[1],
            _ => 0,
        };
        if register == 31 {
            return Ok(());
        }
        let above = 64 - (8 << (syndrome >> 22 & 3));
        let (signed, whole) = (syndrome >> 21 & 1 != 0, syndrome >> 15 & 1 != 0);
        let value = value << above;
        let value = if signed {
            (value.cast_signed() >> above).cast_unsigned()
        } else {
            value >> above
        };
        vcpu.set(register, if whole { value } else { value & 0xffff_ffff })
    }

    fn firmware(&self, n: usize, vcpu: &Vcpu) -> Result<(), Error> {
        const NOT_SUPPORTED: i64 = -1;
        const INVALID: i64 = -2;
        const ALREADY_ON: i64 = -4;
        let [function, a, b, c] = [vcpu.get(0)?, vcpu.get(1)?, vcpu.get(2)?, vcpu.get(3)?];
        let known = |f: u64| {
            matches!(f, 0x8400_0000..=0x8400_0004 | 0x8400_0006 | 0x8400_0008..=0x8400_000a
                | 0xc400_0001 | 0xc400_0003 | 0xc400_0004)
        };
        let answer = match function & 0xffff_ffff {
            // Version 1.1.
            0x8400_0000 => 0x1_0001,
            // A suspended vCPU may come back at once.
            0x8400_0001 | 0xc400_0001 => 0,
            0x8400_0002 => {
                self.lock().power[n] = Power::Off;
                return Ok(());
            }
            0x8400_0003 | 0xc400_0003 => {
                let mut shared = self.lock();
                match shared.power.get(a as usize) {
                    None => INVALID,
                    Some(Power::Off) => {
                        shared.power[a as usize] = Power::Started(b, c);
                        self.changed.notify_all();
                        0
                    }
                    Some(_) => ALREADY_ON,
                }
            }
            0x8400_0004 | 0xc400_0004 => match self.lock().power.get(a as usize) {
                _ if b != 0 => INVALID,
                None => INVALID,
                Some(Power::Off) => 1,
                Some(_) => 0,
            },
            // No trusted system that would have to move.
            0x8400_0006 => 2,
            0x8400_0008 => {
                self.end(End::Off);
                return Ok(());
            }
            0x8400_0009 => {
                self.end(End::Reset);
                return Ok(());
            }
            0x8400_000a if known(a) => 0,
            _ => NOT_SUPPORTED,
        };
        vcpu.set(0, answer as u64)
    }
}

/// Raises the exception of an undefined instruction, as the CPU would.
fn undefined(vcpu: &Vcpu) -> Result<(), Error> {
    let state = vcpu.get(CPSR)?;
    vcpu.set_system(hv::ELR_EL1, vcpu.get(PC)?)?;
    vcpu.set_system(hv::SPSR_EL1, state)?;
    vcpu.set_system(hv::ESR_EL1, 1 << 25)?;
    let vector = match state & 0xf {
        0 => 0x400,
        4 => 0,
        _ => 0x200,
    };
    vcpu.set(PC, vcpu.get_system(hv::VBAR_EL1)? + vector)?;
    // The flags stay, and SSBS, PAN and DIT; SCTLR_EL1.SPAN is taken as set.
    let kept = state & (0xf000_0000 | 1 << 24 | 1 << 22 | 1 << 12);
    vcpu.set(CPSR, kept | START)
}
