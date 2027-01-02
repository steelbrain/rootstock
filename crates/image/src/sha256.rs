//! SHA-256, by which the cache knows the words of a unit.
//!
//! The CPU's own instructions for it do 2 KiB in a microsecond, and most CPUs that run the monitor have
//! them. They need vector registers. In the monitor those hold nothing of its own, and an ARM system's are in its
//! vCPU's memory whenever the runtime works on units.
#[cfg(target_arch = "x86_64")]
use core::arch::{
    naked_asm,
    x86_64::{__cpuid, __cpuid_count},
};
#[cfg(target_arch = "x86_64")]
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

/// The first 32 bits of the fractions of the cube roots of the first 64 primes.
#[repr(align(16))]
struct Constants([u32; 64]);
static K: Constants = Constants([
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
]);
/// The same of the square roots of the first eight.
const START: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];
const BLOCK: usize = 64;

/// The digest of `bytes`.
#[must_use]
pub fn digest(bytes: &[u8]) -> [u8; 32] {
    digest_by(bytes, native())
}

fn digest_by(bytes: &[u8], native: bool) -> [u8; 32] {
    let (whole, rest) = bytes.split_at(bytes.len() / BLOCK * BLOCK);
    let mut hash = Hash::by(native);
    blocks(&mut hash.state, whole, native);
    hash.block[..rest.len()].copy_from_slice(rest);
    hash.bytes = bytes.len();
    let mut digest = [0; 32];
    for (to, word) in digest.as_chunks_mut().0.iter_mut().zip(hash.end()) {
        *to = word.to_be_bytes();
    }
    digest
}

/// A digest of words that lie in several places, each with its low byte first.
pub struct Hash {
    state: [u32; 8],
    block: [u8; BLOCK],
    bytes: usize,
    native: bool,
}

impl Default for Hash {
    fn default() -> Hash {
        Hash::new()
    }
}

impl Hash {
    pub fn new() -> Hash {
        Hash::by(native())
    }

    const fn by(native: bool) -> Hash {
        Hash {
            state: START,
            block: [0; BLOCK],
            bytes: 0,
            native,
        }
    }

    pub fn add(&mut self, words: &[u32]) {
        const WORDS: usize = BLOCK / 4;
        let fill = self.bytes.wrapping_neg() % BLOCK / 4;
        let (first, rest) = words.split_at(fill.min(words.len()));
        self.add_few(first);
        let (whole, last) = rest.as_chunks::<WORDS>();
        for words in whole {
            for (to, word) in self.block.as_chunks_mut().0.iter_mut().zip(words) {
                *to = word.to_le_bytes();
            }
            blocks(&mut self.state, &self.block, self.native);
        }
        self.bytes += size_of_val(whole);
        self.add_few(last);
    }

    /// Not beyond the end of a block.
    fn add_few(&mut self, words: &[u32]) {
        for word in words {
            let at = self.bytes % BLOCK;
            self.block[at..at + 4].copy_from_slice(&word.to_le_bytes());
            self.bytes += 4;
            if at + 4 == BLOCK {
                blocks(&mut self.state, &self.block, self.native);
            }
        }
    }

    pub fn end(mut self) -> [u32; 8] {
        // The rest, a bit, zeros, and the length in bits.
        let rest = self.bytes % BLOCK;
        let mut end = [0; 2 * BLOCK];
        end[..rest].copy_from_slice(&self.block[..rest]);
        end[rest] = 0x80;
        let len = if rest + 9 > BLOCK { 2 * BLOCK } else { BLOCK };
        end[len - 8..len].copy_from_slice(&(self.bytes as u64 * 8).to_be_bytes());
        blocks(&mut self.state, &end[..len], self.native);
        self.state
    }
}

