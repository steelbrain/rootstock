//! Units written by hand, and a cache for them.
use alloc::boxed::Box;

use cache::{Asked, Cache, Found, Image, Key, Mapping};
use unit::{Ctx, EntryPoint, FlagsAt, JMP, MapId, Reloc, Row, Stub, Unit};

use crate::lock::Once;
use crate::percpu::me;
use crate::vcpus::{self, El};
use crate::{code, log, patience, start};

pub(super) const NOP: u8 = 0x90;
/// `mov eax, 7`
pub(super) const MOV_EAX_7: [u8; 5] = [0xb8, 7, 0, 0, 0];
/// `mov rax, [rdi]`
pub(super) const LOAD: [u8; 3] = [0x48, 0x8b, 0x07];
/// `mov [rdi], rax`
pub(super) const STORE: [u8; 3] = [0x48, 0x89, 0x07];

/// A unit's code, piece by piece.
#[derive(Default)]
pub(super) struct Bytes(pub(super) Unit);

impl Bytes {
    pub(super) fn of(bytes: &[u8]) -> Bytes {
        Bytes::default().then(bytes)
    }

    pub(super) fn then(mut self, bytes: &[u8]) -> Bytes {
        self.0.code.extend(bytes);
        self
    }

    pub(super) fn call(self, stub: Stub) -> Bytes {
        self.stub(0xe8, stub)
    }

    pub(super) fn jump(self, stub: Stub) -> Bytes {
        self.stub(JMP, stub)
    }

    fn stub(self, instruction: u8, id: Stub) -> Bytes {
        let mut this = self.then(&[instruction]);
        let at = this.0.code.len() as u32;
        this.0.relocs.push(Reloc::Stub { at, id });
        this.then(&[0; 4])
    }
}

/// The cache of the machine, for whichever test runs. The first vCPU makes it.
static CACHE: Once<Cache> = Once::new();

pub(super) fn make_cache() {
    // SAFETY: the one cache of a machine that runs one test.
    let Some([user, kernel]) = (unsafe { code::levels() }) else {
        log::crash(format_args!("no memory for the cache"))
    };
    let cpus = start::boot().cpus as usize;
    let marks = (0..cpus as u32).map(vcpus::marks).collect();
    CACHE.set(Cache::new_for(user, kernel, cpus, 4096, patience::WAITS).marking(marks));
}

pub(super) fn cache() -> &'static Cache {
    CACHE.get()
}

/// The unit of the first word of `frame`, mapped at its own address, once this vCPU has walked there.
pub(super) fn find(el: El, frame: u64) -> Option<Found> {
    let all = |pages: &mut [Asked]| {
        for page in pages {
            page.found = Some(Mapping::PAGE);
        }
    };
    let (cpu, since) = (me().number as usize, cache().now());
    cache().find(cpu, &key(el, frame), 0, since, all)
}

pub(super) fn key(el: El, frame: u64) -> Key {
    Key {
        frame,
        va_page: frame,
        ctx: if el == El::El1 { Ctx::EL1 } else { Ctx(0) },
    }
}

/// Of one word, from this byte of the code on.
const fn row(host: u32, word: u32) -> Row {
    Row {
        host,
        word,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 0,
        enter: false,
    }
}

/// What the pages have that the units are said to be of: `cbz x0` to the third word, and two times `nop`.
pub(super) const WORDS: [u32; 3] = [0xb400_0040, 0xd503_201f, 0xd503_201f];

/// Places `bytes` as that unit.
pub(super) fn place(el: El, frame: u64, bytes: Bytes) -> Found {
    let mut unit = Box::new(bytes.0);
    // The translator says it itself.
    if unit.entries.is_empty() {
        unit.entries.push(EntryPoint { word: 0, host: 0 });
        unit.used.push(0..1);
        unit.side.push(row(0, 0));
    }
    let (key, since) = (key(el, frame), cache().now());
    let Ok(unit) = Image::new(&unit, &WORDS) else {
        log::crash(format_args!("the test's unit is none"));
    };
    let placed = cache().place(key, since, None, &unit, code::get());
    match (placed, find(el, frame)) {
        (Ok(_), Some(found)) => found,
        (error, _) => log::crash(format_args!("a unit was not placed: {error:?}")),
    }
}
