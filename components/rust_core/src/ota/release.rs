//! RZO Nexus release authentication. The app signature authenticates the exact
//! ESP image; that image contains the SHA256 of its matching WWW partition.
//! No private key or default trust key is shipped with the source.
use sha2::{Digest, Sha256};
use crate::security::secp::Context;

pub const DOMAIN: &[u8; 16] = b"RZO-NEXUS-OTA1\0\0";
pub const SIGNED_LEN: usize = 52;
pub const HEADER_LEN: usize = SIGNED_LEN + 64;
pub const WWW_LEN: usize = 3 * 1024 * 1024;

pub fn hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[i*2..i*2+2], 16).ok()?;
    }
    Some(out)
}
pub fn key() -> Option<[u8; 32]> {
    hex32(option_env!("RZO_OTA_PUBKEY").unwrap_or(""))
}
pub fn expected_www() -> Option<[u8; 32]> {
    hex32(option_env!("RZO_WWW_SHA256").unwrap_or(""))
}
pub fn digest(bytes: &[u8]) -> [u8; 32] { Sha256::digest(bytes).into() }
pub fn signed_part(size: u32, hash: &[u8; 32]) -> [u8; SIGNED_LEN] {
    let mut out = [0; SIGNED_LEN];
    out[..16].copy_from_slice(DOMAIN);
    out[16..20].copy_from_slice(&size.to_le_bytes());
    out[20..].copy_from_slice(hash);
    out
}
/// Validate signed metadata before touching flash; verify the image digest
/// separately after streaming into the inactive slot, before activating it.
pub fn verify_header(header: &[u8; HEADER_LEN], size: usize, key: &[u8; 32], ctx: &Context) -> Option<[u8; 32]> {
    if &header[..16] != DOMAIN || size == 0 || size > 4 * 1024 * 1024 ||
        u32::from_le_bytes(header[16..20].try_into().ok()?) as usize != size { return None; }
    let sig: &[u8; 64] = header[SIGNED_LEN..].try_into().ok()?;
    if ctx.schnorr_verify(sig, &digest(&header[..SIGNED_LEN]), key) != Some(true) { return None; }
    header[20..SIGNED_LEN].try_into().ok()
}

pub(crate) fn nexus() -> bool {
    crate::config::sdkconfig::BOARD == "NEXUSS1_2"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::secp::*;
    #[test]
    fn signed_image_metadata_rejects_tampering() {
        let ctx = Context::new(&[1; 32]).unwrap();
        // TEST ONLY, never a release key.
        let secret = [2u8; 32];
        let mut pair = Keypair([0; 96]);
        let mut public = Opaque64([0; 64]);
        let mut key = [0; 32];
        let mut header = [0; HEADER_LEN];
        let hash = digest(b"firmware");
        header[..SIGNED_LEN].copy_from_slice(&signed_part(8, &hash));
        let msg = digest(&header[..SIGNED_LEN]);
        unsafe {
            assert_eq!(secp256k1_keypair_create(ctx.raw(), &mut pair, secret.as_ptr()), 1);
            assert_eq!(secp256k1_keypair_xonly_pub(ctx.raw(), &mut public, core::ptr::null_mut(), &pair), 1);
            assert_eq!(secp256k1_xonly_pubkey_serialize(ctx.raw(), key.as_mut_ptr(), &public), 1);
            assert_eq!(secp256k1_schnorrsig_sign32(ctx.raw(), header[SIGNED_LEN..].as_mut_ptr(), msg.as_ptr(), &pair, [0u8; 32].as_ptr()), 1);
        }
        assert_eq!(verify_header(&header, 8, &key, &ctx), Some(hash));
        assert_ne!(digest(b"firmwarE"), hash);
        assert_eq!(verify_header(&header, 7, &key, &ctx), None);
        assert_eq!(verify_header(&header, 8, &[0;32], &ctx), None);
        for i in [0, 16, 20, SIGNED_LEN, HEADER_LEN-1] {
            let mut bad = header; bad[i] ^= 1;
            assert_eq!(verify_header(&bad, 8, &key, &ctx), None);
        }
    }
    #[test]
    fn exact_sha256_and_hex() {
        assert_eq!(hex32("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"), Some(digest(b"abc")));
        assert_eq!(hex32(&"é".repeat(32)), None);
        assert_eq!(hex32(&"zz".repeat(32)), None);
        assert_eq!(hex32(""), None);
        // Same length, different bytes: recovery must reject it.
        assert_ne!(digest(b"www1"), digest(b"www2"));
    }
}
