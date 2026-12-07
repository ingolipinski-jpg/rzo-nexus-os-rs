//! The two mining task loops (port of `create_jobs_task()` in
//! `create_jobs_task.cpp` and `ASIC_result_task()` in
//! `asic_result_task.cpp`): building jobs from the pools' work and sending
//! them to the ASICs and CAN slaves, and checking the nonces the ASICs
//! return (counter registers go to the hashrate monitor, `mining/hashrate.rs`).
//! The ASIC driver, CAN, board, statistics and the pool manager are reached
//! through hooks (`tasks.rs`).
//!
//! Behaviour notes:
//! - the job timer is a deadline in the loop instead of a FreeRTOS timer
//!   signalling a condition variable; when the deadline passes while the
//!   task is busy, the job is built right after;
//! - the duplicate nonce counter (a `u64` written by the result task and
//!   read by the HTTP and influx tasks) is behind a lock.

use core::ffi::{c_int, CStr};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::log::log;
use crate::mining::hashrate;
use crate::mining::jobs::{self, BmJob, Job, CAN_SLAVE_MAX, JOB_TABLES};
use crate::mining::{hash_difficulty, is_block_candidate, nonce_hash};
use crate::util::cutil::fixed;

// ---------------------------------------------------------------------------
// Job creation

/// Set by `trigger_job_creation()` (new work), cleared by the job task.
static TRIGGER: Mutex<bool> = Mutex::new(false);
static WAKE: Condvar = Condvar::new();
const METRICS_PERIOD: Duration = Duration::from_secs(30);
const IDLE_BACKOFF: Duration = Duration::from_millis(10);
// Recover transient TX failures without waiting a whole normal job period.
const DISPATCH_RETRY_MS: u64 = 10;

/// Wakes the job task (new work from a pool).
pub fn trigger() {
    *TRIGGER.lock().unwrap_or_else(|e| e.into_inner()) = true;
    WAKE.notify_one();
}

