use super::*;
use crate::Entry;
use crate::fakes::{ARENA, DYN, Desk, PAGE, Ram, elf, machine, two_segments};
use crate::load::Program;

/// A loaded program, with a page of memory to pass things in.
struct Guest {
    process: Process,
    ram: Ram,
    os: Desk,
    page: u64,
}

impl Guest {
    fn new() -> Guest {
        let mut ram = Ram::default();
        let mut os = Desk::default();
        let file = elf(DYN, 0x200, &two_segments(0));
        let program = Program {
            file: &file,
            path: b"/bin/program",
            arguments: &[],
            environment: &[],
        };
        let (process, _) = Process::load(&machine(), &program, &mut ram, &mut os).unwrap();
        let mut guest = Guest {
            process,
            ram,
            os,
            page: 0,
        };
        guest.page = guest.map(PAGE, 3);
        guest
    }

    fn outcome(&mut self, number: u32, arguments: &[u64]) -> Outcome {
        let mut all = [0; 6];
        all[..arguments.len()].copy_from_slice(arguments);
        self.process
            .call(&mut self.ram, &mut self.os, u64::from(number), all)
    }

    /// What the program finds in X0, errors as negative numbers.
    fn call(&mut self, number: u32, arguments: &[u64]) -> i64 {
        match self.outcome(number, arguments) {
            Outcome::Return(value) => value as i64,
            Outcome::Ended(ending) => panic!("ended: {ending:?}"),
        }
    }

    /// Private anonymous memory, anywhere.
    fn map(&mut self, length: u64, protection: u64) -> u64 {
        let address = self.call(number::MMAP, &[0, length, protection, 0x22, u64::MAX, 0]);
        u64::try_from(address).unwrap()
    }

    /// Puts bytes at an offset of the page, and says where that is.
    fn put(&mut self, offset: u64, bytes: &[u8]) -> u64 {
        let at = self.page + offset;
        self.ram.write(at, bytes).unwrap();
        at
    }

    fn put_words(&mut self, offset: u64, words: &[u64]) -> u64 {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.put(offset, &bytes)
    }

    fn open(&mut self, path: &[u8]) -> i64 {
        let path = self.put(0x3000, &[path, b"\0"].concat());
        self.call(number::OPENAT, &[AT_FDCWD as u64, path, 0])
    }

    /// The one thing reported since the last time.
    fn report(&mut self) -> String {
        assert_eq!(self.os.reports.len(), 1, "{:?}", self.os.reports);
        self.os.reports.remove(0)
    }
}

const fn error(e: Errno) -> i64 {
    -(e.0 as i64)
}

const EFAULT: i64 = error(Errno::EFAULT);
const EINVAL: i64 = error(Errno::EINVAL);
const EBADF: i64 = error(Errno::EBADF);
const ENOENT: i64 = error(Errno::ENOENT);
const ENOMEM: i64 = error(Errno::ENOMEM);
const ENOSYS: i64 = error(Errno::ENOSYS);
const NOWHERE: u64 = 0x5000_0000;

#[test]
fn an_unknown_call_is_reported_with_its_number() {
    let mut guest = Guest::new();
    assert_eq!(guest.call(9999, &[1, 2, 3, 4, 5]), ENOSYS);
    assert_eq!(
        guest.report(),
        "system call 9999 with 0x1, 0x2, 0x3, 0x4, 0x5"
    );
}

#[test]
fn only_the_low_half_of_the_number_counts() {
    let mut guest = Guest::new();
    let number = 1 << 32 | u64::from(number::GETPID);
    let outcome = guest
        .process
        .call(&mut guest.ram, &mut guest.os, number, [0; 6]);
    assert_eq!(outcome, Outcome::Return(PID));
}

#[test]
fn an_exit_ends_the_program_with_its_low_byte() {
    for number in [number::EXIT, number::EXIT_GROUP] {
        assert_eq!(
            Guest::new().outcome(number, &[0x1_07]),
            Outcome::Ended(Ending::Status(7))
        );
    }
}

#[test]
fn output_goes_out_in_order() {
    let mut guest = Guest::new();
    let text = guest.put(0, b"hello, world\n");
    assert_eq!(guest.call(number::WRITE, &[1, text, 7]), 7);
    let list = guest.put_words(0x100, &[text + 7, 5, NOWHERE, 0, text + 12, 1]);
    assert_eq!(guest.call(number::WRITEV, &[1, list, 3]), 6);
    assert_eq!(guest.os.output, b"hello, world\n");
    assert_eq!(guest.call(number::WRITE, &[9, text, 7]), EBADF);
    assert_eq!(guest.call(number::WRITE, &[9, text, 0]), EBADF);
}

#[test]
fn a_buffer_that_goes_bad_makes_the_call_shorter() {
    let mut guest = Guest::new();
    // Behind the page there is the program's stack guard: nothing.
    let last = guest.put(PAGE - 4, b"abcd");
    assert_eq!(guest.call(number::WRITE, &[1, last, 100]), 4);
    assert_eq!(guest.os.output, b"abcd");
    assert_eq!(guest.call(number::WRITE, &[1, NOWHERE, 100]), EFAULT);
    assert_eq!(guest.call(number::WRITE, &[1, u64::MAX, 100]), EFAULT);

    guest
        .os
        .files
        .insert(b"/file".to_vec(), b"0123456789".to_vec());
    let fd = guest.open(b"/file") as u64;
    assert_eq!(guest.call(number::READ, &[fd, last, 100]), 4);
    assert_eq!(guest.call(number::READ, &[fd, NOWHERE, 100]), EFAULT);
    assert_eq!(
        guest.call(number::READ, &[fd, guest.page, 100]),
        6,
        "the file stood at 4"
    );
    assert_eq!(&guest.ram.peek(guest.page), b"456789");
}

#[test]
fn memory_without_the_right_is_a_bad_address() {
    let mut guest = Guest::new();
    guest.os.input = b"input".to_vec();
    let read_only = guest.map(PAGE, 1);
    assert_eq!(guest.call(number::READ, &[0, read_only, 5]), EFAULT);
    assert_eq!(guest.os.input, b"input", "nothing is lost");
    assert_eq!(guest.call(number::CLOCK_GETTIME, &[0, read_only]), EFAULT);
    assert_eq!(guest.call(number::WRITE, &[1, read_only, 5]), 5);
    let none = guest.map(PAGE, 0);
    assert_eq!(guest.call(number::WRITE, &[1, none, 5]), EFAULT);
}

