//! Mines blocks on a regtest node with `pool/gbt.rs`: `getblocktemplate`,
//! the coinbase and merkle branches as for a `mining.notify`, a CPU search
//! for the nonce, `submitblock`.
//!
//! `GBT_RPC=127.0.0.1:38332 GBT_USER=claude GBT_PASS=... GBT_ADDR=bcrt1...
//! cargo run --example gbt_regtest -- <blocks>`

use std::io::{Read, Write};
use std::net::TcpStream;

use rust_core::mining::sha256d;
use rust_core::pool::gbt::{self, Template};
use rust_core::pool::gbt_parse;
use rust_core::pool::stratum_v2::jobs::ExtendedJob;
use rust_core::util::ajson::{self, Json};

/// extranonce1 as a miner would get it (e.g. from its MAC)
const EXTRANONCE1: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

fn base64(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in input.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

struct Rpc {
    addr: String,
    auth: String,
}

impl Rpc {
    /// The raw answer body.
    fn raw(&self, method: &str, params: &str) -> Vec<u8> {
        let body = format!(r#"{{"jsonrpc":"1.0","id":1,"method":"{method}","params":{params}}}"#);
        let mut s = TcpStream::connect(&self.addr).expect("connect");
        write!(
            s,
            "POST / HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            self.auth,
            body.len()
        )
        .unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let start = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        resp.split_off(start)
    }

    fn call(&self, method: &str, params: &str) -> Json {
        let body = format!(r#"{{"jsonrpc":"1.0","id":1,"method":"{method}","params":{params}}}"#);
        let mut s = TcpStream::connect(&self.addr).expect("connect");
        write!(
            s,
            "POST / HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            self.auth,
            body.len()
        )
        .unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let start = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let doc = ajson::deserialize(&resp[start..]).expect("json");
        if !doc.get("error").is_null() {
            panic!(
                "{method}: {}",
                String::from_utf8_lossy(&doc.get("error").serialize())
            );
        }
        doc.get("result").clone()
    }
}

fn hex(b: &[u8]) -> String {
    rust_core::util::cutil::to_hex(b)
}

fn main() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
    let blocks: u32 = std::env::args().nth(1).map_or(1, |n| n.parse().unwrap());
    let rpc = Rpc {
        addr: env("GBT_RPC"),
        auth: base64(format!("{}:{}", env("GBT_USER"), env("GBT_PASS")).as_bytes()),
    };
    let addr = env("GBT_ADDR");
    let info = rpc.call("getaddressinfo", &format!(r#"["{addr}"]"#));
    // the firmware's address parsing, checked against the node's
    let payout = gbt::payout_script(&addr).expect("address");
    let node = info.get("scriptPubKey").as_cstr().map(|s| {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(core::str::from_utf8(&s[i..i + 2]).unwrap(), 16).unwrap())
            .collect::<Vec<u8>>()
    });
    assert_eq!(node.as_deref(), Some(&payout[..]));

    for _ in 0..blocks {
        // the streaming reader in odd pieces, checked against the DOM parse
        let raw = rpc.raw("getblocktemplate", r#"[{"rules":["segwit"]}]"#);
        let mut p = gbt_parse::Parser::new();
        for c in raw.chunks(1371) {
            p.feed(c).expect("stream");
        }
        let t = p.finish().expect("template");
        let dom = ajson::deserialize(&raw).expect("json");
        assert_eq!(Template::from_json(dom.get("result")).expect("template"), t);
        // the firmware's way: the job pipeline's extended job builder, the
        // result task's share fields, Work::solve()
        let work =
            gbt::Work::new(t.clone(), &payout, b"/nerd-os-rs/", &EXTRANONCE1, 4).expect("work");
        let job = work.job(1);
        let target = gbt::target(t.bits).expect("valid compact target");
        let mut found = None;
        'search: for counter in 0u32.. {
            let ext = ExtendedJob {
                coinbase_prefix: &job.coinbase_prefix,
                extranonce_prefix: &job.extranonce_prefix,
                extranonce_size: 4,
                coinbase_suffix: &job.coinbase_suffix,
                merkle_path: &job.merkle_path,
                prev_hash: &job.prev_hash,
            };
            let (hashes, en2) = ext.build(counter).expect("build");
            for nonce in 0..=u32::MAX {
                let h = gbt::header(
                    &Template {
                        prev_hash: hashes.prev_block_hash,
                        ..t.clone()
                    },
                    &hashes.merkle_root,
                    job.ntime,
                    nonce,
                );
                if gbt::meets_target(&sha256d(&h), &target) {
                    found = Some((en2, nonce));
                    break 'search;
                }
            }
        }
        let (en2, nonce) = found.unwrap();
        let en2_hex = rust_core::util::cutil::to_hex(&en2);
        let (hash, block) = work
            .solve(en2_hex.as_bytes(), job.ntime, nonce, t.version)
            .expect("solve");
        let block = block.expect("meets the target").to_vec();
        let h: [u8; 80] = block[..80].try_into().unwrap();
        assert_eq!(sha256d(&h), hash);
        let res = rpc.call("submitblock", &format!(r#"["{}"]"#, hex(&block)));
        let mut hash = sha256d(&h);
        hash.reverse();
        let best = rpc.call("getbestblockhash", "[]");
        let accepted = res.is_null() && best.as_cstr() == Some(hex(&hash).as_bytes());
        println!(
            "height {:>4} answer {:>7} bytes txs {:>3} block {} bytes {} -> {}",
            t.height,
            raw.len(),
            t.transactions.len(),
            block.len(),
            hex(&hash),
            if accepted {
                "accepted".to_string()
            } else {
                String::from_utf8_lossy(&res.serialize()).into_owned()
            }
        );
        if !accepted {
            std::process::exit(1);
        }
    }
}