/// Waits until `deadline` or a trigger; true for a trigger.
fn wait(deadline: Instant) -> bool {
    let mut t = TRIGGER.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if *t {
            *t = false;
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        t = WAKE
            .wait_timeout(t, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// What the job task needs from the rest of the firmware.
pub trait JobEnv {
    /// Suspends the task if the board is shut down (overheat etc.).
    fn suspend_if_shutdown(&mut self);
    /// Blocks while mining is paused (`mining/pause.rs`).
    fn park_if_paused(&mut self) {}
    fn job_interval_ms(&mut self) -> u32;
    /// The pool to mine for next; None while there is no pool manager or
    /// no ASIC chain.
    fn next_pool(&mut self) -> Option<c_int>;
    fn select_asic_diff(&mut self, pool: c_int, pool_diff: u32) -> u32;
    fn set_difficulty_mask(&mut self, difficulty: u32) -> bool;
    /// Registers the job before sending to the chain, returning its wire ID.
    fn send_work(&mut self, extranonce2: u32, job: &Job) -> Option<u8>;
    fn slave_active(&mut self, slave: u8) -> bool;
    fn send_slave_job(&mut self, slave: u8, job_id: u8, job: &BmJob);
}

/// extranonce2 of a CAN slave: slave ID in the top 7 bits of the pool's
/// `bits` wide extranonce2 (bits 25..31 for 4 bytes or more, `can_sender.h`),
/// the counter below.
pub fn slave_extranonce2(slave: u8, counter: u32, bits: u32) -> u32 {
    let shift = bits.clamp(8, 32) - 7;
    ((slave as u32 & 0x7f) << shift) | (counter & ((1 << shift) - 1))
}

/// The job task's counters.
pub struct JobTask {
    extranonce2: u32,
    slave_counters: [u32; CAN_SLAVE_MAX],
    last_send: Option<Instant>,
    consecutive_tx_failures: u32,
    metrics: DispatchMetrics,
}

#[derive(Default)]
struct DispatchMetrics {
    attempts: u64,
    no_work: u64,
    obsolete: u64,
    mask_fail: u64,
    dispatch_fail: u64,
    sent: u64,
}

impl Default for JobTask {
    fn default() -> Self {
        Self {
            extranonce2: 0,
            slave_counters: [0; CAN_SLAVE_MAX],
            last_send: None,
            consecutive_tx_failures: 0,
            metrics: DispatchMetrics::default(),
        }
    }
}

impl JobTask {
    /// One job: built for the next pool, sent to the chain and to every
    /// active CAN slave, and stored for the results. False without work.
    pub fn send_next(&mut self, env: &mut impl JobEnv) -> bool {
        self.metrics.attempts += 1;
        let Some(pool) = env.next_pool() else {
            self.metrics.no_work += 1;
            self.consecutive_tx_failures = 0;
            return false;
        };
        let bits = jobs::extranonce2_bits(pool);
        let active: [bool; CAN_SLAVE_MAX] = core::array::from_fn(|s| env.slave_active(s as u8));
        // with slaves the master is ID 0, so its counter stays out of theirs
        let e2 = if active.contains(&true) {
            slave_extranonce2(0, self.extranonce2, bits)
        } else {
            self.extranonce2
        };
        let Some(job) = jobs::build(pool, e2, true, |d| env.select_asic_diff(pool, d)) else {
            self.metrics.no_work += 1;
            self.consecutive_tx_failures = 0;
            return false;
        };
        if !job.is_current() {
            self.metrics.obsolete += 1;
            self.consecutive_tx_failures = 0;
            return false;
        }
        if !env.set_difficulty_mask(job.asic_diff) {
            self.metrics.mask_fail += 1;
            self.consecutive_tx_failures = self.consecutive_tx_failures.saturating_add(1);
            jobs::retry_failed_dispatch(&job);
            return false;
        }
        let counter = self.extranonce2;
        self.extranonce2 = self.extranonce2.wrapping_add(1);
        let sent_at = Instant::now();
        let Some(id) = env.send_work(counter, &job) else {
            self.metrics.dispatch_fail += 1;
            self.consecutive_tx_failures = self.consecutive_tx_failures.saturating_add(1);
            jobs::retry_failed_dispatch(&job);
            return false;
        };
        self.last_send = Some(sent_at);
        self.consecutive_tx_failures = 0;
        self.metrics.sent += 1;

        let master_job = job;
        for slave in 0..CAN_SLAVE_MAX as u8 {
            if !master_job.is_current() {
                break;
            }
            if !active[slave as usize] {
                continue;
            }
            let counter = &mut self.slave_counters[slave as usize];
            let e2 = slave_extranonce2(slave, *counter, bits);
            *counter = counter.wrapping_add(1);
            if let Some(job) =
                jobs::build_for_epoch(&master_job, e2, |d| env.select_asic_diff(pool, d))
            {
                if job.same_epoch(&master_job)
                    && JOB_TABLES[1 + slave as usize].store(job.clone(), id)
                {
                    env.send_slave_job(slave, id, &job);
                }
            }
        }
        true
    }

    /// The task loop: a job every job interval and on new work.
    pub fn run(&mut self, env: &mut impl JobEnv) -> ! {
        let mut interval = env.job_interval_ms().max(1);
        let mut deadline = Instant::now() + Duration::from_millis(interval as u64);
        let mut reported = Instant::now();
        loop {
            env.suspend_if_shutdown();
            env.park_if_paused();
            wait(deadline);
            env.suspend_if_shutdown();
            env.park_if_paused();
            // Do not discard a pending new-work trigger when the UI changes
            // the interval. A successful dispatch starts a fresh period.
            let current = env.job_interval_ms().max(1);
            let changed = current != interval;
            interval = current;
            let sent = self.send_next(env);
            let now = Instant::now();
            let period = Duration::from_millis(interval as u64);
            deadline = next_deadline(
                deadline,
                now,
                period,
                changed,
                if sent { self.last_send } else { None },
            );
            if self.consecutive_tx_failures != 0 {
                // Do not turn a persistent transport failure into a busy loop.
                // A new-work trigger still wakes the task immediately.
                deadline = deadline.min(now + dispatch_retry_delay(period, self.consecutive_tx_failures));
            }
            let elapsed = reported.elapsed();
            if elapsed >= METRICS_PERIOD {
                let m = std::mem::take(&mut self.metrics);
                log!(Info, c"rzo_dispatch", "window_ms={} attempts={} no_work={} obsolete={} mask_fail={} dispatch_fail={} sent={}",
                    elapsed.as_millis(), m.attempts, m.no_work, m.obsolete, m.mask_fail, m.dispatch_fail, m.sent);
                reported = Instant::now();
            }
        }
    }
}

/// Early notifications without work do not postpone the periodic retry.
/// A successful early dispatch resets the cadence, avoiding a second send
/// just because the previous periodic deadline is about to expire.
fn next_deadline(
    previous: Instant,
    now: Instant,
    interval: Duration,
    changed: bool,
    sent_at: Option<Instant>,
) -> Instant {
    if let Some(sent) = sent_at {
        (sent + interval).max(now)
    } else if changed || previous <= now {
        now + interval
    } else {
        previous
    }
}

/// Exponential retry, capped at the configured normal period. The first
/// failure retries in at most 10 ms; persistent failures return to cadence.
fn dispatch_retry_delay(period: Duration, failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(32);
    period.min(Duration::from_millis(DISPATCH_RETRY_MS << shift))
}

// ---------------------------------------------------------------------------
// Results

/// `task_result`
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct TaskResult {
    pub job_id: u8,
    pub nonce: u32,
    pub rolled_version: u32,
    pub asic_nr: c_int,
    pub data: u32,
    pub reg: u8,
    pub is_reg_resp: u8,
}

const _: () = assert!(core::mem::size_of::<TaskResult>() == 24);

/// What the result task needs from the rest of the firmware.
pub trait ResultEnv {
    fn suspend_if_shutdown(&mut self);
    /// Blocks while mining is paused (`mining/pause.rs`).
    fn park_if_paused(&mut self) {}
    /// The next response of the chain; None on a timeout.
    fn process_work(&mut self) -> Option<TaskResult>;
    fn set_chip_temp(&mut self, asic_nr: c_int, temp: f32);
    fn asic_max_difficulty(&mut self) -> u32;
    /// The best session difficulty as "1.23M" (for the log).
    fn best_session_diff(&mut self) -> String;
    /// Counts a share for the hashrate (per chip).
    fn push_share(&mut self, asic_nr: c_int);
    /// True if sent to the transport (or processed by the GBT node path).
    /// Not a pool acceptance acknowledgement.
    #[allow(clippy::too_many_arguments)]
    fn submit_share(
        &mut self,
        pool: c_int,
        job_id: &CStr,
        extranonce2: &CStr,
        ntime: u32,
        nonce: u32,
        version_rolled: u32,
        version: u32,
    ) -> bool;
    /// Best difficulty and found block check.
    fn check_difficulty(&mut self, pool: c_int, difficulty: f64, nbits: u32, hash: &[u8; 32]);
}

/// A short recent-result window scoped to the immutable dispatch generation.
/// Wire IDs are reused, and nonce/version alone is not a block-header identity.
#[derive(Clone, Copy)]
struct SeenEntry {
    generation: u64,
    key: u64,
    complete: bool,
}

#[derive(Default)]
pub struct Seen {
    buf: [Option<SeenEntry>; 32],
    head: usize,
}

impl Seen {
    /// (slot, previously observed, already processed or sent successfully).
    fn observe(&mut self, generation: u64, key: u64) -> (usize, bool, bool) {
        if let Some((i, e)) = self.buf.iter().enumerate().find_map(|(i, entry)| {
            entry.as_ref().filter(|e| e.generation == generation && e.key == key).map(|e| (i, e))
        }) {
            return (i, true, e.complete);
        }
        let i = self.head;
        self.buf[i] = Some(SeenEntry { generation, key, complete: false });
        self.head = (i + 1) % self.buf.len();
        (i, false, false)
    }

    fn complete(&mut self, i: usize, done: bool) {
        if let Some(e) = &mut self.buf[i] {
            e.complete = done;
        }
    }
}

static DUPLICATES: Mutex<u64> = Mutex::new(0);

/// Nonces the chips returned twice (`getDuplicateHWNonces()`).
pub fn duplicates() -> u64 {
    *DUPLICATES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Chip temperature from register 0xb4 (valid if bit 31 is set).
pub fn chip_temp(data: u32) -> Option<f32> {
    (data & 0x8000_0000 != 0).then_some((data & 0xffff) as f32 * 0.171342 - 299.5144)
}

const TAG: &CStr = c"asic_result";

/// The result task's state.
#[derive(Default)]
pub struct ResultTask {
    seen: Seen,
    metrics: ResultMetrics,
    // Only network-target results, never ordinary shares. Allocate lazily.
    pending_candidates: VecDeque<PendingCandidate>,
}

const MAX_PENDING_CANDIDATES: usize = 8;

struct PendingCandidate {
    job: Job,
    nonce: u32,
    version: u32,
    retry_at: Instant,
    delay: Duration,
}

impl PendingCandidate {
    fn key(&self) -> u64 {
        ((self.nonce as u64) << 32) | self.version as u64
    }

    fn new(job: Job, nonce: u32, version: u32, now: Instant) -> Self {
        let delay = Duration::from_millis(20);
        Self { job, nonce, version, retry_at: now + delay, delay }
    }

    fn backoff(&mut self, now: Instant) {
        self.delay = (self.delay * 2).min(Duration::from_secs(1));
        self.retry_at = now + self.delay;
    }
}

/// Local processing observations, not pool-side accepted shares.
#[derive(Default)]
struct ResultMetrics {
    nonces: u64,
    unknown_job: u64,
    duplicates: u64,
    duplicate_skipped: u64,
    hashes: u64,
    hash_fail: u64,
    hash_us: u64,
    below_pool_target: u64,
    candidates: u64,
    submit_ok: u64,
    submit_fail: u64,
    submit_max_us: u64,
}

/// Avoid a high-priority busy loop on a missing ASIC or immediate UART error.
/// Normal blocking receives and successful result processing never sleep here.
fn idle_delay(elapsed: Duration) -> Option<Duration> {
    (elapsed < IDLE_BACKOFF).then_some(IDLE_BACKOFF.saturating_sub(elapsed))
}

impl ResultTask {
    fn submit_verified(&mut self, env: &mut impl ResultEnv, job: &Job, nonce: u32, version: u32) -> bool {
        let started = Instant::now();
        let ok = env.submit_share(job.pool_id, job.job_id(), job.extranonce2(), job.ntime, nonce, version, job.version);
        self.metrics.submit_max_us = self.metrics.submit_max_us.max(started.elapsed().as_micros() as u64);
        if ok {
            self.metrics.submit_ok += 1;
        } else {
            self.metrics.submit_fail += 1;
        }
        ok
    }

    fn discard_invalidated_candidates(&mut self) {
        self.pending_candidates.retain(|p| {
            let current = p.job.is_current();
            if !current {
                log!(Warn, TAG, "Block candidate retry stopped: original work epoch invalidated");
            }
            current
        });
    }

    // Retry independently of new ASIC results and the 32-entry seen ring.
    // One due candidate per loop, to leave time for incoming ASIC frames.
    // The existing ResultEnv bool means transport success/processed GBT,
    // NOT a remote Stratum acceptance acknowledgement.
    fn retry_candidate(&mut self, env: &mut impl ResultEnv, now: Instant) {
        if self.pending_candidates.is_empty() { return; }
        self.discard_invalidated_candidates();
        let Some(i) = self.pending_candidates.iter().position(|p| p.retry_at <= now) else { return; };
        let Some(mut pending) = self.pending_candidates.remove(i) else { return; };
        if !pending.job.is_current() { return; }
        if self.submit_verified(env, &pending.job, pending.nonce, pending.version) {
            // Reinstall completion even if ordinary results evicted the old slot.
            let (slot, _, _) = self.seen.observe(pending.job.generation(), pending.key());
            self.seen.complete(slot, true);
            log!(Info, TAG, "Block candidate retry processed by submit path (not necessarily accepted)");
        } else if pending.job.is_current() {
            pending.backoff(Instant::now().max(now));
            self.pending_candidates.push_back(pending);
        }
    }

    /// Handles one response of the chain.
    pub fn handle(&mut self, env: &mut impl ResultEnv, r: TaskResult) {
        if r.is_reg_resp != 0 {
            match r.reg {
                0xb4 => {
                    if let Some(t) = chip_temp(r.data) {
                        log!(Info, TAG, "asic {} temp: {}", r.asic_nr, fixed(t as f64, 3));
                        env.set_chip_temp(r.asic_nr, t);
                    }
                }
                hashrate::REG_NONCE_TOTAL_CNT => hashrate::on_counter(r.asic_nr, r.data),
                hashrate::REG_HW_ERROR_CNT => hashrate::on_errors(r.asic_nr, r.data),
                _ => {}
            }
            return;
        }

        self.metrics.nonces += 1;
        let Some(j) = JOB_TABLES[0].clone_job(r.job_id) else {
            self.metrics.unknown_job += 1;
            return;
        };
        let version = crate::mining::rolled_header_version(j.version, j.version_mask, r.rolled_version);
        let key = ((r.nonce as u64) << 32) | version as u64;
        // A pending verified candidate stays owned by the retry path even
        // after its short recent-nonce entry has been overwritten.
        if self.pending_candidates.iter().any(|p| p.job.generation() == j.generation() && p.key() == key) {
            self.metrics.duplicates += 1;
            self.metrics.duplicate_skipped += 1;
            *DUPLICATES.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            return;
        }
        let (slot, duplicate, complete) = self.seen.observe(j.generation(), key);
        if duplicate {
            self.metrics.duplicates += 1;
            *DUPLICATES.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            if complete {
                self.metrics.duplicate_skipped += 1;
                // No second SHA256d, logging or pool submission for an
                // already processed result. Failed sends can be retried if
                // the ASIC reports this result again.
                return;
            }
        }
        let hash_started = Instant::now();
        let Some(hash) = nonce_hash(
            version,
            &j.prev_block_hash,
            &j.merkle_root,
            j.ntime,
            j.target,
            r.nonce,
        ) else {
            self.metrics.hash_fail += 1;
            log!(Error, TAG, "SHA256d failed; ASIC result could not be verified");
            if !duplicate {
                // A failed hash is not an observed valid result. If it is
                // reported again, count it normally after verification.
                self.seen.buf[slot] = None;
            }
            return;
        };
        self.metrics.hashes += 1;
        self.metrics.hash_us += hash_started.elapsed().as_micros() as u64;
        let diff = hash_difficulty(&hash);
        let candidate = is_block_candidate(&hash, j.target);
        if candidate && !duplicate {
            self.metrics.candidates += 1;
        }
        let pool_str = if j.pool_id != 0 { "Sec" } else { "Pri" };
        let extranonce2 = j.extranonce2();
        let max = env.asic_max_difficulty() as f64;

        // Submit a real network-target candidate even when the pool's
        // advertised share difficulty is greater than its network target.
        let complete = if candidate || diff >= j.pool_diff as f64 {
            let ok = self.submit_verified(env, &j, r.nonce, version);
            if !ok && candidate && j.is_current() {
                self.discard_invalidated_candidates();
                if self.pending_candidates.len() < MAX_PENDING_CANDIDATES {
                    self.pending_candidates.push_back(PendingCandidate::new(j.clone(), r.nonce, version, Instant::now()));
                    log!(Warn, TAG, "Verified block candidate retained for transport retry");
                    // Owned by the retry path, not by repeated ASIC messages.
                    true
                } else {
                    log!(Error, TAG, "Block candidate retry queue full; no existing candidate overwritten");
                    false
                }
            } else {
                ok
            }
        } else {
            self.metrics.below_pool_target += 1;
            true
        };
        self.seen.complete(slot, complete);

        // only nonces >= the ASIC maximum (or the pool difficulty, which can
        // be lower in dual pool mode) are logged
        if candidate || diff >= max || diff >= j.pool_diff as f64 {
            // solo mining: the network difficulty, capped to u32 in the
            // job; shown from the job's bits instead
            let pool_diff = if j.pool_diff == u32::MAX {
                let network = crate::pool::coinbase::network_difficulty(j.target);
                crate::util::suffix::suffix_string(network as u64, 3)
            } else {
                j.pool_diff.to_string()
            };
            log!(
                Info,
                TAG,
                "({pool_str}) Job ID: {:02X} AsicNr: {} Ver: {:08X} Nonce {:08X}; Extranonce2 {} diff {}/{}/{}",
                r.job_id,
                r.asic_nr,
                version,
                r.nonce,
                extranonce2.to_string_lossy(),
                fixed(diff, 1),
                pool_diff,
                env.best_session_diff()
            );
        }

        if !duplicate && diff >= max {
            env.push_share(r.asic_nr);
        }
        if !duplicate {
            env.check_difficulty(j.pool_id, diff, j.target, &hash);
        }
    }

    pub fn run(&mut self, env: &mut impl ResultEnv) -> ! {
        let mut reported = Instant::now();
        loop {
            env.suspend_if_shutdown();
            env.park_if_paused();
            self.retry_candidate(env, Instant::now());
            let rx_started = Instant::now();
            if let Some(r) = env.process_work() {
                self.handle(env, r);
            } else if let Some(delay) = idle_delay(rx_started.elapsed()) {
                // A full UART timeout already yielded. A missing chain or
                // immediate error must also yield to network and idle tasks.
                std::thread::sleep(delay);
            }
            let elapsed = reported.elapsed();
            if elapsed >= METRICS_PERIOD {
                let m = std::mem::take(&mut self.metrics);
                let mean_hash_us = m.hash_us.checked_div(m.hashes).unwrap_or(0);
                log!(Info, c"rzo_results", "window_ms={} nonces={} unknown_job={} duplicates={} skipped={} hashes={} hash_fail={} mean_hash_us={} below_pool_target={} candidates={} submit_ok={} submit_fail={} submit_max_us={}",
                    elapsed.as_millis(), m.nonces, m.unknown_job, m.duplicates, m.duplicate_skipped,
                    m.hashes, m.hash_fail, mean_hash_us, m.below_pool_target, m.candidates,
                    m.submit_ok, m.submit_fail, m.submit_max_us);
                reported = Instant::now();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// C API

pub(crate) mod api {
    use super::*;

    pub fn asic_result_duplicates() -> u64 {
        duplicates()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mining::jobs::test_support::fresh;
    use crate::pool::stratum_v2::session::{ExtendedJob, StandardJob};

    #[derive(Default)]
    struct Fake {
        pool: Option<c_int>,
        slaves: Vec<u8>,
        sent: Vec<(u32, u32)>,
        slave_jobs: Vec<(u8, u8)>,
        next_id: u8,
        temps: Vec<(c_int, f32)>,
        pushed: Vec<c_int>,
        submitted: Vec<(c_int, String, u32, u32)>,
        checked: Vec<(c_int, u32)>,
        fail_submit: bool,
        fail_mask: bool,
        fail_dispatch: bool,
    }

    impl JobEnv for Fake {
        fn suspend_if_shutdown(&mut self) {}
        fn job_interval_ms(&mut self) -> u32 {
            1000
        }
        fn next_pool(&mut self) -> Option<c_int> {
            self.pool
        }
        fn select_asic_diff(&mut self, _pool: c_int, pool_diff: u32) -> u32 {
            pool_diff / 2
        }
        fn set_difficulty_mask(&mut self, _difficulty: u32) -> bool { !self.fail_mask }
        fn send_work(&mut self, extranonce2: u32, job: &Job) -> Option<u8> {
            if self.fail_dispatch { return None; }
            self.next_id = self.next_id.wrapping_add(8);
            if !JOB_TABLES[0].store(job.clone(), self.next_id) {
                return None;
            }
            assert_eq!(JOB_TABLES[0].clone_job(self.next_id).unwrap().generation(), job.generation());
            self.sent.push((extranonce2, job.asic_diff));
            Some(self.next_id)
        }
        fn slave_active(&mut self, slave: u8) -> bool {
            self.slaves.contains(&slave)
        }
        fn send_slave_job(&mut self, slave: u8, job_id: u8, _job: &BmJob) {
            assert!(JOB_TABLES[1 + slave as usize].clone_job(job_id).is_some());
            self.slave_jobs.push((slave, job_id));
        }
    }

    impl ResultEnv for Fake {
        fn suspend_if_shutdown(&mut self) {}
        fn process_work(&mut self) -> Option<TaskResult> {
            None
        }
        fn set_chip_temp(&mut self, asic_nr: c_int, temp: f32) {
            self.temps.push((asic_nr, temp));
        }
        fn asic_max_difficulty(&mut self) -> u32 {
            // every nonce counts in the tests
            0
        }
        fn best_session_diff(&mut self) -> String {
            "1k".into()
        }
        fn push_share(&mut self, asic_nr: c_int) {
            self.pushed.push(asic_nr);
        }
        fn submit_share(
            &mut self,
            pool: c_int,
            job_id: &CStr,
            _extranonce2: &CStr,
            _ntime: u32,
            nonce: u32,
            version_rolled: u32,
            _version: u32,
        ) -> bool {
            let id = job_id.to_string_lossy().into_owned();
            self.submitted.push((pool, id, nonce, version_rolled));
            !self.fail_submit
        }
        fn check_difficulty(&mut self, pool: c_int, _difficulty: f64, nbits: u32, _hash: &[u8; 32]) {
            self.checked.push((pool, nbits));
        }
    }

    fn standard(pool: c_int, job_id: u32, pool_diff: u32) {
        let job = StandardJob {
            job_id,
            version: 0x2000_0000,
            merkle_root: [3; 32],
            prev_hash: [4; 32],
            ntime: 0x66f0_0000,
            nbits: 0x1703_a30c,
        };
        jobs::sv2_standard(pool, &job, false, 0x1fffe000, pool_diff);
    }

    #[test]
    fn a_job_goes_to_the_chain_the_slaves_and_the_tables() {
        let _g = fresh();
        let mut env = Fake {
            pool: Some(1),
            slaves: vec![2],
            ..Default::default()
        };
        let mut task = JobTask::default();
        // no work yet
        assert!(!task.send_next(&mut env));

        let ext = ExtendedJob {
            job_id: 3,
            version: 0,
            prev_hash: [0; 32],
            ntime: 1,
            nbits: 0,
            merkle_path: Vec::new(),
            coinbase_prefix: Vec::new(),
            coinbase_suffix: Vec::new(),
            extranonce_prefix: Vec::new(),
        };
        jobs::sv2_extended(1, ext, false, 4, 0x1fffe000, 1024);
        assert!(task.send_next(&mut env));
        assert!(task.send_next(&mut env));
        assert_eq!(env.sent, [(0, 512), (1, 512)]);
        assert_eq!(env.slave_jobs, [(2, 8), (2, 16)]);
        // the master and the slave table know the jobs, with their extranonce2
        let job = JOB_TABLES[0].clone_job(16).unwrap();
        let slave = JOB_TABLES[3].clone_job(16).unwrap();
        assert_eq!(job.extranonce2(), c"00000001");
        // slave 2, counter 1
        assert_eq!(slave.extranonce2(), c"04000001");
        // no pool manager yet: nothing
        env.pool = None;
        assert!(!task.send_next(&mut env));
    }

    #[test]
    fn failed_mask_or_job_does_not_consume_standard_work_or_send_can_job() {
        let _g = fresh();
        standard(0, 42, 1024);
        let mut env = Fake { pool: Some(0), slaves: vec![2], fail_mask: true, ..Default::default() };
        let mut task = JobTask::default();
        assert!(!task.send_next(&mut env));
        assert!(env.sent.is_empty());
        assert!(env.slave_jobs.is_empty());
        assert!(task.last_send.is_none());
        env.fail_mask = false;
        env.fail_dispatch = true;
        assert!(!task.send_next(&mut env));
        assert!(task.last_send.is_none());
        env.fail_dispatch = false;
        assert!(task.send_next(&mut env));
        assert_eq!(env.sent.len(), 1);
        assert!(task.last_send.is_some());
        assert!(!task.send_next(&mut env));
    }

    #[test]
    fn dispatch_metrics_distinguish_missing_work_and_failed_sends() {
        let _g = fresh();
        let mut task = JobTask::default();
        let mut env = Fake { pool: Some(0), ..Default::default() };
        assert!(!task.send_next(&mut env));
        standard(0, 42, 1024);
        env.fail_mask = true;
        assert!(!task.send_next(&mut env));
        env.fail_mask = false;
        env.fail_dispatch = true;
        assert!(!task.send_next(&mut env));
        env.fail_dispatch = false;
        assert!(task.send_next(&mut env));
        let m = task.metrics;
        assert_eq!((m.attempts, m.no_work, m.obsolete, m.mask_fail, m.dispatch_fail, m.sent), (4, 1, 0, 1, 1, 1));
    }

    #[test]
    fn transport_retry_backoff_resets_after_success_or_no_work() {
        let _g = fresh();
        standard(0, 42, 1024);
        let mut env = Fake { pool: Some(0), fail_mask: true, ..Default::default() };
        let mut task = JobTask::default();
        assert!(!task.send_next(&mut env));
        assert_eq!(task.consecutive_tx_failures, 1);
        env.fail_mask = false;
        env.fail_dispatch = true;
        assert!(!task.send_next(&mut env));
        assert_eq!(task.consecutive_tx_failures, 2);
        env.fail_dispatch = false;
        assert!(task.send_next(&mut env));
        assert_eq!(task.consecutive_tx_failures, 0);
        standard(0, 43, 1024);
        env.fail_dispatch = true;
        assert!(!task.send_next(&mut env));
        assert_eq!(task.consecutive_tx_failures, 1);
        env.pool = None;
        assert!(!task.send_next(&mut env));
        assert_eq!(task.consecutive_tx_failures, 0);
    }

    #[test]
    fn short_idle_waits_yield_but_blocking_reads_do_not_wait_again() {
        assert_eq!(idle_delay(Duration::ZERO), Some(IDLE_BACKOFF));
        assert_eq!(idle_delay(Duration::from_millis(4)), Some(Duration::from_millis(6)));
        assert_eq!(idle_delay(IDLE_BACKOFF), None);
        assert_eq!(idle_delay(Duration::from_secs(1)), None);
    }

    #[test]
    fn result_metrics_distinguish_unknown_duplicate_and_submit_failure() {
        let _g = fresh();
        standard(0, 42, 0);
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        assert!(JobTask::default().send_next(&mut env));
        let mut rt = ResultTask::default();
        rt.handle(&mut env, TaskResult { job_id: 99, ..Default::default() });
        let r = TaskResult { job_id: 8, nonce: 42, ..Default::default() };
        rt.handle(&mut env, r);
        env.fail_submit = false;
        rt.handle(&mut env, r);
        rt.handle(&mut env, r);
        let m = rt.metrics;
        assert_eq!((m.nonces, m.unknown_job, m.duplicates, m.duplicate_skipped, m.hashes, m.hash_fail, m.submit_ok, m.submit_fail), (4, 1, 2, 1, 2, 0, 1, 1));
    }

    #[test]
    fn slave_extranonce2_layout() {
        assert_eq!(slave_extranonce2(0x7f, 0xffff_ffff, 32), 0xffff_ffff);
        assert_eq!(slave_extranonce2(0x81, 2, 32), 0x0200_0002);
        // a 3 and a 2 byte extranonce2 keep the slave ID
        assert_eq!(slave_extranonce2(2, 0xffff_ffff, 24), 0x05_ffff);
        assert_eq!(slave_extranonce2(2, 0x0201, 16), 0x0401);
    }

    #[test]
    fn slaves_and_master_differ_with_a_short_extranonce2() {
        for len in [2, 3, 4, 8] {
            let _g = fresh();
            jobs::v1_set_extranonce(0, Some(b"aabbccdd"), len);
            let notify = crate::pool::stratum_v1::MiningNotify {
                job_id: b"1".to_vec(),
                coinbase_1: b"0100".to_vec(),
                coinbase_2: b"ffff".to_vec(),
                version: 0x2000_0000,
                target: 0x1703_a30c,
                ntime: 0x66f0_0000,
                ..Default::default()
            };
            jobs::v1_notify(0, &notify, false);
            let mut env = Fake {
                pool: Some(0),
                slaves: vec![1, 2],
                ..Default::default()
            };
            // 512: where slave 1 starts with a 2 byte extranonce2
            let mut task = JobTask {
                extranonce2: 0x0200,
                ..Default::default()
            };
            assert!(task.send_next(&mut env));
            let id = env.slave_jobs[0].1;
            let master = JOB_TABLES[0].clone_job(id).unwrap();
            let slave_1 = JOB_TABLES[2].clone_job(id).unwrap();
            let slave_2 = JOB_TABLES[3].clone_job(id).unwrap();
            assert_ne!(master.merkle_root, slave_1.merkle_root, "len {len}");
            assert_ne!(master.merkle_root, slave_2.merkle_root, "len {len}");
            assert_ne!(slave_1.merkle_root, slave_2.merkle_root, "len {len}");
        }
    }

    #[test]
    fn nonce_results_are_checked_submitted_and_deduplicated() {
        let _g = fresh();
        // pool difficulty 0: every nonce is a share
        standard(0, 42, 0);
        let mut env = Fake {
            pool: Some(0),
            ..Default::default()
        };
        let mut jt = JobTask::default();
        assert!(jt.send_next(&mut env));
        let id = env.sent.len() as u8 * 8;

        let mut rt = ResultTask::default();
        let r = TaskResult {
            job_id: id,
            nonce: 0x1234_5678,
            rolled_version: 0x0000_2000,
            ..Default::default()
        };
        let before = duplicates();
        rt.handle(&mut env, r);
        rt.handle(&mut env, r);
        // Only the first successful send is made; statistics count once.
        assert_eq!(env.submitted.len(), 1);
        assert_eq!(env.checked, [(0, 0x1703_a30c)]);
        assert_eq!(env.pushed, [0]);
        assert_eq!(duplicates(), before + 1);
        for (pool, job_id, nonce, version) in &env.submitted {
            assert_eq!(
                (*pool, job_id.as_str(), *nonce, *version),
                (0, "42", 0x1234_5678, 0x2000_2000)
            );
        }

        // unknown job ID: ignored
        rt.handle(
            &mut env,
            TaskResult {
                job_id: 99,
                ..Default::default()
            },
        );
        assert_eq!(env.checked.len(), 1);
    }

    #[test]
    fn register_responses() {
        let _g = fresh();
        let mut env = Fake::default();
        let mut rt = ResultTask::default();
        let reg = |reg, data| TaskResult {
            is_reg_resp: 1,
            reg,
            data,
            asic_nr: 3,
            ..Default::default()
        };
        rt.handle(&mut env, reg(0xb4, 0x8000_0000 | 2100));
        // without the valid bit: ignored
        rt.handle(&mut env, reg(0xb4, 2100));
        assert_eq!(env.temps.len(), 1);
        assert!((env.temps[0].1 - 60.304).abs() < 0.01);
        assert_eq!(chip_temp(2100), None);
    }

    #[test]
    fn seen_ring_forgets_after_32() {
        let mut s = Seen::default();
        let (i, seen, done) = s.observe(1, 1);
        assert!(!seen && !done);
        s.complete(i, true);
        assert_eq!(s.observe(1, 1), (i, true, true));
        for k in 2..=33 {
            assert!(!s.observe(1, k).1);
        }
        assert!(!s.observe(1, 1).1);
        assert!(s.observe(1, 33).1);
    }

    #[test]
    fn repeated_nonce_on_new_job_with_reused_wire_id_is_not_duplicate() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), ..Default::default() };
        standard(0, 42, 0);
        assert!(JobTask::default().send_next(&mut env));
        let mut rt = ResultTask::default();
        let r = TaskResult { job_id: 8, nonce: 42, ..Default::default() };
        rt.handle(&mut env, r);
        let next = StandardJob {
            job_id: 43,
            version: 0x2000_0000,
            merkle_root: [7; 32],
            prev_hash: [4; 32],
            ntime: 0x66f0_0000,
            nbits: 0x1703_a30c,
        };
        let old = JOB_TABLES[0].clone_job(8).unwrap();
        jobs::sv2_standard(0, &next, false, 0x1fffe000, 0);
        env.next_id = 0;
        assert!(JobTask::default().send_next(&mut env));
        let new = JOB_TABLES[0].clone_job(8).unwrap();
        assert_ne!(old.generation(), new.generation());
        assert_ne!(old.merkle_root, new.merkle_root);
        rt.handle(&mut env, r);
        assert_eq!(env.submitted.len(), 2);
        assert_eq!(env.submitted[0].1, "42");
        assert_eq!(env.submitted[1].1, "43");
        assert_eq!(env.pushed.len(), 2);
    }

    #[test]
    fn failed_submit_can_retry_without_double_counting() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        standard(0, 42, 0);
        assert!(JobTask::default().send_next(&mut env));
        let mut rt = ResultTask::default();
        let r = TaskResult { job_id: 8, nonce: 42, ..Default::default() };
        rt.handle(&mut env, r);
        env.fail_submit = false;
        rt.handle(&mut env, r);
        rt.handle(&mut env, r);
        assert_eq!(env.submitted.len(), 2);
        assert_eq!(env.checked.len(), 1);
        assert_eq!(env.pushed.len(), 1);
        assert!(rt.pending_candidates.is_empty());
    }

    #[test]
    fn same_nonce_with_different_version_is_distinct() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), ..Default::default() };
        standard(0, 42, 0);
        assert!(JobTask::default().send_next(&mut env));
        let mut rt = ResultTask::default();
        let mut r = TaskResult { job_id: 8, nonce: 42, ..Default::default() };
        rt.handle(&mut env, r);
        r.rolled_version = 0x2000;
        rt.handle(&mut env, r);
        assert_eq!(env.submitted.len(), 2);
        assert_eq!(env.pushed.len(), 2);
    }

    #[test]
    fn result_uses_replacement_version_bits() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), ..Default::default() };
        let job = StandardJob {
            job_id: 45, version: 0x2000_6001, merkle_root: [3; 32],
            prev_hash: [4; 32], ntime: 1, nbits: 0x1703_a30c,
        };
        jobs::sv2_standard(0, &job, false, 0x6000, 0);
        assert!(JobTask::default().send_next(&mut env));
        ResultTask::default().handle(&mut env, TaskResult {
            job_id: 8, nonce: 42, rolled_version: 0x2000, ..Default::default()
        });
        assert_eq!(env.submitted, [(0, "45".to_owned(), 42, 0x2000_2001)]);
    }

    #[test]
    fn block_candidate_bypasses_high_pool_difficulty() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), ..Default::default() };
        let root = [
            0x3b, 0xa3, 0xed, 0xfd, 0x7a, 0x7b, 0x12, 0xb2,
            0x7a, 0xc7, 0x2c, 0x3e, 0x67, 0x76, 0x8f, 0x61,
            0x7f, 0xc8, 0x1b, 0xc3, 0x88, 0x8a, 0x51, 0x32,
            0x3a, 0x9f, 0xb8, 0xaa, 0x4b, 0x1e, 0x5e, 0x4a,
        ];
        let job = StandardJob {
            job_id: 44, version: 1, merkle_root: root, prev_hash: [0; 32],
            ntime: 0x495fab29, nbits: 0x1d00ffff,
        };
        jobs::sv2_standard(0, &job, false, 0, u32::MAX);
        assert!(JobTask::default().send_next(&mut env));
        let mut rt = ResultTask::default();
        let r = TaskResult { job_id: 8, nonce: 0x7c2bac1d, ..Default::default() };
        rt.handle(&mut env, r);
        rt.handle(&mut env, r);
        rt.handle(&mut env, TaskResult { nonce: r.nonce + 1, ..r });
        assert_eq!(env.submitted, [(0, "44".to_owned(), r.nonce, 1)]);
        assert_eq!(env.checked.len(), 2);
    }

    fn candidate_fixture(env: &mut Fake) -> TaskResult {
        let root = [
            0x3b, 0xa3, 0xed, 0xfd, 0x7a, 0x7b, 0x12, 0xb2,
            0x7a, 0xc7, 0x2c, 0x3e, 0x67, 0x76, 0x8f, 0x61,
            0x7f, 0xc8, 0x1b, 0xc3, 0x88, 0x8a, 0x51, 0x32,
            0x3a, 0x9f, 0xb8, 0xaa, 0x4b, 0x1e, 0x5e, 0x4a,
        ];
        let job = StandardJob {
            job_id: 44, version: 1, merkle_root: root, prev_hash: [0; 32],
            ntime: 0x495fab29, nbits: 0x1d00ffff,
        };
        jobs::sv2_standard(0, &job, false, 0, u32::MAX);
        assert!(JobTask::default().send_next(env));
        TaskResult { job_id: 8, nonce: 0x7c2bac1d, ..Default::default() }
    }

    #[test]
    fn rzo_candidate_retries_without_asic_replay() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        let r = candidate_fixture(&mut env);
        let mut rt = ResultTask::default();
        rt.handle(&mut env, r);
        assert_eq!(rt.pending_candidates.len(), 1);
        let due = rt.pending_candidates[0].retry_at;
        rt.retry_candidate(&mut env, due - Duration::from_millis(1));
        assert_eq!(env.submitted.len(), 1);
        env.fail_submit = false;
        rt.retry_candidate(&mut env, due);
        assert!(rt.pending_candidates.is_empty());
        rt.handle(&mut env, r);
        assert_eq!(env.submitted.len(), 2);
        assert_eq!(env.submitted[0], (0, "44".to_owned(), r.nonce, 1));
        assert_eq!(env.submitted[0], env.submitted[1]);
        assert_eq!(env.checked.len(), 1);
        assert_eq!(env.pushed.len(), 1);
        assert_eq!(rt.metrics.hashes, 1);
    }

    #[test]
    fn rzo_candidate_retry_survives_seen_ring_and_wire_id_reuse() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        let r = candidate_fixture(&mut env);
        let mut rt = ResultTask::default();
        rt.handle(&mut env, r);
        for nonce in 0..64 {
            rt.handle(&mut env, TaskResult { nonce, ..r });
        }
        rt.handle(&mut env, r);
        assert_eq!(env.submitted.len(), 1);
        standard(0, 42, 0);
        assert!(JobTask::default().send_next(&mut Fake { pool: Some(0), ..Default::default() }));
        assert_eq!(JOB_TABLES[0].clone_job(8).unwrap().job_id(), c"42");
        env.fail_submit = false;
        let due = rt.pending_candidates[0].retry_at;
        rt.retry_candidate(&mut env, due);
        assert_eq!(env.submitted.len(), 2);
        assert_eq!(env.submitted[0], env.submitted[1]);
        assert!(rt.pending_candidates.is_empty());
    }

    #[test]
    fn rzo_candidate_retry_does_not_cross_invalidated_epoch() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        let r = candidate_fixture(&mut env);
        let mut rt = ResultTask::default();
        rt.handle(&mut env, r);
        let due = rt.pending_candidates[0].retry_at;
        jobs::invalidate(0);
        env.fail_submit = false;
        rt.retry_candidate(&mut env, due);
        assert!(rt.pending_candidates.is_empty());
        assert_eq!(env.submitted.len(), 1);
    }

    #[test]
    fn rzo_candidate_retry_backoff_is_bounded_and_no_rehash() {
        let _g = fresh();
        let mut env = Fake { pool: Some(0), fail_submit: true, ..Default::default() };
        let r = candidate_fixture(&mut env);
        let mut rt = ResultTask::default();
        rt.handle(&mut env, r);
        for _ in 0..10 {
            let due = rt.pending_candidates[0].retry_at;
            rt.retry_candidate(&mut env, due);
            assert!(rt.pending_candidates[0].retry_at > due);
            assert!(rt.pending_candidates[0].delay <= Duration::from_secs(1));
        }
        assert_eq!(rt.pending_candidates[0].delay, Duration::from_secs(1));
        assert_eq!(env.submitted.len(), 11);
        assert_eq!(rt.metrics.hashes, 1);
        assert_eq!(env.checked.len(), 1);
        assert_eq!(env.pushed.len(), 1);
    }

    #[test]
    fn trigger_wakes_the_wait() {
        let _g = fresh();
        trigger();
        assert!(wait(Instant::now() + Duration::from_secs(5)));
        assert!(!wait(Instant::now() + Duration::from_millis(5)));
    }
}