#[test]
fn a_large_transfer_is_whole_across_chunks() {
    let mut guest = Guest::new();
    let content: Vec<u8> = (0..2 * CHUNK + 5000).map(|i| (i % 251) as u8).collect();
    let size = content.len() as u64;
    guest.os.files.insert(b"/file".to_vec(), content.clone());
    let fd = guest.open(b"/file") as u64;
    let memory = guest.map(size + 100, 3);
    let list = guest.put_words(0, &[memory, 777, memory + 777, size]);
    assert_eq!(guest.call(number::READV, &[fd, list, 2]), size as i64);
    assert_eq!(guest.call(number::READ, &[fd, memory, 10]), 0, "the end");
    assert_eq!(guest.call(number::WRITE, &[1, memory, size]), size as i64);
    assert!(guest.os.output == content);

    // An output that takes less ends the call there.
    guest.os.output_step = Some(300);
    assert_eq!(guest.call(number::WRITE, &[1, memory, size]), 300);
}

/// A second read could wait for ever.
#[test]
fn reading_at_an_offset_leaves_the_position() {
    let mut guest = Guest::new();
    let content: Vec<u8> = (0..3 << 20).map(|i: u32| (i >> 7) as u8).collect();
    guest.os.files.insert(b"/file".to_vec(), content.clone());
    let fd = guest.open(b"/file") as u64;
    let to = guest.map(3 << 20, 3);
    let all = 3 << 20;
    assert_eq!(
        guest.call(number::PREAD64, &[fd, to, all, 1000]),
        (3 << 20) - 1000
    );
    assert_eq!(
        guest.ram.peek::<8>(to + (2 << 20)),
        content[(2 << 20) + 1000..][..8]
    );
    assert_eq!(guest.call(number::PREAD64, &[fd, to, all, all + 1]), 0);
    assert_eq!(
        guest.call(number::PREAD64, &[fd, to, all, u64::MAX]),
        EINVAL
    );
    assert_eq!(guest.call(number::LSEEK, &[fd, 0, 1]), 0);
}

#[test]
fn a_pipe_is_read_once_even_when_it_fills_the_chunk() {
    let mut guest = Guest::new();
    guest.os.input = vec![1; CHUNK as usize];
    let memory = guest.map(2 * CHUNK, 3);
    assert_eq!(
        guest.call(number::READ, &[0, memory, 2 * CHUNK]),
        CHUNK as i64
    );
    assert_eq!(guest.os.input_reads, 1);
}

#[test]
fn impossible_buffer_lists_are_refused() {
    let mut guest = Guest::new();
    let list = guest.put_words(0, &[guest.page, 1, guest.page, i64::MAX as u64]);
    assert_eq!(guest.call(number::WRITEV, &[1, list, 2]), EINVAL);
    assert_eq!(guest.call(number::WRITEV, &[1, list, 1025]), EINVAL);
    assert_eq!(guest.call(number::WRITEV, &[1, NOWHERE, 1]), EFAULT);
    assert_eq!(guest.call(number::WRITEV, &[1, NOWHERE, 0]), 0);
}

#[test]
fn a_broken_pipe_ends_the_program_unless_it_ignores_the_signal() {
    let mut guest = Guest::new();
    guest.os.output_broken = true;
    let ignore = guest.put_words(0, &[1, 0, 0, 0]);
    assert_eq!(guest.call(number::RT_SIGACTION, &[13, ignore, 0, 8]), 0);
    assert_eq!(
        guest.call(number::WRITE, &[1, guest.page, 1]),
        error(Errno::EPIPE)
    );
    let default = guest.put_words(0, &[0, 0, 0, 0]);
    assert_eq!(guest.call(number::RT_SIGACTION, &[13, default, 0, 8]), 0);
    let ended = guest.outcome(number::WRITE, &[1, guest.page, 1]);
    assert_eq!(ended, Outcome::Ended(Ending::Signal(13)));
}

#[test]
fn files_are_opened_moved_in_and_closed() {
    let mut guest = Guest::new();
    guest
        .os
        .files
        .insert(b"/file".to_vec(), b"0123456789".to_vec());
    assert_eq!(guest.open(b"/none"), ENOENT);
    assert_eq!(guest.open(b""), ENOENT);
    let fd = guest.open(b"/file") as u64;
    assert_eq!(fd, 3);
    assert_eq!(guest.call(number::LSEEK, &[fd, -3i64 as u64, 2]), 7);
    assert_eq!(guest.call(number::LSEEK, &[fd, 1, 1]), 8);
    assert_eq!(guest.call(number::LSEEK, &[fd, -1i64 as u64, 0]), EINVAL);
    assert_eq!(guest.call(number::LSEEK, &[fd, 0, 9]), EINVAL);
    assert_eq!(guest.call(number::LSEEK, &[fd, 2, 0]), 2);
    assert_eq!(guest.call(number::READ, &[fd, guest.page, 3]), 3);
    assert_eq!(&guest.ram.peek(guest.page), b"234");
    assert_eq!(
        guest.call(number::IOCTL, &[fd, 0x5413, guest.page]),
        error(Errno::ENOTTY)
    );
    assert_eq!(guest.call(number::CLOSE, &[fd]), 0);
    assert_eq!(guest.call(number::CLOSE, &[fd]), EBADF);
    assert_eq!(guest.call(number::IOCTL, &[fd, 0x5413, guest.page]), EBADF);
}

#[test]
fn opening_for_writing_is_reported() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    let path = guest.put(0, b"/file\0");
    let harmless = 0o2_400_400;
    assert_eq!(
        guest.call(number::OPENAT, &[AT_FDCWD as u64, path, harmless]),
        3
    );
    assert_eq!(
        guest.call(number::OPENAT, &[AT_FDCWD as u64, path, 0o101]),
        ENOSYS
    );
    assert_eq!(guest.report(), "opening /file with flags 0o101");
}

#[test]
fn the_streams_can_be_opened_for_writing_by_name_and_nothing_is_removed() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    let here = AT_FDCWD as u64;
    let stream = guest.put(0, b"/dev/stdout\0");
    let file = guest.put(16, b"/file\0");
    assert_eq!(guest.call(number::OPENAT, &[here, stream, 0o1101]), 3);
    assert_eq!(
        guest.call(number::UNLINKAT, &[here, file, 0]),
        error(Errno::EROFS)
    );
    assert_eq!(guest.call(number::UNLINKAT, &[here, file + 1, 0]), ENOENT);
}

