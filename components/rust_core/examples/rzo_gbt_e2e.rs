//! Real Bitcoin Core regtest acceptance through the production GBT session,
//! job builder and submit path. Host-only; never flashed into a miner.
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rust_core::mining::sha256d;
use rust_core::pool::gbt::{self, Work};
use rust_core::pool::gbt_client::{self as client, Hooks, HttpRpc, Session, Submitted};
use rust_core::pool::stratum_v2::jobs::ExtendedJob;

struct Found {
    id: u32,
    clean: bool,
    height: u32,
    txs: usize,
    en2: String,
    ntime: u32,
    version: u32,
    valid: u32,
    invalid: u32,
    hash: [u8; 32],
}

struct Capture {
    start: Instant,
    limit: usize,
    jobs: Vec<Found>,
    answers: usize,
}

impl Capture {
    fn new(start: Instant, limit: usize) -> Self {
        Self { start, limit, jobs: Vec::new(), answers: 0 }
    }
}

impl Hooks for Capture {
    fn exit_requested(&mut self) -> bool {
        self.jobs.len() >= self.limit || self.start.elapsed() > Duration::from_secs(30)
    }
    fn on_hold(&mut self) -> bool { false }
    fn node_answered(&mut self) { self.answers += 1; }
    fn now_ms(&mut self) -> u64 { self.start.elapsed().as_millis() as u64 }
    fn sleep_ms(&mut self, ms: u32) { std::thread::sleep(Duration::from_millis(ms as u64)); }
    fn job(&mut self, work: &Work, id: u32, clean: bool, _difficulty: u32) {
        // Construct the exact header fields as in the firmware's job builder.
        let t = &work.template;
        let j = work.job(id);
        let ext = ExtendedJob {
            coinbase_prefix: &j.coinbase_prefix,
            extranonce_prefix: &j.extranonce_prefix,
            extranonce_size: client::EXTRANONCE2_LEN,
            coinbase_suffix: &j.coinbase_suffix,
            merkle_path: &j.merkle_path,
            prev_hash: &j.prev_hash,
        };
        let (h, en2) = ext.build(id).expect("build extended job");
        assert_eq!(h.prev_block_hash, t.prev_hash);
        let target = gbt::target(t.bits).expect("valid target");
        assert_eq!(t.bits, 0x207fffff, "only regtest target permitted");
        let mut valid = None;
        let mut invalid = None;
        for nonce in 0..10_000 {
            let hash = sha256d(&gbt::header(t, &h.merkle_root, j.ntime, nonce));
            if gbt::meets_target(&hash, &target) {
                valid.get_or_insert((nonce, hash));
            } else {
                invalid.get_or_insert(nonce);
            }
            if valid.is_some() && invalid.is_some() { break; }
        }
        let (valid, hash) = valid.expect("regtest candidate");
        println!("JOB id={id} height={} clean={clean} txs={}", t.height, t.transactions.len());
        self.jobs.push(Found {
            id, clean, height: t.height, txs: t.transactions.len(),
            en2: rust_core::util::cutil::to_hex(&en2), ntime: j.ntime, version: j.version,
            valid, invalid: invalid.expect("non-block candidate"), hash,
        });
    }
}

fn submit(rpc: &mut HttpRpc, s: &Mutex<Session>, j: &Found, nonce: u32) -> Submitted {
    client::submit(rpc, s, j.id.to_string().as_bytes(), j.en2.as_bytes(), j.ntime, nonce, j.version)
        .expect("GBT submit transport")
}

fn accept(rpc: &mut HttpRpc, s: &Mutex<Session>, j: &Found) {
    let before = client::best_block_hash(rpc).expect("tip before");
    assert_eq!(submit(rpc, s, j, j.invalid), Submitted::NoBlock);
    assert_eq!(client::best_block_hash(rpc).unwrap(), before);
    assert_eq!(client::submit(rpc, s, j.id.to_string().as_bytes(), b"00", j.ntime, j.valid, j.version).unwrap(), Submitted::Unknown);
    let mut display = j.hash;
    display.reverse();
    let expected = rust_core::util::cutil::to_hex(&display);
    assert_eq!(submit(rpc, s, j, j.valid), Submitted::Accepted(expected.clone()));
    assert_eq!(client::best_block_hash(rpc).unwrap(), j.hash, "independent node tip");
    println!("ACCEPTED height={} hash={expected}", j.height);
    assert!(matches!(submit(rpc, s, j, j.valid), Submitted::Rejected(_)), "duplicate must not be accepted");
    println!("PASS non-block, malformed extranonce, accepted block, duplicate rejection");
}

fn main() {
    let addr = std::env::var("GBT_ADDR").expect("regtest address");
    assert!(addr.starts_with("bcrt1"), "regtest payout only");
    let mut rpc = HttpRpc::new("rzo-regtest", 18443, b"rzo_test:rzo_test_only").unwrap();
    let payout = gbt::payout_script(&addr).expect("payout script");
    let s = Mutex::new(Session::new(payout, vec![0xde, 0xad, 0xbe, 0xef]));
    let start = Instant::now();
    let mut first = Capture::new(start, 1);
    assert_eq!(client::run(&mut rpc, &mut first, &s, c"rzo-regtest"), None);
    assert_eq!(first.jobs.len(), 1);
    assert!(first.answers > 0);
    let a = &first.jobs[0];
    assert!(a.clean && a.height == 102 && a.txs > 0, "first block must contain the test transaction");
    accept(&mut rpc, &s, a);

    // Keep the same monotonic clock across both calls, and let ntime advance.
    std::thread::sleep(Duration::from_secs(3));
    let mut next = Capture::new(start, 2);
    assert_eq!(client::run(&mut rpc, &mut next, &s, c"rzo-regtest"), None);
    assert_eq!(next.jobs.len(), 2, "expected empty job followed by full template");
    let empty = &next.jobs[0];
    let full = &next.jobs[1];
    assert!(empty.clean && empty.txs == 0 && !full.clean);
    assert_eq!((empty.height, full.height), (103, 103));
    assert_ne!(empty.id, full.id);
    assert_eq!(submit(&mut rpc, &s, a, a.valid), Submitted::Unknown);
    println!("PASS new-tip clean job, full-template replacement, stale job invalidated");
    // Deliberately submit the fast empty job after the full template arrived.
    accept(&mut rpc, &s, empty);
    println!("RZO GBT E2E PASS: 2 blocks accepted by independent regtest node");
}
