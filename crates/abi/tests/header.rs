//! The C header says what the Rust file says: the same numbers, and the same fields in the same order.
#![expect(clippy::panic, reason = "a helper's failure is the test's")]

const RUST: &str = include_str!("../src/lib.rs");
const C: &str = include_str!("../include/monitor_abi.h");

/// The names of the fields between `open` and the next line that starts with a closing brace.
fn fields(text: &str, open: &str, name: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let body = text
        .split_once(open)
        .unwrap_or_else(|| panic!("no {open}"))
        .1;
    body.lines()
        .take_while(|l| !l.starts_with('}'))
        .filter_map(|l| name(l.trim()))
        .collect()
}

fn same(rust: &str, c: &str) {
    let r = fields(RUST, rust, |l| {
        Some(l.strip_prefix("pub ")?.split(':').next()?.to_string())
    });
    let c = fields(C, c, |l| {
        Some(
            l.strip_suffix(';')?
                .rsplit(' ')
                .next()?
                .split('[')
                .next()?
                .to_string(),
        )
    });
    assert!(r.len() > 1);
    assert_eq!(r, c);
}

#[test]
fn the_header_has_the_same_fields() {
    same(
        "pub struct ImageHeader {",
        "typedef struct MonitorImageHeader {",
    );
    same("pub struct Span {", "typedef struct MonitorSpan {");
    same("pub struct Boot {", "typedef struct MonitorBoot {");
    same("pub struct Engine {", "typedef struct MonitorEngine {");
    same(
        "pub struct EngineKey {",
        "typedef struct MonitorEngineKey {",
    );
    same("pub struct Shared {", "typedef struct MonitorShared {");
    same("pub struct Item {", "typedef struct MonitorItem {");
    same(
        "pub struct Registers {",
        "typedef struct MonitorRegisters {",
    );
}

#[test]
fn the_header_has_the_same_numbers() {
    let number = |name: &str| {
        let line = C
            .lines()
            .map(str::trim)
            .find(|l| l.split_whitespace().any(|w| w == name));
        let text = line
            .unwrap_or_else(|| panic!("no {name}"))
            .rsplit(name)
            .next()
            .unwrap();
        let text = text.trim_matches([' ', '=', ',']).trim_end_matches("ULL");
        text.strip_prefix("0x")
            .map_or_else(|| text.parse(), |h| u64::from_str_radix(h, 16))
            .unwrap()
    };
    assert_eq!(number("MONITOR_MAGIC"), abi::MAGIC);
    assert_eq!(number("MONITOR_VERSION"), abi::VERSION as u64);
    assert_eq!(number("MONITOR_LOW_END"), abi::LOW_END);
    assert_eq!(number("MONITOR_VECTOR"), abi::VECTOR as u64);
    assert_eq!(number("MONITOR_PORT"), abi::PORT as u64);
    assert_eq!(number("MONITOR_MAX_CPUS"), abi::MAX_CPUS as u64);
    assert_eq!(number("MONITOR_WIDE"), abi::WIDE as u64);
    assert_eq!(number("MONITOR_MAY_WIDEN"), abi::MAY_WIDEN as u64);
    assert_eq!(number("MONITOR_WIDE_SECOND"), abi::WIDE_SECOND as u64);
    assert_eq!(number("MONITOR_ALIVE_STEP"), abi::ALIVE_STEP);
    assert_eq!(number("MONITOR_ITEMS"), abi::ITEMS);
    assert_eq!(number("MONITOR_FINDS_KVM"), abi::FINDS_KVM.into());
    assert_eq!(number("MONITOR_LOOKS"), abi::LOOKS.into());
    assert_eq!(number("MONITOR_NUMBERS_CPUS"), abi::NUMBERS_CPUS.into());
    assert_eq!(number("MONITOR_NAMES_CPU"), abi::NAMES_CPU.into());
    assert_eq!(number("MONITOR_CPUS_BY_16"), abi::CPUS_BY_16.into());
    assert_eq!(number("MONITOR_CPUS_IN_A_ROW"), abi::CPUS_IN_A_ROW.into());
    assert_eq!(number("MONITOR_COUNTS"), abi::COUNTS.into());
    assert_eq!(number("MONITOR_CLOCKS_APART"), abi::CLOCKS_APART.into());
    assert_eq!(number("MONITOR_KERNELS_CODE"), abi::KERNELS_CODE.into());
    assert_eq!(number("MONITOR_STATE_LEN"), abi::STATE_LEN);
    let size = format!("sizeof(MonitorBoot) == {},", size_of::<abi::Boot>());
    assert!(C.contains(&size), "{size}");
    assert!(C.contains("#define MONITOR_LOG_LEN (16384 - 496)") && abi::LOG_LEN == 16384 - 496);
    for (name, call) in [
        ("MONITOR_CALL_OFF", abi::Call::Off),
        ("MONITOR_CALL_RESET", abi::Call::Reset),
        ("MONITOR_CALL_CRASH", abi::Call::Crash),
        ("MONITOR_CALL_LOG", abi::Call::Log),
        ("MONITOR_CALL_PARKED", abi::Call::Parked),
        ("MONITOR_CALL_READY", abi::Call::Ready),
        ("MONITOR_CALL_SAVE", abi::Call::Save),
        ("MONITOR_CALL_NO_STATE", abi::Call::NoState),
        ("MONITOR_CALL_REFUSED", abi::Call::Refused),
        ("MONITOR_CALL_READ", abi::Call::Read),
        ("MONITOR_CALL_FITS", abi::Call::Fits),
        ("MONITOR_CALL_WIDER", abi::Call::Wider),
    ] {
        assert_eq!(number(name), call as u64);
    }
    for (name, what) in [
        ("MONITOR_DO_WRITE", abi::Do::Write),
        ("MONITOR_DO_GIVE_BACK", abi::Do::GiveBack),
        ("MONITOR_DO_READ_AHEAD", abi::Do::ReadAhead),
        ("MONITOR_DO_READ", abi::Do::Read),
    ] {
        assert_eq!(number(name), what as u64);
    }
}

#[test]
fn the_header_has_the_same_needs() {
    let said: Vec<String> = C
        .lines()
        .filter_map(|line| line.trim().strip_prefix("NEED("))
        .map(|line| line.trim_end_matches([' ', '\\', ')']).to_owned())
        .collect();
    let own = abi::NEEDS.map(|need| {
        let register = format!("{:?}", need.register).to_lowercase();
        format!(
            "\"{}\", {:#x}, {register}, {}",
            need.name, need.leaf, need.bit
        )
    });
    assert_eq!(said, own);
}

#[test]
fn devices_are_moved_out_of_the_low_addresses() {
    let b = abi::Boot {
        low_base: 1 << 38,
        ..Default::default()
    };
    assert_eq!(b.guest_physical(0x1000_0000), (1 << 38) + 0x1000_0000);
    assert_eq!(b.guest_physical(0x1_0000_0000), 0x1_0000_0000);
    // And back. macOS has all its memory above them, Linux has some below.
    for arm in [0, 0x4000_0000, 0xffff_ffff, 0x1_0000_0000, 0x3f_ffff_ffff] {
        assert_eq!(b.arm_physical(b.guest_physical(arm)), arm);
    }
}