#[test]
fn a_path_is_read_up_to_its_end() {
    let mut guest = Guest::new();
    // It ends with the last byte of the mapped page.
    let at = guest.put(PAGE - 6, b"/file\0");
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    assert_eq!(guest.call(number::OPENAT, &[AT_FDCWD as u64, at, 0]), 3);
    guest.put(PAGE - 6, b"/file+");
    assert_eq!(
        guest.call(number::OPENAT, &[AT_FDCWD as u64, at, 0]),
        EFAULT
    );
    assert_eq!(guest.call(number::OPENAT, &[AT_FDCWD as u64, 0, 0]), EFAULT);
    let long = guest.put(0, &[b'x'; 4096]);
    let too_long = guest.call(number::OPENAT, &[AT_FDCWD as u64, long, 0]);
    assert_eq!(too_long, error(Errno::ENAMETOOLONG));
}

#[test]
fn a_path_relative_to_a_descriptor_is_reported_and_an_absolute_one_is_not() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    let absolute = guest.put(0, b"/file\0");
    assert_eq!(guest.call(number::OPENAT, &[5, absolute, 0]), 3);
    assert_eq!(guest.call(number::OPENAT, &[5, absolute + 1, 0]), ENOSYS);
    assert_eq!(guest.report(), "the path file, relative to descriptor 5");
}

#[test]
fn a_second_descriptor_is_for_the_same_file() {
    let mut guest = Guest::new();
    guest
        .os
        .files
        .insert(b"/file".to_vec(), b"0123456789".to_vec());
    let fd = guest.open(b"/file") as u64;
    assert_eq!(guest.call(number::DUP, &[fd]), 4);
    assert_eq!(guest.call(number::DUP3, &[fd, 7, 0]), 7);
    assert_eq!(guest.call(number::FCNTL, &[fd, 0, 10]), 10);
    assert_eq!(guest.call(number::FCNTL, &[fd, 1030, 10]), 11);
    assert_eq!(guest.call(number::READ, &[11, guest.page, 100]), 10);
    let closing =
        |guest: &mut Guest| [3, 4, 7, 10, 11].map(|fd| guest.call(number::FCNTL, &[fd, 1]));
    assert_eq!(closing(&mut guest), [0, 0, 0, 0, 1]);
    assert_eq!(guest.call(number::FCNTL, &[fd, 2, 1]), 0);
    assert_eq!(guest.call(number::DUP3, &[11, 4, 0o2_000_000]), 4);
    assert_eq!(guest.call(number::DUP3, &[fd, 11, 0]), 11);
    assert_eq!(closing(&mut guest), [1, 1, 0, 0, 0]);

    assert_eq!(guest.call(number::DUP3, &[fd, fd, 0]), EINVAL);
    assert_eq!(guest.call(number::DUP3, &[fd, MOST_FILES, 0]), EBADF);
    assert_eq!(guest.call(number::DUP3, &[99, 5, 0]), EBADF);
    assert_eq!(guest.call(number::DUP, &[99]), EBADF);
    assert_eq!(guest.call(number::FCNTL, &[99, 2, 1]), EBADF);
    assert_eq!(guest.call(number::FCNTL, &[fd, 0, MOST_FILES]), EINVAL);
    assert_eq!(guest.call(number::FCNTL, &[fd, 3, 0]), 0o400_000);
    assert_eq!(guest.call(number::FCNTL, &[1, 3, 0]), 0o400_002);
    assert_eq!(guest.call(number::FCNTL, &[fd, 4, 0]), ENOSYS);
    assert_eq!(guest.report(), "fcntl 4 of descriptor 3 with 0x0");
}

#[test]
fn a_file_can_be_locked_for_readers_and_nobody_else_has_it_locked() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    let fd = guest.open(b"/file") as u64;
    let mut lock = |command, kind: u64| {
        let at = guest.put_words(0, &[0xabcd_0000 | kind, 0, 0, 0]);
        let answer = guest.call(number::FCNTL, &[fd, command, at]);
        (answer, guest.ram.word(at) - 0xabcd_0000)
    };
    assert_eq!(lock(6, 0), (0, 0));
    assert_eq!(lock(7, 2), (0, 2));
    assert_eq!(lock(6, 1), (EBADF, 1));
    assert_eq!(lock(6, 3), (EINVAL, 3));
    assert_eq!(lock(5, 1), (0, 2));
}

#[test]
fn a_directory_is_told_in_as_many_calls_as_the_buffer_asks_for() {
    const ENOTDIR: i64 = error(Errno::ENOTDIR);
    const DIRECTORY: u64 = 0o40_000;
    let mut guest = Guest::new();
    guest.os.files.insert(Desk::DIRECTORY.to_vec(), Vec::new());
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    guest.os.listing = [(&b"first"[..], 7, 8), (b"longer-name", 9, 4)]
        .map(|(name, ino, kind)| Entry {
            name: name.to_vec(),
            ino,
            kind,
        })
        .to_vec();
    let path = guest.put(0x3000, b"/directory\0");
    let file = guest.put(0x3100, b"/file\0");
    let here = AT_FDCWD as u64;
    let fd = guest.call(number::OPENAT, &[here, path, DIRECTORY]) as u64;
    assert_eq!(
        guest.call(number::OPENAT, &[here, file, DIRECTORY]),
        ENOTDIR
    );
    assert!(!guest.os.open.contains_key(&4), "it is closed again");

    let to = guest.page;
    let mut list = |size| guest.call(number::GETDENTS64, &[fd, to, size]);
    assert_eq!(list(31), EINVAL, "too small for the first one");
    assert_eq!(list(32), 32);
    assert_eq!(list(32), 32);
    assert_eq!(list(32), 0);
    // Again from the start.
    guest.call(number::LSEEK, &[fd, 0, 0]);
    assert_eq!(guest.call(number::GETDENTS64, &[fd, to, 4096]), 64);
    let told = guest.ram.peek::<64>(to);
    assert_eq!(told[..8], 7u64.to_le_bytes());
    assert_eq!(told[16..24], *b"\x20\0\x08first");
    assert_eq!(told[32..40], 9u64.to_le_bytes());
    assert_eq!(told[48..63], *b"\x20\0\x04longer-name\0");

    let fd = guest.open(b"/file") as u64;
    assert_eq!(guest.call(number::GETDENTS64, &[fd, to, 4096]), ENOTDIR);
}