/// Whether the CPU has SHA's instructions. Asked once, as a virtual machine is left for it.
#[cfg(target_arch = "x86_64")]
fn native() -> bool {
    const UNKNOWN: u8 = 2;
    static NATIVE: AtomicU8 = AtomicU8::new(UNKNOWN);
    let known = NATIVE.load(Relaxed);
    if known != UNKNOWN {
        return known != 0;
    }
    let has = __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx >> 29 & 1 != 0;
    NATIVE.store(has.into(), Relaxed);
    has
}

#[cfg(not(target_arch = "x86_64"))]
const fn native() -> bool {
    false
}

fn blocks(state: &mut [u32; 8], bytes: &[u8], native: bool) {
    let count = bytes.len() / BLOCK;
    #[cfg(target_arch = "x86_64")]
    if native && count > 0 {
        // SAFETY: the caller's word, and there are that many blocks.
        unsafe { by_cpu(state, bytes.as_ptr(), count) };
        return;
    }
    let _ = (native, count);
    for block in bytes.as_chunks().0 {
        one(state, block);
    }
}

/// One block, as FIPS 180-4 writes it down.
fn one(state: &mut [u32; 8], block: &[u8; BLOCK]) {
    let mut w = [0u32; 64];
    for (to, from) in w.iter_mut().zip(block.as_chunks().0) {
        *to = u32::from_be_bytes(*from);
    }
    for t in 16..64 {
        let small0 = w[t - 15].rotate_right(7) ^ w[t - 15].rotate_right(18) ^ w[t - 15] >> 3;
        let small1 = w[t - 2].rotate_right(17) ^ w[t - 2].rotate_right(19) ^ w[t - 2] >> 10;
        w[t] = small1
            .wrapping_add(w[t - 7])
            .wrapping_add(small0)
            .wrapping_add(w[t - 16]);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (k, w) in K.0.iter().zip(w) {
        let large1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choice = e & f ^ !e & g;
        let first = h
            .wrapping_add(large1)
            .wrapping_add(choice)
            .wrapping_add(*k)
            .wrapping_add(w);
        let large0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let second = large0.wrapping_add(a & b ^ a & c ^ b & c);
        (h, g, f, e) = (g, f, e, d.wrapping_add(first));
        (d, c, b, a) = (c, b, a, first.wrapping_add(second));
    }
    for (state, now) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *state = state.wrapping_add(now);
    }
}

