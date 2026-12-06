//! Job math shared by the Stratum protocols: double SHA-256, merkle root,
//! byte orders of the header fields and the difficulty of a found nonce.
//!
//!
//! Port of parts of the former `components/bm1397/mining.cpp`, verified
//! against its outputs by `tests/mining.rs`.

pub mod asic;
pub mod hashrate;
pub mod history;
pub mod jobs;

/// The returned BM137x version field replaces the negotiated bits.
pub fn rolled_header_version(base: u32, mask: u32, rolled: u32) -> u32 {
    let mask = mask & 0x1fff_e000;
    (base & !mask) | (rolled & mask)
}

/// BIP310: distinguish an unnegotiated extension from a zero mask.
/// Outer None means the header cannot be represented under the latest mask.
pub fn v1_submit_bits(base: u32, version: u32, mask: Option<u32>) -> Option<Option<u32>> {
    if (base ^ version) & !mask.unwrap_or(0) != 0 {
        return None;
    }
    Some(mask.map(|m| version & m))
}

#[cfg(test)]
mod rzo_version_tests {
    use super::*;
    #[test]
    fn replacement_preserves_fixed_bits_and_clears_rolled_bits() {
        assert_eq!(rolled_header_version(0x2000_6001, 0x6000, 0x2000), 0x2000_2001);
        assert_eq!(rolled_header_version(0x2000_6001, 0x2000, 0), 0x2000_4001);
        assert_eq!(rolled_header_version(0x2000_6001, 0, u32::MAX), 0x2000_6001);
    }
    #[test]
    fn submit_is_value_not_delta() {
        let base = 0x2000_6001;
        let version = 0x2000_2001;
        assert_eq!(v1_submit_bits(base, version, Some(0x6000)), Some(Some(0x2000)));
        assert_eq!(v1_submit_bits(base, version, Some(0x2000)), None);
        assert_eq!(v1_submit_bits(base, base, Some(0)), Some(Some(0)));
        assert_eq!(v1_submit_bits(base, base, None), Some(None));
        assert_eq!(v1_submit_bits(base, version, None), None);
    }
}
pub mod pause;
pub mod tasks;

/// SHA-256. The accelerator is preferred, but a failed call must not lose
/// a nonce or silently poison a coinbase/merkle root with a zero hash.
fn software_sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

#[cfg(any(test, target_os = "espidf"))]
fn sha256_with_fallback(
    data: &[u8],
    accelerator: impl FnOnce(&[u8]) -> Option<[u8; 32]>,
) -> [u8; 32] {
    accelerator(data).unwrap_or_else(|| software_sha256(data))
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    #[cfg(target_os = "espidf")]
    {
        sha256_with_fallback(data, |data| {
            extern "C" {
                fn mbedtls_sha256(
                    input: *const u8,
                    len: usize,
                    output: *mut u8,
                    is224: core::ffi::c_int,
                ) -> core::ffi::c_int;
            }
            let mut out = [0u8; 32];
            // SAFETY: valid input slice and 32-byte output buffer.
            let status = unsafe { mbedtls_sha256(data.as_ptr(), data.len(), out.as_mut_ptr(), 0) };
            if status == 0 {
                return Some(out);
            }
            use core::sync::atomic::{AtomicBool, Ordering};
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                crate::log::log!(Warn, c"sha256", "Accelerator failed ({status}); using software SHA256");
            }
            None
        })
    }
    #[cfg(not(target_os = "espidf"))]
    software_sha256(data)
}

// Keep the checked interface for the mining path: the software digest is
// infallible for valid slices, unlike the accelerator.
pub fn sha256_checked(data: &[u8]) -> Option<[u8; 32]> {
    Some(sha256(data))
}

pub fn sha256d(data: &[u8]) -> [u8; 32] {
    sha256(&sha256(data))
}

pub fn sha256d_checked(data: &[u8]) -> Option<[u8; 32]> {
    sha256_checked(&sha256_checked(data)?)
}

/// Merkle root from the coinbase transaction and the branches of
/// `mining.notify`, in the byte order of the hash output.
pub fn merkle_root(coinbase_tx: &[u8], branches: &[[u8; 32]]) -> [u8; 32] {
    branches.iter().fold(sha256d(coinbase_tx), |root, branch| {
        let mut both = [0u8; 64];
        both[..32].copy_from_slice(&root);
        both[32..].copy_from_slice(branch);
        sha256d(&both)
    })
}