#[cfg(test)]
mod rzo_schedule_tests {
    use super::*;

    #[test]
    fn early_success_resets_the_period() {
        let t = Instant::now();
        let period = Duration::from_millis(500);
        let previous = t + period;
        let sent = t + Duration::from_millis(490);
        assert_eq!(next_deadline(previous, sent, period, false, Some(sent)), sent + period);
    }

    #[test]
    fn failed_early_trigger_keeps_periodic_retry() {
        let t = Instant::now();
        let period = Duration::from_millis(500);
        let previous = t + period;
        assert_eq!(next_deadline(previous, t, period, false, None), previous);
        assert_eq!(next_deadline(previous, previous, period, false, None), previous + period);
        assert_eq!(next_deadline(previous, t, period * 2, true, None), t + period * 2);
    }

    #[test]
    fn transport_retry_is_fast_and_bounded_by_normal_period() {
        let period = Duration::from_millis(500);
        for (failures, delay) in [(1, 10), (2, 20), (3, 40), (4, 80), (5, 160), (6, 320), (7, 500), (u32::MAX, 500)] {
            assert_eq!(dispatch_retry_delay(period, failures), Duration::from_millis(delay));
        }
        assert_eq!(dispatch_retry_delay(Duration::from_millis(5), 1), Duration::from_millis(5));
    }

    #[test]
    fn slow_dispatch_does_not_accumulate_old_deadlines() {
        let t = Instant::now();
        let period = Duration::from_millis(500);
        let now = t + period * 3;
        assert_eq!(next_deadline(t + period, now, period, false, Some(t)), now);
    }
}
