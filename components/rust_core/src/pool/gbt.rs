//! Solo mining against a Bitcoin Core node with `getblocktemplate`
//! (BIP 22/23), without a pool: the template becomes the parts of a Stratum
//! `mining.notify` (coinbase split around the extranonces, merkle branches),
//! so the job pipeline stays the same, and a solved header becomes the block
//! for `submitblock`.
//!
//! Byte orders: GBT gives hashes (`previousblockhash`, `txid`) in the
//! reversed display order; inside this module and in the header they are in
//! the internal order (as hashed).

use crate::mining::sha256d;
use crate::util::ajson::Json;

/// The parts of a template that a block is built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Template {
    pub version: u32,
    /// internal byte order
    pub prev_hash: [u8; 32],
    pub bits: u32,
    pub curtime: u32,
    pub height: u32,
    /// subsidy plus fees (sat)
    pub coinbase_value: u64,
    /// the output script of the witness commitment (BIP 141), if any
    pub witness_commitment: Option<Vec<u8>>,
    pub transactions: Vec<Tx>,
}

/// A template transaction: its txid (internal order) for the merkle tree and
/// its serialization (with witness) for the block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tx {
    pub txid: [u8; 32],
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// a field is missing or has the wrong type or length
    Field(&'static str),
    /// the coinbase scriptSig would exceed 100 bytes (consensus)
    ScriptSigTooLong,
}

fn hex(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    s.chunks(2)
        .map(|p| u8::from_str_radix(core::str::from_utf8(p).ok()?, 16).ok())
        .collect()
}

/// A 32-byte hash in display order (hex) as internal bytes.
fn hash_internal(s: &[u8]) -> Option<[u8; 32]> {
    let mut h: [u8; 32] = hex(s)?.try_into().ok()?;
    h.reverse();
    Some(h)
}

impl Template {
    /// The `result` of `getblocktemplate`.
    pub fn from_json(r: &Json) -> Result<Self, Error> {
        let str_field = |k: &'static str| r.get(k).as_cstr().ok_or(Error::Field(k));
        let prev_hash = hash_internal(str_field("previousblockhash")?)
            .ok_or(Error::Field("previousblockhash"))?;
        let bits = core::str::from_utf8(str_field("bits")?)
            .ok()
            .and_then(|b| u32::from_str_radix(b, 16).ok())
            .ok_or(Error::Field("bits"))?;
        let witness_commitment = match r.get("default_witness_commitment").as_cstr() {
            Some(c) => Some(hex(c).ok_or(Error::Field("default_witness_commitment"))?),
            None => None,
        };
        let txs = r.get("transactions");
        let mut transactions = Vec::with_capacity(txs.len());
        for i in 0..txs.len() {
            let t = txs.at(i);
            let txid = t
                .get("txid")
                .as_cstr()
                .and_then(hash_internal)
                .ok_or(Error::Field("txid"))?;
            let data = t
                .get("data")
                .as_cstr()
                .and_then(hex)
                .ok_or(Error::Field("data"))?;
            transactions.push(Tx { txid, data });
        }
        Ok(Self {
            version: r.get("version").to_u32(),
            prev_hash,
            bits,
            curtime: r.get("curtime").to_u32(),
            height: r.get("height").to_u32(),
            coinbase_value: r.get("coinbasevalue").to_u64(),
            witness_commitment,
            transactions,
        })
    }
}

/// The block height as the first push of the coinbase scriptSig (BIP 34),
/// serialized as Bitcoin Core's `CScript() << height` does: `OP_0`, `OP_1` …
/// `OP_16` for 0..=16, else a minimal little-endian number push (with a sign
/// byte if the top bit is set).
pub fn height_push(height: u32) -> Vec<u8> {
    match height {
        0 => vec![0x00],
        1..=16 => vec![0x50 + height as u8],
        _ => {
            let mut n = height.to_le_bytes().to_vec();
            while n.last() == Some(&0) {
                n.pop();
            }
            if n.last().is_some_and(|b| b & 0x80 != 0) {
                n.push(0);
            }
            let mut out = vec![n.len() as u8];
            out.extend(n);
            out
        }
    }
}