#[test]
fn a_program_may_read_and_run_but_not_write() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    guest.os.files.insert(Desk::DIRECTORY.to_vec(), Vec::new());
    let file = guest.put(0, b"/file\0");
    let directory = guest.put(16, b"/directory\0");
    let nothing = guest.put(32, b"/nothing\0");
    let mut ask = |path, wanted| {
        let answers = [
            guest.call(number::FACCESSAT, &[AT_FDCWD as u64, path, wanted]),
            guest.call(number::FACCESSAT2, &[AT_FDCWD as u64, path, wanted, 0x300]),
        ];
        assert_eq!(answers[0], answers[1]);
        answers[0]
    };
    assert_eq!(ask(file, 0), 0);
    assert_eq!(ask(file, 4), 0);
    assert_eq!(ask(file, 6), error(Errno::EROFS));
    assert_eq!(ask(file, 1), error(Errno::EACCES));
    assert_eq!(ask(directory, 5), 0);
    assert_eq!(ask(nothing, 0), ENOENT);
    assert_eq!(ask(file, 8), EINVAL);
    assert!(guest.os.open.is_empty());
}

#[test]
fn the_working_directory_is_told_when_it_fits() {
    let mut guest = Guest::new();
    assert_eq!(guest.call(number::GETCWD, &[guest.page, 6]), 6);
    assert_eq!(guest.ram.string(guest.page), b"/work");
    let small = guest.call(number::GETCWD, &[guest.page, 5]);
    assert_eq!(small, error(Errno::ERANGE));
}

/// Every field, at its offset in arm64's `struct stat`.
#[test]
fn a_status_has_the_layout_of_arm64() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), vec![0; 700]);
    let fd = guest.open(b"/file") as u64;
    let (path, empty) = (guest.page + 0x3000, guest.put(0x2000, b"\0"));
    let to = guest.page;
    let here = AT_FDCWD as u64;
    for (number, arguments) in [
        (number::FSTAT, [fd, to, 0, 0]),
        (number::NEWFSTATAT, [here, path, to, 0]),
        (number::NEWFSTATAT, [fd, empty, to, 0x1000]),
    ] {
        guest.put(0, &[0xff; 136]);
        assert_eq!(guest.call(number, &arguments), 0);
        let half = |at| u32::from_le_bytes(guest.ram.peek(to + at));
        let word = |at| guest.ram.word(to + at);
        assert_eq!([word(0), word(8)], [1, 2]);
        assert_eq!(
            [half(16), half(20), half(24), half(28)],
            [0o100_644, 3, 4, 5]
        );
        assert_eq!([word(32), word(40), word(48)], [6, 0, 700]);
        assert_eq!([half(56), half(60)], [4096, 0]);
        assert_eq!(
            [word(64), word(72), word(80), word(88), word(96)],
            [8, 9, 10, 11, 12]
        );
        assert_eq!([word(104), word(112), word(120)], [-13i64 as u64, 14, 0]);
        assert_eq!(word(128), u64::MAX, "nothing behind it is touched");
    }
    assert_eq!(
        guest.call(number::NEWFSTATAT, &[here, empty, to, 0]),
        ENOENT
    );
    assert_eq!(guest.call(number::NEWFSTATAT, &[here, path, to, 2]), EINVAL);
    assert_eq!(guest.call(number::FSTAT, &[77, to]), EBADF);
}

#[test]
fn links_are_read_and_followed_when_asked() {
    let mut guest = Guest::new();
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    guest.os.links.insert(b"/link".to_vec(), b"/file".to_vec());
    let path = guest.put(0, b"/link\0");
    let (to, here) = (guest.page + 0x100, AT_FDCWD as u64);
    assert_eq!(guest.call(number::READLINKAT, &[here, path, to, 100]), 5);
    assert_eq!(
        &guest.ram.peek(to),
        b"/file\0",
        "no zero byte is written; one was there"
    );
    assert_eq!(guest.call(number::READLINKAT, &[here, path, to, 3]), 3);
    assert_eq!(guest.call(number::READLINKAT, &[here, path, to, 0]), EINVAL);
    for (flags, mode) in [(0, 0o100_644), (0x100, 0o120_777)] {
        assert_eq!(guest.call(number::NEWFSTATAT, &[here, path, to, flags]), 0);
        assert_eq!(u32::from_le_bytes(guest.ram.peek(to + 16)), mode);
    }
    let no_link = guest.call(number::OPENAT, &[here, path, 0o100_000]);
    assert_eq!(no_link, error(Errno::ELOOP));
}

/// The host's `/proc` tells of another program on another CPU.
#[test]
fn a_program_finds_itself_in_proc_and_nothing_of_the_host() {
    let mut guest = Guest::new();
    guest
        .os
        .files
        .insert(b"/bin/program".to_vec(), b"program".to_vec());
    guest
        .os
        .files
        .insert(b"/proc/cpuinfo".to_vec(), b"x86".to_vec());
    let path = guest.put(0, b"/proc/self/exe\0");
    let to = guest.page + 0x100;
    assert_eq!(
        guest.call(number::READLINKAT, &[AT_FDCWD as u64, path, to, 100]),
        12
    );
    assert_eq!(&guest.ram.peek(to), b"/bin/program");
    assert_eq!(guest.open(b"/proc/self/exe"), 3);
    assert_eq!(guest.open(b"/proc/cpuinfo"), ENOENT);
    assert_eq!(guest.report(), "the file /proc/cpuinfo");
}

#[test]
fn the_heap_grows_with_zeros_and_shrinks() {
    let mut guest = Guest::new();
    let start = guest.call(number::BRK, &[0]) as u64;
    assert_eq!(start % PAGE, 0);
    assert_eq!(guest.call(number::BRK, &[start + 100]) as u64, start + 100);
    assert_eq!(guest.ram.peek::<100>(start), [0; 100]);
    assert_eq!(
        guest.call(number::BRK, &[start + 3 * PAGE]) as u64,
        start + 3 * PAGE
    );
    guest.ram.write(start + 2 * PAGE, b"old").unwrap();
    assert_eq!(
        guest.call(number::BRK, &[start + PAGE + 1]) as u64,
        start + PAGE + 1
    );
    assert_eq!(guest.ram.rights(start + PAGE), Some(Rights::READ_WRITE));
    assert_eq!(guest.ram.rights(start + 2 * PAGE), None);
    assert_eq!(
        guest.call(number::BRK, &[start + 3 * PAGE]) as u64,
        start + 3 * PAGE
    );
    assert_eq!(guest.ram.peek(start + 2 * PAGE), [0; 3]);
}