/// Reverses the bytes of each 4-byte word (`swap_endian_words_bin`).
pub fn swap_words(data: &[u8; 32]) -> [u8; 32] {
    let mut out = *data;
    for word in out.chunks_exact_mut(4) {
        word.reverse();
    }
    out
}

pub fn reversed(data: &[u8; 32]) -> [u8; 32] {
    let mut out = *data;
    out.reverse();
    out
}

/// The four hash fields of a `bm_job`, in the byte orders the hashing code
/// (`*`) and the ASIC drivers (`*_be`) expect.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobHashes {
    pub merkle_root: [u8; 32],
    pub merkle_root_be: [u8; 32],
    pub prev_block_hash: [u8; 32],
    pub prev_block_hash_be: [u8; 32],
}

impl JobHashes {
    /// As `construct_bm_job()` derives them from the merkle root (hash byte
    /// order) and the prevhash as sent in `mining.notify`.
    pub fn new(merkle_root: [u8; 32], notify_prev_hash: &[u8; 32]) -> Self {
        Self {
            merkle_root,
            merkle_root_be: reversed(&swap_words(&merkle_root)),
            prev_block_hash: swap_words(notify_prev_hash),
            prev_block_hash_be: reversed(notify_prev_hash),
        }
    }
}

/// 2^208 * 0xffff: the target of difficulty 1.
pub(crate) const TRUEDIFFONE: f64 =
    26959535291011309493156476344723991336010898738574164086137773096960.0;

/// A little-endian 256-bit value as f64, computed exactly like cgminer's
/// `le256todouble()` (same order of operations, so bit-identical).
pub(crate) fn le256_to_f64(v: &[u8; 32]) -> f64 {
    let word = |i: usize| u64::from_le_bytes(v[i * 8..i * 8 + 8].try_into().unwrap()) as f64;
    const BITS192: f64 = 6277101735386680763835789423207666416102355444464034512896.0;
    const BITS128: f64 = 340282366920938463463374607431768211456.0;
    const BITS64: f64 = 18446744073709551616.0;
    let mut d = word(3) * BITS192;
    d += word(2) * BITS128;
    d += word(1) * BITS64;
    d += word(0);
    d
}

/// Difficulty of the block header hash for `nonce` (`test_nonce_value()`).
/// `prev_block_hash` and `merkle_root` are the hashing-order fields of a job.
pub fn nonce_difficulty(
    version: u32,
    prev_block_hash: &[u8; 32],
    merkle_root: &[u8; 32],
    ntime: u32,
    nbits: u32,
    nonce: u32,
) -> f64 {
    nonce_hash(version, prev_block_hash, merkle_root, ntime, nbits, nonce)
        .map_or(0.0, |hash| hash_difficulty(&hash))
}

/// The exact hash in Bitcoin's internal (little-endian integer) order.
/// A failed accelerator call is not a zero hash / infinitely good share.
pub fn nonce_hash(
    version: u32,
    prev_block_hash: &[u8; 32],
    merkle_root: &[u8; 32],
    ntime: u32,
    nbits: u32,
    nonce: u32,
) -> Option<[u8; 32]> {
    let mut header = [0u8; 80];
    header[0..4].copy_from_slice(&version.to_le_bytes());
    header[4..36].copy_from_slice(prev_block_hash);
    header[36..68].copy_from_slice(merkle_root);
    header[68..72].copy_from_slice(&ntime.to_le_bytes());
    header[72..76].copy_from_slice(&nbits.to_le_bytes());
    header[76..80].copy_from_slice(&nonce.to_le_bytes());
    sha256d_checked(&header)
}

/// Approximate difficulty for statistics and the existing share filter.
pub fn hash_difficulty(hash: &[u8; 32]) -> f64 {
    TRUEDIFFONE / le256_to_f64(hash)
}

/// Decode Bitcoin's compact target (SetCompact semantics). Reject negative,
/// zero and overflowing values rather than silently truncating them.
/// The chain-specific powLimit is enforced by the node, not by this helper.
pub fn compact_target(bits: u32) -> Option<[u8; 32]> {
    let exp = (bits >> 24) as usize;
    let mant = bits & 0x007f_ffff;
    if bits & 0x0080_0000 != 0 || mant == 0 {
        return None;
    }
    let mut target = [0u8; 32];
    for i in 0..3 {
        let byte = (mant >> (8 * i)) as u8;
        if byte == 0 {
            continue;
        }
        if let Some(pos) = (exp + i).checked_sub(3) {
            *target.get_mut(pos)? = byte;
        }
    }
    target.iter().any(|&b| b != 0).then_some(target)
}

