//! Linux's KVM interface, as much of it as this machine uses: the numbers and layouts of its public
//! user-space API.
use crate::Error;
use crate::exits::Counts;
use libc::{Ioctl, c_int};
use std::ffi::c_ulong;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

// The system takes 32 bits of these, and C libraries disagree whether they are an `int`: a call converts them to the `Ioctl` of the one at hand.
pub(crate) const CREATE_VM: c_ulong = 0xae01;
pub(crate) const CHECK_EXTENSION: c_ulong = 0xae03;
pub(crate) const GET_VCPU_MMAP_SIZE: c_ulong = 0xae04;
pub(crate) const CREATE_VCPU: c_ulong = 0xae41;
pub(crate) const RUN: c_ulong = 0xae80;
pub(crate) const GET_TSC_KHZ: c_ulong = 0xaea3;
const GET_SUPPORTED_CPUID: c_ulong = 0xc008_ae05;
const SET_USER_MEMORY_REGION: c_ulong = 0x4020_ae46;
const GET_REGS: c_ulong = 0x8090_ae81;
const SET_REGS: c_ulong = 0x4090_ae82;
const GET_SREGS: c_ulong = 0x8138_ae83;
const SET_SREGS: c_ulong = 0x4138_ae84;
const SET_CPUID2: c_ulong = 0x4008_ae90;
const SET_MP_STATE: c_ulong = 0x4004_ae99;
const GET_MSRS: c_ulong = 0xc008_ae88;
const SET_MSRS: c_ulong = 0x4008_ae89;
const ENABLE_CAP: c_ulong = 0x4068_aea3;
const SIGNAL_MSI: c_ulong = 0x4020_aea5;
const GET_STATS_FD: c_ulong = 0xaece;
const SET_DEVICE_ATTR: c_ulong = 0x4018_aee1;
const GET_DEVICE_ATTR: c_ulong = 0x4018_aee2;
const IOEVENTFD: c_ulong = 0x4040_ae79;

pub(crate) const CAP_TSC_DEADLINE_TIMER: c_ulong = 72;
pub(crate) const CAP_SPLIT_IRQCHIP: u32 = 121;
pub(crate) const CAP_DISABLE_EXITS: u32 = 143;
const CAP_HYPERV_SYNIC2: u32 = 148;
/// The rate at which the timers of its APICs count, if nobody asks for another one.
pub(crate) const APIC_HZ: u64 = 1_000_000_000;
/// Of these, `mwait` and `mwaitx`.
pub(crate) const EXITS_OF_MWAIT: u64 = 1;