#[test]
fn a_heap_that_cannot_move_stays_where_it_is() {
    let mut guest = Guest::new();
    let start = guest.call(number::BRK, &[0]) as u64;
    assert_eq!(guest.call(number::BRK, &[start - 1]) as u64, start);
    assert_eq!(guest.call(number::BRK, &[u64::MAX]) as u64, start);
    assert_eq!(guest.call(number::BRK, &[ARENA.end]) as u64, start);
    let taken = [start + PAGE, PAGE, 3, 0x32];
    assert_eq!(guest.call(number::MMAP, &taken) as u64, start + PAGE);
    assert_eq!(guest.call(number::BRK, &[start + 2 * PAGE]) as u64, start);
    assert_eq!(
        guest.call(number::BRK, &[start + PAGE]) as u64,
        start + PAGE
    );
}

#[test]
fn mappings_do_not_overlap_and_are_given_back() {
    let mut guest = Guest::new();
    let a = guest.map(1, 3);
    let b = guest.map(PAGE + 1, 3);
    assert_eq!(b + 2 * PAGE, a, "whole pages, from the top down");
    assert_eq!(guest.call(number::MUNMAP, &[a, 1]), 0);
    assert_eq!(guest.ram.rights(a), None);
    assert_eq!(
        guest.call(number::MUNMAP, &[a, 1]),
        0,
        "nothing there is no error"
    );
    assert_eq!(guest.map(PAGE, 3), a);
    assert_eq!(guest.call(number::MUNMAP, &[a + 1, 1]), EINVAL);
    assert_eq!(guest.call(number::MUNMAP, &[a, 0]), EINVAL);
    assert_eq!(guest.call(number::MUNMAP, &[a, u64::MAX]), EINVAL);
}

#[test]
fn a_fixed_mapping_replaces_unless_told_not_to() {
    let mut guest = Guest::new();
    guest.put(0, b"old");
    let at = guest.page;
    assert_eq!(
        guest.call(number::MMAP, &[at, PAGE, 3, 0x10_0022]),
        error(Errno::EEXIST)
    );
    assert_eq!(guest.ram.peek(at), *b"old");
    assert_eq!(guest.call(number::MMAP, &[at, PAGE, 1, 0x32]) as u64, at);
    assert_eq!(guest.ram.peek(at), [0; 3]);
    assert_eq!(guest.ram.rights(at), Some(Rights::new(true, false, false)));
    assert_eq!(guest.call(number::MMAP, &[at + 1, PAGE, 3, 0x32]), EINVAL);
    assert_eq!(
        guest.call(number::MMAP, &[0, PAGE, 3, 0x32]),
        ENOMEM,
        "the host's own memory"
    );
    assert_eq!(
        guest.call(number::MMAP, &[ADDRESS_LIMIT, PAGE, 3, 0x32]),
        ENOMEM
    );
}

#[test]
fn a_mapping_that_cannot_be_is_an_error() {
    let mut guest = Guest::new();
    assert_eq!(guest.call(number::MMAP, &[0, 0, 3, 0x22]), EINVAL);
    assert_eq!(
        guest.call(number::MMAP, &[0, ARENA.end - ARENA.start, 3, 0x22]),
        ENOMEM
    );
    assert_eq!(guest.call(number::MMAP, &[0, u64::MAX, 3, 0x22]), ENOMEM);
    // Of a file, shared, with a flag or a right nobody knows.
    for (protection, flags) in [(3, 0x2), (3, 0x21), (3, 0x4000_0022), (0x10, 0x22)] {
        assert_eq!(
            guest.call(number::MMAP, &[0, PAGE, protection, flags]),
            ENOSYS
        );
        assert_eq!(
            guest.report(),
            format!("mmap with protection {protection:#x} and flags {flags:#x}")
        );
    }
}

#[test]
fn rights_change_page_by_page() {
    let mut guest = Guest::new();
    let at = guest.map(3 * PAGE, 3);
    assert_eq!(guest.call(number::MPROTECT, &[at + PAGE, 1, 5]), 0);
    assert_eq!(guest.ram.rights(at), Some(Rights::READ_WRITE));
    assert_eq!(
        guest.ram.rights(at + PAGE),
        Some(Rights::new(true, false, true))
    );
    assert_eq!(guest.ram.rights(at + 2 * PAGE), Some(Rights::READ_WRITE));
    assert_eq!(guest.call(number::MPROTECT, &[at + 1, 1, 5]), EINVAL);
    assert_eq!(guest.call(number::MPROTECT, &[at, 0, 5]), 0);
    guest.call(number::MUNMAP, &[at + PAGE, PAGE]);
    assert_eq!(guest.call(number::MPROTECT, &[at, 3 * PAGE, 1]), ENOMEM);
    assert_eq!(guest.ram.rights(at), Some(Rights::READ_WRITE));
}

#[test]
fn advice_that_would_change_memory_is_reported() {
    let mut guest = Guest::new();
    guest.put(0, b"kept");
    assert_eq!(guest.call(number::MADVISE, &[guest.page, PAGE, 8]), 0);
    assert_eq!(&guest.ram.peek(guest.page), b"kept");
    assert_eq!(
        guest.call(number::MADVISE, &[NOWHERE & !(PAGE - 1), PAGE, 8]),
        ENOMEM
    );
    assert_eq!(guest.call(number::MADVISE, &[guest.page, PAGE, 4]), ENOSYS);
    assert_eq!(guest.report(), "madvise with advice 4");
}

/// As a C library's `abort` does: it holds all signals back while it sends one.
#[test]
fn an_abort_ends_the_program_once_the_signal_is_let_through() {
    let mut guest = Guest::new();
    let set = guest.put_words(0, &[u64::MAX, 0]);
    let old = guest.page + 0x100;
    assert_eq!(guest.call(number::RT_SIGPROCMASK, &[0, set, old, 8]), 0);
    assert_eq!(guest.call(number::TGKILL, &[PID, PID, 6]), 0);
    assert_eq!(guest.call(number::GETPID, &[]), PID as i64, "it still runs");
    let ended = guest.outcome(number::RT_SIGPROCMASK, &[2, old, 0, 8]);
    assert_eq!(ended, Outcome::Ended(Ending::Signal(6)));
    let ended = Guest::new().outcome(number::TKILL, &[PID, 6]);
    assert_eq!(ended, Outcome::Ended(Ending::Signal(6)));
}

