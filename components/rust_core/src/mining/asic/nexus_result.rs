//! Offline BM1373 response association. No runtime dispatch or pool submit.
//! The wire mapping and RX integrity rule MUST be established from actual
//! Nexus captures before this path can be connected to the hardware.
use super::{parse_response, Chip, RESPONSE_LEN};

pub const ROLLING_FIELD: u32 = 0x1fff_e000;

/// NexusS1_2 stock v1.0.4.4: response parser at 0x42033878 calls the
/// nonce-index virtual method (slot +28, 0x42128838). Its EXTUI at
/// 0x4212883b extracts bits 12..14 of the little-endian nonce.
/// Keep out-of-range indices as-is: they must never invalidate a nonce.
/// The history counter bounds-checks them independently of submission.
pub(super) fn parse_nexus_response(frame: &[u8]) -> Option<super::TaskResult> {
    let mut result = parse_response(Chip::Bm1373, 16, frame)?;
    if result.is_reg_resp == 0 {
        result.asic_nr = ((result.nonce >> 12) & 7) as i32;
    }
    Some(result)
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Mapping,
    Integrity,
    Frame,
    RegisterAddress,
    UnknownJob,
    Version,
}

/// Explicit observed RX byte -> transmitted job-table key. The low bits
/// are not assumed to be irrelevant. Multiple observed RX bytes may refer
/// to one TX key, but no RX byte may refer to two different keys.
pub struct WireMap([Option<u8>; 256]);