fn varint(n: u64, out: &mut Vec<u8>) {
    match n {
        0..=0xfc => out.push(n as u8),
        0xfd..=0xffff => {
            out.push(0xfd);
            out.extend((n as u16).to_le_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(0xfe);
            out.extend((n as u32).to_le_bytes());
        }
        _ => {
            out.push(0xff);
            out.extend(n.to_le_bytes());
        }
    }
}

/// The coinbase split around the extranonces, as in `mining.notify`:
/// `prefix | extranonce | suffix` is the transaction without witness (for the
/// txid and the merkle root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coinbase {
    pub prefix: Vec<u8>,
    pub suffix: Vec<u8>,
    pub extranonce_len: usize,
}

const SEQUENCE: [u8; 4] = [0xff; 4];

impl Coinbase {
    /// The coinbase of `t` paying everything to `payout_script`, with `tag`
    /// after the height and room for `extranonce_len` bytes at the end of the
    /// scriptSig.
    pub fn new(
        t: &Template,
        payout_script: &[u8],
        tag: &[u8],
        extranonce_len: usize,
    ) -> Result<Self, Error> {
        let mut script_sig = height_push(t.height);
        if !tag.is_empty() {
            // a push, so the tag stays data in any client's view
            script_sig.push(tag.len() as u8);
            script_sig.extend(tag);
        }
        let script_sig_len = script_sig.len() + extranonce_len;
        if script_sig_len > 100 || tag.len() > 75 {
            return Err(Error::ScriptSigTooLong);
        }

        let mut prefix = Vec::new();
        prefix.extend(1u32.to_le_bytes()); // version
        prefix.push(1); // one input: the null prevout
        prefix.extend([0u8; 32]);
        prefix.extend([0xff; 4]);
        varint(script_sig_len as u64, &mut prefix);
        prefix.extend(&script_sig);

        let mut suffix = SEQUENCE.to_vec();
        let outputs = 1 + usize::from(t.witness_commitment.is_some());
        varint(outputs as u64, &mut suffix);
        suffix.extend(t.coinbase_value.to_le_bytes());
        varint(payout_script.len() as u64, &mut suffix);
        suffix.extend(payout_script);
        if let Some(c) = &t.witness_commitment {
            suffix.extend(0u64.to_le_bytes());
            varint(c.len() as u64, &mut suffix);
            suffix.extend(c);
        }
        suffix.extend(0u32.to_le_bytes()); // locktime
        Ok(Self {
            prefix,
            suffix,
            extranonce_len,
        })
    }

    /// The transaction without witness for `extranonce`.
    pub fn tx(&self, extranonce: &[u8]) -> Vec<u8> {
        debug_assert_eq!(extranonce.len(), self.extranonce_len);
        [&self.prefix[..], extranonce, &self.suffix].concat()
    }

    /// The transaction with the witness reserved value (32 zero bytes, BIP
    /// 141) as it goes into a block with a witness commitment.
    pub fn tx_with_witness(&self, extranonce: &[u8]) -> Vec<u8> {
        let tx = self.tx(extranonce);
        let (head, rest) = tx.split_at(4);
        let (body, locktime) = rest.split_at(rest.len() - 4);
        let mut out = head.to_vec();
        out.extend([0x00, 0x01]); // marker, flag
        out.extend(body);
        out.extend([0x01, 0x20]); // one witness item of 32 bytes
        out.extend([0u8; 32]);
        out.extend(locktime);
        out
    }
}

/// The merkle branches of the coinbase (position 0) over `txids`, in the
/// order `mining.notify` gives them.
pub fn merkle_branches(txids: &[[u8; 32]]) -> Vec<[u8; 32]> {
    let mut branches = Vec::new();
    // the coinbase's slot is None, the rest are the hashes of a level
    let mut level: Vec<[u8; 32]> = txids.to_vec();
    while !level.is_empty() {
        branches.push(level[0]);
        // pair the rest after the sibling; an odd count repeats the last
        let rest = &level[1..];
        let mut next = Vec::with_capacity(rest.len().div_ceil(2));
        for pair in rest.chunks(2) {
            let b = if pair.len() == 2 { pair[1] } else { pair[0] };
            next.push(sha256d(&[pair[0], b].concat()));
        }
        level = next;
    }
    branches
}

/// The 80-byte header.
pub fn header(t: &Template, merkle_root: &[u8; 32], ntime: u32, nonce: u32) -> [u8; 80] {
    let mut h = [0u8; 80];
    h[0..4].copy_from_slice(&t.version.to_le_bytes());
    h[4..36].copy_from_slice(&t.prev_hash);
    h[36..68].copy_from_slice(merkle_root);
    h[68..72].copy_from_slice(&ntime.to_le_bytes());
    h[72..76].copy_from_slice(&t.bits.to_le_bytes());
    h[76..80].copy_from_slice(&nonce.to_le_bytes());
    h
}