#[test]
fn a_signal_goes_to_this_process_or_nowhere() {
    let mut guest = Guest::new();
    let esrch = error(Errno::ESRCH);
    assert_eq!(guest.call(number::KILL, &[PID, 0]), 0);
    assert_eq!(guest.call(number::KILL, &[PID, 65]), EINVAL);
    assert_eq!(guest.call(number::KILL, &[PID + 1, 9]), esrch);
    assert_eq!(guest.call(number::TGKILL, &[PID + 1, PID, 9]), esrch);
    assert_eq!(guest.call(number::TGKILL, &[PID, 0, 9]), EINVAL);
    assert_eq!(
        guest.call(number::KILL, &[PID, 17]),
        0,
        "SIGCHLD does nothing"
    );
    assert_eq!(guest.call(number::KILL, &[-1i64 as u64, 9]), ENOSYS);
    assert_eq!(guest.report(), "signal 9 to the process group -1");
}

#[test]
fn an_alarm_ends_the_program_when_it_is_due() {
    let mut guest = Guest::new();
    let (new, old) = (guest.page, guest.page + 0x100);
    let set = |guest: &mut Guest, seconds, micros| {
        guest.put_words(0, &[0, 0, seconds, micros]);
        let result = guest.call(number::SETITIMER, &[0, new, old]);
        (result, [0, 8, 16, 24].map(|at| guest.ram.word(old + at)))
    };
    assert_eq!(set(&mut guest, 100, 5), (0, [0; 4]));
    guest.os.passed = Duration::from_secs(1);
    assert_eq!(set(&mut guest, 0, 0), (0, [0, 0, 99, 5]));
    guest.os.passed = Duration::from_secs(1000);
    assert_eq!(set(&mut guest, 2, 0), (0, [0; 4]));
    assert_eq!(set(&mut guest, 2, 1_000_000).0, EINVAL);
    guest.os.passed += Duration::from_secs(1);
    assert_eq!(guest.call(number::GETPID, &[]), PID as i64);
    guest.os.passed += Duration::from_secs(1);
    let outcome = guest.outcome(number::GETPID, &[]);
    assert_eq!(outcome, Outcome::Ended(Ending::Signal(14)));

    let mut guest = Guest::new();
    guest.put_words(0, &[1, 0, 1, 0]);
    assert_eq!(guest.call(number::SETITIMER, &[0, new, 0]), ENOSYS);
    assert_eq!(guest.report(), "timer 0, or one that repeats");
}

#[test]
fn a_signal_with_a_handler_is_reported() {
    let mut guest = Guest::new();
    let action = guest.put_words(0, &[0x1234, 0, 0, 0]);
    assert_eq!(guest.call(number::RT_SIGACTION, &[6, action, 0, 8]), 0);
    assert_eq!(guest.call(number::TGKILL, &[PID, PID, 6]), ENOSYS);
    assert_eq!(
        guest.report(),
        "signal 6, which has a handler or stops the process"
    );

    // One that waits would need its handler run as well.
    let set = guest.put_words(0x100, &[1 << 9]);
    guest.call(number::RT_SIGPROCMASK, &[0, set, 0, 8]);
    assert_eq!(guest.call(number::KILL, &[PID, 10]), 0);
    assert_eq!(
        guest.call(number::RT_SIGACTION, &[10, action, 0, 8]),
        ENOSYS
    );
    assert_eq!(guest.report(), "a handler for signal 10, which waits");
}

#[test]
fn signal_actions_and_the_mask_read_back() {
    let mut guest = Guest::new();
    let action = guest.put_words(0, &[0x1234, 0x0400_0000, 0x5678, 0xff]);
    let old = guest.page + 0x100;
    assert_eq!(guest.call(number::RT_SIGACTION, &[11, action, old, 8]), 0);
    assert_eq!(guest.ram.word(old), 0);
    assert_eq!(guest.call(number::RT_SIGACTION, &[11, 0, old, 8]), 0);
    assert_eq!(guest.ram.peek::<32>(old), guest.ram.peek::<32>(action));
    for signal in [0, 9, 19, 65] {
        assert_eq!(
            guest.call(number::RT_SIGACTION, &[signal, action, 0, 8]),
            EINVAL
        );
    }
    assert_eq!(
        guest.call(number::RT_SIGACTION, &[11, action, 0, 16]),
        EINVAL
    );

    let set = guest.put_words(0, &[u64::MAX, 0b110]);
    guest.call(number::RT_SIGPROCMASK, &[2, set, 0, 8]);
    guest.call(number::RT_SIGPROCMASK, &[1, set + 8, old, 8]);
    assert_eq!(
        guest.ram.word(old),
        !(1 << 8 | 1 << 18),
        "never SIGKILL and SIGSTOP"
    );
    guest.call(number::RT_SIGPROCMASK, &[77, 0, old, 8]);
    assert_eq!(guest.ram.word(old), !(1 << 8 | 1 << 18 | 0b110));
    assert_eq!(guest.call(number::RT_SIGPROCMASK, &[3, set, 0, 8]), EINVAL);
}

#[test]
fn clocks_give_seconds_and_nanoseconds() {
    let mut guest = Guest::new();
    let to = guest.page;
    for (clock, expected) in [(0, [1_700_000_000, 5]), (1, [77, 6]), (7, [77, 6])] {
        assert_eq!(guest.call(number::CLOCK_GETTIME, &[clock, to]), 0);
        assert_eq!([guest.ram.word(to), guest.ram.word(to + 8)], expected);
    }
    assert_eq!(guest.call(number::CLOCK_GETTIME, &[2, to]), ENOSYS);
    assert_eq!(guest.report(), "clock 2");
}

#[test]
fn random_bytes_fill_what_is_asked_and_no_more() {
    let mut guest = Guest::new();
    let to = guest.map(3 * CHUNK, 3);
    let length = 2 * CHUNK + 3;
    assert_eq!(
        guest.call(number::GETRANDOM, &[to, length, 1]),
        length as i64
    );
    assert_eq!(guest.ram.peek(to + length - 2), [0xa5, 0xa5, 0]);
    assert_eq!(guest.call(number::GETRANDOM, &[to, 8, 6]), EINVAL);
    assert_eq!(guest.call(number::GETRANDOM, &[NOWHERE, 8, 0]), EFAULT);
}

