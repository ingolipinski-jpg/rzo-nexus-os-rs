//! Stratum v2 session state (port of the message handling in
//! `main/stratum/stratum_task_v2.cpp`): channel setup checks, pending jobs
//! waiting for their prevhash, the extranonce prefix in force per job, the
//! target, share submission. The connection loop (`connection.rs`) feeds
//! received frames in; the pool manager turns the resulting [`Event`]s into
//! calls to the statistics and the job pipeline (`pool/dispatch.rs`).
//!
//! Behaviour notes:
//! * an extended channel's `extranonce_size` (a u16 from the pool) must be
//!   at least the [`MIN_EXTRANONCE_SIZE`] the channel asked for and at most
//!   32: fewer bytes repeat the extranonce2 counter and cut off the CAN
//!   slave ID in its top bits, more does not fit the submit,
//! * share submissions must match the negotiated channel type and extranonce
//!   size; malformed hex is rejected before serializing a frame.

use std::collections::VecDeque;

use super::protocol as p;
use crate::log::log;

pub const PENDING_JOBS: usize = 8;
pub(super) const OPEN_REQUEST_ID: u32 = 1;
const MSG_SETUP_CONNECTION_SUCCESS: u8 = 0x01;
const MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS: u8 = 0x11;
const MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS: u8 = 0x14;
const MSG_NEW_MINING_JOB: u8 = 0x15;
const MSG_NEW_EXTENDED_MINING_JOB: u8 = 0x1f;
const MSG_SUBMIT_SHARES_SUCCESS: u8 = 0x1c;
const MSG_SUBMIT_SHARES_ERROR: u8 = 0x1d;
const MSG_SET_EXTRANONCE_PREFIX: u8 = 0x19;
const MSG_SET_NEW_PREV_HASH: u8 = 0x20;
const MSG_SET_TARGET: u8 = 0x21;
const MSG_SET_GROUP_CHANNEL: u8 = 0x25;
const MSG_CLOSE_CHANNEL: u8 = 0x18;
const SETUP_SUCCESS_REQUIRES_FIXED_VERSION: u32 = 1 << 0;
/// The extranonce size an extended channel asks for (spec 5.3.4: the least
/// the miner needs; a pool that cannot give it refuses the channel with
/// `min-extranonce-size-too-large`).
pub const MIN_EXTRANONCE_SIZE: u16 = 6;
/// Accepted extended channel extranonce sizes (B0_32 in the submit).
pub const EXTRANONCE_SIZE: core::ops::RangeInclusive<u16> = MIN_EXTRANONCE_SIZE..=32;
/// The C++ code capped a suspicious accepted count to this.
const MAX_ACCEPTED_PER_MESSAGE: u32 = 1000;