impl WireMap {
    /// A complete candidate mapping covers all sixteen TX keys. This is
    /// structural validation only; caller evidence must establish each pair.
    pub fn from_observations(pairs: &[(u8, u8)]) -> Result<Self, Error> {
        let mut map = [None; 256];
        let mut seen = [false; 128];
        for &(rx, tx) in pairs {
            if tx >= 128 || tx & 7 != 0 {
                return Err(Error::Mapping);
            }
            let slot = &mut map[rx as usize];
            if slot.is_some_and(|old| old != tx) {
                return Err(Error::Mapping);
            }
            *slot = Some(tx);
            seen[tx as usize] = true;
        }
        if !(0..16).all(|n| seen[Chip::Bm1373.job_to_asic_id(n) as usize]) {
            return Err(Error::Mapping);
        }
        Ok(Self(map))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    Register { chip: u8, reg: u8, data: u32 },
    Nonce { job_key: u8, nonce: u32, rolled: u32, chip: Option<u8> },
}

/// Exact frame and caller-provided integrity verification. No guessed CRC
/// algorithm or default acceptance. Unknown chip attribution must not itself
/// discard a candidate nonce: the header hash is independent of chip index.
pub fn decode(
    frame: &[u8],
    map: &WireMap,
    verify_integrity: impl FnOnce(&[u8; RESPONSE_LEN]) -> bool,
) -> Result<Response, Error> {
    let raw: &[u8; RESPONSE_LEN] = frame.try_into().map_err(|_| Error::Frame)?;
    if raw[..2] != [0xaa, 0x55] {
        return Err(Error::Frame);
    }
    if !verify_integrity(raw) {
        return Err(Error::Integrity);
    }
    let r = parse_nexus_response(raw).ok_or(Error::Frame)?;
    if r.is_reg_resp != 0 {
        let chip = match raw[6] {
            0 => 0,
            16 => 1,
            _ => return Err(Error::RegisterAddress),
        };
        return Ok(Response::Register { chip, reg: r.reg, data: r.data });
    }
    let job_key = map.0[raw[7] as usize].ok_or(Error::UnknownJob)?;
    let chip = (0..2).contains(&r.asic_nr).then_some(r.asic_nr as u8);
    Ok(Response::Nonce { job_key, nonce: r.nonce, rolled: r.rolled_version, chip })
}

/// Candidate full-field interpretation: the ASIC reported the complete
/// bits 13..28 of the header. Check fixed bits, then replace (not OR) the
/// negotiated mask. Do not use for hardware until this interpretation is
/// established by captures with independently verified header hashes.
pub fn candidate_version(base: u32, mask: u32, rolled: u32) -> Result<u32, Error> {
    if mask & !ROLLING_FIELD != 0 || rolled & !ROLLING_FIELD != 0
        || (rolled ^ base) & ROLLING_FIELD & !mask != 0
    {
        return Err(Error::Version);
    }
    Ok((base & !mask) | (rolled & mask))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic identity echo only: NOT a hardware mapping.
    fn pairs() -> Vec<(u8, u8)> {
        (0..16).map(|i| { let key = Chip::Bm1373.job_to_asic_id(i); (key, key) }).collect()
    }
    fn map() -> WireMap { WireMap::from_observations(&pairs()).unwrap() }
    fn frame(rx: u8, nonce_first: u8) -> [u8; 11] {
        [0xaa, 0x55, nonce_first, 0x22, 0x33, 0x44, 0, rx, 0x12, 0x34, 0x80]
    }
    #[test]
    fn upstream_keys_and_echo_decoder_are_not_identity() {
        let keys: Vec<u8> = (0..16).map(|i| Chip::Bm1373.job_to_asic_id(i)).collect();
        assert_eq!(keys, [0,24,48,72,96,120,16,40,64,88,112,8,32,56,80,104]);
        assert_eq!(Chip::Bm1373.asic_to_job_id(0x18), 0x08);
        assert_ne!(Chip::Bm1373.asic_to_job_id(0x18), 0x18);
    }
    #[test]
    fn complete_mapping_required() {
        assert!(matches!(WireMap::from_observations(&pairs()[..15]), Err(Error::Mapping)));
        let mut p = pairs(); p.push((0, 24));
        assert!(matches!(WireMap::from_observations(&p), Err(Error::Mapping)));
        let mut p = pairs(); p.push((1, 128));
        assert!(matches!(WireMap::from_observations(&p), Err(Error::Mapping)));
    }
    #[test]
    fn each_observed_wire_byte_maps_to_tx_key() {
        for (rx, tx) in pairs() {
            let mut f = frame(rx, 1);
            f[3] = 0x12;
            assert_eq!(decode(&f, &map(), |_| true), Ok(Response::Nonce {
                job_key: tx, nonce: 0x44331201, rolled: 0x1234 << 13, chip: Some(1)
            }));
        }
    }
    #[test]
    fn no_guess_for_unobserved_low_bits() {
        assert_eq!(decode(&frame(0x19, 0), &map(), |_| true), Err(Error::UnknownJob));
    }
    #[test]
    fn integrity_is_required() {
        assert_eq!(decode(&frame(0, 0), &map(), |_| false), Err(Error::Integrity));
    }
    #[test]
    fn exact_frame_length_and_preamble() {
        let f = frame(0, 0);
        assert_eq!(decode(&f[..10], &map(), |_| true), Err(Error::Frame));
        let mut long = f.to_vec(); long.push(0);
        assert_eq!(decode(&long, &map(), |_| true), Err(Error::Frame));
        let mut bad = f; bad[0] = 0;
        assert_eq!(decode(&bad, &map(), |_| true), Err(Error::Frame));
    }
    #[test]
    fn uncertain_chip_does_not_discard_nonce() {
        for index in 2..8 {
            let mut f = frame(0, 0);
            f[3] = index << 4;
            assert!(matches!(decode(&f, &map(), |_| true), Ok(Response::Nonce { chip: None, .. })));
        }
    }
    #[test]
    fn register_addresses_are_exact() {
        let mut f = frame(0x10, 0); f[10] = 0; f[6] = 16;
        assert_eq!(decode(&f, &map(), |_| true), Ok(Response::Register { chip: 1, reg: 0x10, data: 0x00223344 }));
        for addr in [1, 15, 17, 32, 255] {
            f[6] = addr;
            assert_eq!(decode(&f, &map(), |_| true), Err(Error::RegisterAddress));
        }
    }
    #[test]
    fn negotiated_bits_can_be_cleared() {
        assert_eq!(candidate_version(0x2000_2000, 0x2000, 0), Ok(0x2000_0000));
        assert_eq!(candidate_version(0x2000_0000, 0x2000, 0x2000), Ok(0x2000_2000));
    }
    #[test]
    fn fixed_bits_and_mask_are_checked() {
        assert_eq!(candidate_version(0x2000_2000, 0, 0), Err(Error::Version));
        assert_eq!(candidate_version(0x2000_0000, 0, 0x2000), Err(Error::Version));
        assert_eq!(candidate_version(0x2000_0000, 1, 0), Err(Error::Version));
        assert_eq!(candidate_version(0x2000_0000, 0, 1), Err(Error::Version));
        assert_eq!(candidate_version(0x2000_2000, 0, 0x2000), Ok(0x2000_2000));
    }
}
