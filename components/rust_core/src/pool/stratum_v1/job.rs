//! Job construction for Stratum v1 (port of `MiningInfoV1::buildBmJob` in
//! `main/tasks/create_jobs_task.cpp` and `construct_bm_job()`): extranonce2,
//! coinbase transaction, merkle root and the job's hash fields.

use core::ffi::c_char;

use super::{MiningNotify, EXTRANONCE2_LEN};
use crate::mining::{merkle_root, JobHashes};
use crate::util::cutil::hex2bin;

/// Longest extranonce2 hex string plus NUL.
pub const EXTRANONCE2_HEX_MAX: usize = 2 * 16 + 1;

/// Hash fields and extranonce2 of a job, `stratum_v1_job_t`.
#[repr(C)]
pub struct Job {
    pub hashes: JobHashes,
    /// Hex, NUL-terminated; also sent with `mining.submit`.
    pub extranonce2: [c_char; EXTRANONCE2_HEX_MAX],
}

/// extranonce2 as `len` bytes of hex: the low `len` bytes of the counter,
/// zero-padded (a counter that outgrows `len` keeps its *low* digits).
pub fn extranonce2_hex(counter: u32, len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * len);
    for _ in 4..len {
        out.push_str("00");
    }
    let bytes = counter.to_be_bytes();
    for &byte in &bytes[4 - len.min(4)..] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

/// Valid SV1 coinbase parts are byte-aligned hex. Decode them straight
/// into the final binary transaction. Retain the former concatenation
/// semantics on odd boundaries (including invalid digit handling).
fn coinbase_bytes(parts: [&[u8]; 4]) -> Vec<u8> {
    let len = parts.iter().map(|p| p.len()).sum::<usize>();
    let mut tx = vec![0u8; len / 2];
    if parts.iter().all(|p| p.len() % 2 == 0) {
        let mut offset = 0;
        for part in parts {
            let end = offset + part.len() / 2;
            hex2bin(part, &mut tx[offset..end]);
            offset = end;
        }
    } else {
        let mut hex = Vec::with_capacity(len);
        for part in parts {
            hex.extend_from_slice(part);
        }
        hex2bin(&hex, &mut tx);
    }
    tx
}

/// Builds the job's hash fields for the notify, extranonce1 (hex) and the
/// extranonce2 counter. None if `extranonce2_len` is outside 1..=16.
pub fn build(
    notify: &MiningNotify,
    coinbase: [&[u8]; 3],
    extranonce2_len: i32,
    extranonce2: u32,
) -> Option<(JobHashes, String)> {
    build_parts(
        &notify.prev_block_hash,
        &notify.merkle_branches,
        coinbase,
        extranonce2_len,
        extranonce2,
    )
}

/// [`build`] from the notify's prevhash and merkle branches.
pub fn build_parts(
    prev_block_hash: &[u8; 32],
    merkle_branches: &[[u8; 32]],
    coinbase: [&[u8]; 3],
    extranonce2_len: i32,
    extranonce2: u32,
) -> Option<(JobHashes, String)> {
    if !EXTRANONCE2_LEN.contains(&extranonce2_len) {
        return None;
    }
    let extranonce2 = extranonce2_hex(extranonce2, extranonce2_len as usize);
    let [coinbase_1, extranonce1, coinbase_2] = coinbase;

    let tx = coinbase_bytes([coinbase_1, extranonce1, extranonce2.as_bytes(), coinbase_2]);

    let root = merkle_root(&tx, merkle_branches);
    Some((JobHashes::new(root, prev_block_hash), extranonce2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rzo_coinbase_direct_decode_matches_previous() {
        let input = b"0123456789aBcDeFz12345";
        for a in 0..=input.len() {
            for b in a..=input.len() {
                for c in b..=input.len() {
                    let parts = [&input[..a], &input[a..b], &input[b..c], &input[c..]];
                    let mut expected = vec![0; input.len() / 2];
                    hex2bin(input, &mut expected);
                    assert_eq!(coinbase_bytes(parts), expected);
                    let aligned = [b"1234".as_slice(), b"AB".as_slice(), b"00".as_slice(), b"zF".as_slice()];
                    assert_eq!(coinbase_bytes(aligned), [0x12, 0x34, 0xab, 0, 0x0f]);
                }
            }
        }
        for len in 0..=16 {
            for counter in [0u32, 1, 0xff, 0x12345678, u32::MAX] {
                let digits = len * 2;
                let old = format!("{counter:0digits$x}");
                assert_eq!(extranonce2_hex(counter, len), &old[old.len()-digits..]);
            }
        }
    }

    #[test]
    fn extranonce2_formatting() {
        assert_eq!(extranonce2_hex(0x1234, 4), "00001234");
        assert_eq!(extranonce2_hex(0xdeadbeef, 8), "00000000deadbeef");
        assert_eq!(extranonce2_hex(0x1234, 1), "34");
        assert_eq!(extranonce2_hex(0x0203_0001, 2), "0001");
    }
}
