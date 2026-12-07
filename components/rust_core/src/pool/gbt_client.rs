//! The "pool" for solo mining against a Bitcoin Core node: JSON-RPC over
//! HTTP to the node, no Stratum server in between. The loop waits for a new
//! block with `waitfornewblock` (or, on older nodes, asks for the best block
//! hash every `POLL_MS`); on a new block it hands an
//! empty job to the job pipeline at once, then reads the template (streamed,
//! `gbt_parse.rs`) and hands it on as an extended job (`gbt.rs`). One
//! template per block: no refresh for newer transactions, so only one is
//! in memory (a mainnet one takes megabytes and seconds to read). A share that meets the network target becomes a
//! block for `submitblock`.
//!
//! Pool settings: the host and port of the node's RPC, the payout address
//! as the user (a `.worker` suffix is ignored), `rpcuser:rpcpassword` as the
//! password.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::gbt::{self, Block, Template, Work};
use super::gbt_parse::{self, Parser};
use crate::log::log;
use crate::util::ajson;

/// the best block hash is asked this often (ms) when the node has no
/// `waitfornewblock`
pub const POLL_MS: u32 = 2000;
/// a `waitfornewblock` ends after this long (ms) without a block, so a
/// stop or pause is not kept waiting
pub const WAIT_MS: u32 = 1000;
/// no new block for this long (ms): the node counts as stuck (no peers, a
/// stalled sync) and the connection ends, for a reconnect or the failover;
/// by chance on mainnet about once in three years
pub const STALE_MS: u64 = 2 * 3600 * 1000;
/// the coinbase tag after the height
pub const TAG: &[u8] = b"/nerd-os-rs/";
/// the extranonce2 the job task rolls (and the CAN slave ID in its top bits)
pub const EXTRANONCE2_LEN: usize = 4;
/// the works of a block: its empty job and its template
const WORKS_KEPT: usize = 2;

/// Why a request failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// no connection
    Connect,
    /// an HTTP status other than 200 (401: wrong RPC credentials)
    Http(u16),
    /// the connection broke while reading
    Read,
    /// no new block for `STALE_MS`
    Stale,
    Answer(gbt_parse::Error),
}

/// A piece of a request body: as it is, or written as hex.
#[derive(Clone, Copy)]
pub enum Part<'a> {
    Raw(&'a [u8]),
    Hex(&'a [u8]),
}

/// The length of the body.
pub fn body_len(body: &[Part]) -> usize {
    body.iter()
        .map(|p| match p {
            Part::Raw(b) => b.len(),
            Part::Hex(b) => 2 * b.len(),
        })
        .sum()
}

/// The body in pieces of at most 4 KB, so a block is never held as hex
/// (3–4 MB); stops at the first `false` from `out`.
pub fn write_body(body: &[Part], out: &mut dyn FnMut(&[u8]) -> bool) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    const CAP: usize = 4096;
    // Ordinary getblocktemplate, waitfornewblock and other small RPCs
    // already contain the complete JSON request. No staging allocation/copy.
    if let [Part::Raw(bytes)] = body {
        return bytes.chunks(CAP).all(|chunk| out(chunk));
    }
    // For submitblock, fill the bounded buffer across transaction boundaries.
    let mut buf = Vec::with_capacity(CAP);
    for p in body {
        let (mut bytes, hex) = match p {
            Part::Raw(b) => (*b, false),
            Part::Hex(b) => (*b, true),
        };
        let width = if hex { 2 } else { 1 };
        while !bytes.is_empty() {
            let n = ((CAP - buf.len()) / width).min(bytes.len());
            if n == 0 {
                if !out(&buf) { return false; }
                buf.clear();
                continue;
            }
            let (chunk, rest) = bytes.split_at(n);
            if hex {
                for &b in chunk {
                    buf.push(HEX[(b >> 4) as usize]);
                    buf.push(HEX[(b & 15) as usize]);
                }
            } else {
                buf.extend_from_slice(chunk);
            }
            bytes = rest;
        }
    }
    buf.is_empty() || out(&buf)
}

/// Complete a partially accepted HTTP body chunk without resending its
/// prefix. Stop on no progress, error or impossible transport count.
#[cfg(any(test, target_os = "espidf"))]
fn write_fully(mut data: &[u8], mut write: impl FnMut(&[u8]) -> core::ffi::c_int) -> bool {
    while !data.is_empty() {
        let n = write(data);
        if n <= 0 || n as usize > data.len() { return false; }
        data = &data[n as usize..];
    }
    true
}

/// A JSON-RPC POST to the node.
pub trait Rpc {
    /// A separate transport for the one in-flight full template. Mocks and
    /// transports without independent connections retain the serial path.
    fn independent(&self) -> Option<Box<dyn Rpc + Send>> { None }
    /// Sends `body`; the answer arrives in pieces in `sink`.
    fn post(
        &mut self,
        body: &[Part],
        sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>,
    ) -> Result<(), Fail>;
}

impl Rpc for Box<dyn Rpc + Send> {
    fn post(&mut self, body: &[Part], sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>) -> Result<(), Fail> {
        (**self).post(body, sink)
    }
}

