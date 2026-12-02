//! Mines blocks on a regtest node with `pool/gbt.rs`: `getblocktemplate`,
//! the coinbase and merkle branches as for a `mining.notify`, a CPU search
//! for the nonce, `submitblock`.
//!
//! `GBT_RPC=127.0.0.1:38332 GBT_USER=claude GBT_PASS=... GBT_ADDR=bcrt1...
//! cargo run --example gbt_regtest -- <blocks>`

use std::io::{Read, Write};
use std::net::TcpStream;

use rust_core::mining::{merkle_root, sha256d};
use rust_core::pool::gbt::{self, Coinbase, Template};
use rust_core::util::ajson::{self, Json};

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
    let payout = info.get("scriptPubKey").as_cstr().map(|s| {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(core::str::from_utf8(&s[i..i + 2]).unwrap(), 16).unwrap())
            .collect::<Vec<u8>>()
    });
    let payout = payout.expect("scriptPubKey");

    for _ in 0..blocks {
        let r = rpc.call("getblocktemplate", r#"[{"rules":["segwit"]}]"#);
        let t = Template::from_json(&r).expect("template");
        let cb = Coinbase::new(&t, &payout, b"/nerd-os-rs/", 8).expect("coinbase");
        let txids: Vec<[u8; 32]> = t.transactions.iter().map(|tx| tx.txid).collect();
        let branches = gbt::merkle_branches(&txids);
        let target = gbt::target(t.bits);

        // extranonce, then nonce, as the chips and the job task would
        let mut found = None;
        'search: for en in 0u64.. {
            let extranonce = en.to_le_bytes();
            let root = merkle_root(&cb.tx(&extranonce), &branches);
            for nonce in 0..=u32::MAX {
                let h = gbt::header(&t, &root, t.curtime, nonce);
                if gbt::meets_target(&sha256d(&h), &target) {
                    found = Some((h, extranonce));
                    break 'search;
                }
            }
        }
        let (h, extranonce) = found.unwrap();
        let block = gbt::block(&t, &h, &cb, &extranonce);
        let res = rpc.call("submitblock", &format!(r#"["{}"]"#, hex(&block)));
        let mut hash = sha256d(&h);
        hash.reverse();
        let best = rpc.call("getbestblockhash", "[]");
        let accepted = res.is_null() && best.as_cstr() == Some(hex(&hash).as_bytes());
        println!(
            "height {:>4} txs {:>3} block {} bytes {} -> {}",
            t.height,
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