/// Unsigned 256-bit comparison, including exact equality.
pub fn meets_target(hash: &[u8; 32], target: &[u8; 32]) -> bool {
    hash.iter().rev().cmp(target.iter().rev()).is_le()
}

/// A proof-of-work candidate, not an accepted block or a consensus verdict.
pub fn is_block_candidate(hash: &[u8; 32], nbits: u32) -> bool {
    compact_target(nbits).is_some_and(|target| meets_target(hash, &target))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0u8; N];
        crate::util::cutil::hex2bin(s.as_bytes(), &mut out);
        out
    }

    /// The genesis block: one transaction, so the merkle root is its txid.
    const GENESIS_COINBASE: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";

    #[test]
    fn genesis_block() {
        let mut tx = vec![0u8; GENESIS_COINBASE.len() / 2];
        crate::util::cutil::hex2bin(GENESIS_COINBASE.as_bytes(), &mut tx);
        let root = merkle_root(&tx, &[]);
        // txid 4a5e1e4b...a33b is displayed byte-reversed
        assert_eq!(
            reversed(&root),
            unhex::<32>("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
        );

        // Header hash 000000000019d668...: difficulty about 2536 (truediffone / hash)
        let hashes = JobHashes::new(root, &[0; 32]);
        let d = nonce_difficulty(
            1,
            &hashes.prev_block_hash,
            &hashes.merkle_root,
            0x495fab29,
            0x1d00ffff,
            0x7c2bac1d,
        );
        assert!((2500.0..2600.0).contains(&d), "{d}");
    }

    #[test]
    fn compact_target_rejects_negative_zero_and_overflow() {
        for bits in [0, 0x1d80ffff, 0x23000001, 0x22000100, 0x21010000, 0x01000001] {
            assert_eq!(compact_target(bits), None, "{bits:08x}");
            assert!(!is_block_candidate(&[0; 32], bits));
        }
        assert_eq!(compact_target(0x220000ff).unwrap()[31], 0xff);
        assert_eq!(compact_target(0x2100ffff).unwrap()[30..], [0xff, 0xff]);
        assert_eq!(compact_target(0x01010000).unwrap()[0], 1);
    }

    #[test]
    fn exact_target_includes_equality_and_distinguishes_adjacent_hashes() {
        let bits = 0x1d00ffff;
        let target = compact_target(bits).unwrap();
        let mut above = target;
        above[0] = 1;
        let mut below = target;
        below[..26].fill(0xff);
        below[26] -= 1;
        assert_eq!(hash_difficulty(&above), hash_difficulty(&target));
        assert_eq!(hash_difficulty(&below), hash_difficulty(&target));
        assert!(is_block_candidate(&target, bits));
        assert!(is_block_candidate(&below, bits));
        assert!(!is_block_candidate(&above, bits));
    }

    #[test]
    fn genesis_nonce_hash_exactly_matches_known_header() {
        let root = unhex::<32>("3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a");
        let hash = nonce_hash(1, &[0; 32], &root, 0x495fab29, 0x1d00ffff, 0x7c2bac1d).unwrap();
        assert_eq!(reversed(&hash), unhex::<32>("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"));
        assert!(is_block_candidate(&hash, 0x1d00ffff));
        let bad = nonce_hash(1, &[0; 32], &root, 0x495fab29, 0x1d00ffff, 0x7c2bac1e).unwrap();
        assert!(!is_block_candidate(&bad, 0x1d00ffff));
    }

    #[test]
    fn software_fallback_matches_sha256_known_vector() {
        let expected = unhex::<32>("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_with_fallback(b"abc", |_| None), expected);
        assert_eq!(sha256_with_fallback(b"abc", |_| Some(expected)), expected);
    }

    #[test]
    fn software_fallback_keeps_genesis_block_candidate() {
        let header = unhex::<80>("0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c");
        let first = sha256_with_fallback(&header, |_| None);
        let hash = sha256_with_fallback(&first, |_| None);
        assert_eq!(reversed(&hash), unhex::<32>("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"));
        assert!(is_block_candidate(&hash, 0x1d00ffff));
    }

    #[test]
    fn byte_orders() {
        let mut x = [0u8; 32];
        for (i, b) in x.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert_eq!(&swap_words(&x)[..8], &[3, 2, 1, 0, 7, 6, 5, 4]);
        assert_eq!(reversed(&x)[0], 31);
    }
}