/// A small answer (not a template) as a document; its `result` or the RPC
/// error.
fn call(rpc: &mut impl Rpc, method: &str, params: &str) -> Result<ajson::Json, Fail> {
    let body = format!(r#"{{"jsonrpc":"1.0","id":1,"method":"{method}","params":{params}}}"#);
    call_with(rpc, &[Part::Raw(body.as_bytes())])
}

fn call_with(rpc: &mut impl Rpc, body: &[Part]) -> Result<ajson::Json, Fail> {
    let mut answer = Vec::new();
    rpc.post(body, &mut |c| {
        if answer.len() + c.len() > 64 * 1024 {
            return Err(gbt_parse::Error::Syntax("answer too long"));
        }
        answer.extend_from_slice(c);
        Ok(())
    })?;
    let doc = ajson::deserialize(&answer)
        .map_err(|_| Fail::Answer(gbt_parse::Error::Syntax("not JSON")))?;
    small_rpc_result(&doc)
}

/// The small RPC calls above use id 1. Missing result is not JSON null:
/// especially for submitblock, only an explicit null means success.
fn small_rpc_result(doc: &ajson::Json) -> Result<ajson::Json, Fail> {
    if doc.get("id").as_int() != Some(1) {
        return Err(Fail::Answer(gbt_parse::Error::Field("id")));
    }
    let error = doc.get("error");
    if !error.is_null() {
        let msg = error.get("message").as_cstr().unwrap_or(b"error");
        return Err(Fail::Answer(gbt_parse::Error::Rpc(
            String::from_utf8_lossy(msg).into_owned(),
        )));
    }
    let ajson::Json::Obj(members) = doc else {
        return Err(Fail::Answer(gbt_parse::Error::Field("result")));
    };
    members.iter().find(|(k, _)| k.as_slice() == b"result")
        .map(|(_, v)| v.clone())
        .ok_or(Fail::Answer(gbt_parse::Error::Field("result")))
}

/// A block hash from its display-order hex, in internal order.
fn hash_internal(h: &[u8]) -> Option<[u8; 32]> {
    let s = core::str::from_utf8(h).ok()?;
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    out.reverse();
    Some(out)
}

/// The hash of the node's best block (internal order).
pub fn best_block_hash(rpc: &mut impl Rpc) -> Result<[u8; 32], Fail> {
    let r = call(rpc, "getbestblockhash", "[]")?;
    r.as_cstr()
        .and_then(hash_internal)
        .ok_or(Fail::Answer(gbt_parse::Error::Field("bestblockhash")))
}

/// `waitfornewblock` (Bitcoin Core 29 and newer): the node answers when its
/// tip is no longer `current`, at the latest after `timeout_ms` (then with
/// the same tip). The hash in internal order.
pub fn wait_for_new_block(
    rpc: &mut impl Rpc,
    current: &[u8; 32],
    timeout_ms: u32,
) -> Result<[u8; 32], Fail> {
    let mut display = *current;
    display.reverse();
    let hex = crate::util::cutil::to_hex(&display);
    let r = call(
        rpc,
        "waitfornewblock",
        &format!(r#"[{timeout_ms},"{hex}"]"#),
    )?;
    r.get("hash")
        .as_cstr()
        .and_then(hash_internal)
        .ok_or(Fail::Answer(gbt_parse::Error::Field("hash")))
}

/// A new template, read as it arrives.
pub fn template(rpc: &mut impl Rpc) -> Result<Template, Fail> {
    template_profiled(rpc).map(|(t, _)| t)
}

#[derive(Default)]
struct TemplateTiming {
    bytes: u64,
    chunks: u64,
    first_chunk_us: u64,
    rpc_total_us: u64,
    parser_feed_us: u64,
    parser_finish_us: u64,
}

fn template_profiled(rpc: &mut impl Rpc) -> Result<(Template, TemplateTiming), Fail> {
    template_cancellable(rpc, || false)
}

fn template_cancellable(rpc: &mut impl Rpc, cancelled: impl Fn() -> bool) -> Result<(Template, TemplateTiming), Fail> {
    let mut p = Parser::new();
    let mut timing = TemplateTiming::default();
    let started = std::time::Instant::now();
    rpc.post(
        &[Part::Raw(
            br#"{"jsonrpc":"1.0","id":1,"method":"getblocktemplate","params":[{"rules":["segwit"]}]}"#,
        )],
        &mut |c| {
            if cancelled() {
                return Err(gbt_parse::Error::Syntax("superseded template"));
            }
            if timing.chunks == 0 {
                timing.first_chunk_us = started.elapsed().as_micros() as u64;
            }
            timing.bytes += c.len() as u64;
            timing.chunks += 1;
            let feed_started = std::time::Instant::now();
            let result = p.feed(c);
            timing.parser_feed_us += feed_started.elapsed().as_micros() as u64;
            result
        },
    )?;
    if cancelled() {
        return Err(Fail::Answer(gbt_parse::Error::Syntax("superseded template")));
    }
    timing.rpc_total_us = started.elapsed().as_micros() as u64;
    let finish_started = std::time::Instant::now();
    let t = p.finish().map_err(Fail::Answer)?;
    timing.parser_finish_us = finish_started.elapsed().as_micros() as u64;
    Ok((t, timing))
}

/// The next block as `getmininginfo` tells it (Bitcoin Core 29 and newer):
/// height, bits and the chain's halving interval.
pub fn next_block(rpc: &mut impl Rpc) -> Result<(u32, u32, u32), Fail> {
    let r = call(rpc, "getmininginfo", "[]")?;
    let next = r.get("next");
    let height = next.get("height").as_uint(u32::MAX as u64);
    let bits = next
        .get("bits")
        .as_cstr()
        .and_then(|b| u32::from_str_radix(core::str::from_utf8(b).ok()?, 16).ok());
    let halving = match r.get("chain").as_cstr() {
        Some(b"regtest") => 150,
        _ => 210_000,
    };
    match (height, bits) {
        (Some(h), Some(b)) => Ok((h as u32, b, halving)),
        _ => Err(Fail::Answer(gbt_parse::Error::Field("next"))),
    }
}

/// A template without transactions on the new `tip`, from the one before
/// and `next_block()`: mined while the full template is read (seconds for
/// a mainnet one), as pools do.
pub fn empty_template(
    before: &Template,
    tip: [u8; 32],
    (height, bits, halving): (u32, u32, u32),
    secs_since: u32,
) -> Template {
    let halvings = height / halving;
    Template {
        version: before.version,
        prev_hash: tip,
        bits,
        curtime: before.curtime.saturating_add(secs_since),
        height,
        coinbase_value: if halvings >= 64 {
            0
        } else {
            5_000_000_000 >> halvings
        },
        witness_commitment: None,
        transactions: Vec::new(),
    }
}

/// `submitblock`: None if the node took the block, else its reason.
pub fn submit_block(rpc: &mut impl Rpc, block: &Block) -> Result<Option<String>, Fail> {
    let mut body = vec![Part::Raw(
        br#"{"jsonrpc":"1.0","id":1,"method":"submitblock","params":[""#,
    )];
    body.extend(block.parts().map(Part::Hex));
    body.push(Part::Raw(br#""]}"#));
    let r = call_with(rpc, &body)?;
    submit_result(&r)
}

fn submit_result(r: &ajson::Json) -> Result<Option<String>, Fail> {
    match r {
        ajson::Json::Null => Ok(None),
        ajson::Json::Str(s) => Ok(Some(String::from_utf8_lossy(s).into_owned())),
        _ => Err(Fail::Answer(gbt_parse::Error::Field("submitblock result"))),
    }
}

/// The pool difficulty for the job pipeline: the network difficulty (so
/// only shares that may be blocks come to `submit()`), at most `u32::MAX`.
pub fn pool_difficulty(bits: u32) -> u32 {
    let d = super::coinbase::network_difficulty(bits);
    if d >= u32::MAX as f64 {
        u32::MAX
    } else {
        d as u32
    }
}

/// One connection's state: the payout, the extranonce1 and the recent
/// templates by job ID (a share may arrive for an older one).
pub struct Session {
    payout: Vec<u8>,
    extranonce1: Vec<u8>,
    works: VecDeque<(u32, Arc<Work>)>,
    next_id: u32,
    tip: Option<[u8; 32]>,
    fetched_ms: Option<u64>,
}

impl Session {
    pub fn new(payout: Vec<u8>, extranonce1: Vec<u8>) -> Self {
        Self {
            payout,
            extranonce1,
            works: VecDeque::new(),
            next_id: 1,
            tip: None,
            fetched_ms: None,
        }
    }
}

/// Templates on hold: an update needs the PSRAM (the web UI image, 3 MB).
static HOLD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Puts the templates on hold (`true`): the connections drop theirs and
/// read no new ones until released.
pub fn hold(on: bool) {
    HOLD.store(on, core::sync::atomic::Ordering::Release);
}

pub fn on_hold() -> bool {
    HOLD.load(core::sync::atomic::Ordering::Acquire)
}

/// Templates being read now.
static READING: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Whether templates still take memory (read or kept).
pub fn templates_in_memory() -> bool {
    READING.load(core::sync::atomic::Ordering::Acquire) > 0 || super::gbt::live_works() > 0
}

struct Reading;

impl Reading {
    fn new() -> Self {
        READING.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        Reading
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        READING.fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    }
}

/// What the loop needs from the pool manager.
pub trait Hooks {
    /// stop, reconnect, shutdown or pause
    fn exit_requested(&mut self) -> bool;
    /// templates on hold (`on_hold()`)
    fn on_hold(&mut self) -> bool;
    /// the node answered (`waitfornewblock` or the best block hash): the
    /// watchdog's sign of life, as share responses are for a pool
    fn node_answered(&mut self);
    fn now_ms(&mut self) -> u64;
    fn sleep_ms(&mut self, ms: u32);
    /// A new job for the pipeline; `clean`: on a new block.
    fn job(&mut self, work: &Work, job_id: u32, clean: bool, pool_difficulty: u32);
}

/// The loop of a connection; returns why it ended (None: exit requested).
pub fn run(
    rpc: &mut impl Rpc,
    hooks: &mut impl Hooks,
    session: &Mutex<Session>,
    tag: &core::ffi::CStr,
) -> Option<Fail> {
    let lock = || session.lock().unwrap_or_else(|e| e.into_inner());
    // the node tells about a new block at once, else it is asked
    let mut long_poll = true;
    // the tip and since when (ms)
    let mut tip_since: Option<([u8; 32], u64)> = None;
    let mut pending_tip = None;
    loop {
        if hooks.exit_requested() {
            return None;
        }
        if hooks.on_hold() {
            {
                let mut s = lock();
                if !s.works.is_empty() {
                    log!(Info, tag, "GBT: templates on hold, memory released");
                }
                s.works.clear();
                s.tip = None;
                s.fetched_ms = None;
            }
            pending_tip = None;
            hooks.sleep_ms(100);
            continue;
        }
        let known = lock().tip;
        let tip = if let Some(tip) = pending_tip.take() {
            tip
        } else { match known {
            Some(k) if long_poll => match wait_for_new_block(rpc, &k, WAIT_MS) {
                Ok(t) => t,
                // an older node, or not allowed for the RPC user
                Err(e @ (Fail::Http(_) | Fail::Answer(gbt_parse::Error::Rpc(_)))) => {
                    log!(
                        Warn,
                        tag,
                        "GBT: no waitfornewblock ({e:?}; Bitcoin Core 29+, allowed for the RPC user): asking every {} s",
                        POLL_MS / 1000
                    );
                    long_poll = false;
                    continue;
                }
                Err(e) => return Some(e),
            },
            _ => match best_block_hash(rpc) {
                Ok(t) => t,
                Err(e) => return Some(e),
            },
        }};
        hooks.node_answered();
        let now = hooks.now_ms();
        match tip_since {
            Some((t, since)) if t == tip => {
                if now.saturating_sub(since) >= STALE_MS {
                    log!(
                        Error,
                        tag,
                        "GBT: no new block from the node for {} h: stuck (no peers, a stalled sync?)",
                        STALE_MS / 3_600_000
                    );
                    return Some(Fail::Stale);
                }
            }
            _ => tip_since = Some((tip, now)),
        }
        // A new tip gets the fast job before a full-template fetch.
        match fast_empty(rpc, hooks, session, tag, tip, now) {
            Ok(Some(newer)) => { pending_tip = Some(newer); continue; }
            Ok(None) => {}
            Err(e) => return Some(e),
        }
        if hooks.exit_requested() { return None; }
        if hooks.on_hold() { continue; }
        let due = {
            let s = lock();
            s.tip != Some(tip) || s.fetched_ms.is_none()
        };
        if due {
            // room for the new template first: on a new block the old ones
            // are stale, else the empty job stays for late shares
            {
                let mut s = lock();
                let keep = if s.tip == Some(tip) {
                    WORKS_KEPT - 1
                } else {
                    0
                };
                while s.works.len() > keep {
                    s.works.pop_front();
                }
            }
            let started = hooks.now_ms();
            // counted until it is a work (or dropped)
            let _reading = Reading::new();
            if let Some(worker_rpc) = rpc.independent() {
                match fetch_parallel(rpc, worker_rpc, hooks, session, tag, tip, &mut long_poll) {
                    Ok(Fetch::Ready(prepared)) => {
                        let Prepared { work, timing, work_us } = prepared;
                        let clean = lock().tip != Some(work.template.prev_hash);
                        log_template_timing(&work.template, &timing);
                        let (work, id) = publish_prepared(work, session, hooks, now, work_us);
                        log!(Info, tag,
                            "GBT: template for height {} with {} transactions in {} ms, job {id}{}",
                            work.template.height, work.template.transactions.len(),
                            hooks.now_ms().saturating_sub(started),
                            if clean { " (new block)" } else { "" });
                        continue;
                    }
                    Ok(Fetch::Retry(newer)) => { pending_tip = Some(newer); continue; }
                    Ok(Fetch::Hold) => continue,
                    Ok(Fetch::Stop) => return None,
                    Ok(Fetch::Unavailable) => {} // normal serial fallback on thread allocation failure
                    Err(e) => return Some(e),
                }
            }
            let (t, timing) = match template_profiled(rpc) {
                Ok(t) => t,
                Err(e) => return Some(e),
            };
            log_template_timing(&t, &timing);
            if hooks.exit_requested() { return None; }
            if hooks.on_hold() { continue; }
            // Even the serial fallback must not publish work for an outdated tip.
            let latest = match best_block_hash(rpc) { Ok(h) => h, Err(e) => return Some(e) };
            if t.prev_hash != latest {
                pending_tip = Some(latest);
                continue;
            }
            let fetched = now;
            let (work, id, clean) = {
                let new_block = lock().tip != Some(t.prev_hash);
                let (payout, en1) = payout_parts(session);
                let started_work = std::time::Instant::now();
                let work = match Work::new(t, &payout, TAG, &en1, EXTRANONCE2_LEN) {
                    Ok(w) => Arc::new(w),
                    Err(e) => {
                        log!(Error, tag, "GBT: no coinbase for the template: {e:?}");
                        return Some(Fail::Answer(gbt_parse::Error::Field("coinbase")));
                    }
                };
                let work_us = started_work.elapsed().as_micros() as u64;
                let latest = match best_block_hash(rpc) { Ok(h) => h, Err(e) => return Some(e) };
                if latest != work.template.prev_hash {
                    pending_tip = Some(latest);
                    continue;
                }
                if hooks.exit_requested() { return None; }
                if hooks.on_hold() { continue; }
                let (w, id) = publish_prepared(work, session, hooks, fetched, work_us);
                (w, id, new_block)
            };
            log!(
                Info,
                tag,
                "GBT: template for height {} with {} transactions in {} ms, job {id}{}",
                work.template.height,
                work.template.transactions.len(),
                hooks.now_ms().saturating_sub(started),
                if clean { " (new block)" } else { "" }
            );
        }
        if long_poll {
            continue;
        }
        // in steps, so a stop or pause is not kept waiting
        let mut slept = 0;
        while slept < POLL_MS {
            if hooks.exit_requested() {
                return None;
            }
            hooks.sleep_ms(100);
            slept += 100;
        }
    }
}

// Only one full-template worker per connection. The ordinary pool task
// remains in charge of all job publication and chain-tip transitions.
const FETCH_WAIT_MS: u32 = 250;

struct Prepared {
    work: Arc<Work>,
    timing: TemplateTiming,
    work_us: u64,
}
enum Fetch { Ready(Prepared), Retry([u8; 32]), Stop, Hold, Unavailable }
enum Decision { Ready([u8; 32]), Retry([u8; 32]), Stop, Hold }

fn log_template_timing(t: &Template, timing: &TemplateTiming) {
    log!(Info, c"rzo_gbt_timing",
        "height={} txs={} bytes={} chunks={} first_chunk_us={} rpc_total_us={} parser_feed_us={} parser_finish_us={} rpc_other_us={}",
        t.height, t.transactions.len(), timing.bytes, timing.chunks,
        timing.first_chunk_us, timing.rpc_total_us, timing.parser_feed_us,
        timing.parser_finish_us, timing.rpc_total_us.saturating_sub(timing.parser_feed_us));
}

// Bind getmininginfo's height/bits to the observed tip, rather than mixing
// metadata for a later block with an earlier previousblockhash.
fn fast_empty(rpc: &mut impl Rpc, hooks: &mut impl Hooks, session: &Mutex<Session>, tag: &core::ffi::CStr,
              tip: [u8; 32], now: u64) -> Result<Option<[u8; 32]>, Fail> {
    let before = {
        let s = session.lock().unwrap_or_else(|e| e.into_inner());
        s.works.back().filter(|_| s.tip != Some(tip)).map(|(_, w)|
            (w.template.version, w.template.curtime, s.fetched_ms.unwrap_or(now)))
    };
    let Some((version, curtime, fetched)) = before else { return Ok(None); };
    let next = match next_block(rpc) {
        Ok(n) => n,
        Err(e) => {
            log!(Warn, tag, "GBT: no empty job on the new block (getmininginfo: {e:?})");
            return Ok(None);
        }
    };
    let latest = best_block_hash(rpc)?;
    if latest != tip { return Ok(Some(latest)); }
    if next.0 == 0 || gbt::target(next.1).is_none() {
        return Ok(None);
    }
    if hooks.exit_requested() || hooks.on_hold() { return Ok(None); }
    let before = Template { version, curtime, ..Template::default() };
    let secs = (now.saturating_sub(fetched) / 1000).min(u32::MAX as u64) as u32;
    let t = empty_template(&before, tip, next, secs);
    session.lock().unwrap_or_else(|e| e.into_inner()).works.clear();
    match publish(t, session, hooks, now) {
        Ok((work, id)) => log!(Info, tag, "GBT: empty job {id} for height {} until the template is read", work.template.height),
        Err(e) => log!(Error, tag, "GBT: no coinbase for the empty job: {e:?}"),
    }
    session.lock().unwrap_or_else(|e| e.into_inner()).fetched_ms = None;
    Ok(None)
}

fn fetch_parallel(rpc: &mut impl Rpc, mut worker_rpc: Box<dyn Rpc + Send>, hooks: &mut impl Hooks,
                  session: &Mutex<Session>, tag: &core::ffi::CStr, expected: [u8; 32],
                  long_poll: &mut bool) -> Result<Fetch, Fail> {
    use core::sync::atomic::{AtomicBool, Ordering};
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancel);
    let (payout, en1) = payout_parts(session);
    let worker = match std::thread::Builder::new().name("rzo-gbt-fetch".into()).stack_size(16 * 1024).spawn(move || {
        let _reading = Reading::new();
        let (t, timing) = template_cancellable(&mut worker_rpc, || stop.load(Ordering::Acquire))?;
        if stop.load(Ordering::Acquire) {
            return Err(Fail::Answer(gbt_parse::Error::Syntax("superseded template")));
        }
        let started = std::time::Instant::now();
        let work = Arc::new(Work::new(t, &payout, TAG, &en1, EXTRANONCE2_LEN)
            .map_err(|_| Fail::Answer(gbt_parse::Error::Field("coinbase")))?);
        Ok::<Prepared, Fail>(Prepared { work, timing, work_us: started.elapsed().as_micros() as u64 })
    }) {
        Ok(w) => w,
        Err(_) => {
            log!(Warn, tag, "GBT: template worker unavailable, using serial fetch");
            return Ok(Fetch::Unavailable);
        }
    };
    // All exits pass through cancel + join. A superseded worker can never
    // publish a job, and we never start another full fetch until it exits.
    let decision = (|| -> Result<Decision, Fail> {
        loop {
            if hooks.exit_requested() { return Ok(Decision::Stop); }
            if hooks.on_hold() { return Ok(Decision::Hold); }
            let finished = worker.is_finished();
            let latest = if finished {
                best_block_hash(rpc)?
            } else if *long_poll {
                match wait_for_new_block(rpc, &expected, FETCH_WAIT_MS) {
                    Ok(t) => t,
                    Err(Fail::Http(_) | Fail::Answer(gbt_parse::Error::Rpc(_))) => {
                        *long_poll = false;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                hooks.sleep_ms(FETCH_WAIT_MS);
                best_block_hash(rpc)?
            };
            hooks.node_answered();
            if latest != expected {
                cancel.store(true, Ordering::Release);
                // Publish fast work on the fresh tip while the obsolete
                // transfer is still unwinding. Do not wait for its join.
                let now = hooks.now_ms();
                let newer = fast_empty(rpc, hooks, session, tag, latest, now)?;
                return Ok(Decision::Retry(newer.unwrap_or(latest)));
            }
            if finished { return Ok(Decision::Ready(latest)); }
        }
    })();
    if !matches!(&decision, Ok(Decision::Ready(_))) { cancel.store(true, Ordering::Release); }
    let result = worker.join().map_err(|_| Fail::Answer(gbt_parse::Error::Syntax("template worker failed")))?;
    match decision? {
        Decision::Ready(latest) => {
            let prepared = result?;
            if hooks.exit_requested() { return Ok(Fetch::Stop); }
            if hooks.on_hold() { return Ok(Fetch::Hold); }
            if prepared.work.template.prev_hash != latest { return Ok(Fetch::Retry(latest)); }
            Ok(Fetch::Ready(prepared))
        }
        Decision::Retry(tip) => Ok(Fetch::Retry(tip)),
        Decision::Stop => Ok(Fetch::Stop),
        Decision::Hold => Ok(Fetch::Hold),
    }
}

/// Makes `t` the newest work and hands it to the job pipeline (clean when
/// it is on another block than the work before).
fn publish(
    t: Template,
    session: &Mutex<Session>,
    hooks: &mut impl Hooks,
    now: u64,
) -> Result<(Arc<Work>, u32), gbt::Error> {
    let (payout, en1) = payout_parts(session);
    let work_started = std::time::Instant::now();
    let work = Arc::new(Work::new(t, &payout, TAG, &en1, EXTRANONCE2_LEN)?);
    let work_us = work_started.elapsed().as_micros() as u64;
    Ok(publish_prepared(work, session, hooks, now, work_us))
}

fn payout_parts(session: &Mutex<Session>) -> (Vec<u8>, Vec<u8>) {
    let s = session.lock().unwrap_or_else(|e| e.into_inner());
    (s.payout.clone(), s.extranonce1.clone())
}

fn publish_prepared(work: Arc<Work>, session: &Mutex<Session>, hooks: &mut impl Hooks, now: u64, work_us: u64) -> (Arc<Work>, u32) {
    let (id, clean) = {
        let mut s = session.lock().unwrap_or_else(|e| e.into_inner());
        let prev = work.template.prev_hash;
        let clean = s.tip != Some(prev);
        let id = s.next_id;
        s.next_id = s.next_id.wrapping_add(1).max(1);
        s.works.push_back((id, work.clone()));
        while s.works.len() > WORKS_KEPT {
            s.works.pop_front();
        }
        s.tip = Some(prev);
        s.fetched_ms = Some(now);
        (id, clean)
    };
    let handoff_started = std::time::Instant::now();
    hooks.job(&work, id, clean, pool_difficulty(work.template.bits));
    log!(Info, c"rzo_gbt_publish",
        "height={} job={} clean={} txs={} work_us={} handoff_us={}",
        work.template.height, id, clean, work.template.transactions.len(), work_us,
        handoff_started.elapsed().as_micros() as u64);
    (work, id)
}

/// What became of a share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Submitted {
    /// below the network target (only the pool difficulty was met)
    NoBlock,
    /// the node took the block (its hash, display order hex)
    Accepted(String),
    /// the node refused the block, with its reason
    Rejected(String),
    /// the job is gone (older than the templates kept) or the share fields
    /// do not fit it
    Unknown,
}

/// A share of `job_id` (the result task's fields).
pub fn submit(
    rpc: &mut impl Rpc,
    session: &Mutex<Session>,
    job_id: &[u8],
    extranonce2_hex: &[u8],
    ntime: u32,
    nonce: u32,
    version: u32,
) -> Result<Submitted, Fail> {
    let id: Option<u32> = core::str::from_utf8(job_id)
        .ok()
        .and_then(|s| s.parse().ok());
    let work = {
        let s = session.lock().unwrap_or_else(|e| e.into_inner());
        id.and_then(|id| {
            s.works
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, w)| w.clone())
        })
    };
    let Some(work) = work else {
        return Ok(Submitted::Unknown);
    };
    let Some((hash, block)) = work.solve(extranonce2_hex, ntime, nonce, version) else {
        return Ok(Submitted::Unknown);
    };
    let Some(block) = block else {
        return Ok(Submitted::NoBlock);
    };
    let mut display = hash;
    display.reverse();
    let hash = crate::util::cutil::to_hex(&display);
    Ok(match submit_block(rpc, &block)? {
        None => Submitted::Accepted(hash),
        Some(reason) => Submitted::Rejected(reason),
    })
}

/// `user:password` as an HTTP Basic credential (RFC 7617).
pub fn basic_auth(credentials: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("Basic ");
    for c in credentials.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// The payout address of a pool user (`address` or `address.worker`).
pub fn payout_address(user: &str) -> &str {
    user.split('.').next().unwrap_or("")
}

/// The node's RPC over HTTP (esp_http_client), one request per call.
#[cfg(target_os = "espidf")]
#[derive(Clone)]
pub struct HttpRpc {
    url: std::ffi::CString,
    auth: std::ffi::CString,
}

#[cfg(target_os = "espidf")]
impl HttpRpc {
    pub fn new(ip: &str, port: u16, credentials: &[u8]) -> Option<Self> {
        let host = if ip.contains(':') {
            format!("[{ip}]")
        } else {
            ip.to_string()
        };
        Some(Self {
            url: std::ffi::CString::new(format!("http://{host}:{port}/")).ok()?,
            auth: std::ffi::CString::new(basic_auth(credentials)).ok()?,
        })
    }
}

#[cfg(target_os = "espidf")]
impl Rpc for HttpRpc {
    fn independent(&self) -> Option<Box<dyn Rpc + Send>> { Some(Box::new(self.clone())) }
    fn post(
        &mut self,
        body: &[Part],
        sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>,
    ) -> Result<(), Fail> {
        use crate::idf::http_client::{Client, METHOD_POST};
        let c = Client::new(&self.url, METHOD_POST, 30_000).ok_or(Fail::Connect)?;
        c.set_header(c"Authorization", &self.auth);
        c.set_header(c"Content-Type", c"application/json");
        if c.open(body_len(body)) != crate::idf::ESP_OK {
            return Err(Fail::Connect);
        }
        if !write_body(body, &mut |b| write_fully(b, |remaining| c.write(remaining))) {
            return Err(Fail::Connect);
        }
        if c.fetch_headers() < 0 {
            return Err(Fail::Read);
        }
        let status = c.status();
        // the node answers RPC errors with 500 and a JSON body
        if status != 200 && status != 500 {
            return Err(Fail::Http(status as u16));
        }
        // a PSRAM buffer: 4 KB per read keeps the task stack small
        let mut buf = vec![0u8; 4096];
        loop {
            let n = c.read(&mut buf);
            if n < 0 {
                return Err(Fail::Read);
            }
            if n == 0 {
                return Ok(());
            }
            sink(&buf[..n as usize]).map_err(Fail::Answer)?;
        }
    }
}

/// The node's RPC over a plain TCP connection (host builds: tools and
/// tests).
#[cfg(not(target_os = "espidf"))]
#[derive(Clone)]
pub struct HttpRpc {
    addr: String,
    auth: String,
}

#[cfg(not(target_os = "espidf"))]
impl HttpRpc {
    pub fn new(ip: &str, port: u16, credentials: &[u8]) -> Option<Self> {
        let host = if ip.contains(':') {
            format!("[{ip}]")
        } else {
            ip.to_string()
        };
        Some(Self {
            addr: format!("{host}:{port}"),
            auth: basic_auth(credentials),
        })
    }
}

#[cfg(not(target_os = "espidf"))]
impl Rpc for HttpRpc {
    fn independent(&self) -> Option<Box<dyn Rpc + Send>> { Some(Box::new(self.clone())) }
    fn post(
        &mut self,
        body: &[Part],
        sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>,
    ) -> Result<(), Fail> {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(&self.addr).map_err(|_| Fail::Connect)?;
        let head = format!(
            "POST / HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr,
            self.auth,
            body_len(body)
        );
        s.write_all(head.as_bytes()).map_err(|_| Fail::Connect)?;
        if !write_body(body, &mut |b| s.write_all(b).is_ok()) {
            return Err(Fail::Connect);
        }
        let mut answer = Vec::new();
        s.read_to_end(&mut answer).map_err(|_| Fail::Read)?;
        let end = answer
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(Fail::Read)?;
        let status: u16 = core::str::from_utf8(&answer[..end])
            .ok()
            .and_then(|h| h.split(' ').nth(1)?.parse().ok())
            .ok_or(Fail::Read)?;
        if status != 200 && status != 500 {
            return Err(Fail::Http(status));
        }
        // (the node answers with a Content-Length, not chunked)
        sink(&answer[end + 4..]).map_err(Fail::Answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rzo_rpc_body_packing_and_partial_write() {
        let raw = vec![b'x'; 4095];
        let data = vec![0xab; 10_000];
        let parts = [Part::Raw(&raw), Part::Hex(&data[..3000]), Part::Hex(&[]),
            Part::Hex(&data[3000..]), Part::Raw(b"tail")];
        let expected = [raw.as_slice(), crate::util::cutil::to_hex(&data).as_bytes(), b"tail"].concat();
        let mut actual = Vec::new();
        let mut sizes = Vec::new();
        assert!(write_body(&parts, &mut |b| {
            assert!(!b.is_empty() && b.len() <= 4096);
            sizes.push(b.len());
            write_fully(b, |remaining| {
                let n = remaining.len().min(137);
                actual.extend_from_slice(&remaining[..n]);
                n as core::ffi::c_int
            })
        }));
        assert_eq!(actual, expected);
        assert_eq!(sizes, [4095, 4096, 4096, 4096, 4096, 3620]);
        let request = b"small rpc";
        assert!(write_body(&[Part::Raw(request)], &mut |b| {
            assert_eq!(b.as_ptr(), request.as_ptr());
            true
        }));
        for n in [-1, 0, 4] {
            assert!(!write_fully(b"abc", |_| n));
        }
    }

    #[test]
    fn body_in_chunks() {
        let big: Vec<u8> = (0..10_000u32).map(|i| (i * 7) as u8).collect();
        let body = [
            Part::Raw(b"head"),
            Part::Hex(&big[..3000]),
            Part::Hex(&[]),
            Part::Hex(&big[3000..]),
            Part::Raw(b"tail"),
        ];
        let mut out = Vec::new();
        let mut chunks = 0;
        assert!(write_body(&body, &mut |b| {
            assert!(b.len() <= 4096);
            out.extend_from_slice(b);
            chunks += 1;
            true
        }));
        let want = [
            b"head".to_vec(),
            crate::util::cutil::to_hex(&big).into_bytes(),
            b"tail".to_vec(),
        ]
        .concat();
        assert_eq!(out, want);
        assert_eq!(body_len(&body), want.len());
        assert!(chunks > 4);
        // a failed write stops it
        let mut calls = 0;
        assert!(!write_body(&body, &mut |_| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 1);
    }

    #[test]
    fn rpc_response_requires_matching_id_and_explicit_result() {
        for bad in [
            br#"{}"#.as_slice(),
            br#"{"id":1,"error":null}"#,
            br#"{"id":2,"result":null,"error":null}"#,
            br#"{"id":1,"result":null,"error":{"code":-1,"message":"failed"}}"#,
        ] {
            assert!(small_rpc_result(&ajson::deserialize(bad).unwrap()).is_err());
        }
        let doc = ajson::deserialize(br#"{"id":1,"result":null,"error":null}"#).unwrap();
        assert!(small_rpc_result(&doc).unwrap().is_null());
    }

    #[test]
    fn submitblock_only_explicit_null_means_accepted() {
        assert!(matches!(submit_result(&ajson::Json::Null), Ok(None)));
        assert!(matches!(submit_result(&ajson::Json::Str(b"duplicate".to_vec())),
            Ok(Some(s)) if s == "duplicate"));
        for bad in [ajson::Json::Bool(true), ajson::Json::Arr(vec![]), ajson::Json::Obj(vec![])] {
            assert!(submit_result(&bad).is_err());
        }
    }

    /// A node: the best block, a template per block, submitblock answers.
    struct Node {
        tip: u8,
        submitted: Vec<Vec<u8>>,
        templates_sent: u32,
        fail: Option<Fail>,
        /// answers `getmininginfo` (Bitcoin Core 29+)
        mining_info: bool,
        /// answers `waitfornewblock`: the waits so far, a new block at
        /// this wait
        waits: Option<(u32, u32)>,
    }

    fn template_json(tip: u8) -> String {
        format!(
            r#"{{"result":{{"version":536870912,"previousblockhash":"{:064x}","transactions":[],"coinbasevalue":5000000000,"curtime":1700000000,"bits":"207fffff","height":{},"default_witness_commitment":"6a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf9"}},"error":null,"id":1}}"#,
            tip,
            tip as u32 + 1
        )
    }

    impl Rpc for Node {
        fn post(
            &mut self,
            body: &[Part],
            sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>,
        ) -> Result<(), Fail> {
            if let Some(f) = self.fail.clone() {
                return Err(f);
            }
            let mut bytes = Vec::new();
            assert!(write_body(body, &mut |b| {
                bytes.extend_from_slice(b);
                true
            }));
            assert_eq!(bytes.len(), body_len(body));
            let body = String::from_utf8_lossy(&bytes);
            let answer = if body.contains("getbestblockhash") {
                format!(r#"{{"result":"{:064x}","error":null,"id":1}}"#, self.tip)
            } else if body.contains("getblocktemplate") {
                self.templates_sent += 1;
                template_json(self.tip)
            } else if body.contains("submitblock") {
                let hex = body.split("[\"").nth(1).unwrap().split('"').next().unwrap();
                self.submitted.push(hex.as_bytes().to_vec());
                r#"{"result":null,"error":null,"id":1}"#.to_string()
            } else if body.contains("waitfornewblock") && self.waits.is_some() {
                let (n, at) = self.waits.as_mut().unwrap();
                *n += 1;
                if *n == *at {
                    self.tip += 1;
                }
                format!(
                    r#"{{"result":{{"hash":"{:064x}","height":{}}},"error":null,"id":1}}"#,
                    self.tip, self.tip
                )
            } else if body.contains("getmininginfo") && self.mining_info {
                format!(
                    r#"{{"result":{{"blocks":{},"chain":"regtest","next":{{"height":{},"bits":"207fffff"}}}},"error":null,"id":1}}"#,
                    self.tip,
                    self.tip as u32 + 1
                )
            } else {
                r#"{"result":null,"error":{"code":-32601,"message":"Method not found"},"id":1}"#
                    .to_string()
            };
            for c in answer.as_bytes().chunks(17) {
                sink(c).map_err(Fail::Answer)?;
            }
            Ok(())
        }
    }

    struct Fake<'a> {
        node: &'a Mutex<Node>,
        now: u64,
        /// polls left before the loop is told to exit
        polls: u32,
        /// a new block after this many polls
        new_block_at: Option<u32>,
        jobs: Vec<(u32, bool, u32, u32)>,
        /// coinbase value and transactions per job
        contents: Vec<(u64, usize)>,
        /// on hold after this many polls
        hold_at: Option<u32>,
        /// node answers seen
        answers: u32,
    }

    impl Hooks for Fake<'_> {
        fn exit_requested(&mut self) -> bool {
            // with waitfornewblock: `polls` counts the waits
            let waits = self.node.lock().unwrap().waits.map(|w| w.0);
            self.polls == 0 || waits.is_some_and(|w| w >= self.polls)
        }
        fn on_hold(&mut self) -> bool {
            self.hold_at.is_some_and(|h| self.polls <= h)
        }
        fn node_answered(&mut self) {
            self.answers += 1;
        }
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn sleep_ms(&mut self, ms: u32) {
            self.now += ms as u64;
            if self.now % POLL_MS as u64 == 0 {
                self.polls -= 1;
                if self.new_block_at == Some(self.polls) {
                    self.node.lock().unwrap().tip += 1;
                }
            }
        }
        fn job(&mut self, work: &Work, job_id: u32, clean: bool, pool_difficulty: u32) {
            self.jobs
                .push((job_id, clean, work.template.height, pool_difficulty));
            self.contents.push((
                work.template.coinbase_value,
                work.template.transactions.len(),
            ));
        }
    }

    struct Shared<'a>(&'a Mutex<Node>);
    impl Rpc for Shared<'_> {
        fn post(
            &mut self,
            body: &[Part],
            sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>,
        ) -> Result<(), Fail> {
            self.0.lock().unwrap().post(body, sink)
        }
    }

    fn session() -> Mutex<Session> {
        Mutex::new(Session::new(vec![0x51], vec![1, 2, 3, 4]))
    }

    #[test]
    fn rzo_parallel_discards_superseded_template_before_worker_finishes() {
        use core::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        #[derive(Default)]
        struct State { downloading: AtomicBool, empty_published: AtomicBool }
        struct ParallelRpc(Arc<State>);
        fn wait_flag(flag: &AtomicBool) {
            let started = Instant::now();
            while !flag.load(Ordering::Acquire) {
                assert!(started.elapsed() < Duration::from_secs(5), "parallel handoff timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        impl Rpc for ParallelRpc {
            fn post(&mut self, body: &[Part], sink: &mut dyn FnMut(&[u8]) -> Result<(), gbt_parse::Error>) -> Result<(), Fail> {
                let mut bytes = Vec::new();
                assert!(write_body(body, &mut |b| { bytes.extend_from_slice(b); true }));
                let method = String::from_utf8_lossy(&bytes);
                let response = if method.contains("getblocktemplate") {
                    self.0.downloading.store(true, Ordering::Release);
                    // The old fetch cannot complete until the new job is published.
                    wait_flag(&self.0.empty_published);
                    template_json(7)
                } else if method.contains("waitfornewblock") {
                    wait_flag(&self.0.downloading);
                    format!(r#"{{"result":{{"hash":"{:064x}","height":8}},"error":null,"id":1}}"#, 8)
                } else if method.contains("getbestblockhash") {
                    format!(r#"{{"result":"{:064x}","error":null,"id":1}}"#, 8)
                } else if method.contains("getmininginfo") {
                    r#"{"result":{"blocks":8,"chain":"regtest","next":{"height":9,"bits":"207fffff"}},"error":null,"id":1}"#.into()
                } else { panic!("unexpected RPC"); };
                sink(response.as_bytes()).map_err(Fail::Answer)
            }
        }
        struct H { state: Arc<State>, jobs: Vec<(u32,bool)> }
        impl Hooks for H {
            fn exit_requested(&mut self) -> bool { false }
            fn on_hold(&mut self) -> bool { false }
            fn node_answered(&mut self) {}
            fn now_ms(&mut self) -> u64 { 1000 }
            fn sleep_ms(&mut self, ms: u32) { std::thread::sleep(Duration::from_millis(ms as u64)); }
            fn job(&mut self, work: &Work, _: u32, clean: bool, _: u32) {
                self.jobs.push((work.template.height,clean));
                if work.template.height == 9 { self.state.empty_published.store(true, Ordering::Release); }
            }
        }
        let state = Arc::new(State::default());
        let mut h = H { state: state.clone(), jobs: vec![] };
        let s = session();
        let mut parser = Parser::new();
        parser.feed(template_json(7).as_bytes()).unwrap();
        publish(parser.finish().unwrap(), &s, &mut h, 0).unwrap();
        let mut old_tip = [0;32]; old_tip[0] = 7;
        let mut new_tip = [0;32]; new_tip[0] = 8;
        // An intervening tip must not combine metadata for tip 8 with tip 9.
        let mut incorrect_tip = [0;32]; incorrect_tip[0] = 9;
        assert_eq!(fast_empty(&mut ParallelRpc(state.clone()), &mut h, &s,
            c"test", incorrect_tip, 1000).unwrap(), Some(new_tip));
        assert_eq!(h.jobs, [(8,true)]);
        let mut long_poll = true;
        let result = fetch_parallel(&mut ParallelRpc(state.clone()), Box::new(ParallelRpc(state)),
            &mut h, &s, c"test", old_tip, &mut long_poll).unwrap();
        assert!(matches!(result, Fetch::Retry(tip) if tip == new_tip));
        assert_eq!(h.jobs, [(8,true),(9,true)]);
        let s = s.lock().unwrap();
        assert_eq!(s.tip, Some(new_tip));
        assert!(s.fetched_ms.is_none());
        assert_eq!(s.works.len(), 1);
        assert!(s.works.back().unwrap().1.template.transactions.is_empty());
    }

    #[test]
    fn a_template_per_block_and_no_refresh() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: false,
            waits: None,
        });
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 40,
            new_block_at: Some(35),
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        let s = session();
        assert_eq!(run(&mut Shared(&node), &mut f, &s, c"t"), None);
        // the first template, the next on the new block after 5 polls
        // (10 s), nothing in the 70 s after that
        assert_eq!(f.jobs, [(1, true, 8, 0), (2, true, 9, 0)]);
        assert_eq!(node.lock().unwrap().templates_sent, 2);
    }

    #[test]
    fn waitfornewblock_instead_of_polling() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: true,
            waits: Some((0, 4)),
        });
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 10,
            new_block_at: None,
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        let s = session();
        assert_eq!(run(&mut Shared(&node), &mut f, &s, c"t"), None);
        // no sleeping: the node answers on the new block; each answer is a
        // sign of life
        assert_eq!(f.now, 0);
        assert!(f.answers >= 4);
        assert_eq!(f.jobs, [(1, true, 8, 0), (2, true, 9, 0), (3, false, 9, 0)]);
        assert_eq!(node.lock().unwrap().templates_sent, 2);
    }

    #[test]
    fn a_node_without_new_blocks_is_stuck() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: false,
            waits: None,
        });
        let polls = (STALE_MS / POLL_MS as u64) as u32 + 10;
        let mut f = Fake {
            node: &node,
            now: 0,
            polls,
            new_block_at: None,
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        let s = session();
        assert_eq!(run(&mut Shared(&node), &mut f, &s, c"t"), Some(Fail::Stale));
        assert_eq!(f.now, STALE_MS);
        // a new block in time keeps it going
        let mut f = Fake {
            node: &node,
            now: 0,
            polls,
            new_block_at: Some(polls / 2),
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        assert_eq!(run(&mut Shared(&node), &mut f, &session(), c"t"), None);
    }

    #[test]
    fn an_empty_job_first_on_a_new_block() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: true,
            waits: None,
        });
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 10,
            new_block_at: Some(5),
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        let s = session();
        assert_eq!(run(&mut Shared(&node), &mut f, &s, c"t"), None);
        // the first template; on the new block the empty job (clean), then
        // the full template on the same block (not clean)
        assert_eq!(f.jobs, [(1, true, 8, 0), (2, true, 9, 0), (3, false, 9, 0)]);
        assert_eq!(f.contents[1], (5_000_000_000, 0));
        assert_eq!(node.lock().unwrap().templates_sent, 2);
        // a share of the empty job still becomes a block
        let work = s
            .lock()
            .unwrap()
            .works
            .iter()
            .find(|(i, _)| *i == 2)
            .unwrap()
            .1
            .clone();
        assert_eq!(work.template.prev_hash[0], 8);
        assert!(work.template.witness_commitment.is_none());
        let n = (0u32..)
            .find(|&n| {
                work.solve(b"00000000", work.template.curtime, n, 0x2000_0000)
                    .unwrap()
                    .1
                    .is_some()
            })
            .unwrap();
        let r = submit(
            &mut Shared(&node),
            &s,
            b"2",
            b"00000000",
            work.template.curtime,
            n,
            0x2000_0000,
        );
        assert!(matches!(r, Ok(Submitted::Accepted(_))), "{r:?}");
    }

    #[test]
    fn on_hold_the_templates_are_dropped() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: false,
            waits: None,
        });
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 10,
            new_block_at: Some(3),
            jobs: vec![],
            contents: vec![],
            hold_at: Some(5),
            answers: 0,
        };
        let s = session();
        assert_eq!(run(&mut Shared(&node), &mut f, &s, c"t"), None);
        // the first template, then nothing: not even on the new block
        assert_eq!(f.jobs, [(1, true, 8, 0)]);
        assert_eq!(node.lock().unwrap().templates_sent, 1);
        assert!(s.lock().unwrap().works.is_empty());
    }

    #[test]
    fn a_share_becomes_a_block_and_old_jobs_are_known() {
        let node = Mutex::new(Node {
            tip: 7,
            submitted: vec![],
            templates_sent: 0,
            fail: None,
            mining_info: false,
            waits: None,
        });
        let s = session();
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 1,
            new_block_at: None,
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        run(&mut Shared(&node), &mut f, &s, c"t");
        // find a nonce for job 1 as the chips would (regtest target)
        let work = s.lock().unwrap().works[0].1.clone();
        let (nonce, _) = (0u32..)
            .map(|n| {
                (
                    n,
                    work.solve(b"00000000", 1_700_000_000, n, 0x2000_0000)
                        .unwrap(),
                )
            })
            .find(|(_, (_, b))| b.is_some())
            .unwrap();
        let r = submit(
            &mut Shared(&node),
            &s,
            b"1",
            b"00000000",
            1_700_000_000,
            nonce,
            0x2000_0000,
        );
        assert!(matches!(r, Ok(Submitted::Accepted(_))), "{r:?}");
        assert_eq!(node.lock().unwrap().submitted.len(), 1);
        // an unknown job, a wrong extranonce2 length
        assert_eq!(
            submit(&mut Shared(&node), &s, b"9", b"00000000", 0, 0, 0),
            Ok(Submitted::Unknown)
        );
        assert_eq!(
            submit(&mut Shared(&node), &s, b"1", b"00", 0, 0, 0),
            Ok(Submitted::Unknown)
        );
    }

    #[test]
    fn errors_end_the_connection() {
        let node = Mutex::new(Node {
            tip: 1,
            submitted: vec![],
            templates_sent: 0,
            fail: Some(Fail::Http(401)),
            mining_info: false,
            waits: None,
        });
        let mut f = Fake {
            node: &node,
            now: 0,
            polls: 10,
            new_block_at: None,
            jobs: vec![],
            contents: vec![],
            hold_at: None,
            answers: 0,
        };
        assert_eq!(
            run(&mut Shared(&node), &mut f, &session(), c"t"),
            Some(Fail::Http(401))
        );
        assert!(f.jobs.is_empty());
    }

    #[test]
    fn helpers() {
        assert_eq!(basic_auth(b"user:pass"), "Basic dXNlcjpwYXNz");
        assert_eq!(basic_auth(b"ab"), "Basic YWI=");
        assert_eq!(payout_address("bc1qabc.worker1"), "bc1qabc");
        assert_eq!(payout_address("bc1qabc"), "bc1qabc");
        assert_eq!(pool_difficulty(0x207f_ffff), 0);
        assert_eq!(pool_difficulty(0x1d00_ffff), 1);
        assert_eq!(pool_difficulty(0x1702_3a5f), u32::MAX);
    }
}
