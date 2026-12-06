//! Offline release signer. Run only on a trusted host, never on a miner.
use rust_core::ota::release::{digest, signed_part, verify_header, HEADER_LEN, SIGNED_LEN};
use rust_core::security::{crypto::wipe, secp::*};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

fn random() -> [u8;32] {
    let mut out = [0;32];
    // Do not use the test/host ESP random stub for a release key.
    File::open("/dev/urandom").unwrap().read_exact(&mut out).unwrap();
    out
}
fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }
fn read_key(path: &Path) -> [u8;32] {
    let meta = fs::symlink_metadata(path).expect("release key missing");
    assert!(meta.is_file() && meta.permissions().mode() & 0o077 == 0, "release key must be a regular private file (0600)");
    let mut data = fs::read(path).unwrap();
    let result: [u8;32] = data.as_slice().try_into().expect("release key must be 32 raw bytes");
    wipe(&mut data);
    result
}
fn keypair(ctx: &Context, secret: &[u8;32]) -> (Keypair,[u8;32]) {
    let mut pair = Keypair([0;96]);
    let mut pubkey = Opaque64([0;64]);
    let mut x = [0;32];
    // SAFETY: all buffers and the live context have the required sizes.
    unsafe {
        assert_eq!(secp256k1_keypair_create(ctx.raw(), &mut pair, secret.as_ptr()), 1);
        assert_eq!(secp256k1_keypair_xonly_pub(ctx.raw(), &mut pubkey, std::ptr::null_mut(), &pair), 1);
        assert_eq!(secp256k1_xonly_pubkey_serialize(ctx.raw(), x.as_mut_ptr(), &pubkey), 1);
    }
    (pair,x)
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    assert!(args.len() >= 3, "keygen KEY | sign KEY APP OUTPUT");
    let path = Path::new(&args[2]);
    let ctx = Context::new(&random()).unwrap();
    if args[1] == "keygen" {
        assert_eq!(args.len(), 3);
        // Never replace an established release key. An existing key is reused.
        if !path.exists() {
            let mut secret = random();
            let (mut pair, _) = keypair(&ctx, &secret);
            wipe(&mut pair.0);
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).unwrap();
            file.write_all(&secret).unwrap();
            file.sync_all().unwrap();
            wipe(&mut secret);
        }
        let mut secret = read_key(path);
        let (mut pair,key) = keypair(&ctx,&secret);
        wipe(&mut secret); wipe(&mut pair.0);
        println!("{}", hex(&key));
    } else if args[1] == "sign" {
        assert_eq!(args.len(), 5);
        let app = fs::read(&args[3]).unwrap();
        assert!(!app.is_empty() && app.len() <= 4*1024*1024 && app[0] == 0xe9, "expected ESP app image");
        let mut secret = read_key(path);
        let (mut pair,key) = keypair(&ctx,&secret);
        wipe(&mut secret);
        let hash = digest(&app);
        let mut header = [0; HEADER_LEN];
        header[..SIGNED_LEN].copy_from_slice(&signed_part(app.len() as u32, &hash));
        let msg = digest(&header[..SIGNED_LEN]);
        let aux = random();
        // SAFETY: all buffers and the live keypair have the required sizes.
        let ok = unsafe { secp256k1_schnorrsig_sign32(ctx.raw(), header[SIGNED_LEN..].as_mut_ptr(), msg.as_ptr(), &pair, aux.as_ptr()) };
        wipe(&mut pair.0);
        assert_eq!(ok,1);
        assert_eq!(verify_header(&header,app.len(),&key,&ctx),Some(hash));
        let mut out = OpenOptions::new().write(true).create_new(true).mode(0o644).open(&args[4]).unwrap();
        out.write_all(&header).unwrap(); out.write_all(&app).unwrap(); out.sync_all().unwrap();
        println!("Signed RZO app SHA256 {}",hex(&hash));
    } else { panic!("unknown command"); }
}
