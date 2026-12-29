//! An arm64 Linux in memory, as its boot protocol asks (Documentation/arch/arm64/booting.rst).
use abi::Span;
use std::io::Read;

use crate::{Error, tree};

const MIB: u64 = 1 << 20;
/// Of the kernel's header: "ARM\x64" at 56, the offset from a multiple of 2 MiB at 8, and the bytes of
/// memory it takes at 16.
const MAGIC: [u8; 4] = *b"ARM\x64";
const HEADER: usize = 64;
/// What a device tree may take.
const TREE: u64 = 2 * MIB;

/// A kernel to start.
#[derive(Clone, Debug)]
pub struct Linux {
    /// `arch/arm64/boot/Image`.
    pub kernel: Vec<u8>,
    /// A cpio archive with its first programs; none if empty.
    pub initramfs: Vec<u8>,
    pub command_line: String,
}

/// Where everything goes: what to load, the first instruction, and x0 there.
#[derive(Debug)]
pub struct Placed {
    pub load: Vec<(u64, Vec<u8>)>,
    pub entry: u64,
    pub x0: u64,
}

impl Linux {
    /// The device tree goes first, then the kernel, then the first programs. `cpus` says how many there are, and how they are numbered.
    ///
    /// # Errors
    /// The file is no kernel, or it does not fit.
    pub fn place(self, cpus: (u32, u32), ram: Span) -> Result<Placed, Error> {
        let number = |at: usize| {
            self.kernel
                .get(at..at + 8)
                .and_then(|b| b.try_into().ok())
                .map(u64::from_le_bytes)
        };
        let (Some(offset), Some(size)) = (number(8), number(16)) else {
            return Err(Error::new("the kernel's file is cut short"));
        };
        if self.kernel.len() < HEADER || self.kernel[56..60] != MAGIC {
            return Err(Error::new(
                "the kernel isn't an arm64 Image; a compressed one has to be unpacked",
            ));
        }
        if !ram.at.is_multiple_of(2 * MIB) || size < self.kernel.len() as u64 {
            return Err(Error::new(
                "the memory isn't aligned to 2 MiB, or the kernel's header is wrong",
            ));
        }
        let entry = ram.at + TREE + offset;
        let files = Span {
            at: (entry + size).next_multiple_of(2 * MIB),
            len: self.initramfs.len() as u64,
        };
        if files.at + files.len > ram.at + ram.len {
            return Err(Error::new(
                "the kernel and its files don't fit into the memory",
            ));
        }
        let shown = (files.len > 0).then_some(files);
        let mut seed = [0; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut seed))
            .map_err(|e| Error::new(format!("reading 32 random bytes for the kernel: {e}")))?;
        let tree = tree::of_machine(cpus, ram, &self.command_line, shown, &seed);
        if tree.len() as u64 > TREE {
            return Err(Error::new("the device tree is too large"));
        }
        Ok(Placed {
            load: vec![
                (ram.at, tree),
                (entry, self.kernel),
                (files.at, self.initramfs),
            ],
            entry,
            x0: ram.at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM: Span = Span {
        at: 1 << 30,
        len: 64 * MIB,
    };

    fn kernel(offset: u64, size: u64) -> Vec<u8> {
        let mut kernel = vec![0; 0x3000];
        kernel[8..16].copy_from_slice(&offset.to_le_bytes());
        kernel[16..24].copy_from_slice(&size.to_le_bytes());
        kernel[56..60].copy_from_slice(&MAGIC);
        kernel
    }

    fn linux(kernel: Vec<u8>, initramfs: usize) -> Linux {
        Linux {
            kernel,
            initramfs: vec![7; initramfs],
            command_line: "quiet".to_owned(),
        }
    }

    #[test]
    fn a_kernel_lies_as_the_boot_protocol_asks() {
        let placed = linux(kernel(0x8_0000, 0x70_0001), 0x1235)
            .place((2, abi::CPUS_BY_16), RAM)
            .unwrap();
        let [(tree, _), (at, _), (files, _)] = &placed.load[..] else {
            panic!()
        };
        assert_eq!((placed.x0, *tree % 8), (*tree, 0));
        assert_eq!((placed.entry, (*at - 0x8_0000) % (2 * MIB)), (*at, 0));
        assert!(
            *files >= at + 0x70_0001,
            "behind the kernel's zeroed data too"
        );
        for (n, (at, bytes)) in placed.load.iter().enumerate() {
            let end = at + bytes.len() as u64;
            assert!(*at >= RAM.at && end <= RAM.at + RAM.len);
            assert!(placed.load[n + 1..].iter().all(|(next, _)| *next >= end));
        }
        assert!(placed.load[0].1.windows(6).any(|w| w == b"quiet\0"));
    }

    #[test]
    fn what_is_no_kernel_or_does_not_fit_is_refused() {
        let refused = |l: Linux| l.place((1, abi::CPUS_BY_16), RAM).unwrap_err().to_string();
        assert!(refused(linux(vec![0x1f; 40], 0)).contains("Image"));
        assert!(refused(linux(vec![0; 12], 0)).contains("cut short"));
        assert!(refused(linux(kernel(0, 63 * MIB), 0)).contains("don't fit"));
        assert!(refused(linux(kernel(0, 8 * MIB), 60 << 20)).contains("don't fit"));
        assert!(refused(linux(kernel(0, 8), 0)).contains("header"));
    }
}