/// The block for `submitblock`: header, the coinbase (with witness when the
/// template commits to one) and the template's transactions.
pub fn block(t: &Template, header: &[u8; 80], coinbase: &Coinbase, extranonce: &[u8]) -> Vec<u8> {
    let mut b = header.to_vec();
    varint(1 + t.transactions.len() as u64, &mut b);
    if t.witness_commitment.is_some() {
        b.extend(coinbase.tx_with_witness(extranonce));
    } else {
        b.extend(coinbase.tx(extranonce));
    }
    for tx in &t.transactions {
        b.extend(&tx.data);
    }
    b
}

/// The target of `bits` as a little-endian 256-bit number.
pub fn target(bits: u32) -> [u8; 32] {
    let mut t = [0u8; 32];
    let exp = (bits >> 24) as usize;
    let mant = bits & 0x007f_ffff;
    for i in 0..3 {
        let byte = (mant >> (8 * i)) as u8;
        if let Some(pos) = (exp + i).checked_sub(3) {
            if pos < 32 {
                t[pos] = byte;
            }
        }
    }
    t
}

/// The header hash meets the target (both little-endian 256-bit numbers).
pub fn meets_target(hash: &[u8; 32], target: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        if hash[i] != target[i] {
            return hash[i] < target[i];
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_push_like_bitcoin_core() {
        assert_eq!(height_push(0), [0x00]);
        assert_eq!(height_push(1), [0x51]);
        assert_eq!(height_push(16), [0x60]);
        assert_eq!(height_push(17), [0x01, 0x11]);
        assert_eq!(height_push(127), [0x01, 0x7f]);
        // the top bit set: a sign byte follows
        assert_eq!(height_push(128), [0x02, 0x80, 0x00]);
        assert_eq!(height_push(255), [0x02, 0xff, 0x00]);
        assert_eq!(height_push(256), [0x02, 0x00, 0x01]);
        assert_eq!(height_push(925_000), [0x03, 0x48, 0x1d, 0x0e]);
    }

    #[test]
    fn merkle_branches_give_the_full_root() {
        // the root over [coinbase, txids...] computed level by level equals
        // the coinbase hash folded with the branches
        let coinbase = sha256d(b"coinbase");
        for n in 0..9u8 {
            let txids: Vec<[u8; 32]> = (0..n).map(|i| sha256d(&[i])).collect();
            let mut level: Vec<[u8; 32]> = core::iter::once(coinbase)
                .chain(txids.iter().copied())
                .collect();
            while level.len() > 1 {
                if level.len() % 2 == 1 {
                    level.push(*level.last().unwrap());
                }
                level = level
                    .chunks(2)
                    .map(|p| sha256d(&[p[0], p[1]].concat()))
                    .collect();
            }
            let folded = merkle_branches(&txids)
                .iter()
                .fold(coinbase, |r, b| sha256d(&[r, *b].concat()));
            assert_eq!(folded, level[0], "{n} transactions");
        }
    }

    #[test]
    fn target_of_bits() {
        let t = target(0x207f_ffff);
        assert_eq!(&t[29..32], &[0xff, 0xff, 0x7f]);
        assert!(t[..29].iter().all(|&b| b == 0));
        let t = target(0x1d00_ffff); // difficulty 1
        assert_eq!(&t[26..29], &[0xff, 0xff, 0x00]);
    }

    #[test]
    fn coinbase_parts_and_witness_form() {
        let t = Template {
            height: 2,
            coinbase_value: 5_000_000_000,
            witness_commitment: Some(vec![0x6a, 0x01, 0xaa]),
            ..Default::default()
        };
        let cb = Coinbase::new(&t, &[0x51], b"nerd", 8).unwrap();
        let tx = cb.tx(&[0x11; 8]);
        // scriptSig: OP_2, push "nerd", 8 extranonce bytes
        assert_eq!(tx[41], 1 + 5 + 8);
        assert_eq!(&tx[42..48], &[0x52, 4, b'n', b'e', b'r', b'd']);
        let w = cb.tx_with_witness(&[0x11; 8]);
        assert_eq!(&w[4..6], &[0x00, 0x01]);
        assert_eq!(w.len(), tx.len() + 2 + 2 + 32);
        assert_eq!(&w[w.len() - 4..], &tx[tx.len() - 4..]);
        assert!(Coinbase::new(&t, &[0x51], &[0; 75], 32).is_err());
    }
}