pub(crate) const EXIT_IO: u32 = 2;
pub(crate) const EXIT_MMIO: u32 = 6;
pub(crate) const EXIT_FAIL_ENTRY: u32 = 9;
pub(crate) const EXIT_INTR: u32 = 10;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Regs {
    pub(crate) rax: u64,
    pub(crate) rbx: u64,
    pub(crate) rcx: u64,
    pub(crate) rdx: u64,
    pub(crate) rsi: u64,
    pub(crate) rdi: u64,
    pub(crate) rsp: u64,
    pub(crate) rbp: u64,
    pub(crate) r: [u64; 8],
    pub(crate) rip: u64,
    pub(crate) rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Segment {
    pub(crate) base: u64,
    pub(crate) limit: u32,
    pub(crate) selector: u16,
    pub(crate) kind: u8,
    pub(crate) present: u8,
    pub(crate) dpl: u8,
    pub(crate) db: u8,
    pub(crate) s: u8,
    pub(crate) l: u8,
    pub(crate) g: u8,
    pub(crate) avl: u8,
    pub(crate) unusable: u8,
    pub(crate) pad: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Table {
    pub(crate) base: u64,
    pub(crate) limit: u16,
    pub(crate) pad: [u16; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Sregs {
    pub(crate) cs: Segment,
    pub(crate) ds: Segment,
    pub(crate) es: Segment,
    pub(crate) fs: Segment,
    pub(crate) gs: Segment,
    pub(crate) ss: Segment,
    pub(crate) tr: Segment,
    pub(crate) ldt: Segment,
    pub(crate) gdt: Table,
    pub(crate) idt: Table,
    pub(crate) cr0: u64,
    pub(crate) cr2: u64,
    pub(crate) cr3: u64,
    pub(crate) cr4: u64,
    pub(crate) cr8: u64,
    pub(crate) efer: u64,
    pub(crate) apic_base: u64,
    pub(crate) interrupts: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MemoryRegion {
    pub(crate) slot: u32,
    pub(crate) flags: u32,
    pub(crate) at: u64,
    pub(crate) size: u64,
    pub(crate) host: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CpuidEntry {
    pub(crate) function: u32,
    pub(crate) index: u32,
    pub(crate) flags: u32,
    pub(crate) eax: u32,
    pub(crate) ebx: u32,
    pub(crate) ecx: u32,
    pub(crate) edx: u32,
    pub(crate) pad: [u32; 3],
}

/// That a TLB can be emptied by a call of Hyper-V's interface.
const CAP_HYPERV_TLBFLUSH: c_ulong = 155;
/// Of Linux 5.17, as is that such a call waits until the vCPUs that it throws out are out.
const CAP_XSAVE2: c_ulong = 208;

const CPUID_ENTRIES: usize = 256;
#[repr(C)]
#[derive(Clone)]
pub(crate) struct Cpuid {
    pub(crate) count: u32,
    pad: u32,
    pub(crate) entries: [CpuidEntry; CPUID_ENTRIES],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct EnableCap {
    cap: u32,
    flags: u32,
    args: [u64; 4],
    pad: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Msi {
    address_low: u32,
    address_high: u32,
    data: u32,
    flags: u32,
    device: u32,
    pad: [u8; 12],
}

/// What KVM is to do with a value that a vCPU writes, in place of an exit.
#[repr(C)]
struct IoEvent {
    value: u64,
    at: u64,
    len: u32,
    fd: i32,
    flags: u32,
    pad: [u32; 9],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Msr {
    index: u32,
    pad: u32,
    value: u64,
}

/// Names one of a vCPU's own settings, all zero for the first of the first group: how far its time-stamp counter is
/// from the CPU's.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct DeviceAttr {
    flags: u32,
    group: u32,
    attr: u64,
    /// Where its value is, in our memory.
    at: u64,
}

const MSRS: usize = 16;
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Msrs {
    count: u32,
    pad: u32,
    entries: [Msr; MSRS],
}

/// The head of the page a vCPU shares with us, with the largest of its unions we read.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Run {
    pub(crate) request_window: u8,
    pub(crate) immediate_exit: u8,
    pad: [u8; 6],
    pub(crate) reason: u32,
    ready: u8,
    if_flag: u8,
    flags: u16,
    cr8: u64,
    apic_base: u64,
    /// The exit's own words; [`Run::io`] and [`Run::mmio`] read two kinds.
    pub(crate) words: [u64; 18],
}

pub(crate) struct Io {
    pub(crate) out: bool,
    pub(crate) size: u8,
    pub(crate) port: u16,
    /// Where in the shared page the value is.
    pub(crate) offset: usize,
}

pub(crate) struct Mmio {
    pub(crate) at: u64,
    /// What is written, in as many bytes as the access has.
    pub(crate) data: u64,
    pub(crate) write: bool,
}

impl Run {
    pub(crate) fn io(&self) -> Io {
        let [direction, size, p0, p1, ..] = self.words[0].to_le_bytes();
        let port = u16::from_le_bytes([p0, p1]);
        Io {
            out: direction == 1,
            size,
            port,
            offset: self.words[1] as usize,
        }
    }

    pub(crate) fn mmio(&self) -> Mmio {
        let [at, data, more, ..] = self.words;
        // Its length is 1 to 8.
        let bits = 8 * (more as u32).clamp(1, 8);
        Mmio {
            at,
            data: data & u64::MAX >> (64 - bits),
            write: more >> 32 & 0xff != 0,
        }
    }
}

const _: () = {
    assert!(size_of::<Regs>() == 0x90 && size_of::<Sregs>() == 0x138);
    assert!(size_of::<MemoryRegion>() == 0x20 && size_of::<EnableCap>() == 0x68);
    assert!(size_of::<IoEvent>() == 0x40);
    assert!(size_of::<Msi>() == 0x20 && size_of::<CpuidEntry>() == 40);
    assert!(size_of::<DeviceAttr>() == 0x18);
    assert!(size_of::<Msr>() == 16 && size_of::<Msrs>() == 8 + 16 * MSRS);
    assert!(std::mem::offset_of!(Run, words) == 32);
};

/// The first of the registers of AMD's counters: what one counts, and behind it how much that was.
const COUNTERS: u32 = 0xc001_0200;
/// When the local APIC's timer is due, by the vCPU's time-stamp counter. 0: it is off.
const TSC_DEADLINE: u32 = 0x6e0;
const TSC: u32 = 0x10;

/// One of KVM's three kinds of file: the system, a machine, a vCPU.
pub(crate) struct Fd(OwnedFd);

/// What says that KVM has the CPU send interrupts from one vCPU to another without an exit: AMD's AVIC, and Intel's IPI virtualization.
const SENDS_BY_ITSELF: [&str; 2] = [
    "/sys/module/kvm_amd/parameters/avic",
    "/sys/module/kvm_intel/parameters/enable_ipiv",
];

fn failed(what: &str) -> Error {
    Error::new(format!("{what}: {}", io::Error::last_os_error()))
}

impl Cpuid {
    /// Says that KVM has Hyper-V's interface, of which the monitor uses one call. KVM takes that only from a vCPU whose CPUID has the
    /// interface's name, at the place where its own leaves are otherwise: they go to the next one that KVM's documentation has for them.
    pub(crate) fn speak_as_hyperv(&mut self) {
        let count = self.count as usize;
        let leaf = |function, eax| CpuidEntry {
            function,
            eax,
            ..CpuidEntry::default()
        };
        let new = [
            // The last leaf.
            leaf(0x4000_0000, 0x4000_0004),
            leaf(0x4000_0001, u32::from_le_bytes(*b"Hv#1")),
            // Better empty other vCPUs' TLBs by a call.
            leaf(0x4000_0004, 1 << 2),
        ];
        let Some(room) = self.entries.get_mut(count..count + new.len()) else {
            return;
        };
        room.copy_from_slice(&new);
        self.count += new.len() as u32;
        for entry in &mut self.entries[..count] {
            match entry.function {
                0x4000_0000 => (entry.function, entry.eax) = (0x4000_0100, 0x4000_0101),
                0x4000_0001 => entry.function = 0x4000_0101,
                _ => (),
            }
        }
    }
}

impl Fd {
    pub(crate) fn system() -> Result<Fd, Error> {
        let file = File::options().read(true).write(true).open("/dev/kvm");
        Ok(Fd(file
            .map_err(|e| Error::new(format!("opening /dev/kvm: {e}")))?
            .into()))
    }

    pub(crate) fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    /// A call whose argument is a number. Gives what the kernel answers.
    pub(crate) fn call(&self, name: &str, request: c_ulong, n: c_ulong) -> Result<c_int, Error> {
        // SAFETY: none of the requests that take a number touch our memory.
        let answer = unsafe { libc::ioctl(self.raw(), request as Ioctl, n) };
        if answer < 0 {
            Err(failed(name))
        } else {
            Ok(answer)
        }
    }

    /// A call that makes a new file.
    pub(crate) fn make(&self, name: &str, request: c_ulong, n: c_ulong) -> Result<Fd, Error> {
        let fd = self.call(name, request, n)?;
        // SAFETY: the kernel just gave us this descriptor.
        Ok(Fd(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// What KVM counts of this vCPU, if it tells.
    pub(crate) fn counts(&self) -> Option<Counts> {
        let Fd(file) = self.make("KVM_GET_STATS_FD", GET_STATS_FD, 0).ok()?;
        Counts::new(file.into())
    }

    /// A call on a structure of ours.
    ///
    /// # Safety
    /// `T` is what the request reads and writes.
    unsafe fn with<T>(&self, name: &str, request: c_ulong, what: &mut T) -> Result<(), Error> {
        // SAFETY: the caller's.
        if unsafe { self.with_answer(request, what) } < 0 {
            Err(failed(name))
        } else {
            Ok(())
        }
    }

    /// The same for one whose answer is a number.
    ///
    /// # Safety
    /// `T` is what the request reads and writes.
    unsafe fn with_answer<T>(&self, request: c_ulong, what: &mut T) -> c_int {
        // SAFETY: the caller's; the pointer is good for the call.
        unsafe { libc::ioctl(self.raw(), request as Ioctl, &raw mut *what) }
    }

    pub(crate) fn supported_cpuid(&self) -> Result<Box<Cpuid>, Error> {
        let entries = [CpuidEntry::default(); CPUID_ENTRIES];
        let mut all = Box::new(Cpuid {
            count: CPUID_ENTRIES as u32,
            pad: 0,
            entries,
        });
        // SAFETY: the structure is KVM's, and `count` says how many entries it has room for.
        unsafe { self.with("KVM_GET_SUPPORTED_CPUID", GET_SUPPORTED_CPUID, &mut *all)? };
        Ok(all)
    }

    /// Whether a vCPU may [ask for others to be thrown out](Cpuid::speak_as_hyperv).
    pub(crate) fn throws_out(&self) -> Result<bool, Error> {
        let has = |what| self.call("KVM_CHECK_EXTENSION", CHECK_EXTENSION, what);
        Ok(has(CAP_HYPERV_TLBFLUSH)? != 0 && has(CAP_XSAVE2)? != 0)
    }

    /// Has an eventfd ring when a vCPU writes these four bytes to a port. That vCPU doesn't leave the kernel for it.
    pub(crate) fn rings(&self, port: u16, value: u32, fd: &OwnedFd) -> Result<(), Error> {
        /// Only this value, and a port.
        const FLAGS: u32 = 1 | 1 << 1;
        let mut event = IoEvent {
            value: value.into(),
            at: port.into(),
            len: 4,
            fd: fd.as_raw_fd(),
            flags: FLAGS,
            pad: [0; 9],
        };
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_IOEVENTFD", IOEVENTFD, &mut event) }
    }

    /// Puts our memory at `host` into the machine.
    ///
    /// # Safety
    /// The memory stays mapped while the machine lives.
    pub(crate) unsafe fn add_memory(&self, mut region: MemoryRegion) -> Result<(), Error> {
        // SAFETY: the structure is the one the request reads.
        unsafe {
            self.with(
                "KVM_SET_USER_MEMORY_REGION",
                SET_USER_MEMORY_REGION,
                &mut region,
            )
        }
    }

    pub(crate) fn enable(&self, cap: u32, value: u64) -> Result<(), Error> {
        let mut cap = EnableCap {
            cap,
            flags: 0,
            args: [value, 0, 0, 0],
            pad: [0; 64],
        };
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_ENABLE_CAP", ENABLE_CAP, &mut cap) }
    }

    /// Has every interrupt that a vCPU of this one's machine sends leave the guest, as our QEMU does, so that both run the monitor in
    /// the same way. Gives the line that says how it is, as an error where the CPU goes on sending them.
    ///
    /// KVM gives up all of its APICs' acceleration, for the whole machine, once a vCPU has an interrupt of Hyper-V's that ends itself.
    /// This one never comes: its vector is one of those that x86 keeps for exceptions, and which no device and no vCPU may send.
    pub(crate) fn send_by_exits(&self) -> Result<&'static str, String> {
        /// Hyper-V's first synthetic interrupt.
        const SINT0: u32 = 0x4000_0090;
        const ENDS_ITSELF: u64 = 1 << 17;
        const VECTOR: u64 = 31;
        let is_on = |file| {
            let is = std::fs::read(file).unwrap_or_default();
            matches!(is.first(), Some(b'Y' | b'1'))
        };
        if !SENDS_BY_ITSELF.into_iter().any(is_on) {
            return Ok("run-vm: this host's KVM doesn't have the CPU send interrupts by itself\n");
        }
        let enabled = self.enable(CAP_HYPERV_SYNIC2, 0);
        let set = enabled.and_then(|()| {
            let set = self.set_msrs(&[(SINT0, ENDS_ITSELF | VECTOR)]);
            set.then_some(())
                .ok_or_else(|| failed("KVM_SET_MSRS of an interrupt of Hyper-V's"))
        });
        match set {
            Ok(()) => Ok(
                "run-vm: this host's CPU can send interrupts by itself: switched off for this machine\n",
            ),
            Err(error) => Err(format!(
                "run-vm: warning: this host's CPU can send interrupts by itself, which is untested, and KVM refused to switch it off: {error}\n"
            )),
        }
    }

    pub(crate) fn interrupt(&self, cpu: u32, vector: u8) -> Result<(), Error> {
        let address_low = 0xfee0_0000 | cpu << 12;
        let mut msi = Msi {
            address_low,
            data: u32::from(vector),
            ..Msi::default()
        };
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_SIGNAL_MSI", SIGNAL_MSI, &mut msi) }
    }

    pub(crate) fn set_cpuid(&self, all: &mut Cpuid) -> Result<(), Error> {
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_SET_CPUID2", SET_CPUID2, all) }
    }

    pub(crate) fn regs(&self) -> Result<Regs, Error> {
        let mut regs = Regs::default();
        // SAFETY: the structure is the one the request fills.
        unsafe { self.with("KVM_GET_REGS", GET_REGS, &mut regs)? };
        Ok(regs)
    }

    pub(crate) fn set_regs(&self, mut regs: Regs) -> Result<(), Error> {
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_SET_REGS", SET_REGS, &mut regs) }
    }

    pub(crate) fn sregs(&self) -> Result<Sregs, Error> {
        let mut sregs = Sregs::default();
        // SAFETY: the structure is the one the request fills.
        unsafe { self.with("KVM_GET_SREGS", GET_SREGS, &mut sregs)? };
        Ok(sregs)
    }

    pub(crate) fn set_sregs(&self, sregs: &mut Sregs) -> Result<(), Error> {
        // SAFETY: the structure is the one the request reads.
        unsafe { self.with("KVM_SET_SREGS", SET_SREGS, sregs) }
    }

    /// Has the vCPU count these events, by the numbers that AMD gives them, whatever it runs, but not what the host does
    /// for it. False if this KVM gives it no such counters, or not so many.
    pub(crate) fn count(&self, events: &[u64]) -> bool {
        /// Turns on those that have been told what to count, on CPUs that have a register for all together.
        const ALL: (u32, u64) = (0xc000_0301, 0x3f);
        const EVERYWHERE: u64 = 1 << 16 | 1 << 17;
        const ON: u64 = 1 << 22;
        let _ = self.set_msrs(&[ALL]);
        let each = (0..).zip(events);
        let all: Vec<_> = each
            .flat_map(|(n, event)| {
                let select = COUNTERS + 2 * n;
                let rings = if event & EVERYWHERE == 0 {
                    EVERYWHERE
                } else {
                    0
                };
                [(select + 1, 0), (select, event | rings | ON)]
            })
            .collect();
        all.chunks(MSRS).all(|some| self.set_msrs(some))
    }

    /// What KVM adds to the CPU's time-stamp counter to have this vCPU's.
    pub(crate) fn tsc_offset(&self) -> Result<u64, Error> {
        let mut offset = 0u64;
        let mut which = DeviceAttr {
            at: &raw mut offset as u64,
            ..DeviceAttr::default()
        };
        // SAFETY: the structure is the one the request reads, and what it names has 64 bits.
        unsafe { self.with("KVM_GET_DEVICE_ATTR", GET_DEVICE_ATTR, &mut which)? };
        Ok(offset)
    }

    pub(crate) fn set_tsc_offset(&self, offset: u64) -> Result<(), Error> {
        let mut which = DeviceAttr {
            at: &raw const offset as u64,
            ..DeviceAttr::default()
        };
        // SAFETY: as above.
        unsafe { self.with("KVM_SET_DEVICE_ATTR", SET_DEVICE_ATTR, &mut which) }
    }

    pub(crate) fn deadline(&self) -> Result<u64, Error> {
        let mut one = Msrs {
            count: 1,
            ..Msrs::default()
        };
        one.entries[0].index = TSC_DEADLINE;
        // SAFETY: the structure is the one the request reads and fills, and has as many entries as it says.
        if unsafe { self.with_answer(GET_MSRS, &mut one) } == 1 {
            Ok(one.entries[0].value)
        } else {
            Err(failed("KVM_GET_MSRS of the timer's deadline"))
        }
    }

    pub(crate) fn set_deadline(&self, at: u64) -> Result<(), Error> {
        let set = self.set_msrs(&[(TSC_DEADLINE, at)]);
        set.then_some(())
            .ok_or_else(|| failed("KVM_SET_MSRS of the timer's deadline"))
    }

    /// Has the vCPU's time-stamp counter go on from there.
    pub(crate) fn set_tsc(&self, value: u64) -> Result<(), Error> {
        let set = self.set_msrs(&[(TSC, value)]);
        set.then_some(())
            .ok_or_else(|| failed("KVM_SET_MSRS of the time-stamp counter"))
    }

    /// What the first `many` of them say.
    pub(crate) fn counted(&self, many: usize) -> Option<Vec<u64>> {
        let mut all = Msrs {
            count: many as u32,
            ..Msrs::default()
        };
        for (n, msr) in (0..).zip(all.entries.get_mut(..many)?) {
            msr.index = COUNTERS + 2 * n + 1;
        }
        // SAFETY: the structure is the one the request reads and fills, and has as many entries as it says.
        let read = unsafe { self.with_answer(GET_MSRS, &mut all) };
        let read = usize::try_from(read).ok()? == many;
        read.then(|| all.entries[..many].iter().map(|msr| msr.value).collect())
    }

    /// False if the vCPU has not all of them.
    fn set_msrs(&self, values: &[(u32, u64)]) -> bool {
        let mut all = Msrs {
            count: values.len() as u32,
            ..Msrs::default()
        };
        for (msr, &(index, value)) in all.entries.iter_mut().zip(values) {
            (msr.index, msr.value) = (index, value);
        }
        // SAFETY: the structure is the one the request reads, and has as many entries as it says.
        let set = unsafe { self.with_answer(SET_MSRS, &mut all) };
        usize::try_from(set) == Ok(values.len())
    }

    /// The vCPU runs from the start, and waits for no other's start signal.
    pub(crate) fn set_runnable(&self) -> Result<(), Error> {
        let mut state = 0u32;
        // SAFETY: the request reads one 32-bit number.
        unsafe { self.with("KVM_SET_MP_STATE", SET_MP_STATE, &mut state) }
    }
}
