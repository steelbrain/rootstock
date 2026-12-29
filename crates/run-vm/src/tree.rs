//! A device tree, as a kernel gets it: the flattened form, version 17, of the Devicetree
//! Specification, and the one that describes this machine.
use abi::Span;

use crate::places::{GICD, GICD_LEN, GICR, GICR_LEN, SERIAL, SERIAL_LEN, SERIAL_SPI};

const MAGIC: u32 = 0xd00d_feed;
const BEGIN: u32 = 1;
const END: u32 = 2;
const PROPERTY: u32 = 3;
const LAST: u32 = 9;
const HEADER: usize = 40;

/// Writes a tree node by node. Nodes end where [`Writer::node`] returns, so none is left open.
#[derive(Default)]
struct Writer {
    structure: Vec<u8>,
    names: Vec<u8>,
}

impl Writer {
    fn word(&mut self, word: u32) {
        self.structure.extend(word.to_be_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.structure.extend(bytes);
        self.structure
            .resize(self.structure.len().next_multiple_of(4), 0);
    }

    fn node(&mut self, name: &str, inside: impl FnOnce(&mut Writer)) {
        self.word(BEGIN);
        self.bytes(&[name.as_bytes(), b"\0"].concat());
        inside(self);
        self.word(END);
    }

    fn property(&mut self, name: &str, value: &[u8]) {
        let name = [name.as_bytes(), b"\0"].concat();
        // The names are one block of strings; an earlier property's serves again.
        let known = self.names.windows(name.len()).enumerate();
        let at = known
            .filter(|(at, text)| *text == name && (*at == 0 || self.names[at - 1] == 0))
            .map(|(at, _)| at)
            .next();
        let at = at.unwrap_or_else(|| {
            self.names.extend(&name);
            self.names.len() - name.len()
        });
        self.word(PROPERTY);
        self.word(value.len() as u32);
        self.word(at as u32);
        self.bytes(value);
    }

    fn words(&mut self, name: &str, words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        self.property(name, &bytes);
    }

    /// Strings, each with its end.
    fn text(&mut self, name: &str, texts: &[&str]) {
        let bytes: Vec<u8> = texts
            .iter()
            .flat_map(|text| text.bytes().chain([0]))
            .collect();
        self.property(name, &bytes);
    }

    /// Ranges of addresses, in two cells for the address and two for the length.
    fn ranges(&mut self, ranges: &[Span]) {
        let words: Vec<u32> = ranges
            .iter()
            .flat_map(|s| [s.at >> 32, s.at, s.len >> 32, s.len])
            .map(|half| half as u32)
            .collect();
        self.words("reg", &words);
    }

    fn finish(mut self) -> Vec<u8> {
        self.word(LAST);
        // No memory is reserved: an empty list, which ends with two zeros of 64 bits.
        let reserved = [0; 16];
        let structure = HEADER + reserved.len();
        let names = structure + self.structure.len();
        let total = names + self.names.len();
        let header = [
            MAGIC as usize,
            total,
            structure,
            names,
            HEADER,
            17,
            16,
            0,
            self.names.len(),
            self.structure.len(),
        ];
        let mut tree: Vec<u8> = header
            .iter()
            .flat_map(|word| (*word as u32).to_be_bytes())
            .collect();
        tree.extend(reserved);
        tree.extend(self.structure);
        tree.extend(self.names);
        tree
    }
}

/// The numbers by which other nodes name these.
const CONTROLLER: u32 = 1;
const CLOCK: u32 = 2;
/// An interrupt's kind and trigger in the controller's binding.
const SPI: u32 = 0;
const PPI: u32 = 1;
const LEVEL_HIGH: u32 = 4;
const LEVEL_LOW: u32 = 8;

/// The tree of this machine, with a kernel's command line, where its first files are, and `seed`: random
/// bytes, or none, with which a kernel may wait for seconds until it has gathered its own.
pub(crate) fn of_machine(
    (cpus, numbers): (u32, u32),
    ram: Span,
    command_line: &str,
    files: Option<Span>,
    seed: &[u8],
) -> Vec<u8> {
    let mut tree = Writer::default();
    tree.node("", |root| {
        root.words("#address-cells", &[2]);
        root.words("#size-cells", &[2]);
        root.words("interrupt-parent", &[CONTROLLER]);
        root.text("compatible", &["rootstock,run-vm"]);
        root.text("model", &["run-vm"]);
        root.node("chosen", |chosen| {
            chosen.text("bootargs", &[command_line]);
            chosen.text("stdout-path", &[&format!("/pl011@{SERIAL:x}")]);
            if !seed.is_empty() {
                chosen.property("rng-seed", seed);
            }
            if let Some(Span { at, len }) = files {
                let end = at + len;
                chosen.words("linux,initrd-start", &[(at >> 32) as u32, at as u32]);
                chosen.words("linux,initrd-end", &[(end >> 32) as u32, end as u32]);
            }
        });
        root.node(&format!("memory@{:x}", ram.at), |memory| {
            memory.text("device_type", &["memory"]);
            memory.ranges(&[ram]);
        });
        root.node("cpus", |all| {
            all.words("#address-cells", &[1]);
            all.words("#size-cells", &[0]);
            for cpu in 0..cpus {
                // An SGI reaches 16 values of the lowest affinity, or finds the others by its range selector.
                let affinity = match numbers {
                    abi::CPUS_IN_A_ROW => cpu,
                    _ => cpu >> 4 << 8 | cpu & 15,
                };
                all.node(&format!("cpu@{affinity:x}"), |node| {
                    node.text("device_type", &["cpu"]);
                    node.text("compatible", &["arm,armv8"]);
                    node.words("reg", &[affinity]);
                    node.text("enable-method", &["psci"]);
                });
            }
        });
        root.node("psci", |psci| {
            psci.text("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
            psci.text("method", &["hvc"]);
        });
        root.node("timer", |timer| {
            timer.text("compatible", &["arm,armv8-timer"]);
            // Secure, physical, virtual and the hypervisor's: 29, 30, 27 and 26.
            let words: Vec<u32> = [13, 14, 11, 10]
                .iter()
                .flat_map(|ppi| [PPI, *ppi, LEVEL_LOW])
                .collect();
            timer.words("interrupts", &words);
            timer.property("always-on", &[]);
        });
        root.node(&format!("interrupt-controller@{GICD:x}"), |gic| {
            gic.text("compatible", &["arm,gic-v3"]);
            gic.property("interrupt-controller", &[]);
            gic.words("#interrupt-cells", &[3]);
            gic.words("phandle", &[CONTROLLER]);
            let redistributors = u64::from(cpus) * GICR_LEN;
            gic.ranges(&[
                Span {
                    at: GICD,
                    len: GICD_LEN,
                },
                Span {
                    at: GICR,
                    len: redistributors,
                },
            ]);
        });
        root.node("clock", |clock| {
            clock.text("compatible", &["fixed-clock"]);
            clock.words("#clock-cells", &[0]);
            clock.words("clock-frequency", &[24_000_000]);
            clock.words("phandle", &[CLOCK]);
        });
        root.node(&format!("pl011@{SERIAL:x}"), |serial| {
            serial.text("compatible", &["arm,pl011", "arm,primecell"]);
            serial.ranges(&[Span {
                at: SERIAL,
                len: SERIAL_LEN,
            }]);
            serial.words("interrupts", &[SPI, SERIAL_SPI, LEVEL_HIGH]);
            serial.words("clocks", &[CLOCK, CLOCK]);
            serial.text("clock-names", &["uartclk", "apb_pclk"]);
        });
    });
    tree.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a tree back as lines, by the specification: every node with its properties' lengths.
    fn read(tree: &[u8]) -> Vec<String> {
        let word = |at: usize| u32::from_be_bytes(tree[at..at + 4].try_into().unwrap()) as usize;
        let text = |at: usize| {
            let end = at + tree[at..].iter().position(|b| *b == 0).unwrap();
            std::str::from_utf8(&tree[at..end]).unwrap().to_owned()
        };
        assert_eq!((word(0), word(4)), (MAGIC as usize, tree.len()));
        let (mut at, names) = (word(8), word(12));
        assert_eq!(
            (at % 8, at + word(36), names + word(32)),
            (0, names, tree.len())
        );
        let (mut lines, mut path) = (Vec::new(), Vec::new());
        loop {
            at += 4;
            match word(at - 4) as u32 {
                BEGIN => {
                    path.push(text(at));
                    lines.push(path.join("/"));
                    at = (at + path.last().unwrap().len() + 1).next_multiple_of(4);
                }
                END => drop(path.pop().unwrap()),
                PROPERTY => {
                    let len = word(at);
                    let name = text(names + word(at + 4));
                    let value: String = tree[at + 8..at + 8 + len]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    lines.push(format!("{}:{name}={value}", path.join("/")));
                    at = (at + 8 + len).next_multiple_of(4);
                }
                LAST => break,
                other => panic!("token {other}"),
            }
        }
        assert!(path.is_empty() && at == names);
        lines
    }

    #[test]
    fn the_tree_reads_back_as_the_machine() {
        let ram = Span {
            at: 1 << 32,
            len: 0x1000_0000,
        };
        let files = Span {
            at: 0x1_0800_0000,
            len: 0x1234,
        };
        let lines = read(&of_machine(
            (20, abi::CPUS_BY_16),
            ram,
            "quiet",
            Some(files),
            &[1, 2, 3, 4, 5],
        ));
        for line in [
            "/chosen:bootargs=717569657400",
            "/chosen:linux,initrd-end=0000000108001234",
            "/chosen:rng-seed=0102030405",
            "/memory@100000000:reg=00000001000000000000000010000000",
            "/cpus/cpu@f:reg=0000000f",
            // The affinity has 16 values in its lowest part.
            "/cpus/cpu@100:reg=00000100",
            "/interrupt-controller@8000000:interrupt-controller=",
            "/pl011@9000000:interrupts=000000000000000100000004",
        ] {
            assert!(
                lines.iter().any(|l| l == line),
                "{line} is not in {lines:#?}"
            );
        }
        assert_eq!(
            lines.iter().filter(|l| l.contains("enable-method")).count(),
            20
        );
        let row = read(&of_machine((20, abi::CPUS_IN_A_ROW), ram, "", None, &[]));
        assert!(row.iter().any(|l| l == "/cpus/cpu@10:reg=00000010"));
    }

    #[test]
    fn a_name_inside_another_is_not_taken_for_it() {
        let mut tree = Writer::default();
        tree.node("", |root| {
            root.words("clock-names", &[1]);
            root.words("names", &[2]);
            root.words("clock-names", &[3]);
        });
        let tree = tree.finish();
        let lines = [
            "",
            ":clock-names=00000001",
            ":names=00000002",
            ":clock-names=00000003",
        ];
        assert_eq!(read(&tree), lines);
        assert!(tree.ends_with(b"clock-names\0names\0"));
    }
}