#[test]
fn the_system_names_itself_in_fields_of_65_bytes() {
    let mut guest = Guest::new();
    guest.put(0, &[0xff; 400]);
    assert_eq!(guest.call(number::UNAME, &[guest.page]), 0);
    assert_eq!(guest.ram.string(guest.page), b"Linux");
    assert_eq!(guest.ram.string(guest.page + 4 * 65), b"aarch64");
    assert_eq!(guest.ram.peek(guest.page + 389), [0, 0xff]);
}

#[test]
fn a_program_is_called_as_its_file_until_it_gives_itself_a_name_of_15_bytes() {
    let mut guest = Guest::new();
    let name = |guest: &mut Guest| {
        guest.put(0, &[0xff; 17]);
        assert_eq!(guest.call(number::PRCTL, &[16, guest.page]), 0);
        assert_eq!(guest.ram.peek(guest.page + 15), [0, 0xff]);
        guest.ram.string(guest.page)
    };
    assert_eq!(name(&mut guest), b"program");
    let long = guest.put(0x100, b"longer than it may be\0");
    assert_eq!(guest.call(number::PRCTL, &[15, long]), 0);
    assert_eq!(name(&mut guest), b"longer than it ");
    let short = guest.put(0x100, b"new\0behind it");
    assert_eq!(guest.call(number::PRCTL, &[15, short]), 0);
    assert_eq!(name(&mut guest), b"new");
    assert_eq!(guest.call(number::PRCTL, &[15, NOWHERE]), EFAULT);
    assert_eq!(guest.call(number::PRCTL, &[16, NOWHERE]), EFAULT);
    assert_eq!(name(&mut guest), b"new");
}

#[test]
fn limits_are_told_but_not_set() {
    let mut guest = Guest::new();
    let to = guest.page;
    for (resource, limit) in [(3, STACK_SIZE), (7, 1024), (9, u64::MAX)] {
        assert_eq!(guest.call(number::PRLIMIT64, &[0, resource, 0, to]), 0);
        assert_eq!([guest.ram.word(to), guest.ram.word(to + 8)], [limit; 2]);
    }
    assert_eq!(guest.call(number::PRLIMIT64, &[0, 16, 0, to]), EINVAL);
    assert_eq!(guest.call(number::PRLIMIT64, &[0, 7, to, 0]), ENOSYS);
    assert_eq!(guest.report(), "setting the resource limit 7");
}

#[test]
fn a_single_thread_wakes_nobody_and_never_waits() {
    let mut guest = Guest::new();
    let word = guest.put_words(0, &[5]);
    assert_eq!(guest.call(number::FUTEX, &[word, 129, 1]), 0);
    assert_eq!(
        guest.call(number::FUTEX, &[word, 128, 4]),
        error(Errno::EAGAIN)
    );
    assert_eq!(guest.call(number::FUTEX, &[word + 1, 129, 1]), EINVAL);
    assert_eq!(guest.call(number::FUTEX, &[NOWHERE, 128, 4]), EFAULT);
    assert_eq!(guest.call(number::FUTEX, &[word, 128, 5]), ENOSYS);
    assert_eq!(
        guest.report(),
        "waiting on a futex, which no other thread can wake"
    );
}

#[test]
fn a_starting_c_library_learns_who_it_is() {
    let mut guest = Guest::new();
    assert_eq!(
        guest.call(number::SET_TID_ADDRESS, &[guest.page]),
        PID as i64
    );
    assert_eq!(guest.call(number::SET_ROBUST_LIST, &[guest.page, 24]), 0);
    assert_eq!(
        guest.call(number::SET_ROBUST_LIST, &[guest.page, 23]),
        EINVAL
    );
    assert_eq!(guest.call(number::RSEQ, &[guest.page, 32, 0, 0]), ENOSYS);
    assert_eq!(guest.call(number::GETTID, &[]), PID as i64);
    for number in [
        number::GETUID,
        number::GETEUID,
        number::GETGID,
        number::GETEGID,
    ] {
        assert_eq!(guest.call(number, &[]), USER as i64);
    }
    assert_eq!(guest.call(number::GETGROUPS, &[32, guest.page]), 0);
    for number in [number::SETUID, number::SETGID] {
        assert_eq!(guest.call(number, &[USER]), 0);
        assert_eq!(guest.call(number, &[0]), error(Errno::EPERM));
    }
    assert!(guest.os.reports.is_empty(), "{:?}", guest.os.reports);
}

/// As the Rust library does before `main`.
#[test]
fn a_poll_without_events_tells_which_descriptors_are_not_open() {
    let mut guest = Guest::new();
    let entries = [0, 77, u32::MAX as u64 | 0xffff << 48];
    let list = guest.put_words(0, &entries);
    let now = guest.put_words(0x100, &[0, 0]);
    assert_eq!(guest.call(number::PPOLL, &[list, 3, now, 0, 8]), 1);
    let answers = [0, 8, 16].map(|at| guest.ram.word(list + at));
    assert_eq!(answers, [0, 77 | 0x20 << 48, u32::MAX as u64]);
    assert_eq!(guest.call(number::PPOLL, &[list, 1, now, 0, 8]), 0);

    assert_eq!(
        guest.call(number::PPOLL, &[list, 1, 0, 0, 8]),
        ENOSYS,
        "it would wait for ever"
    );
    assert_eq!(guest.report(), "ppoll that waits, for events 0x0");
    guest.put_words(0, &[1 << 32]);
    assert_eq!(guest.call(number::PPOLL, &[list, 1, now, 0, 8]), ENOSYS);
    assert_eq!(guest.report(), "ppoll that waits, for events 0x1");

    // A file always has something, if only its end.
    guest.os.files.insert(b"/file".to_vec(), Vec::new());
    let file = guest.open(b"/file") as u64;
    guest.put_words(0, &[1 << 32 | file]);
    assert_eq!(guest.call(number::PPOLL, &[list, 1, 0, 0, 8]), 1);
    assert_eq!(guest.ram.word(list), 1 << 48 | 1 << 32 | file);
}