const TAG: &core::ffi::CStr = c"stratum_v2";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrevHash {
    pub hash: [u8; 32],
    pub ntime: u32,
    pub nbits: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandardJob {
    pub job_id: u32,
    pub version: u32,
    pub merkle_root: [u8; 32],
    pub prev_hash: [u8; 32],
    pub ntime: u32,
    pub nbits: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtendedJob {
    pub job_id: u32,
    pub version: u32,
    pub prev_hash: [u8; 32],
    /// min_ntime, 0 for a future job until its prevhash arrives
    pub ntime: u32,
    pub nbits: u32,
    pub merkle_path: Vec<[u8; 32]>,
    pub coinbase_prefix: Vec<u8>,
    pub coinbase_suffix: Vec<u8>,
    /// The prefix in force when the job arrived (spec 5.3.10: a change
    /// applies to jobs sent after it).
    pub extranonce_prefix: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// nbits of a new prevhash
    NetworkDifficulty(u32),
    /// pool difficulty of the opened channel
    PoolDifficulty(u32),
    /// pool difficulty from SetTarget
    SetTarget(u32),
    StandardJob {
        job: StandardJob,
        pool_difficulty: u32,
        clean: bool,
    },
    ExtendedJob {
        job: ExtendedJob,
        extranonce_size: u8,
        pool_difficulty: u32,
        clean: bool,
    },
    SharesAccepted(u32),
    ShareRejected(Vec<u8>),
    /// The connection is unusable (e.g. the pool forbids version rolling).
    SetupFailed,
    /// A prevhash arrived that none of the waiting jobs is for: the work for
    /// the old block is void, and there is none for the new block until the
    /// pool sends a job.
    Invalidate,
    /// A prevhash arrived: the pool sends valid work.
    ValidNotify,
}

pub struct Session {
    extended: bool,
    channel_id: u32,
    group_channel_id: u32,
    channel_open: bool,
    sequence_number: u32,
    target: [u8; 32],
    prev: Option<PrevHash>,
    extranonce_prefix: Vec<u8>,
    extranonce_size: u8,
    pending_standard: [Option<(u32, u32, [u8; 32])>; PENDING_JOBS],
    pending_extended: [Option<ExtendedJob>; PENDING_JOBS],
    /// A new block has started (SetNewPrevHash) and no job has gone out for
    /// it yet: the next job emitted drops the old block's jobs.
    clean_pending: bool,
    pub(crate) events: VecDeque<Event>,
}

impl Session {
    pub fn new(extended: bool) -> Self {
        Self {
            extended,
            channel_id: 0,
            group_channel_id: 0,
            channel_open: false,
            sequence_number: 0,
            target: [0; 32],
            prev: None,
            extranonce_prefix: Vec::new(),
            extranonce_size: 0,
            pending_standard: Default::default(),
            pending_extended: Default::default(),
            clean_pending: false,
            events: VecDeque::new(),
        }
    }

    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    fn pool_difficulty(&self) -> u32 {
        p::target_to_pdiff(&self.target)
    }

    /// The answer to SetupConnection.
    pub fn setup_success(&mut self, msg_type: u8, payload: &[u8]) -> bool {
        if msg_type != MSG_SETUP_CONNECTION_SUCCESS {
            log!(
                Error,
                TAG,
                "SetupConnection rejected by pool (msg_type=0x{msg_type:02x})"
            );
            return false;
        }
        let Some((version, flags)) = p::setup_connection_success(payload) else {
            log!(Error, TAG, "Failed to parse SetupConnectionSuccess");
            return false;
        };
        if version != 2 {
            log!(Error, TAG, "Unexpected SV2 version {version}");
            return false;
        }
        if flags & SETUP_SUCCESS_REQUIRES_FIXED_VERSION != 0 {
            log!(
                Error,
                TAG,
                "Pool requires a fixed block version, but the ASICs always roll version bits (flags=0x{flags:08x})"
            );
            return false;
        }
        log!(
            Info,
            TAG,
            "Pool accepted connection: SV2 version={version}, flags=0x{flags:08x}"
        );
        true
    }

    /// The answer to OpenStandard/ExtendedMiningChannel.
    pub fn open_channel_success(&mut self, msg_type: u8, payload: &[u8]) -> bool {
        let expected = if self.extended {
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
        } else {
            MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
        };
        if msg_type != expected {
            log!(Error, TAG, "OpenChannel rejected by pool (msg_type=0x{msg_type:02x}, expected=0x{expected:02x})");
            return false;
        }
        let Some(s) = p::open_channel_success(payload, self.extended) else {
            log!(Error, TAG, "Failed to parse OpenChannelSuccess");
            return false;
        };
        if s.request_id != OPEN_REQUEST_ID || s.channel_id == s.group_channel_id {
            log!(Error, TAG, "Invalid OpenChannelSuccess request or group ID");
            return false;
        }
        if self.extended {
            if !EXTRANONCE_SIZE.contains(&s.extranonce_size) {
                log!(
                    Error,
                    TAG,
                    "Pool assigned an unusable extranonce_size {} ({}..={})",
                    s.extranonce_size,
                    EXTRANONCE_SIZE.start(),
                    EXTRANONCE_SIZE.end()
                );
                return false;
            }
            self.extranonce_size = s.extranonce_size as u8;
            self.extranonce_prefix = s.extranonce_prefix.to_vec();
            log!(
                Info,
                TAG,
                "Extended channel: extranonce_size={}, prefix_len={}, prefix={}",
                s.extranonce_size,
                s.extranonce_prefix.len(),
                hex(s.extranonce_prefix)
            );
        }
        self.channel_id = s.channel_id;
        self.group_channel_id = s.group_channel_id;
        self.channel_open = true;
        self.target = s.target;
        let pdiff = self.pool_difficulty();
        log!(
            Info,
            TAG,
            "Mining channel opened: channel_id={}, type={}, difficulty={pdiff}",
            s.channel_id,
            if self.extended {
                "extended"
            } else {
                "standard"
            }
        );
        self.events.push_back(Event::PoolDifficulty(pdiff));
        true
    }

    /// Group broadcasts are permitted only for messages that support them.
    fn accepts_channel(&self, id: u32, group_allowed: bool) -> bool {
        self.channel_open
            && (id == self.channel_id || (group_allowed && id == self.group_channel_id))
    }

    /// A frame from the main loop.
    pub fn handle(&mut self, msg_type: u8, payload: &[u8]) {
        match msg_type {
            MSG_SET_GROUP_CHANNEL => self.set_group_channel(payload),
            MSG_CLOSE_CHANNEL => self.close_channel(payload),
            MSG_NEW_MINING_JOB => self.new_mining_job(payload),
            MSG_NEW_EXTENDED_MINING_JOB => self.new_extended_job(payload),
            MSG_SET_EXTRANONCE_PREFIX => self.set_extranonce_prefix(payload),
            MSG_SET_NEW_PREV_HASH => self.set_new_prev_hash(payload),
            MSG_SET_TARGET => self.set_target(payload),
            MSG_SUBMIT_SHARES_SUCCESS => self.submit_success(payload),
            MSG_SUBMIT_SHARES_ERROR => self.submit_error(payload),
            _ => log!(
                Warn,
                TAG,
                "Unknown SV2 message type: 0x{msg_type:02x} (len={})",
                payload.len()
            ),
        }
    }

    /// The first job emitted after a SetNewPrevHash goes out with `clean`:
    /// it starts a new block, so the older jobs are dropped. That is the job
    /// the prevhash activates or, if it activates none, the next current job
    /// from the pool. A further job for the same block keeps the older ones,
    /// the pool still accepts their shares.
    fn emit_standard(&mut self, job: StandardJob) {
        let clean = core::mem::take(&mut self.clean_pending);
        let pool_difficulty = self.pool_difficulty();
        self.events.push_back(Event::StandardJob {
            job,
            pool_difficulty,
            clean,
        });
    }

    fn emit_extended(&mut self, job: ExtendedJob) {
        let clean = core::mem::take(&mut self.clean_pending);
        let pool_difficulty = self.pool_difficulty();
        let extranonce_size = self.extranonce_size;
        self.events.push_back(Event::ExtendedJob {
            job,
            extranonce_size,
            pool_difficulty,
            clean,
        });
    }

    fn new_mining_job(&mut self, payload: &[u8]) {
        // A standard job has no coinbase to verify: not on an extended channel.
        if self.extended {
            log!(Warn, TAG, "Ignoring NewMiningJob on an extended channel");
            return;
        }
        let Some(j) = p::new_mining_job(payload) else {
            log!(Error, TAG, "Failed to parse NewMiningJob");
            return;
        };
        if !self.accepts_channel(j.channel_id, false) {
            return;
        }
        log!(
            Info,
            TAG,
            "New mining job: id={}, version={:08x}, future={}",
            j.job_id,
            j.version,
            if j.min_ntime.is_some() { "no" } else { "yes" }
        );
        match (j.min_ntime, &self.prev) {
            (Some(ntime), Some(prev)) => {
                let job = StandardJob {
                    job_id: j.job_id,
                    version: j.version,
                    merkle_root: j.merkle_root,
                    prev_hash: prev.hash,
                    ntime,
                    nbits: prev.nbits,
                };
                self.emit_standard(job);
            }
            _ => {
                self.pending_standard[j.job_id as usize % PENDING_JOBS] =
                    Some((j.job_id, j.version, j.merkle_root));
            }
        }
    }

    fn new_extended_job(&mut self, payload: &[u8]) {
        if !self.extended {
            return; // standard-only connection requested standard jobs
        }
        let Ok(j) = p::new_extended_mining_job(payload) else {
            log!(Error, TAG, "Failed to parse NewExtendedMiningJob");
            return;
        };
        if !self.accepts_channel(j.channel_id, true) {
            return;
        }
        log!(
            Info,
            TAG,
            "New extended mining job: id={}, version={:08x}, merkle_branches={}",
            j.job_id,
            j.version,
            j.merkle_path.len()
        );
        // Spec 5.3.16: without version_rolling_allowed the version must be
        // used as sent; the ASICs roll it regardless, so every share would be
        // invalid. Drop the connection instead of silently mining nothing.
        if !j.version_rolling_allowed {
            log!(
                Error,
                TAG,
                "Dropping extended job {}: pool does not allow version rolling",
                j.job_id
            );
            self.events.push_back(Event::SetupFailed);
            return;
        }
        let mut job = ExtendedJob {
            job_id: j.job_id,
            version: j.version,
            prev_hash: [0; 32],
            ntime: j.min_ntime.unwrap_or(0),
            nbits: 0,
            merkle_path: j.merkle_path,
            coinbase_prefix: j.coinbase_prefix.to_vec(),
            coinbase_suffix: j.coinbase_suffix.to_vec(),
            extranonce_prefix: self.extranonce_prefix.clone(),
        };
        // Like the C++ code, a job counts as current if it has a non-zero
        // min_ntime.
        match (&self.prev, job.ntime > 0) {
            (Some(prev), true) => {
                job.prev_hash = prev.hash;
                job.nbits = prev.nbits;
                self.emit_extended(job);
            }
            _ => {
                let slot = job.job_id as usize % PENDING_JOBS;
                self.pending_extended[slot] = Some(job);
            }
        }
    }

    fn set_extranonce_prefix(&mut self, payload: &[u8]) {
        let Some((channel_id, prefix)) = p::set_extranonce_prefix(payload) else {
            log!(Error, TAG, "Failed to parse SetExtranoncePrefix");
            return;
        };
        if !self.accepts_channel(channel_id, false) {
            return;
        }
        let old = if self.extranonce_prefix.is_empty() {
            "(none)".into()
        } else {
            hex(&self.extranonce_prefix)
        };
        let new = if prefix.is_empty() {
            "(empty)".into()
        } else {
            hex(prefix)
        };
        // Jobs already received keep their prefix; only later jobs use the new one.
        log!(Info, TAG, "SetExtranoncePrefix: {old} -> {new} (channel {channel_id}, applies to jobs from here on)");
        self.extranonce_prefix = prefix.to_vec();
    }

    fn set_new_prev_hash(&mut self, payload: &[u8]) {
        let Some((channel_id, job_id, hash, ntime, nbits)) = p::set_new_prev_hash(payload) else {
            log!(Error, TAG, "Failed to parse SetNewPrevHash");
            return;
        };
        if !self.accepts_channel(channel_id, true) {
            return;
        }
        log!(
            Info,
            TAG,
            "New prev_hash: job_id={job_id}, ntime={ntime}, nbits={nbits:08x}"
        );
        self.events.push_back(Event::NetworkDifficulty(nbits));
        self.prev = Some(PrevHash { hash, ntime, nbits });
        let slot = job_id as usize % PENDING_JOBS;
        // the first job emitted for the new block drops the old block's jobs,
        // also when it is not one of the jobs activated here
        self.clean_pending = true;

        // Spec 5.3.17: only the job the prevhash names is valid, all other
        // queued jobs are invalid (also when the prev hash repeats).

        // Standard channel: the job this prevhash is for; the others waiting
        // are dropped.
        let standard = |(id, version, merkle_root): (u32, u32, [u8; 32])| StandardJob {
            job_id: id,
            version,
            merkle_root,
            prev_hash: hash,
            ntime,
            nbits,
        };
        if let Some(pending) = self.pending_standard[slot].filter(|&(id, _, _)| id == job_id) {
            self.emit_standard(standard(pending));
        }
        self.pending_standard = Default::default();

        // Extended channel: the same.
        let activate = |mut job: ExtendedJob| {
            job.prev_hash = hash;
            job.ntime = ntime;
            job.nbits = nbits;
            job
        };
        if self.pending_extended[slot]
            .as_ref()
            .is_some_and(|j| j.job_id == job_id)
        {
            let job = self.pending_extended[slot].take().unwrap();
            self.emit_extended(activate(job));
        }
        self.pending_extended = Default::default();

        // No job went out for the new prev hash (the server must not name a
        // job it has not sent, but a slot may have been overwritten or the
        // job failed to parse): the queued work is invalid, so the miner has
        // none until the pool sends the next job.
        if self.clean_pending {
            log!(
                Warn,
                TAG,
                "No job is waiting for prev_hash job_id={job_id}: no work until the pool sends one"
            );
            self.events.push_back(Event::Invalidate);
        }

        self.events.push_back(Event::ValidNotify);
    }

    fn set_target(&mut self, payload: &[u8]) {
        let Some((channel_id, target)) = p::set_target(payload) else {
            log!(Error, TAG, "Failed to parse SetTarget");
            return;
        };
        if !self.accepts_channel(channel_id, true) {
            return;
        }
        self.target = target;
        let pdiff = self.pool_difficulty();
        log!(Info, TAG, "Set pool difficulty: {pdiff}");
        self.events.push_back(Event::SetTarget(pdiff));
    }

    fn submit_success(&mut self, payload: &[u8]) {
        let Some((channel_id, mut accepted)) = p::submit_shares_success(payload) else {
            return;
        };
        if !self.accepts_channel(channel_id, false) {
            return;
        }
        if accepted > MAX_ACCEPTED_PER_MESSAGE {
            log!(
                Warn,
                TAG,
                "Suspicious accepted_count {accepted}, capping to {MAX_ACCEPTED_PER_MESSAGE}"
            );
            accepted = MAX_ACCEPTED_PER_MESSAGE;
        }
        self.events.push_back(Event::SharesAccepted(accepted));
    }

    fn submit_error(&mut self, payload: &[u8]) {
        if let Some((channel_id, _seq, code)) = p::submit_shares_error(payload) {
            if !self.accepts_channel(channel_id, false) {
                return;
            }
            // The C++ code read the code into a 64-byte buffer.
            let code = &code[..code.len().min(63)];
            log!(
                Warn,
                TAG,
                "Share rejected: {}",
                String::from_utf8_lossy(code)
            );
            self.events.push_back(Event::ShareRejected(code.to_vec()));
        }
    }

    // SetGroupChannel: group_channel_id, SEQ0_64K[U32] (u16 count).
    fn set_group_channel(&mut self, payload: &[u8]) {
        if !self.channel_open || !self.extended || payload.len() < 6 {
            return;
        }
        let group = u32::from_le_bytes(payload[..4].try_into().unwrap());
        let count = u16::from_le_bytes(payload[4..6].try_into().unwrap()) as usize;
        if payload.len() != 6 + count * 4 || group == self.channel_id {
            return;
        }
        let own = self.channel_id.to_le_bytes();
        if payload[6..].chunks_exact(4).any(|c| c == &own[..]) {
            self.group_channel_id = group;
        }
    }

    fn close_channel(&mut self, payload: &[u8]) {
        if payload.len() < 5 || payload.len() != 5 + payload[4] as usize {
            return;
        }
        let id = u32::from_le_bytes(payload[..4].try_into().unwrap());
        if self.accepts_channel(id, true) {
            self.channel_open = false;
            self.events.push_back(Event::Invalidate);
            self.events.push_back(Event::SetupFailed); // existing reconnect path
        }
    }

    /// The SubmitShares frame for a share; None if it cannot be built.
    /// Only valid frames consume a sequence number.
    ///
    /// `job_id` is the decimal job ID string of the bm_job, `extranonce2_hex`
    /// its extranonce2 (empty for standard jobs).
    pub fn submit(
        &mut self,
        job_id: &[u8],
        extranonce2_hex: &[u8],
        ntime: u32,
        nonce: u32,
        version: u32,
    ) -> Option<Vec<u8>> {
        if !self.channel_open {
            return None;
        }
        let job_id = parse_job_id(job_id)?;
        let mut en2 = [0u8; 32];
        let size = self.extranonce_size as usize;
        if self.extended {
            if size > en2.len() || size == 0 || extranonce2_hex.len() != size * 2
                || !extranonce2_hex.iter().all(u8::is_ascii_hexdigit)
            {
                return None;
            }
            crate::util::cutil::hex2bin(extranonce2_hex, &mut en2[..size]);
        } else if !extranonce2_hex.is_empty() {
            return None;
        }
        let seq = self.sequence_number;
        self.sequence_number = seq.wrapping_add(1);
        Some(if self.extended {
            p::submit_shares_extended(self.channel_id, seq, job_id, nonce, ntime, version, &en2[..size])
        } else {
            p::submit_shares_standard(self.channel_id, seq, job_id, nonce, ntime, version)
        })
    }
}

/// Job IDs are our own decimal u32 strings, never partially parsed.
fn parse_job_id(s: &[u8]) -> Option<u32> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(s).ok()?.parse().ok()
}

fn hex(b: &[u8]) -> String {
    crate::util::cutil::to_hex(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(s: &mut Session) -> Vec<Event> {
        std::iter::from_fn(|| s.next_event()).collect()
    }

    fn open_extended(size: u16, prefix: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend(1u32.to_le_bytes());
        m.extend(7u32.to_le_bytes()); // channel id
        let mut target = [0u8; 32];
        target[27] = 0x01; // difficulty > 1
        m.extend(target);
        m.extend(size.to_le_bytes());
        m.push(prefix.len() as u8);
        m.extend(prefix);
        m.extend(0u32.to_le_bytes());
        m
    }

    fn ext_job(job_id: u32, min_ntime: Option<u32>, rolling: bool) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend(7u32.to_le_bytes());
        m.extend(job_id.to_le_bytes());
        match min_ntime {
            Some(t) => {
                m.push(1);
                m.extend(t.to_le_bytes());
            }
            None => m.push(0),
        }
        m.extend(0x2000_0000u32.to_le_bytes());
        m.push(rolling as u8);
        m.push(1); // one merkle branch
        m.extend([0xab; 32]);
        m.extend(3u16.to_le_bytes());
        m.extend([1, 2, 3]);
        m.extend(2u16.to_le_bytes());
        m.extend([4, 5]);
        m
    }

    fn prev_hash(job_id: u32, ntime: u32) -> Vec<u8> {
        prev_hash_of(job_id, ntime, 0xcd)
    }

    /// A SetNewPrevHash for the block whose hash is 32 times `hash`.
    fn prev_hash_of(job_id: u32, ntime: u32, hash: u8) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend(7u32.to_le_bytes());
        m.extend(job_id.to_le_bytes());
        m.extend([hash; 32]);
        m.extend(ntime.to_le_bytes());
        m.extend(0x1703_4219u32.to_le_bytes());
        m
    }

    fn prefix_msg(prefix: &[u8]) -> Vec<u8> {
        let mut m = 7u32.to_le_bytes().to_vec();
        m.push(prefix.len() as u8);
        m.extend(prefix);
        m
    }

    #[test]
    fn extranonce_size_is_checked() {
        // below the requested size the extranonce2 counter repeats and the
        // CAN slave ID is cut off
        for size in [0u16, 1, 3, MIN_EXTRANONCE_SIZE - 1, 33, 255, 256, 1000] {
            let mut s = Session::new(true);
            assert!(
                !s.open_channel_success(
                    MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                    &open_extended(size, b"")
                ),
                "{size}"
            );
        }
        let mut s = Session::new(true);
        assert!(s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"\x01\x02")
        ));
        assert!(matches!(events(&mut s)[..], [Event::PoolDifficulty(_)]));
        assert!(!s.open_channel_success(
            MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"")
        ));
    }

    #[test]
    fn future_jobs_wait_for_their_prevhash() {
        let mut s = Session::new(true);
        s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"\xaa"),
        );
        events(&mut s);

        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(1, None, true));
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(2, None, true));
        assert!(events(&mut s).is_empty());

        // Spec 5.3.17: the prevhash activates only the job it names; the
        // other waiting job is invalid and dropped.
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(2, 1000));
        let ev = events(&mut s);
        let ids: Vec<(u32, bool)> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ExtendedJob {
                    job,
                    extranonce_size: 8,
                    clean,
                    ..
                } => {
                    assert_eq!(
                        (job.ntime, job.nbits, job.prev_hash),
                        (1000, 0x1703_4219, [0xcd; 32])
                    );
                    Some((job.job_id, *clean))
                }
                _ => None,
            })
            .collect();
        assert_eq!(ids, [(2, true)]);
        assert!(!ev.contains(&Event::Invalidate));
        assert!(matches!(
            ev.first(),
            Some(Event::NetworkDifficulty(0x1703_4219))
        ));
        assert!(matches!(ev.last(), Some(Event::ValidNotify)));

        // A current job after that is delivered right away and keeps the
        // jobs of the same block (the pool still accepts their shares).
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(3, Some(1001), true));
        assert!(matches!(
            &events(&mut s)[..],
            [Event::ExtendedJob { job, clean: false, .. }] if job.ntime == 1001
        ));

        // A later prevhash only activates its own job.
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(4, None, true));
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(5, None, true));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(5, 1002));
        let ids: Vec<(u32, bool)> = events(&mut s)
            .iter()
            .filter_map(|e| {
                if let Event::ExtendedJob { job, clean, .. } = e {
                    Some((job.job_id, *clean))
                } else {
                    None
                }
            })
            .collect();
        // a new block: the old block's jobs are dropped
        assert_eq!(ids, [(5, true)]);

        // job 4 was dropped with prevhash 5: a prevhash naming it finds no
        // job, so the queued work is void
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash_of(4, 1003, 0xce));
        let ev = events(&mut s);
        assert!(!ev.iter().any(|e| matches!(e, Event::ExtendedJob { .. })));
        assert!(ev.contains(&Event::Invalidate));
    }

    fn open_standard() -> Session {
        let mut s = Session::new(false);
        let mut m = open_extended(8, b"");
        m.drain(40..42); // standard channel omits extranonce_size
        assert!(s.open_channel_success(MSG_OPEN_STANDARD_MINING_CHANNEL_SUCCESS, &m));
        events(&mut s);
        s
    }

    fn std_job(job_id: u32, min_ntime: Option<u32>) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend(7u32.to_le_bytes());
        m.extend(job_id.to_le_bytes());
        match min_ntime {
            Some(t) => {
                m.push(1);
                m.extend(t.to_le_bytes());
            }
            None => m.push(0),
        }
        m.extend(0x2000_0000u32.to_le_bytes());
        m.extend([0x11; 32]);
        m
    }

    #[test]
    fn standard_jobs_clean_only_on_a_new_block() {
        let mut s = open_standard();
        let jobs = |s: &mut Session| -> Vec<(u32, bool)> {
            events(s)
                .iter()
                .filter_map(|e| match e {
                    Event::StandardJob { job, clean, .. } => Some((job.job_id, *clean)),
                    _ => None,
                })
                .collect()
        };
        s.handle(MSG_NEW_MINING_JOB, &std_job(1, None));
        assert!(jobs(&mut s).is_empty());
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        assert_eq!(jobs(&mut s), [(1, true)]);
        // the same block: the older jobs stay
        s.handle(MSG_NEW_MINING_JOB, &std_job(2, Some(1001)));
        assert_eq!(jobs(&mut s), [(2, false)]);
        // a new block
        s.handle(MSG_NEW_MINING_JOB, &std_job(3, None));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(3, 1002));
        assert_eq!(jobs(&mut s), [(3, true)]);
    }

    #[test]
    fn standard_jobs_are_ignored_on_an_extended_channel() {
        let mut s = Session::new(true);
        s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"\xaa"),
        );
        s.handle(MSG_NEW_MINING_JOB, &std_job(1, None));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        s.handle(MSG_NEW_MINING_JOB, &std_job(2, Some(1001)));
        let ev = events(&mut s);
        assert!(!ev.iter().any(|e| matches!(e, Event::StandardJob { .. })));
    }

    #[test]
    fn a_prevhash_without_its_job_cleans_with_the_next_job() {
        // Extended channel: the prevhash names a job that is not waiting.
        let mut s = Session::new(true);
        s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"\xaa"),
        );
        let jobs = |s: &mut Session| -> Vec<(u32, bool)> {
            events(s)
                .iter()
                .filter_map(|e| match e {
                    Event::ExtendedJob { job, clean, .. } => Some((job.job_id, *clean)),
                    _ => None,
                })
                .collect()
        };
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(1, None, true));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        assert_eq!(jobs(&mut s), [(1, true)]);

        // job 9 was never sent, and job 17 has taken its slot: the work for
        // the old block is invalidated
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(17, None, true));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash_of(9, 1002, 0xce));
        assert_eq!(
            events(&mut s),
            [
                Event::NetworkDifficulty(0x1703_4219),
                Event::Invalidate,
                Event::ValidNotify
            ]
        );
        // the first job of the new block still drops the old block's jobs
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(18, Some(1003), true));
        assert_eq!(jobs(&mut s), [(18, true)]);
        // and only that one
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(19, Some(1004), true));
        assert_eq!(jobs(&mut s), [(19, false)]);

        // the same prev hash again, for a job that is not waiting: spec
        // 5.3.17 makes every other job invalid, also for the same block
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash_of(99, 1005, 0xce));
        assert_eq!(
            events(&mut s),
            [
                Event::NetworkDifficulty(0x1703_4219),
                Event::Invalidate,
                Event::ValidNotify
            ]
        );

        // Standard channel: the prevhash arrives before any job.
        let mut s = open_standard();
        let jobs = |s: &mut Session| -> Vec<(u32, bool)> {
            events(s)
                .iter()
                .filter_map(|e| match e {
                    Event::StandardJob { job, clean, .. } => Some((job.job_id, *clean)),
                    _ => None,
                })
                .collect()
        };
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        assert!(events(&mut s).contains(&Event::Invalidate));
        s.handle(MSG_NEW_MINING_JOB, &std_job(2, Some(1001)));
        assert_eq!(jobs(&mut s), [(2, true)]);
        s.handle(MSG_NEW_MINING_JOB, &std_job(3, Some(1002)));
        assert_eq!(jobs(&mut s), [(3, false)]);
    }

    #[test]
    fn extranonce_prefix_is_pinned_at_arrival() {
        let mut s = Session::new(true);
        s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b"\x01"),
        );
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(1, None, true));
        s.handle(MSG_SET_EXTRANONCE_PREFIX, &prefix_msg(b"\x02\x02"));
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(2, None, true));
        // each future job is activated by its own prevhash
        let prefixes = |s: &mut Session| -> Vec<(u32, Vec<u8>)> {
            events(s)
                .into_iter()
                .filter_map(|e| {
                    if let Event::ExtendedJob { job, .. } = e {
                        Some((job.job_id, job.extranonce_prefix))
                    } else {
                        None
                    }
                })
                .collect()
        };
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        assert_eq!(prefixes(&mut s), [(1, vec![1])]);
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(2, None, true));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash_of(2, 1001, 0xce));
        assert_eq!(prefixes(&mut s), [(2, vec![2, 2])]);
    }

    #[test]
    fn version_rolling_must_be_allowed() {
        let mut s = Session::new(true);
        assert!(s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &open_extended(8, b"")));
        events(&mut s);
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(1, Some(5), false));
        assert_eq!(events(&mut s), [Event::SetupFailed]);
    }

    #[test]
    fn shares() {
        let mut s = Session::new(true);
        s.open_channel_success(
            MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            &open_extended(8, b""),
        );
        events(&mut s);
        let f = s.submit(b"12", b"0000000000000001", 3, 4, 5).unwrap();
        assert_eq!(&f[..6], &[0x00, 0x80, 0x1b, 33, 0, 0]);
        assert_eq!(&f[6..14], &[7, 0, 0, 0, 0, 0, 0, 0]); // channel 7, sequence 0
        assert_eq!(&f[14..18], &12u32.to_le_bytes());
        assert_eq!(&f[30..], &[8, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert!(s.submit(b"1", &[b'0'; 66], 0, 0, 0).is_none());
        assert!(s.submit(b"1", b"", 0, 0, 0).is_none());
        let f = s.submit(b"1", b"0000000000000000", 0, 0, 0).unwrap();
        assert_eq!((f[2], &f[10..14]), (0x1b, &1u32.to_le_bytes()[..]));
        let mut standard = open_standard();
        let f = standard.submit(b"1", b"", 0, 0, 0).unwrap();
        assert_eq!((f[2], &f[10..14]), (0x1a, &0u32.to_le_bytes()[..]));

        let mut ok = 7u32.to_le_bytes().to_vec();
        ok.extend([0; 4]);
        ok.extend(5000u32.to_le_bytes());
        ok.extend([0; 8]);
        s.handle(MSG_SUBMIT_SHARES_SUCCESS, &ok);
        let mut err = 7u32.to_le_bytes().to_vec();
        err.extend([0; 4]);
        err.push(5);
        err.extend(b"stale");
        s.handle(MSG_SUBMIT_SHARES_ERROR, &err);
        assert_eq!(
            events(&mut s),
            [
                Event::SharesAccepted(1000),
                Event::ShareRejected(b"stale".to_vec())
            ]
        );
    }

    #[test]
    fn decimal_job_ids() {
        assert_eq!(parse_job_id(b"4294967295"), Some(u32::MAX));
        assert_eq!(parse_job_id(b"4294967296"), None);
        assert_eq!(parse_job_id(b" 42x"), None);
        assert_eq!(parse_job_id(b""), None);
    }

    fn addressed(mut payload: Vec<u8>, id: u32) -> Vec<u8> {
        payload[..4].copy_from_slice(&id.to_le_bytes());
        payload
    }

    #[test]
    fn submits_require_channel_type_and_exact_extranonce() {
        let mut s = Session::new(true);
        assert!(s.submit(b"1", b"0000000000000000", 0, 0, 0).is_none());
        assert!(s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &open_extended(8, b"")));
        for bad in [&b""[..], b"00000000000000", b"000000000000000", b"000000000000000z", b"000000000000000000"] {
            assert!(s.submit(b"1", bad, 0, 0, 0).is_none());
        }
        assert!(s.submit(b"12x", b"0000000000000000", 0, 0, 0).is_none());
        let f = s.submit(b"12", b"0123456789ABCDEF", 1, 2, 3).unwrap();
        assert_eq!(f[2], 0x1b);
        assert_eq!(&f[10..14], &0u32.to_le_bytes());
        assert_eq!(&f[30..], &[8, 1, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        let mut standard = open_standard();
        assert!(standard.submit(b"1", b"00", 0, 0, 0).is_none());
        assert_eq!(standard.submit(b"1", b"", 0, 0, 0).unwrap()[2], 0x1a);
    }

    #[test]
    fn unrelated_channel_cannot_change_active_work() {
        let mut s = Session::new(true);
        assert!(s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &open_extended(8, b"a")));
        events(&mut s);
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &addressed(ext_job(8, None, false), 99));
        s.handle(MSG_SET_NEW_PREV_HASH, &addressed(prev_hash(8, 1000), 99));
        s.handle(MSG_SET_EXTRANONCE_PREFIX, &addressed(prefix_msg(b"b"), 99));
        s.handle(MSG_SET_EXTRANONCE_PREFIX, &addressed(prefix_msg(b"c"), 0));
        let mut target = vec![0xff; 36];
        target[..4].copy_from_slice(&99u32.to_le_bytes());
        s.handle(MSG_SET_TARGET, &target);
        assert!(events(&mut s).is_empty());
        assert!(s.prev.is_none());
        assert_eq!(s.extranonce_prefix.as_slice(), b"a");
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(8, None, true));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(8, 1000));
        assert!(events(&mut s).iter().any(|e| matches!(e, Event::ExtendedJob { job, clean: true, .. } if job.job_id == 8)));
    }

    #[test]
    fn group_broadcast_and_reassignment_preserve_routing() {
        let mut s = Session::new(true);
        assert!(s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &open_extended(8, b"")));
        events(&mut s);
        let mut group = 42u32.to_le_bytes().to_vec();
        group.extend(1u16.to_le_bytes());
        group.extend(7u32.to_le_bytes());
        s.handle(MSG_SET_GROUP_CHANNEL, &group[..9]); // truncated, no mutation
        assert_eq!(s.group_channel_id, 0);
        s.handle(MSG_SET_GROUP_CHANNEL, &group);
        assert_eq!(s.group_channel_id, 42);
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &addressed(ext_job(1, None, true), 42));
        s.handle(MSG_SET_NEW_PREV_HASH, &addressed(prev_hash(1, 1000), 42));
        assert!(events(&mut s).iter().any(|e| matches!(e, Event::ExtendedJob { job, .. } if job.job_id == 1)));
        s.handle(MSG_SET_NEW_PREV_HASH, &addressed(prev_hash(2, 1001), 0));
        assert!(events(&mut s).is_empty());
        let mut target = vec![0; 36];
        target[..4].copy_from_slice(&42u32.to_le_bytes());
        target[31] = 1;
        s.handle(MSG_SET_TARGET, &target);
        assert!(matches!(events(&mut s)[..], [Event::SetTarget(_)]));
    }

    #[test]
    fn share_responses_and_close_are_channel_scoped() {
        let mut s = open_standard();
        let mut ok = vec![0; 20];
        ok[..4].copy_from_slice(&99u32.to_le_bytes());
        ok[8..12].copy_from_slice(&1u32.to_le_bytes());
        s.handle(MSG_SUBMIT_SHARES_SUCCESS, &ok);
        let mut err = 99u32.to_le_bytes().to_vec();
        err.extend([0; 4]); err.push(5); err.extend(b"stale");
        s.handle(MSG_SUBMIT_SHARES_ERROR, &err);
        s.handle(MSG_CLOSE_CHANNEL, &[99, 0, 0, 0, 0]);
        assert!(events(&mut s).is_empty());
        s.handle(MSG_SUBMIT_SHARES_SUCCESS, &addressed(ok, 7));
        s.handle(MSG_SUBMIT_SHARES_ERROR, &addressed(err, 7));
        assert_eq!(events(&mut s), [Event::SharesAccepted(1), Event::ShareRejected(b"stale".to_vec())]);
        s.handle(MSG_CLOSE_CHANNEL, &[7, 0, 0, 0, 0]);
        assert_eq!(events(&mut s), [Event::Invalidate, Event::SetupFailed]);
        assert!(s.submit(b"1", b"", 0, 0, 0).is_none());
    }

    #[test]
    fn extended_jobs_do_not_enter_standard_channel() {
        let mut s = open_standard();
        s.handle(MSG_NEW_EXTENDED_MINING_JOB, &ext_job(1, None, false));
        assert!(events(&mut s).is_empty());
        s.handle(MSG_NEW_MINING_JOB, &std_job(1, None));
        s.handle(MSG_SET_NEW_PREV_HASH, &prev_hash(1, 1000));
        assert!(events(&mut s).iter().any(|e| matches!(e, Event::StandardJob { job, .. } if job.job_id == 1)));
    }


    #[test]
    fn handshake_matches_requested_protocol_and_channel() {
        let mut s = Session::new(true);
        assert!(!s.setup_success(MSG_SETUP_CONNECTION_SUCCESS, &[3, 0, 0, 0, 0, 0]));
        assert!(s.setup_success(MSG_SETUP_CONNECTION_SUCCESS, &[2, 0, 0, 0, 0, 0]));
        let mut bad = open_extended(8, b"");
        bad[..4].copy_from_slice(&2u32.to_le_bytes());
        assert!(!s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &bad));
        let mut bad = open_extended(8, b"");
        let n = bad.len();
        bad[n-4..].copy_from_slice(&7u32.to_le_bytes());
        assert!(!s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &bad));
        assert!(!s.channel_open);
        assert!(events(&mut s).is_empty());
        assert!(s.open_channel_success(MSG_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, &open_extended(8, b"")));
        assert!(s.channel_open);
    }

}