/// `count` blocks from `from` on.
///
/// # Safety
/// The CPU has the instructions, and AVX, and nobody needs `xmm0` to `xmm10`, nor the upper halves of any `ymm`: to all targets but the
/// monitor's they are the callee's to change. That one has none for Rust to know of, so whoever hashes there while the ARM program's are still
/// in the CPU keeps them (`x86::keep_vectors`).
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn by_cpu(state: &mut [u32; 8], from: *const u8, count: usize) {
    naked_asm!(
        // These have no VEX form: docs/interfaces/state.md, section 3.
        "vzeroupper",
        "lea rax, [rip + {K}]",
        "movdqa xmm8, [rip + {SWAP}]",
        // The instructions want a, b, e and f in one register, c, d, g and h in the other.
        "movdqu xmm7, [rdi]",
        "movdqu xmm2, [rdi + 16]",
        "pshufd xmm7, xmm7, 0xb1",
        "pshufd xmm2, xmm2, 0x1b",
        "movdqa xmm1, xmm7",
        "palignr xmm1, xmm2, 8",
        "pblendw xmm2, xmm7, 0xf0",
        "2:",
        "movdqa xmm9, xmm1",
        "movdqa xmm10, xmm2",
        // Four rounds with the words that `m` holds.
        ".macro rounds m, at",
        "movdqa xmm0, \\m",
        "paddd xmm0, [rax + \\at * 16]",
        "sha256rnds2 xmm2, xmm1",
        "pshufd xmm0, xmm0, 0x0e",
        "sha256rnds2 xmm1, xmm2",
        ".endm",
        // The first 16 words are the message. Each four after them come from the 16 before.
        ".macro first m, at",
        "movdqu \\m, [rsi + \\at * 16]",
        "pshufb \\m, xmm8",
        "rounds \\m, \\at",
        ".endm",
        ".macro next a, b, c, d, at",
        "sha256msg1 \\a, \\b",
        "movdqa xmm7, \\d",
        "palignr xmm7, \\c, 4",
        "paddd \\a, xmm7",
        "sha256msg2 \\a, \\d",
        "rounds \\a, \\at",
        ".endm",
        "first xmm3, 0",
        "first xmm4, 1",
        "first xmm5, 2",
        "first xmm6, 3",
        "next xmm3, xmm4, xmm5, xmm6, 4",
        "next xmm4, xmm5, xmm6, xmm3, 5",
        "next xmm5, xmm6, xmm3, xmm4, 6",
        "next xmm6, xmm3, xmm4, xmm5, 7",
        "next xmm3, xmm4, xmm5, xmm6, 8",
        "next xmm4, xmm5, xmm6, xmm3, 9",
        "next xmm5, xmm6, xmm3, xmm4, 10",
        "next xmm6, xmm3, xmm4, xmm5, 11",
        "next xmm3, xmm4, xmm5, xmm6, 12",
        "next xmm4, xmm5, xmm6, xmm3, 13",
        "next xmm5, xmm6, xmm3, xmm4, 14",
        "next xmm6, xmm3, xmm4, xmm5, 15",
        "paddd xmm1, xmm9",
        "paddd xmm2, xmm10",
        "add rsi, 64",
        "dec rdx",
        "jnz 2b",
        "pshufd xmm7, xmm1, 0x1b",
        "pshufd xmm2, xmm2, 0xb1",
        "movdqa xmm1, xmm7",
        "pblendw xmm1, xmm2, 0xf0",
        "palignr xmm2, xmm7, 8",
        "movdqu [rdi], xmm1",
        "movdqu [rdi + 16], xmm2",
        "ret",
        ".purgem rounds",
        ".purgem first",
        ".purgem next",
        K = sym K,
        SWAP = sym SWAP,
    )
}

/// The words of a message have their high byte first.
#[cfg(target_arch = "x86_64")]
static SWAP: u128 = 0x0c0d_0e0f_0809_0a0b_0405_0607_0001_0203;

#[cfg(test)]
mod tests {
    extern crate std;
    use std::{format, string::String, vec, vec::Vec};

    use super::*;

    fn hex(digest: [u8; 32]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn natives() -> Vec<bool> {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("sha") {
            return vec![false, true];
        }
        vec![false]
    }

    /// The examples of FIPS 180-4, and the empty message.
    #[test]
    fn known_messages_have_their_digests() {
        let long = "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        for native in natives() {
            for (message, digest_is) in [
                (
                    "",
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                ),
                (
                    "abc",
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                ),
                (
                    long,
                    "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
                ),
            ] {
                assert_eq!(hex(digest_by(message.as_bytes(), native)), digest_is);
            }
            let million = vec![b'a'; 1_000_000];
            let is = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";
            assert_eq!(hex(digest_by(&million, native)), is);
        }
    }

    #[test]
    fn the_cpu_and_the_formula_agree_at_every_length() {
        let bytes: Vec<u8> = (0..300u32).map(|n| (n * 7 + n / 11) as u8).collect();
        for len in 0..bytes.len() {
            let of = |native| digest_by(&bytes[..len], native);
            assert!(
                natives().into_iter().all(|native| of(native) == of(false)),
                "{len}"
            );
        }
    }

    #[test]
    fn words_in_pieces_have_the_digest_of_their_bytes() {
        let words: Vec<u32> = (0..100u32).map(|n| n.wrapping_mul(0x9e37_79b9)).collect();
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        for cut in 0..words.len() {
            for native in natives() {
                let mut hash = Hash::by(native);
                hash.add(&words[..cut]);
                hash.add(&words[cut..]);
                let its: Vec<u8> = hash.end().iter().flat_map(|w| w.to_be_bytes()).collect();
                assert_eq!(its, digest_by(&bytes, native), "{cut}");
            }
        }
    }
}