#[test]
fn the_stack_for_handlers_reads_back() {
    let mut guest = Guest::new();
    let (new, old) = (
        guest.put_words(0, &[0x1234_0000, 0, 0x8000]),
        guest.page + 0x100,
    );
    let set = |guest: &mut Guest, new| {
        let result = guest.call(number::SIGALTSTACK, &[new, old]);
        (result, [0, 8, 16].map(|at| guest.ram.word(old + at)))
    };
    assert_eq!(
        set(&mut guest, new),
        (0, [0, 2, 0]),
        "there is none at first"
    );
    assert_eq!(set(&mut guest, 0), (0, [0x1234_0000, 0, 0x8000]));
    guest.put_words(0, &[0x1234_0000, 0, 100]);
    assert_eq!(set(&mut guest, new).0, ENOMEM);
    guest.put_words(0, &[0x1234_0000, 4, 0x8000]);
    assert_eq!(set(&mut guest, new).0, EINVAL);
    guest.put_words(0, &[0x1234_0000, 2, 0x8000]);
    assert_eq!(set(&mut guest, new).0, 0);
    assert_eq!(set(&mut guest, 0), (0, [0, 2, 0]));
}

#[test]
fn a_mapping_shrinks_in_place() {
    let mut guest = Guest::new();
    let at = guest.map(3 * PAGE, 3);
    assert_eq!(
        guest.call(number::MREMAP, &[at, 3 * PAGE, PAGE + 1, 1]) as u64,
        at
    );
    assert_eq!(guest.ram.rights(at + PAGE), Some(Rights::READ_WRITE));
    assert_eq!(guest.ram.rights(at + 2 * PAGE), None);
    assert_eq!(guest.call(number::MREMAP, &[at, 3 * PAGE, PAGE, 1]), EFAULT);
    assert_eq!(guest.call(number::MREMAP, &[at, 2 * PAGE, 0, 1]), EINVAL);
    assert_eq!(guest.call(number::MREMAP, &[at, 2 * PAGE, PAGE, 4]), ENOSYS);
    assert_eq!(guest.report(), "mremap of 0x8000 bytes with flags 0x4");
}

#[test]
fn a_mapping_grows_elsewhere_with_what_is_in_it() {
    let mut guest = Guest::new();
    let at = guest.map(3 * PAGE, 3);
    guest.ram.write(at + PAGE - 1, &[7, 8]).unwrap();
    let grown = guest.call(number::MREMAP, &[at, 2 * PAGE, 5 * PAGE, 1]) as u64;
    assert_eq!(guest.ram.word(grown + PAGE - 1) & 0xffff, 0x0807);
    for page in 0..5 {
        let rights = guest.ram.rights(grown + page * PAGE);
        assert_eq!(rights, Some(Rights::READ_WRITE), "page {page}");
    }
    assert_eq!(guest.ram.word(grown + 5 * PAGE - 8), 0);
    let left = [0, 1, 2].map(|page| guest.ram.rights(at + page * PAGE).is_some());
    assert_eq!(left, [false, false, true], "the third page was not named");
    // The addresses that it left are free again.
    assert_eq!(guest.map(2 * PAGE, 3), at);
}

#[test]
fn a_mapping_that_can_not_be_moved_whole_stays() {
    let mut guest = Guest::new();
    let at = guest.map(2 * PAGE, 3);
    let grow =
        |guest: &mut Guest, flags| guest.call(number::MREMAP, &[at, 2 * PAGE, 3 * PAGE, flags]);
    assert_eq!(grow(&mut guest, 0), ENOMEM, "it may not move");
    guest.call(number::MPROTECT, &[at + PAGE, PAGE, 1]);
    assert_eq!(grow(&mut guest, 1), EFAULT, "two kinds of rights");
    guest.call(number::MPROTECT, &[at, 2 * PAGE, 5]);
    assert_eq!(grow(&mut guest, 1), ENOMEM, "code");
    assert_eq!(
        guest.call(number::MREMAP, &[at, 2 * PAGE, 1 << 46, 1]),
        ENOMEM,
        "no room"
    );
    assert!(guest.ram.rights(at + PAGE).is_some());
}

#[test]
fn a_mapping_that_may_not_move_grows_into_free_pages() {
    let mut guest = Guest::new();
    let at = guest.map(4 * PAGE, 3);
    guest.ram.write(at, &[7]).unwrap();
    guest.call(number::MUNMAP, &[at + PAGE, 2 * PAGE]);
    let grow = |guest: &mut Guest, pages| guest.call(number::MREMAP, &[at, PAGE, pages * PAGE, 0]);
    assert_eq!(grow(&mut guest, 4), ENOMEM, "the fourth page is taken");
    assert_eq!(grow(&mut guest, 3) as u64, at);
    let rights = guest.ram.rights(at + 2 * PAGE);
    assert_eq!(rights, Some(Rights::READ_WRITE));
    assert_eq!(guest.ram.word(at), 7);
}

#[test]
fn a_mapping_goes_where_the_program_says() {
    let mut guest = Guest::new();
    let room = guest.map(4 * PAGE, 1);
    let at = guest.map(2 * PAGE, 3);
    guest.ram.write(at, &[7]).unwrap();
    let fixed = |guest: &mut Guest, new_length, flags, to| {
        let arguments = [at, 2 * PAGE, new_length, flags, to];
        guest.call(number::MREMAP, &arguments)
    };
    assert_eq!(fixed(&mut guest, PAGE, 2, room), EINVAL, "may not move");
    assert_eq!(fixed(&mut guest, PAGE, 3, room + 1), EINVAL);
    assert_eq!(fixed(&mut guest, PAGE, 3, at + PAGE), EINVAL, "onto itself");
    assert_eq!(fixed(&mut guest, 3 * PAGE, 3, room) as u64, room);
    let rights = [0, 1, 2, 3].map(|page| guest.ram.rights(room + page * PAGE).unwrap().write);
    assert_eq!(
        rights,
        [true, true, true, false],
        "in place of what was there"
    );
    assert_eq!(guest.ram.word(room), 7);
    assert_eq!(guest.ram.rights(at), None);
    // Shorter elsewhere: the rest is gone from both places.
    let arguments = [room, 3 * PAGE, PAGE, 3, at];
    assert_eq!(guest.call(number::MREMAP, &arguments) as u64, at);
    assert_eq!(guest.ram.word(at), 7);
    let left = [at + PAGE, room, room + PAGE, room + 2 * PAGE].map(|at| guest.ram.rights(at));
    assert_eq!(left, [None; 4]);
}
